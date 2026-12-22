use crate::library::{Library, Node, ROOT};
use http_body_util::{BodyExt, Limited, channel::Channel};
use hyper::body::{Bytes, Incoming};
use hyper::header::{AUTHORIZATION, CONTENT_LENGTH, CONTENT_TYPE, HOST, RETRY_AFTER};
use hyper::{Method, Request, Response, StatusCode, service::service_fn};
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::io;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::pki_types::PrivatePkcs8KeyDer;
use tokio_rustls::rustls::{ServerConfig, crypto::ring};

pub const ACCOUNT: u64 = 7;
const TOKEN_ID: u64 = 42;
const HOSTS: [&str; 1] = ["api.put.io"];
const MAX_REQUEST: usize = 64 * 1024;
const LISTINGS: usize = 1_000;
const CONTINUATIONS: usize = 300;

/// put.io counts requests per clock minute. The lab counts them per window of this length.
pub const WINDOW: Duration = Duration::from_secs(2);

/// A way the service can answer one request badly.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    /// End a listing after this page.
    ShortListing,
    /// Do the work, then close the connection without a reply.
    LostReply,
    /// Do the work, then close the connection halfway through the reply.
    CutReply,
    /// Do the work, then never reply.
    Stall,
    /// Refuse with status 503.
    Unavailable,
    /// Refuse with status 429 and a wait in seconds.
    Limited(u64),
    /// Refuse every folder listing for some seconds, as when the quota is spent.
    /// The reported reset time is `early` seconds too soon.
    Spent { seconds: u64, early: u64 },
}

/// How fast every reply travels.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Link {
    /// Wait before each reply starts.
    pub delay: Duration,
    /// Wait between blocks of 16 KiB.
    pub pace: Duration,
}

const BLOCK: usize = 16 * 1024;

struct State {
    library: Library,
    token: String,
    codes: BTreeMap<String, bool>,
    requests: Vec<String>,
    unexpected: Vec<String>,
    received: usize,
    open: usize,
    peak: usize,
    faults: BTreeMap<usize, Fault>,
    link: Link,
    window: u64,
    spent_until: Option<(SystemTime, u64)>,
    spent: [usize; 2],
    refused: usize,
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
            received: 0,
            open: 0,
            peak: 0,
            faults: BTreeMap::new(),
            link: Link::default(),
            window: 0,
            spent_until: None,
            spent: [0; 2],
            refused: 0,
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

    /// Schedule a fault for the request that follows `skip` others.
    pub fn fail(&self, skip: usize, fault: Fault) {
        let mut state = lock(&self.state);
        let at = state.received + skip;
        state.faults.insert(at, fault);
    }

    pub fn set_link(&self, link: Link) {
        lock(&self.state).link = link;
    }

    /// Take the requests received since the last call, without credentials.
    pub fn take_requests(&self) -> Vec<String> {
        std::mem::take(&mut lock(&self.state).requests)
    }

    /// Take the highest number of requests answered at the same time.
    pub fn take_peak(&self) -> usize {
        std::mem::take(&mut lock(&self.state).peak)
    }

