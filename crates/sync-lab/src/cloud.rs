use crate::library::{Content, Library, Node, ROOT};
use base64::{Engine, engine::general_purpose::STANDARD};
use http_body_util::{BodyExt, Limited, channel::Channel};
use hyper::body::{Bytes, Incoming};
use hyper::header::{CONTENT_LENGTH, HeaderMap};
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
const API: &str = "api.put.io";
const UPLOAD: &str = "upload.put.io";
const MEDIA: &str = "s1.put.io";
const DOWNLOAD_TOKEN: &str = "lab-download-token";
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
    /// Accept half of the bytes in one upload chunk, then close the connection.
    CutUpload,
    /// Flip one bit halfway through the reply.
    Corrupt,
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
    /// Wait between blocks of 16 KiB, in both directions.
    pub pace: Duration,
}

const BLOCK: usize = 16 * 1024;

struct Session {
    name: String,
    parent: u64,
    length: usize,
    bytes: Vec<u8>,
    finished: bool,
}

struct State {
    library: Library,
    token: String,
    codes: BTreeMap<String, bool>,
    requests: Vec<String>,
    unexpected: Vec<String>,
    uploads: Vec<Session>,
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
        let hosts = [API, UPLOAD, MEDIA].map(String::from).to_vec();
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
        let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        listener.set_nonblocking(true)?;
        let address = listener.local_addr()?;
        let state = Arc::new(Mutex::new(State {
            library,
            token: "lab-token".into(),
            codes: BTreeMap::new(),
            requests: Vec::new(),
            unexpected: Vec::new(),
            uploads: Vec::new(),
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
                let Ok(listener) = TcpListener::from_std(listener) else {
                    return;
                };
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
    host: String,
    method: Method,
    headers: HeaderMap,
    path: String,
    query: HashMap<String, String>,
    token: Option<String>,
    body: Bytes,
}

impl Call {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name)?.to_str().ok()
    }
}

enum Body {
    Text(Bytes),
    File { content: Content, offset: u64 },
}

impl Body {
    fn len(&self) -> u64 {
        match self {
            Self::Text(bytes) => bytes.len() as u64,
            Self::File { content, offset } => content.size() - offset,
        }
    }

