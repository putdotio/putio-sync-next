use crate::library::{Library, Node, ROOT};
use http_body_util::{BodyExt, Full, Limited};
use hyper::body::{Bytes, Incoming};
use hyper::header::{AUTHORIZATION, CONTENT_TYPE, HOST};
use hyper::{Method, Request, Response, StatusCode, service::service_fn};
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::convert::Infallible;
use std::io;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::pki_types::PrivatePkcs8KeyDer;
use tokio_rustls::rustls::{ServerConfig, crypto::ring};

pub const ACCOUNT: u64 = 7;
const TOKEN_ID: u64 = 42;
const HOSTS: [&str; 1] = ["api.put.io"];
const MAX_REQUEST: usize = 64 * 1024;

/// A way the service can misbehave until cleared.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    /// End every multi-page listing after its first page.
    ShortListing,
}

struct State {
    library: Library,
    token: String,
    codes: BTreeMap<String, bool>,
    requests: Vec<String>,
    unexpected: Vec<String>,
    fault: Option<Fault>,
}

/// A put.io library served over HTTPS on loopback.
pub struct Cloud {
    address: SocketAddr,
    certificate: Vec<u8>,
    state: Arc<Mutex<State>>,
    stop: Option<oneshot::Sender<()>>,
    server: Option<JoinHandle<()>>,
}

fn lock(state: &Mutex<State>) -> MutexGuard<'_, State> {
    state.lock().unwrap_or_else(|error| error.into_inner())
}

impl Cloud {
    pub fn start(library: Library) -> io::Result<Self> {
        let hosts = HOSTS.map(String::from).to_vec();
        let signed = rcgen::generate_simple_self_signed(hosts).map_err(io::Error::other)?;
        let certificate = signed.cert.der().to_vec();
        let key = PrivatePkcs8KeyDer::from(signed.signing_key.serialize_der());
        #[expect(deprecated, reason = "Match reqwest's ring provider on loopback only")]
        let provider = ring::default_provider();
        let config = ServerConfig::builder_with_provider(provider.into())
            .with_safe_default_protocol_versions()
            .map_err(io::Error::other)?
            .with_no_client_auth()
            .with_single_cert(vec![signed.cert.der().clone()], key.into())
            .map_err(io::Error::other)?;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let listener = runtime.block_on(TcpListener::bind((Ipv4Addr::LOCALHOST, 0)))?;
        let address = listener.local_addr()?;
        let state = Arc::new(Mutex::new(State {
            library,
            token: "lab-token".into(),
            codes: BTreeMap::new(),
            requests: Vec::new(),
            unexpected: Vec::new(),
            fault: None,
        }));
        let (stop, stopped) = oneshot::channel();
        let shared = state.clone();
        let server = thread::spawn(move || {
            runtime.block_on(async {
                tokio::select! {
                    () = serve(listener, TlsAcceptor::from(Arc::new(config)), shared) => (),
                    _ = stopped => (),
                }
            });
        });
        Ok(Self {
            address,
            certificate,
            state,
            stop: Some(stop),
            server: Some(server),
        })
    }

    pub fn address(&self) -> SocketAddr {
        self.address
    }

    /// DER certificate the daemon must trust.
    pub fn certificate(&self) -> &[u8] {
        &self.certificate
    }

    pub fn token(&self) -> String {
        lock(&self.state).token.clone()
    }

    /// Approve a device code as the account owner.
    pub fn approve(&self, code: &str) -> io::Result<()> {
        let mut state = lock(&self.state);
        let approved = state.codes.get_mut(code).ok_or(io::ErrorKind::NotFound)?;
        *approved = true;
        Ok(())
    }

    /// Read or change the library between requests.
    pub fn library<T>(&self, action: impl FnOnce(&mut Library) -> T) -> T {
        action(&mut lock(&self.state).library)
    }

    pub fn set_fault(&self, fault: Option<Fault>) {
        lock(&self.state).fault = fault;
    }

    /// Take the requests received since the last call, without credentials.
    pub fn take_requests(&self) -> Vec<String> {
        std::mem::take(&mut lock(&self.state).requests)
    }

