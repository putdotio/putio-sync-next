pub use crate::events::Frame;
use crate::events::{self, SOCKET};
use crate::library::{Content, Library, Node, ROOT};
use base64::{Engine, engine::general_purpose::STANDARD};
use http_body_util::{BodyExt, Limited, channel::Channel};
use hyper::body::{Body as _, Bytes, Incoming};
use hyper::header::{CONTENT_LENGTH, HeaderMap};
use hyper::{Method, Request, Response, StatusCode, service::service_fn};
use hyper_util::rt::TokioIo;
use percent_encoding::percent_decode_str;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::io;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::net::TcpListener;
use tokio::sync::{broadcast, oneshot, watch};
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::pki_types::PrivatePkcs8KeyDer;
use tokio_rustls::rustls::{ServerConfig, crypto::ring};

pub const ACCOUNT: u64 = 7;
const TOKEN_ID: u64 = 42;
const API: &str = "api.put.io";
const UPLOAD: &str = "upload.put.io";
const MEDIA: &str = "s1.put.io";
/// The server that put.io names for each upload.
const UPLOADED: &str = "s98.put.io";
const DOWNLOAD_TOKEN: &str = "lab-download-token";
const MAX_REQUEST: usize = 64 * 1024;
const LISTINGS: usize = 1_000;
const CONTINUATIONS: usize = 300;

/// put.io counts requests per clock minute. The lab counts them per window of this length.
pub const WINDOW: Duration = Duration::from_secs(2);

/// A way the service can answer one request badly.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    /// End a listing after this page. It waits for the next listing request.
    ShortListing,
    /// Do the work, then close the connection without a reply.
    LostReply,
    /// Do the work, then close the connection halfway through the reply. An empty reply is lost.
    CutReply,
    /// Accept half of the bytes in one upload chunk, then close the connection.
    CutUpload,
    /// Flip one bit halfway through the reply.
    Corrupt,
    /// Do the work, then never reply.
    Stall,
    /// Refuse with status 503.
    Unavailable,
    /// Refuse with status 403 and a web page, as a server in between can do.
    Blocked,
    /// Refuse with status 404 and a web page, as a server in between can do.
    NoPage,
    /// Refuse with status 429 and a wait in seconds.
    Limited(u64),
    /// Reply as usual, and report that no more requests are allowed for some seconds.
    Last(u64),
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
    overwrite: bool,
    /// Bytes in storage. `None` before the first chunk and after a cancel.
    stored: Option<Vec<u8>>,
    /// The offset storage reports. It moves when a chunk ends, even in a cut.
    saved: usize,
    /// The offset the upload server expects. A cut leaves it behind until the next HEAD.
    recorded: usize,
    /// The newest chunk. Older ones may no longer write.
    writer: usize,
}

/// Saves the offset when a chunk ends for any reason, including a client that leaves.
struct Chunk<'a> {
    state: &'a Mutex<State>,
    call: &'a Call,
    writer: usize,
    at: usize,
}

impl Drop for Chunk<'_> {
    fn drop(&mut self) {
        lock(self.state).save(self.call, self.writer, self.at);
    }
}

pub(crate) struct State {
    library: Library,
    account: u64,
    pub(crate) token: String,
    pub(crate) frames: broadcast::Sender<Frame>,
    /// Connections for messages that are open now, and all so far.
    pub(crate) listeners: usize,
    pub(crate) opened: usize,
    codes: BTreeMap<String, bool>,
    issued_codes: usize,
    requests: Vec<String>,
    pub(crate) unexpected: Vec<String>,
    void: Vec<Fault>,
    armed: Option<(usize, Fault)>,
    uploads: Vec<Option<Session>>,
    received: usize,
    blocks: usize,
    held: watch::Receiver<bool>,
    listing: Option<Listing>,
    closes: bool,
    open: usize,
    peak: usize,
    faults: BTreeMap<usize, Fault>,
    link: Link,
    window: u64,
    spent_until: Option<(SystemTime, u64)>,
    spent: [usize; 2],
    refused: usize,
    shortened: bool,
    offline: bool,
    media_down: bool,
    media_limit: Option<u64>,
    stuck: Option<String>,
    damaged: Option<String>,
    refused_files: HashMap<u64, StatusCode>,
    refused_folders: HashMap<u64, (StatusCode, &'static str)>,
    denied_lists: HashMap<u64, usize>,
    name: String,
    name_fault: Option<Fault>,
    hiding: bool,
    overwrites: bool,
    renames: bool,
    page: usize,
}

struct Listing {
    parent: u64,
    reached: std::sync::mpsc::Sender<()>,
    release: oneshot::Receiver<()>,
}

/// A put.io library served over HTTPS on loopback.
pub struct Cloud {
    address: SocketAddr,
    certificate: Vec<u8>,
    state: Arc<Mutex<State>>,
    held: watch::Sender<bool>,
    stop: Option<oneshot::Sender<()>>,
    server: Option<JoinHandle<()>>,
}

pub(crate) fn lock(state: &Mutex<State>) -> MutexGuard<'_, State> {
    state.lock().unwrap_or_else(|error| error.into_inner())
}