    /// Take the number of requests refused for exceeding a quota.
    pub fn take_refused(&self) -> usize {
        std::mem::take(&mut lock(&self.state).refused)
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
        let _ = stream.set_nodelay(true);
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

struct Open(Arc<Mutex<State>>);

impl Open {
    fn new(state: &Arc<Mutex<State>>) -> Self {
        let mut held = lock(state);
        held.open += 1;
        held.peak = held.peak.max(held.open);
        Self(state.clone())
    }
}

impl Drop for Open {
    fn drop(&mut self) {
        lock(&self.0).open -= 1;
    }
}

async fn answer(
    state: Arc<Mutex<State>>,
    request: Request<Incoming>,
) -> io::Result<Response<Channel<Bytes, io::Error>>> {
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
    let _open = Open::new(&state);
    let (status, body, fault, link, reset) = {
        let mut state = lock(&state);
        let at = state.received;
        state.received += 1;
        state.requests.push(line.clone());
        let fault = state.faults.remove(&at);
        if let Some(Fault::Spent { seconds, early }) = fault {
            state.spent_until = Some((SystemTime::now() + Duration::from_secs(seconds), early));
        }
        let quota = state.exceeded(&call);
        let reply = match fault {
            _ if quota.is_some() => refuse(StatusCode::TOO_MANY_REQUESTS, "TooManyRequests"),
            Some(Fault::Unavailable) => {
                refuse(StatusCode::SERVICE_UNAVAILABLE, "ServiceUnavailable")
            }
            Some(Fault::Limited(_)) => refuse(StatusCode::TOO_MANY_REQUESTS, "TooManyRequests"),
            _ => known
                .then(|| state.route(&call))
                .flatten()
                .unwrap_or_else(|| {
                    state.unexpected.push(line);
                    refuse(StatusCode::NOT_FOUND, "NotFound")
                }),
        };
        let (status, mut body) = reply;
        if fault == Some(Fault::ShortListing) {
            body["cursor"] = Value::Null;
        }
        (
            status,
            Bytes::from(body.to_string()),
            fault,
            state.link,
            quota,
        )
    };
    match fault {
        Some(Fault::Stall) => std::future::pending().await,
        Some(Fault::LostReply) => return Err(io::ErrorKind::ConnectionAborted.into()),
        _ => tokio::time::sleep(link.delay).await,
    }
    let mut response = Response::builder()
        .status(status)
        .header(CONTENT_TYPE, "application/json")
        .header(CONTENT_LENGTH, body.len());
    if let Some(Fault::Limited(seconds)) = fault {
        response = response.header(RETRY_AFTER, seconds);
    }
    if let Some((limit, reset)) = reset {
        response = response
            .header("X-RateLimit-Limit", limit)
            .header("X-RateLimit-Remaining", 0)
            .header("X-RateLimit-Reset", reset);
    }
    let (mut sender, channel) = Channel::new(1);
    let cut = fault == Some(Fault::CutReply);
    tokio::spawn(async move {
        let end = if cut { body.len() / 2 } else { body.len() };
        let mut at = 0;
        while at < end {
            let next = end.min(at + BLOCK);
            if at > 0 {
                tokio::time::sleep(link.pace).await;
            }
            if sender.send_data(body.slice(at..next)).await.is_err() {
                return;
            }
            at = next;
        }
        if cut {
            sender.abort(io::ErrorKind::ConnectionAborted.into());
        }
    });
    response.body(channel).map_err(io::Error::other)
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

    fn exceeded(&mut self, call: &Call) -> Option<(usize, u64)> {
        let (kind, limit) = match call.path.as_str() {
            "/v2/files/list" => (0, LISTINGS),
            "/v2/files/list/continue" => (1, CONTINUATIONS),
            _ => return None,
        };
        let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?;
        if let Some((until, early)) = self.spent_until {
            if until > SystemTime::now() {
                self.refused += 1;
                let until = until.duration_since(UNIX_EPOCH).ok()?.as_secs();
                return Some((limit, until + 1 - early));
            }
            self.spent_until = None;
        }
        let window = now.as_secs() / WINDOW.as_secs();
        if self.window != window {
            self.window = window;
            self.spent = [0; 2];
        }
        self.spent[kind] += 1;
        (self.spent[kind] > limit).then(|| {
            self.refused += 1;
            (limit, (window + 1) * WINDOW.as_secs())
        })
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

    fn list(&self, parent: u64, returned: usize, size: usize) -> Reply {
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
        let end = returned.saturating_add(size.clamp(1, 1000)).min(total);
        let more = end < total;
        let mut body = json!({
            "status": "OK",
            "files": files.get(returned..end).unwrap_or_default(),
            "total": total,
            "cursor": more.then(|| format!("{parent}x{end}")),
        });
        if returned == 0 {
            body["parent"] = folder;
        }
        (StatusCode::OK, body)
    }
}