    /// Requests no put.io endpoint in this stand-in accepts.
    pub fn unexpected(&self) -> Vec<String> {
        lock(&self.state).unexpected.clone()
    }
}

impl Drop for Cloud {
    fn drop(&mut self) {
        self.stop.take();
        if let Some(server) = self.server.take() {
            let _ = server.join();
        }
    }
}

async fn serve(listener: TcpListener, tls: TlsAcceptor, state: Arc<Mutex<State>>) {
    while let Ok((stream, _)) = listener.accept().await {
        let (tls, state) = (tls.clone(), state.clone());
        tokio::spawn(async move {
            let Ok(stream) = tls.accept(stream).await else {
                return;
            };
            let service = service_fn(move |request| answer(state.clone(), request));
            let _ = hyper::server::conn::http1::Builder::new()
                .serve_connection(TokioIo::new(stream), service)
                .await;
        });
    }
}

struct Call {
    method: Method,
    path: String,
    query: HashMap<String, String>,
    token: Option<String>,
    body: Bytes,
}

type Reply = (StatusCode, Value);

fn refuse(status: StatusCode, error: &str) -> Reply {
    (status, json!({"status": "ERROR", "error_type": error}))
}

fn pairs(text: &str) -> HashMap<String, String> {
    text.split('&')
        .filter_map(|pair| pair.split_once('='))
        .map(|(key, value)| (key.into(), value.into()))
        .collect()
}

async fn answer(
    state: Arc<Mutex<State>>,
    request: Request<Incoming>,
) -> Result<Response<Full<Bytes>>, Infallible> {
    let (head, body) = request.into_parts();
    let line = format!("{} {}", head.method, head.uri);
    let text = |name| head.headers.get(name).and_then(|value| value.to_str().ok());
    let known = text(HOST).is_some_and(|host| HOSTS.contains(&host));
    let call = Call {
        token: text(AUTHORIZATION)
            .and_then(|value| value.strip_prefix("Token "))
            .map(str::to_owned),
        path: head.uri.path().to_owned(),
        query: pairs(head.uri.query().unwrap_or_default()),
        method: head.method,
        body: match Limited::new(body, MAX_REQUEST).collect().await {
            Ok(body) => body.to_bytes(),
            Err(_) => Bytes::new(),
        },
    };
    let (status, body) = {
        let mut state = lock(&state);
        state.requests.push(line.clone());
        known
            .then(|| state.route(&call))
            .flatten()
            .unwrap_or_else(|| {
                state.unexpected.push(line);
                refuse(StatusCode::NOT_FOUND, "NotFound")
            })
    };
    let mut response = Response::new(Full::new(Bytes::from(body.to_string())));
    *response.status_mut() = status;
    response.headers_mut().insert(
        CONTENT_TYPE,
        hyper::header::HeaderValue::from_static("application/json"),
    );
    Ok(response)
}

fn timestamp(tick: u64) -> String {
    let (seconds, minutes, hours) = (tick % 60, tick / 60 % 60, tick / 3600 % 24);
    let (day, month) = (tick / 86_400 % 28 + 1, tick / 2_419_200 % 12 + 1);
    format!("2026-{month:02}-{day:02}T{hours:02}:{minutes:02}:{seconds:02}")
}

fn describe(id: u64, node: &Node) -> Value {
    json!({
        "id": id,
        "parent_id": node.parent,
        "name": node.name,
        "file_type": if node.file.is_some() { "VIDEO" } else { "FOLDER" },
        "size": node.file.map_or(0, |(content, _)| content.size),
        "crc32": node.file.map(|(_, crc)| format!("{crc:08x}")),
        "updated_at": timestamp(node.updated),
    })
}

fn root() -> Value {
    json!({
        "id": ROOT,
        "parent_id": null,
        "name": "Your Files",
        "file_type": "FOLDER",
        "size": 0,
        "crc32": null,
        "updated_at": null,
    })
}

fn shared() -> Value {
    json!({
        "id": -2,
        "parent_id": ROOT,
        "name": "Items shared with you",
        "file_type": "FOLDER",
        "folder_type": "SHARED_ROOT",
        "size": 0,
        "crc32": null,
        "updated_at": timestamp(0),
    })
}