impl Cloud {
    pub fn start(library: Library) -> io::Result<Self> {
        let hosts = [API, UPLOAD, MEDIA, UPLOADED, SOCKET]
            .map(String::from)
            .to_vec();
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
        let (hold, held) = watch::channel(false);
        let state = Arc::new(Mutex::new(State {
            library,
            account: ACCOUNT,
            token: "lab-token".into(),
            frames: broadcast::channel(16 * 1024).0,
            listeners: 0,
            opened: 0,
            codes: BTreeMap::new(),
            issued_codes: 0,
            requests: Vec::new(),
            unexpected: Vec::new(),
            void: Vec::new(),
            armed: None,
            uploads: Vec::new(),
            received: 0,
            blocks: 0,
            held,
            listing: None,
            closes: false,
            open: 0,
            peak: 0,
            faults: BTreeMap::new(),
            link: Link::default(),
            window: 0,
            spent_until: None,
            spent: [0; 2],
            refused: 0,
            shortened: false,
            offline: false,
            media_down: false,
            media_limit: None,
            stuck: None,
            damaged: None,
            refused_files: HashMap::new(),
            refused_folders: HashMap::new(),
            denied_lists: HashMap::new(),
            name: "altay".into(),
            name_fault: None,
            hiding: false,
            overwrites: false,
            renames: false,
            page: 1000,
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
            held: hold,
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

    /// The newest device code still awaiting approval.
    pub fn pending_code(&self) -> io::Result<String> {
        let state = lock(&self.state);
        let mut codes = state.codes.iter().rev();
        codes
            .find_map(|(code, approved)| (!*approved).then(|| code.clone()))
            .ok_or_else(|| io::ErrorKind::NotFound.into())
    }

    /// Make the next check of this device code return 404.
    pub fn expire_code(&self, code: &str) -> io::Result<()> {
        let mut state = lock(&self.state);
        state.codes.remove(code).ok_or(io::ErrorKind::NotFound)?;
        Ok(())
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

    /// Schedule a fault for the next call that checks the session, counted from that check.
    /// Requests from an earlier call that arrive before the check do not count.
    pub fn fail_call(&self, skip: usize, fault: Fault) {
        lock(&self.state).armed = Some((skip, fault));
    }

    /// Schedule a fault for the request that follows `skip` others.
    pub fn fail(&self, skip: usize, fault: Fault) {
        let mut state = lock(&self.state);
        let at = state.received + skip;
        state.faults.insert(at, fault);
    }

    /// Send at most this many items per listing page, so small folders need several.
    pub fn set_page(&self, items: usize) {
        lock(&self.state).page = items.max(1);
    }

    /// Leave the last item out of every listing and its total. A harness must notice.
    pub fn hide_last_item(&self, hide: bool) {
        lock(&self.state).hiding = hide;
    }

    /// Accept uploads that replace a file. Sync must never send one, so any other run fails on it.
    pub fn allow_overwrites(&self) {
        lock(&self.state).overwrites = true;
    }

    /// Accept renames and moves through the API. Sync must never send one, so any other run fails on it.
    pub fn allow_renames(&self) {
        lock(&self.state).renames = true;
    }

    /// Send only the first block of files with this name.
    pub fn hold_file(&self, name: &str) {
        lock(&self.state).stuck = Some(name.into());
    }

    /// Flip one bit in every reply with the bytes of files with this name.
    pub fn damage_file(&self, name: Option<&str>) {
        lock(&self.state).damaged = name.map(Into::into);
    }

    /// Change the account for the next sign-in after logout.
    pub fn set_account(&self, account: u64) {
        lock(&self.state).account = account;
    }

    /// The name of the account owner.
    pub fn set_name(&self, name: impl Into<String>) {
        lock(&self.state).name = name.into();
    }

    /// Schedule a fault for the next request for the account name and the download token.
    pub fn fail_name(&self, fault: Fault) {
        lock(&self.state).name_fault = Some(fault);
    }

    /// Answer every download of this file with this status, although listings still show it.
    pub fn refuse_file(&self, id: u64, status: Option<u16>) {
        let status = status.and_then(|status| StatusCode::from_u16(status).ok());
        let files = &mut lock(&self.state).refused_files;
        match status {
            Some(status) => files.insert(id, status),
            None => files.remove(&id),
        };
    }

    /// Answer every request about this folder itself with this status and error type.
    pub fn refuse_folder(&self, id: u64, refusal: Option<(u16, &'static str)>) {
        let folders = &mut lock(&self.state).refused_folders;
        folders.remove(&id);
        let refusal = refusal.and_then(|(status, error)| {
            let status = StatusCode::from_u16(status).ok()?;
            Some((status, error))
        });
        folders.extend(refusal.map(|refusal| (id, refusal)));
    }

    /// Close every new connection after one reply. A client that keeps connections opens more or
    /// fewer of them, whichever is ready first: a new one or a returning one.
    pub fn close_connections(&self) {
        lock(&self.state).closes = true;
    }

    /// The number of requests being answered now.
    pub fn open(&self) -> usize {
        lock(&self.state).open
    }

    /// Refuse the current token from now on, as when the user removes the app on put.io.
    pub fn revoke(&self) {
        lock(&self.state).token.push_str("-new");
    }

    /// Drop every connection and refuse new ones, as when the machine has no network.
    pub fn set_offline(&self, offline: bool) {
        lock(&self.state).offline = offline;
        if offline {
            self.tell(Frame::Drop);
        }
    }

    /// Do this on every open connection for messages.
    pub fn tell(&self, frame: Frame) {
        let _ = lock(&self.state).frames.send(frame);
    }

    /// How many connections for messages are open and signed in.
    pub fn listeners(&self) -> usize {
        lock(&self.state).listeners
    }

    /// Take the number of connections for messages that opened.
    pub fn take_opened(&self) -> usize {
        std::mem::take(&mut lock(&self.state).opened)
    }

    /// Close every request for file bytes without a reply.
    pub fn set_media_down(&self, down: bool) {
        lock(&self.state).media_down = down;
    }

    /// Refuse every request for file bytes, and ask for a wait in seconds.
    pub fn limit_media(&self, wait: Option<u64>) {
        lock(&self.state).media_limit = wait;
    }

    pub fn set_link(&self, link: Link) {
        lock(&self.state).link = link;
    }

    /// Take the requests received since the last call, without credentials.
    pub fn take_requests(&self) -> Vec<String> {
        std::mem::take(&mut lock(&self.state).requests)
    }

    /// Whether any request arrived since the last call to `take_requests`.
    pub fn was_asked(&self) -> bool {
        !lock(&self.state).requests.is_empty()
    }

    /// Take the highest number of requests answered at the same time.
    pub fn take_peak(&self) -> usize {
        std::mem::take(&mut lock(&self.state).peak)
    }

    /// Take the number of requests refused for exceeding a quota.
    pub fn take_refused(&self) -> usize {
        std::mem::take(&mut lock(&self.state).refused)
    }

    /// Deny the next `count` listings without affecting lookups by ID.
    pub fn deny_listings(&self, id: u64, count: usize) {
        lock(&self.state).denied_lists.insert(id, count);
    }

    /// Hold the next listing of this folder until the caller drops the sender.
    pub fn hold_listing(
        &self,
        parent: u64,
    ) -> (std::sync::mpsc::Receiver<()>, oneshot::Sender<()>) {
        let (reached, wait) = std::sync::mpsc::channel();
        let (resume, release) = oneshot::channel();
        lock(&self.state).listing = Some(Listing {
            parent,
            reached,
            release,
        });
        (wait, resume)
    }

    /// Stop file bytes after the next block of every transfer, until `release`.
    pub fn hold(&self) {
        self.held.send_replace(true);
    }

    pub fn release(&self) {
        self.held.send_replace(false);
    }

    /// How many blocks of upload bytes were stored so far.
    pub fn stored_blocks(&self) -> usize {
        lock(&self.state).blocks
    }

    /// Take the faults that changed nothing, and cancel those still waiting for their request.
    pub fn take_unused(&self) -> Vec<Fault> {
        let mut state = lock(&self.state);
        let mut unused = std::mem::take(&mut state.void);
        unused.extend(std::mem::take(&mut state.faults).into_values());
        unused.extend(state.armed.take().map(|(_, fault)| fault));
        unused
    }

    /// Take the requests this stand-in does not accept, and every unused fault.
    /// Any left when the run ends fail it.
    pub fn take_unexpected(&self) -> Vec<String> {
        let mut found = std::mem::take(&mut lock(&self.state).unexpected);
        let unused = self.take_unused();
        found.extend(
            unused
                .iter()
                .map(|fault| format!("{fault:?} changed nothing")),
        );
        found
    }
}

impl Drop for Cloud {
    fn drop(&mut self) {
        self.stop.take();
        if let Some(server) = self.server.take() {
            let _ = server.join();
        }
        if !thread::panicking() {
            assert_eq!(
                self.take_unexpected(),
                [""; 0],
                "the run was not as planned"
            );
        }
    }
}

async fn serve(listener: TcpListener, tls: TlsAcceptor, state: Arc<Mutex<State>>) {
    while let Ok((stream, _)) = listener.accept().await {
        if lock(&state).offline {
            continue;
        }
        let keeps = !lock(&state).closes;
        let _ = stream.set_nodelay(true);
        let (tls, state) = (tls.clone(), state.clone());
        tokio::spawn(async move {
            let Ok(stream) = tls.accept(stream).await else {
                return;
            };
            let service = service_fn(move |request| answer(state.clone(), request));
            let _ = hyper::server::conn::http1::Builder::new()
                .keep_alive(keeps)
                .serve_connection(TokioIo::new(stream), service)
                .with_upgrades()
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
    if lock(&state).offline {
        return Err(io::ErrorKind::ConnectionAborted.into());
    }
    if request
        .headers()
        .get("Host")
        .is_some_and(|host| host == SOCKET)
    {
        return events::accept(state, request);
    }
    let open = Open::new(&state);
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
    if call.host == MEDIA && lock(&state).media_down {
        return Err(io::ErrorKind::ConnectionAborted.into());
    }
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
        if call.path == "/v2/oauth2/validate"
            && let Some((skip, fault)) = state.armed.take()
        {
            state.faults.insert(at + skip, fault);
        }
        let mut fault = state.faults.remove(&at);
        if fault == Some(Fault::ShortListing) && !call.path.starts_with("/v2/files/list") {
            state.faults.entry(at + 1).or_insert(Fault::ShortListing);
            fault = None;
        }
        if call.path == "/v2/account/info" {
            fault = state.name_fault.take().or(fault);
        }
        if call.host == MEDIA {
            fault = state.media_limit.map(Fault::Limited).or(fault);
        }
        if let Some(Fault::Spent { seconds, early }) = fault {
            state.spent_until = Some((SystemTime::now() + Duration::from_secs(seconds), early));
        }
        (fault, state.link)
    };
    let quota = match call.host.as_str() {
        API => lock(&state).exceeded(&call),
        _ => None,
    };
    let spent = quota.is_some();
    let refusal = match fault {
        _ if quota.is_some() => quota,
        Some(Fault::Unavailable) => Some(refuse(
            StatusCode::SERVICE_UNAVAILABLE,
            "ServiceUnavailable",
        )),
        Some(Fault::Blocked) => Some(Reply {
            status: StatusCode::FORBIDDEN,
            headers: Vec::new(),
            body: Body::Text(Bytes::from_static(b"<html>Blocked</html>")),
        }),
        Some(Fault::NoPage) => Some(Reply {
            status: StatusCode::NOT_FOUND,
            headers: Vec::new(),
            body: Body::Text(Bytes::from_static(b"<html>Not found</html>")),
        }),
        Some(Fault::Limited(seconds)) => {
            let mut reply = refuse(StatusCode::TOO_MANY_REQUESTS, "TooManyRequests");
            reply.headers.push(("Retry-After", seconds.to_string()));
            Some(reply)
        }
        _ => None,
    };
    let reply = if let Some(reply) = refusal {
        drain(body).await;
        Some(reply)
    } else if call.host == UPLOADED && call.method == Method::PATCH {
        receive(&state, &call, body, fault, link).await?
    } else {
        if let Ok(body) = Limited::new(body, MAX_REQUEST).collect().await {
            call.body = body.to_bytes();
        }
        let mut state = lock(&state);
        match call.host.as_str() {
            API => state.route(&call, fault == Some(Fault::ShortListing)),
            UPLOAD | UPLOADED => state.upload(&call),
            MEDIA => state.media(&call),
            _ => None,
        }
    };
    let reply = reply.unwrap_or_else(|| {
        lock(&state).unexpected.push(line);
        refuse(StatusCode::NOT_FOUND, "NotFound")
    });
    let mut reply = reply;
    if let Some(Fault::Last(seconds)) = fault {
        reply.headers.extend([
            ("X-RateLimit-Remaining", "0".into()),
            ("Retry-After", seconds.to_string()),
        ]);
    }
    if call.path == "/v2/files/list" {
        let parent = call.query.get("parent_id").and_then(|id| id.parse().ok());
        let held = lock(&state).listing.take_if(|l| Some(l.parent) == parent);
        if let Some(listing) = held {
            let _ = listing.reached.send(());
            let _ = listing.release.await;
        }
    }
    let length = reply.body.len();
    let void = match fault {
        Some(Fault::CutUpload) => true,
        Some(Fault::ShortListing) => !std::mem::take(&mut lock(&state).shortened),
        Some(Fault::Limited(_) | Fault::Unavailable | Fault::Blocked | Fault::NoPage) => spent,
        Some(Fault::Corrupt) => length == 0,
        _ => false,
    };
    if let Some(fault) = fault.filter(|_| void) {
        lock(&state).void.push(fault);
    }
    match fault {
        Some(Fault::Stall) => std::future::pending().await,
        Some(Fault::CutReply) if length == 0 => {
            return Err(io::ErrorKind::ConnectionAborted.into());
        }
        Some(Fault::LostReply) => return Err(io::ErrorKind::ConnectionAborted.into()),
        _ => wait(link.delay).await,
    }
    let mut response = Response::builder().status(reply.status);
    if reply.status != StatusCode::NO_CONTENT && call.method != Method::HEAD {
        response = response.header(CONTENT_LENGTH, length);
    }
    for (name, value) in reply.headers {
        response = response.header(name, value);
    }
    let (mut sender, channel) = Channel::new(1);
    let media = call.host == MEDIA;
    let (stuck, damaged) = {
        let state = lock(&state);
        let named =
            |name: &Option<String>| media && name.is_some() && state.asked_name(&call) == *name;
        (named(&state.stuck), named(&state.damaged))
    };
    let corrupt = damaged || fault == Some(Fault::Corrupt);
    tokio::spawn(async move {
        let _open = open;
        let cut = fault == Some(Fault::CutReply);
        let end = if cut { length / 2 } else { length };
        let mut at = 0;
        while at < end {
            let next = end.min(at + BLOCK as u64);
            if at > 0 && stuck {
                return std::future::pending().await;
            }
            if at > 0 && media {
                flow(&state, link).await;
            } else if at > 0 {
                wait(link.pace).await;
            }
            let mut block = reply.body.read(at, (next - at) as usize);
            if corrupt && (at..next).contains(&(length / 2)) {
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

/// Read and drop the rest of a refused request, so the client hears the refusal.
async fn drain(mut body: Incoming) {
    while let Some(Ok(_)) = body.frame().await {}
}

async fn wait(time: Duration) {
    if !time.is_zero() {
        tokio::time::sleep(time).await;
    }
}

/// Pace one block of file bytes, and wait while the test holds them.
async fn flow(state: &Mutex<State>, link: Link) {
    wait(link.pace).await;
    let mut held = lock(state).held.clone();
    let _ = held.wait_for(|held| !held).await;
}

async fn receive(
    state: &Mutex<State>,
    call: &Call,
    mut body: Incoming,
    fault: Option<Fault>,
    link: Link,
) -> io::Result<Option<Reply>> {
    let resumed = lock(state).resume(call);
    let (at, length, writer) = match resumed {
        Ok(place) => place,
        Err(reply) => {
            drain(body).await;
            return Ok(Some(reply));
        }
    };
    let sent = body
        .size_hint()
        .exact()
        .and_then(|n| usize::try_from(n).ok());
    let Some(sent) = sent.filter(|sent| *sent <= length - at) else {
        drain(body).await;
        return Ok(None);
    };
    let mut chunk = Chunk {
        state,
        call,
        writer,
        at,
    };
    let stop = match fault {
        Some(Fault::CutUpload) if sent > 1 => at + sent / 2,
        _ => usize::MAX,
    };
    while let Some(frame) = body.frame().await {
        let frame = frame.map_err(io::Error::other)?;
        let Ok(data) = frame.into_data() else {
            continue;
        };
        for block in data.chunks(BLOCK) {
            let block = &block[..block.len().min(stop - chunk.at)];
            let appended = lock(state).append(call, writer, block);
            if let Err(reply) = appended {
                drain(body).await;
                return Ok(Some(reply));
            }
            chunk.at += block.len();
            if chunk.at == stop {
                return Err(io::ErrorKind::ConnectionAborted.into());
            }
            flow(state, link).await;
        }
    }
    let end = chunk.at;
    drop(chunk);
    Ok(Some(lock(state).finish(call, writer, end)))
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
        "crc32": node.file.as_ref().filter(|_| !node.unlisted).map(|(_, crc)| format!("{crc:08x}")),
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
                        "user_id": self.account,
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
            let id = id.parse().ok()?;
            if let Some(&status) = self.refused_files.get(&id) {
                return Some(refuse(status, "Refused"));
            }
            return Some(self.redirect(call, id));
        }
        if !self.authorized(call) {
            return Some(refuse(StatusCode::UNAUTHORIZED, "invalid_token"));
        }
        let folder = match path {
            "files/list" => call.query.get("parent_id").map(String::as_str),
            path => path.strip_prefix("files/"),
        };
        let folder = folder.and_then(|id| id.parse().ok());
        if let Some((status, error)) = folder.and_then(|id: u64| self.refused_folders.get(&id)) {
            return Some(refuse(*status, error));
        }
        let size = || call.query.get("per_page")?.parse::<usize>().ok();
        match (call.method.as_str(), path) {
            ("GET", "files/list") => {
                let parent = call.query.get("parent_id")?.parse().ok()?;
                if let Some(left) = self.denied_lists.get_mut(&parent)
                    && *left > 0
                {
                    *left -= 1;
                    return Some(refuse(StatusCode::FORBIDDEN, "AccessDenied"));
                }
                Some(self.list(parent, 0, size()?, short))
            }
            ("POST", "files/list/continue") => {
                let form = pairs(std::str::from_utf8(&call.body).ok()?);
                let (parent, start) = form.get("cursor")?.split_once('x')?;
                Some(self.list(parent.parse().ok()?, start.parse().ok()?, size()?, short))
            }
            ("POST", "files/create-folder") => {
                let form = pairs(std::str::from_utf8(&call.body).ok()?);
                let name = percent_decode_str(form.get("name")?).decode_utf8().ok()?;
                let parent = form.get("parent_id")?.parse().ok()?;
                Some(self.create_folder(parent, &name))
            }
            ("POST", "files/rename") if self.renames => {
                let form = pairs(std::str::from_utf8(&call.body).ok()?);
                let name = percent_decode_str(form.get("name")?).decode_utf8().ok()?;
                Some(self.rename(form.get("file_id")?.parse().ok()?, &name))
            }
            ("POST", "files/move") if self.renames => {
                let form = pairs(std::str::from_utf8(&call.body).ok()?);
                let id = form.get("file_ids")?.parse().ok()?;
                Some(self.move_file(id, form.get("parent_id")?.parse().ok()?))
            }
            ("POST", "files/delete") => {
                let form = pairs(std::str::from_utf8(&call.body).ok()?);
                let id = form.get("file_ids")?.parse().ok()?;
                match self.library.remove(id) {
                    Ok(()) => ok(json!({"status": "OK", "skipped": 0, "cursor": null})),
                    Err(_) => Some(refuse(StatusCode::NOT_FOUND, "NotFound")),
                }
            }
            ("GET", "account/info") => {
                let token = call.query.get("download_token").map(|_| DOWNLOAD_TOKEN);
                ok(
                    json!({"status": "OK", "info": {"user_id": self.account, "username": self.name, "download_token": token}}),
                )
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
        // A claimed or expired code must not be issued to the next sign-in.
        let mut index = self.issued_codes;
        self.issued_codes += 1;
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

    fn list(&mut self, parent: u64, returned: usize, size: usize, short: bool) -> Reply {
        let folder = match self.library.node(parent) {
            Some(node) if node.file.is_none() => describe(parent, node),
            None if parent == ROOT => root(),
            _ => return refuse(StatusCode::NOT_FOUND, "NotFound"),
        };
        let mut items: Vec<_> = self.library.children(parent).collect();
        items.sort_by(|a, b| (&a.1.name, a.0).cmp(&(&b.1.name, b.0)));
        let mut files: Vec<_> = (parent == ROOT).then(shared).into_iter().collect();
        files.extend(items.into_iter().map(|(id, node)| describe(id, node)));
        if self.hiding {
            files.pop();
        }
        let total = files.len();
        let end = returned.saturating_add(size.clamp(1, self.page)).min(total);
        self.shortened = short && end < total;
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

    fn create_folder(&mut self, parent: u64, name: &str) -> Reply {
        let folder = self.library.node(parent);
        if parent != ROOT && folder.is_none_or(|node| node.file.is_some()) {
            return refuse(StatusCode::NOT_FOUND, "NotFound");
        }
        if name.is_empty()
            || self
                .library
                .children(parent)
                .any(|(_, node)| node.name == name)
        {
            return refuse(StatusCode::BAD_REQUEST, "NAME_ALREADY_EXIST");
        }
        let id = self.library.folder(parent, name);
        let folder = self.library.node(id).map(|node| describe(id, node));
        json(StatusCode::OK, json!({"status": "OK", "file": folder}))
    }

    fn rename(&mut self, id: u64, name: &str) -> Reply {
        let Some(parent) = self.library.node(id).map(|node| node.parent) else {
            return refuse(StatusCode::NOT_FOUND, "NotFound");
        };
        let same = |(other, node): (u64, &Node)| {
            other != id && node.name.to_lowercase() == name.to_lowercase()
        };
        let error = if name.trim().is_empty() {
            "EMPTY_NAME"
        } else if name.contains('/') {
            "SLASH_IN_NAME"
        } else if name.chars().count() > 255 {
            "NAME_TOO_LONG"
        } else if self.library.children(parent).any(same) {
            "NAME_ALREADY_EXIST"
        } else {
            return match self.library.rename(id, name) {
                Ok(()) => json(StatusCode::OK, json!({"status": "OK"})),
                Err(_) => refuse(StatusCode::NOT_FOUND, "NotFound"),
            };
        };
        refuse(StatusCode::BAD_REQUEST, error)
    }

    /// put.io reports a problem with the item itself in a list, with the status of a success.
    fn move_file(&mut self, id: u64, parent: u64) -> Reply {
        let folder = self.library.node(parent);
        if parent != ROOT && folder.is_none_or(|node| node.file.is_some()) {
            return refuse(StatusCode::NOT_FOUND, "FileNotFound");
        }
        let mut above = parent;
        while above != ROOT && above != id {
            above = self.library.node(above).map_or(ROOT, |node| node.parent);
        }
        if above == id {
            return refuse(StatusCode::FORBIDDEN, "ACCESS_DENIED");
        }
        let name = self.library.node(id).map(|node| node.name.clone());
        let taken = name.as_ref().is_some_and(|name| {
            let mut inside = self.library.children(parent);
            inside.any(|(_, node)| node.name.to_lowercase() == name.to_lowercase())
        });
        let error = if taken {
            Some(("NAME_ALREADY_EXIST", 400))
        } else {
            let moved = self.library.move_to(id, parent);
            moved.err().map(|_| ("FileNotFound", 404))
        };
        let errors: Vec<_> = error
            .map(|(kind, code)| {
                json!({"id": id, "name": name, "error_type": kind, "status_code": code})
            })
            .into_iter()
            .collect();
        json(StatusCode::OK, json!({"status": "OK", "errors": errors}))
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

    fn asked_name(&self, call: &Call) -> Option<String> {
        let id = call.path.strip_prefix("/download/")?;
        Some(self.library.node(id.parse().ok()?)?.name.clone())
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

    fn session(&mut self, call: &Call) -> Result<&mut Option<Session>, Reply> {
        let gone = || tus(StatusCode::NOT_FOUND, vec![]);
        if !self.authorized(call) {
            return Err(refuse(StatusCode::UNAUTHORIZED, "invalid_token"));
        }
        let id = call.path.strip_prefix("/files/").ok_or_else(gone)?;
        let index = usize::from_str_radix(id, 16).map_err(|_| gone())?;
        self.uploads
            .get_mut(index)
            .filter(|session| session.is_some())
            .ok_or_else(gone)
    }

    fn upload(&mut self, call: &Call) -> Option<Reply> {
        if call.header("Tus-Resumable") != Some("1.0.0") {
            return None;
        }
        if call.host == UPLOAD {
            let creates = call.method == Method::POST && call.path == "/files/";
            return creates.then(|| self.create(call)).flatten();
        }
        let session = match self.session(call) {
            Ok(session) => session.as_mut()?,
            Err(reply) => return Some(reply),
        };
        match call.method {
            Method::HEAD => {
                session.recorded = session.saved;
                Some(tus(
                    StatusCode::OK,
                    vec![
                        ("Upload-Length", session.length.to_string()),
                        ("Upload-Offset", session.recorded.to_string()),
                    ],
                ))
            }
            Method::DELETE => Some(match session.stored.take() {
                Some(_) => {
                    session.saved = 0;
                    tus(StatusCode::NO_CONTENT, vec![])
                }
                None => tus(StatusCode::INTERNAL_SERVER_ERROR, vec![]),
            }),
            _ => None,
        }
    }

    fn create(&mut self, call: &Call) -> Option<Reply> {
        if !self.authorized(call) {
            return Some(refuse(StatusCode::UNAUTHORIZED, "invalid_token"));
        }
        let mut fields = HashMap::new();
        for field in call.header("Upload-Metadata")?.split(',') {
            let (key, value) = field.split_once(' ')?;
            fields.insert(key, String::from_utf8(STANDARD.decode(value).ok()?).ok()?);
        }
        let enabled = |key| fields.get(key).map(String::as_str) == Some("true");
        let overwrite = enabled("overwrite");
        if !enabled("no-torrent") || (overwrite && !self.overwrites) {
            return None;
        }
        let location = format!("https://{UPLOADED}/files/{:032x}", self.uploads.len());
        self.uploads.push(Some(Session {
            name: fields.remove("name")?,
            parent: fields.get("parent_id")?.parse().ok()?,
            length: call.header("Upload-Length")?.parse().ok()?,
            overwrite,
            stored: None,
            saved: 0,
            recorded: 0,
            writer: 0,
        }));
        Some(tus(StatusCode::CREATED, vec![("Location", location)]))
    }

    /// Accept a chunk at the recorded offset. Offset zero starts over.
    /// The newest chunk wins an overlap. On put.io both keep writing and either can win.
    fn resume(&mut self, call: &Call) -> Result<(usize, usize, usize), Reply> {
        let status = |status| Err(tus(status, vec![]));
        let Some(session) = self.session(call)? else {
            return status(StatusCode::NOT_FOUND);
        };
        if call.header("Content-Type") != Some("application/offset+octet-stream") {
            return status(StatusCode::UNSUPPORTED_MEDIA_TYPE);
        }
        let Some(offset) = call.header("Upload-Offset").and_then(|n| n.parse().ok()) else {
            return status(StatusCode::BAD_REQUEST);
        };
        if session.recorded != offset {
            return status(StatusCode::CONFLICT);
        }
        if offset == 0 {
            session.stored = Some(Vec::new());
            session.saved = 0;
        } else if session.saved != offset {
            session.recorded = session.saved;
            return status(StatusCode::CONFLICT);
        }
        if let Some(stored) = &mut session.stored {
            stored.truncate(offset);
        }
        session.writer += 1;
        Ok((offset, session.length, session.writer))
    }

    fn append(&mut self, call: &Call, writer: usize, block: &[u8]) -> Result<(), Reply> {
        let stored = match self.session(call)? {
            Some(session) if session.writer == writer => session.stored.as_mut(),
            _ => None,
        };
        let Some(stored) = stored else {
            return Err(tus(StatusCode::CONFLICT, vec![]));
        };
        stored.extend_from_slice(block);
        self.blocks += 1;
        Ok(())
    }

    fn save(&mut self, call: &Call, writer: usize, at: usize) {
        if let Ok(Some(session)) = self.session(call)
            && session.writer == writer
            && session.stored.is_some()
        {
            session.saved = at;
        }
    }

    /// Record the new offset. The last byte ends the session, even when saving the file fails.
    fn finish(&mut self, call: &Call, writer: usize, end: usize) -> Reply {
        let mut headers = vec![("Upload-Offset", end.to_string())];
        let slot = match self.session(call) {
            Ok(slot) => slot,
            Err(reply) => return reply,
        };
        let current = |session: &&mut Session| session.writer == writer && session.stored.is_some();
        let Some(session) = slot.as_mut().filter(current) else {
            return tus(StatusCode::CONFLICT, vec![]);
        };
        session.recorded = end;
        if let Some(done) = slot.take_if(|session| session.length == end) {
            let bytes = done.stored.unwrap_or_default().into();
            let saved = self
                .library
                .upload(done.parent, &done.name, bytes, done.overwrite);
            let Some((id, crc32)) = saved else {
                return tus(StatusCode::INTERNAL_SERVER_ERROR, vec![]);
            };
            headers.push(("Putio-File-Id", id.to_string()));
            headers.push(("Putio-File-Crc32", format!("{crc32:08x}")));
        }
        tus(StatusCode::NO_CONTENT, headers)
    }
}