    fn read(&self, at: u64, count: usize) -> Vec<u8> {
        match self {
            Self::Text(bytes) => bytes[at as usize..at as usize + count].to_vec(),
            Self::File { content, offset } => {
                let mut block = vec![0; count];
                content.read_at(offset + at, &mut block);
                block
            }
        }
    }
}

struct Reply {
    status: StatusCode,
    headers: Vec<(&'static str, String)>,
    body: Body,
}

fn json(status: StatusCode, body: Value) -> Reply {
    Reply {
        status,
        headers: vec![("Content-Type", "application/json".into())],
        body: Body::Text(body.to_string().into()),
    }
}

fn refuse(status: StatusCode, error: &str) -> Reply {
    json(status, json!({"status": "ERROR", "error_type": error}))
}

fn tus(status: StatusCode, headers: Vec<(&'static str, String)>) -> Reply {
    let mut reply = Reply {
        status,
        headers,
        body: Body::Text(Bytes::new()),
    };
    reply.headers.push(("Tus-Resumable", "1.0.0".into()));
    reply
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
    let _open = Open::new(&state);
    let (head, body) = request.into_parts();
    let text = |name: &str| {
        let value = head.headers.get(name)?;
        value.to_str().ok().map(str::to_owned)
    };
    let mut call = Call {
        host: text("Host").unwrap_or_default(),
        token: text("Authorization")
            .and_then(|value| value.strip_prefix("Token ").map(str::to_owned)),
        path: head.uri.path().to_owned(),
        query: pairs(head.uri.query().unwrap_or_default()),
        method: head.method,
        headers: head.headers,
        body: Bytes::new(),
    };
    let line = match call.host.as_str() {
        API => format!("{} {}", call.method, head.uri),
        host => {
            let place = call.header("Range").or(call.header("Upload-Offset"));
            let line = format!(
                "{} https://{host}{} {}",
                call.method,
                call.path,
                place.unwrap_or_default()
            );
            line.trim_end().to_owned()
        }
    };
    let (fault, link) = {
        let mut state = lock(&state);
        let at = state.received;
        state.received += 1;
        state.requests.push(line.clone());
        let fault = state.faults.remove(&at);
        if let Some(Fault::Spent { seconds, early }) = fault {
            state.spent_until = Some((SystemTime::now() + Duration::from_secs(seconds), early));
        }
        (fault, state.link)
    };
    let refusal = match fault {
        Some(Fault::Unavailable) => Some(refuse(
            StatusCode::SERVICE_UNAVAILABLE,
            "ServiceUnavailable",
        )),
        Some(Fault::Limited(seconds)) => {
            let mut reply = refuse(StatusCode::TOO_MANY_REQUESTS, "TooManyRequests");
            reply.headers.push(("Retry-After", seconds.to_string()));
            Some(reply)
        }
        _ => None,
    };
    let reply = if let Some(reply) = refusal {
        Some(reply)
    } else if call.host == UPLOAD && call.method == Method::PATCH {
        Some(receive(&state, &call, body, fault, link).await?)
    } else {
        if let Ok(body) = Limited::new(body, MAX_REQUEST).collect().await {
            call.body = body.to_bytes();
        }
        let mut state = lock(&state);
        match call.host.as_str() {
            API => state
                .exceeded(&call)
                .or_else(|| state.route(&call, fault == Some(Fault::ShortListing))),
            UPLOAD => state.upload(&call),
            MEDIA => state.media(&call),
            _ => None,
        }
    };
    let reply = reply.unwrap_or_else(|| {
        lock(&state).unexpected.push(line);
        refuse(StatusCode::NOT_FOUND, "NotFound")
    });
    match fault {
        Some(Fault::Stall) => std::future::pending().await,
        Some(Fault::LostReply) => return Err(io::ErrorKind::ConnectionAborted.into()),
        _ => tokio::time::sleep(link.delay).await,
    }
    let length = reply.body.len();
    let mut response = Response::builder().status(reply.status);
    if reply.status != StatusCode::NO_CONTENT && call.method != Method::HEAD {
        response = response.header(CONTENT_LENGTH, length);
    }
    for (name, value) in reply.headers {
        response = response.header(name, value);
    }
    let (mut sender, channel) = Channel::new(1);
    tokio::spawn(async move {
        let cut = fault == Some(Fault::CutReply);
        let end = if cut { length / 2 } else { length };
        let mut at = 0;
        while at < end {
            let next = end.min(at + BLOCK as u64);
            if at > 0 {
                tokio::time::sleep(link.pace).await;
            }
            let mut block = reply.body.read(at, (next - at) as usize);
            if fault == Some(Fault::Corrupt) && (at..next).contains(&(length / 2)) {
                block[(length / 2 - at) as usize] ^= 1;
            }
            if sender.send_data(block.into()).await.is_err() {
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

async fn receive(
    state: &Mutex<State>,
    call: &Call,
    mut body: Incoming,
    fault: Option<Fault>,
    link: Link,
) -> io::Result<Reply> {
    let mut at = match lock(state).resume(call) {
        Ok(at) => at,
        Err(reply) => return Ok(reply),
    };
    let expected = call
        .header("Content-Length")
        .and_then(|n| n.parse::<usize>().ok());
    let stop = match (fault, expected) {
        (Some(Fault::CutUpload), Some(length)) => at + length / 2,
        _ => usize::MAX,
    };
    while let Some(frame) = body.frame().await {
        let frame = frame.map_err(io::Error::other)?;
        let Ok(data) = frame.into_data() else {
            continue;
        };
        for block in data.chunks(BLOCK) {
            let block = &block[..block.len().min(stop - at)];
            if let Err(reply) = lock(state).append(call, at, block) {
                return Ok(reply);
            }
            at += block.len();
            if at == stop {
                return Err(io::ErrorKind::ConnectionAborted.into());
            }
            tokio::time::sleep(link.pace).await;
        }
    }
    Ok(lock(state).finish(call, at))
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
        "size": node.file.as_ref().map_or(0, |(content, _)| content.size()),
        "crc32": node.file.as_ref().map(|(_, crc)| format!("{crc:08x}")),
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
    fn route(&mut self, call: &Call, short: bool) -> Option<Reply> {
        let path = call.path.strip_prefix("/v2/")?;
        let ok = |body| Some(json(StatusCode::OK, body));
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
        if let Some(id) = path
            .strip_prefix("files/")
            .and_then(|path| path.strip_suffix("/download"))
            && call.method == Method::GET
        {
            return Some(self.redirect(call, id.parse().ok()?));
        }
        if !self.authorized(call) {
            return Some(refuse(StatusCode::UNAUTHORIZED, "invalid_token"));
        }
        let size = || call.query.get("per_page")?.parse::<usize>().ok();
        match (call.method.as_str(), path) {
            ("GET", "files/list") => {
                let parent = call.query.get("parent_id")?.parse().ok()?;
                Some(self.list(parent, 0, size()?, short))
            }
            ("POST", "files/list/continue") => {
                let form = pairs(std::str::from_utf8(&call.body).ok()?);
                let (parent, start) = form.get("cursor")?.split_once('x')?;
                Some(self.list(parent.parse().ok()?, start.parse().ok()?, size()?, short))
            }
            ("GET", "account/info") => {
                let token = call.query.get("download_token").map(|_| DOWNLOAD_TOKEN);
                ok(json!({"status": "OK", "info": {"user_id": ACCOUNT, "download_token": token}}))
            }
            ("GET", path) => {
                let id = path.strip_prefix("files/")?.parse().ok()?;
                Some(match self.library.node(id) {
                    Some(node) => json(
                        StatusCode::OK,
                        json!({"status": "OK", "file": describe(id, node)}),
                    ),
                    None if id == ROOT => {
                        json(StatusCode::OK, json!({"status": "OK", "file": root()}))
                    }
                    None => refuse(StatusCode::NOT_FOUND, "NotFound"),
                })
            }
            _ => None,
        }
    }

    fn exceeded(&mut self, call: &Call) -> Option<Reply> {
        let (kind, limit) = match call.path.as_str() {
            "/v2/files/list" => (0, LISTINGS),
            "/v2/files/list/continue" => (1, CONTINUATIONS),
            _ => return None,
        };
        let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?;
        let window = now.as_secs() / WINDOW.as_secs();
        if self.window != window {
            self.window = window;
            self.spent = [0; 2];
        }
        let reset = match self.spent_until {
            Some((until, early)) if until > SystemTime::now() => {
                until.duration_since(UNIX_EPOCH).ok()?.as_secs() + 1 - early
            }
            _ => {
                self.spent[kind] += 1;
                if self.spent[kind] <= limit {
                    return None;
                }
                (window + 1) * WINDOW.as_secs()
            }
        };
        self.refused += 1;
        let mut reply = refuse(StatusCode::TOO_MANY_REQUESTS, "TooManyRequests");
        reply.headers.extend([
            ("X-RateLimit-Limit", limit.to_string()),
            ("X-RateLimit-Remaining", "0".into()),
            ("X-RateLimit-Reset", reset.to_string()),
        ]);
        Some(reply)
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
        json(
            StatusCode::OK,
            json!({"status": "OK", "oauth_token": token}),
        )
    }

    fn list(&self, parent: u64, returned: usize, size: usize, short: bool) -> Reply {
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
        let more = end < total && !short;
        let mut body = json!({
            "status": "OK",
            "files": files.get(returned..end).unwrap_or_default(),
            "total": total,
            "cursor": more.then(|| format!("{parent}x{end}")),
        });
        if returned == 0 {
            body["parent"] = folder;
        }
        json(StatusCode::OK, body)
    }

    fn redirect(&self, call: &Call, id: u64) -> Reply {
        if !self.authorized(call) && call.token.as_deref() != Some(DOWNLOAD_TOKEN) {
            return refuse(StatusCode::UNAUTHORIZED, "invalid_token");
        }
        if self.library.node(id).is_none_or(|node| node.file.is_none()) {
            return refuse(StatusCode::NOT_FOUND, "NotFound");
        }
        let mut reply = json(StatusCode::FOUND, Value::Null);
        let location = format!("https://{MEDIA}/download/{id}?u=lab&oauth_token={DOWNLOAD_TOKEN}");
        reply.headers.push(("Location", location));
        reply
    }

    fn media(&self, call: &Call) -> Option<Reply> {
        let id = call.path.strip_prefix("/download/")?.parse().ok()?;
        if call.method != Method::GET || call.token.is_some() {
            return None;
        }
        if call.query.get("oauth_token").map(String::as_str) != Some(DOWNLOAD_TOKEN) {
            return Some(refuse(StatusCode::FORBIDDEN, "Forbidden"));
        }
        let Some((content, _)) = self.library.node(id).and_then(|node| node.file.as_ref()) else {
            return Some(refuse(StatusCode::NOT_FOUND, "NotFound"));
        };
        let size = content.size();
        let start = match call.header("Range") {
            Some(range) => Some(
                range
                    .strip_prefix("bytes=")?
                    .strip_suffix('-')?
                    .parse::<u64>()
                    .ok()?,
            ),
            None => None,
        };
        let (status, offset, range) = match start {
            Some(start) if size > 0 && start >= size => {
                let mut reply = refuse(StatusCode::RANGE_NOT_SATISFIABLE, "InvalidRange");
                reply
                    .headers
                    .push(("Content-Range", format!("bytes */{size}")));
                return Some(reply);
            }
            Some(start) if size > 0 => {
                let range = format!("bytes {start}-{}/{size}", size - 1);
                (StatusCode::PARTIAL_CONTENT, start, Some(range))
            }
            _ => (StatusCode::OK, 0, None),
        };
        let mut headers = vec![("Content-Type", "application/octet-stream".into())];
        headers.extend(range.map(|range| ("Content-Range", range)));
        Some(Reply {
            status,
            headers,
            body: Body::File {
                content: content.clone(),
                offset,
            },
        })
    }

    fn session(&mut self, call: &Call) -> Result<&mut Session, Reply> {
        let gone = || tus(StatusCode::NOT_FOUND, vec![]);
        if !self.authorized(call) {
            return Err(tus(StatusCode::UNAUTHORIZED, vec![]));
        }
        let id = call.path.strip_prefix("/files/").ok_or_else(gone)?;
        let index = usize::from_str_radix(id, 16).map_err(|_| gone())?;
        self.uploads
            .get_mut(index)
            .filter(|session| session.length != usize::MAX)
            .ok_or_else(gone)
    }

    fn upload(&mut self, call: &Call) -> Option<Reply> {
        if call.header("Tus-Resumable") != Some("1.0.0") {
            return None;
        }
        if call.method == Method::POST && call.path == "/files/" {
            return self.create(call);
        }
        let session = match self.session(call) {
            Ok(session) => session,
            Err(reply) => return Some(reply),
        };
        match call.method {
            Method::HEAD => Some(tus(
                StatusCode::OK,
                vec![
                    ("Upload-Length", session.length.to_string()),
                    ("Upload-Offset", session.bytes.len().to_string()),
                ],
            )),
            Method::DELETE => {
                session.length = usize::MAX;
                session.bytes = Vec::new();
                Some(tus(StatusCode::NO_CONTENT, vec![]))
            }
            _ => None,
        }
    }

    fn create(&mut self, call: &Call) -> Option<Reply> {
        if !self.authorized(call) {
            return Some(tus(StatusCode::UNAUTHORIZED, vec![]));
        }
        let mut fields = HashMap::new();
        for field in call.header("Upload-Metadata")?.split(',') {
            let (key, value) = field.split_once(' ')?;
            fields.insert(key, String::from_utf8(STANDARD.decode(value).ok()?).ok()?);
        }
        let enabled = |key| fields.get(key).map(String::as_str) == Some("true");
        if !enabled("no-torrent") || enabled("overwrite") {
            return None;
        }
        let location = format!("https://{UPLOAD}/files/{:032x}", self.uploads.len());
        self.uploads.push(Session {
            name: fields.remove("name")?,
            parent: fields.get("parent_id")?.parse().ok()?,
            length: call.header("Upload-Length")?.parse().ok()?,
            bytes: Vec::new(),
            finished: false,
        });
        Some(tus(StatusCode::CREATED, vec![("Location", location)]))
    }

    fn resume(&mut self, call: &Call) -> Result<usize, Reply> {
        let offset = call.header("Upload-Offset").and_then(|n| n.parse().ok());
        let session = self.session(call)?;
        if session.finished {
            return Err(tus(StatusCode::NOT_FOUND, vec![]));
        }
        offset
            .filter(|offset| *offset == session.bytes.len())
            .ok_or_else(|| tus(StatusCode::CONFLICT, vec![]))
    }

    fn append(&mut self, call: &Call, at: usize, block: &[u8]) -> Result<(), Reply> {
        let session = self.session(call)?;
        if session.bytes.len() != at || block.len() > session.length - at {
            return Err(tus(StatusCode::CONFLICT, vec![]));
        }
        session.bytes.extend_from_slice(block);
        Ok(())
    }

    fn finish(&mut self, call: &Call, end: usize) -> Reply {
        let mut headers = vec![("Upload-Offset", end.to_string())];
        let session = match self.session(call) {
            Ok(session) => session,
            Err(reply) => return reply,
        };
        if end == session.length && !session.finished {
            session.finished = true;
            let (parent, name) = (session.parent, session.name.clone());
            let bytes = session.bytes.clone().into();
            let (id, crc32) = self.library.upload(parent, &name, bytes);
            headers.push(("Putio-File-Id", id.to_string()));
            headers.push(("Putio-File-Crc32", format!("{crc32:08x}")));
        }
        tus(StatusCode::NO_CONTENT, headers)
    }
}