impl State {
    fn route(&mut self, call: &Call) -> Option<Reply> {
        let path = call.path.strip_prefix("/v2/")?;
        let ok = |body| Some((StatusCode::OK, body));
        if call.method == Method::GET {
            if path == "oauth2/oob/code" {
                return ok(self.code());
            }
            if let Some(code) = path.strip_prefix("oauth2/oob/code/") {
                return Some(self.claim(code));
            }
            if path == "oauth2/validate" {
                return ok(if self.authorized(call) {
                    json!({
                        "result": true,
                        "user_id": ACCOUNT,
                        "token_id": TOKEN_ID,
                        "token_scope": "default",
                    })
                } else {
                    json!({"result": false})
                });
            }
        }
        if !self.authorized(call) {
            return Some(refuse(StatusCode::UNAUTHORIZED, "invalid_token"));
        }
        let size = || call.query.get("per_page")?.parse::<usize>().ok();
        match (call.method.as_str(), path) {
            ("GET", "files/list") => {
                let parent = call.query.get("parent_id")?.parse().ok()?;
                Some(self.list(parent, 0, size()?))
            }
            ("POST", "files/list/continue") => {
                let form = pairs(std::str::from_utf8(&call.body).ok()?);
                let (parent, start) = form.get("cursor")?.split_once('x')?;
                Some(self.list(parent.parse().ok()?, start.parse().ok()?, size()?))
            }
            ("GET", path) => {
                let id = path.strip_prefix("files/")?.parse().ok()?;
                Some(match self.library.node(id) {
                    Some(node) => (
                        StatusCode::OK,
                        json!({"status": "OK", "file": describe(id, node)}),
                    ),
                    None if id == ROOT => (StatusCode::OK, json!({"status": "OK", "file": root()})),
                    None => refuse(StatusCode::NOT_FOUND, "NotFound"),
                })
            }
            _ => None,
        }
    }

    fn authorized(&self, call: &Call) -> bool {
        call.token.as_deref() == Some(self.token.as_str())
    }

    fn code(&mut self) -> Value {
        let mut index = self.codes.len();
        let mut code = String::new();
        for _ in 0..6 {
            code.insert(0, char::from(b'A' + (index % 26) as u8));
            index /= 26;
        }
        self.codes.insert(code.clone(), false);
        json!({"status": "OK", "code": code, "qr_code_url": "https://put.io/qr"})
    }

    fn claim(&mut self, code: &str) -> Reply {
        let token = match self.codes.get(code) {
            None => return refuse(StatusCode::NOT_FOUND, "NotFound"),
            Some(false) => None,
            Some(true) => {
                self.codes.remove(code);
                Some(self.token.clone())
            }
        };
        (
            StatusCode::OK,
            json!({"status": "OK", "oauth_token": token}),
        )
    }

    /// `start` counts the items already returned, so an edit between pages shifts the rest.
    fn list(&self, parent: u64, start: usize, size: usize) -> Reply {
        let folder = match self.library.node(parent) {
            Some(node) if node.file.is_none() => describe(parent, node),
            None if parent == ROOT => root(),
            _ => return refuse(StatusCode::NOT_FOUND, "NotFound"),
        };
        let mut items: Vec<_> = self.library.children(parent).collect();
        items.sort_by(|a, b| (&a.1.name, a.0).cmp(&(&b.1.name, b.0)));
        let mut files: Vec<_> = (parent == ROOT).then(shared).into_iter().collect();
        files.extend(items.into_iter().map(|(id, node)| describe(id, node)));
        let total = files.len();
        let end = start.saturating_add(size.clamp(1, 1000)).min(total);
        let more = end < total && self.fault != Some(Fault::ShortListing);
        let mut body = json!({
            "status": "OK",
            "files": files.get(start..end).unwrap_or_default(),
            "total": total,
            "cursor": more.then(|| format!("{parent}x{end}")),
        });
        if start == 0 {
            body["parent"] = folder;
        }
        (StatusCode::OK, body)
    }
}
