use serde_json::{Value, json};
use std::io::{self, Read, Write};
use std::net::{SocketAddrV4, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

pub const NAME: &str = "Northbound (2019).mkv";
pub const TOKEN: &str = "POST /v2/oauth2/access_token";
pub const VALIDATE: &str = "GET /v2/oauth2/validate";
pub const ROOT: &str = "GET /v2/files/list?parent_id=0&per_page=1000";
pub const FOLDER: &str = "GET /v2/files/1";
pub const LIST: &str = "GET /v2/files/list?parent_id=1&per_page=1000";
pub const RANGE: &str = "GET /media/2";
pub const DOWNLOAD_URL: &str = "GET /v2/files/2/url?notunnel=0";
pub const MUSIC_RANGE: &str = "GET /media/4";
pub const CREATE: &str = "POST /tus";
pub const OFFSET: &str = "HEAD /tus/1";
pub const APPEND: &str = "PATCH /tus/1";
pub const TRANSFERS: &str = "GET /v2/transfers/list";

const TIMEOUT: Duration = Duration::from_secs(20);
const MAX_REPLY: usize = 8192;
const MAX_BODY: usize = 4096;

pub fn reject_ambient_auth() -> io::Result<()> {
    for (key, _) in std::env::vars_os() {
        let key = key.to_string_lossy().to_ascii_uppercase();
        if key.starts_with("PUTIO_")
            || matches!(
                key.as_str(),
                "OAUTH_TOKEN" | "AUTHORIZATION" | "ACCESS_TOKEN"
            )
        {
            return Err(io::Error::other(
                "Remove ambient authentication before running fixtures.",
            ));
        }
    }
    Ok(())
}

fn endpoint(text: &str) -> io::Result<SocketAddrV4> {
    text.parse::<SocketAddrV4>()
        .ok()
        .filter(|addr| addr.ip().is_loopback() && addr.port() != 0)
        .ok_or_else(|| io::Error::other("Expected a loopback socket address."))
}

pub struct Client {
    addr: SocketAddrV4,
    token: String,
}

fn read_range<T>(
    elapsed: impl Fn() -> Duration,
    mut read: impl FnMut(&mut [u8], Duration) -> io::Result<usize>,
    mut interrupted: impl FnMut() -> bool,
    observe: impl FnOnce(&Response) -> io::Result<T>,
) -> io::Result<(T, Vec<u8>)> {
    let mut observe = Some(observe);
    let mut received = None;
    let mut bytes = vec![0; MAX_REPLY];
    let mut used = 0;
    let interval = Duration::from_millis(25);
    let mut check_at = interval;
    while used < MAX_REPLY {
        let now = elapsed();
        if now >= check_at.min(TIMEOUT) {
            if interrupted() {
                return Err(io::ErrorKind::Interrupted.into());
            }
            if now >= TIMEOUT {
                return Err(io::ErrorKind::TimedOut.into());
            }
            check_at = elapsed().saturating_add(interval);
            continue;
        }
        let wait = check_at.min(TIMEOUT) - now;
        match read(&mut bytes[used..], wait) {
            Ok(0) => break,
            Ok(n) => {
                let start = used;
                used += n;
                if observe.is_some()
                    && bytes[start..used].contains(&b'\n')
                    && let Some((head, offset)) = Response::head(&bytes[..used])?
                    && let Some(notify) = observe.take()
                {
                    received = Some((notify(&head)?, offset));
                }
            }
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::Interrupted
                        | io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                ) =>
            {
                continue;
            }
            Err(error) => return Err(error),
        }
    }
    let (head, offset) = received.ok_or_else(incomplete)?;
    Ok((head, bytes[offset..used].to_vec()))
}

fn incomplete() -> io::Error {
    io::Error::new(io::ErrorKind::UnexpectedEof, "Incomplete fixture response.")
}

impl Client {
    pub fn new(address: &str, token: String) -> io::Result<Self> {
        let addr = endpoint(address)?;
        if token.len() != 32 || !token.bytes().all(|c| c.is_ascii_hexdigit()) {
            return Err(io::Error::other("Invalid fixture credential."));
        }
        Ok(Self { addr, token })
    }

    pub fn request(&self, route: &str, headers: &str, body: &[u8]) -> io::Result<Response> {
        self.exchange(route, headers, body, |stream| {
            let mut bytes = Vec::new();
            stream.take(MAX_REPLY as u64).read_to_end(&mut bytes)?;
            Response::parse(&bytes)
        })
    }

    pub fn range<T>(
        &self,
        route: &str,
        headers: &str,
        interrupted: impl FnMut() -> bool,
        observe: impl FnOnce(&Response) -> io::Result<T>,
    ) -> io::Result<(T, Vec<u8>)> {
        if !matches!(route, RANGE | MUSIC_RANGE) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        self.exchange(route, headers, &[], |stream| {
            let start = Instant::now();
            read_range(
                || start.elapsed(),
                |buf, wait| {
                    stream.set_read_timeout(Some(wait))?;
                    stream.read(buf)
                },
                interrupted,
                observe,
            )
        })
    }

    fn exchange<T>(
        &self,
        route: &str,
        headers: &str,
        body: &[u8],
        receive: impl FnOnce(&mut TcpStream) -> io::Result<T>,
    ) -> io::Result<T> {
        let mut stream = TcpStream::connect_timeout(&self.addr.into(), TIMEOUT)?;
        stream.set_write_timeout(Some(TIMEOUT))?;
        stream.set_read_timeout(Some(TIMEOUT))?;
        let auth = if route == TOKEN {
            "Content-Type: application/x-www-form-urlencoded\r\n".to_owned()
        } else {
            format!("Authorization: Bearer {}\r\n", self.token)
        };
        write!(
            stream,
            "{route} HTTP/1.1\r\nHost: {}\r\n{auth}{headers}Content-Length: {}\r\nConnection: close\r\n\r\n",
            self.addr,
            body.len()
        )?;
        stream.write_all(body)?;
        receive(&mut stream)
    }
}

impl Response {
    fn head(bytes: &[u8]) -> io::Result<Option<(Self, usize)>> {
        let mut headers = [httparse::EMPTY_HEADER; 16];
        let mut response = httparse::Response::new(&mut headers);
        let httparse::Status::Complete(offset) = response.parse(bytes).map_err(io::Error::other)?
        else {
            return Ok(None);
        };
        Ok(Some((
            Response {
                status: response
                    .code
                    .ok_or_else(|| io::Error::other("Missing status."))?,
                headers: String::from_utf8_lossy(&bytes[..offset]).into_owned(),
                body: Vec::new(),
            },
            offset,
        )))
    }

    fn parse(bytes: &[u8]) -> io::Result<Self> {
        let (mut response, offset) = Self::head(bytes)?.ok_or_else(incomplete)?;
        response.body.extend_from_slice(&bytes[offset..]);
        Ok(response)
    }
}

pub struct Response {
    pub status: u16,
    pub headers: String,
    pub body: Vec<u8>,
}

impl Response {
    pub fn json(&self) -> io::Result<Value> {
        Ok(serde_json::from_slice(&self.body)?)
    }

    fn new(status: u16, headers: &str, body: &[u8]) -> Self {
        Self {
            status,
            headers: headers.into(),
            body: body.into(),
        }
    }

    fn data(value: Value) -> Self {
        Self::new(
            200,
            "Content-Type: application/json\r\n",
            value.to_string().as_bytes(),
        )
    }
}

#[derive(Default)]
pub struct Record {
    pub requests: Vec<String>,
    pub range_starts: Vec<usize>,
    pub range_sent: Vec<usize>,
    pub upload_metadata: Option<String>,
    pub uploaded: Vec<u8>,
}

struct Api {
    ticket: String,
    interrupted: bool,
    limit_range: Arc<Mutex<Option<RangeLimit>>>,
    token: String,
    grant: Option<String>,
    bytes: Vec<u8>,
    length: Option<usize>,
    expired: bool,
    record: Record,
}

impl Api {
    fn route(&mut self, request: &httparse::Request<'_, '_>, body: &[u8]) -> io::Result<Response> {
        let header = |key: &str| {
            request
                .headers
                .iter()
                .find(|h| h.name.eq_ignore_ascii_case(key))
                .map(|h| h.value)
        };
        let value = |key: &str| header(key).and_then(|v| std::str::from_utf8(v).ok());
        let number = |key| value(key).and_then(|s| s.parse::<usize>().ok());
        let route = format!(
            "{} {}",
            request.method.unwrap_or_default(),
            request.path.unwrap_or_default()
        );
        let media = self.interrupted && route == format!("GET /media/2?ticket={}", self.ticket);
        let route = if media { RANGE.to_owned() } else { route };
        if !media
            && route != TOKEN
            && header("Authorization") != Some(format!("Bearer {}", self.token).as_bytes())
        {
            return Err(io::Error::other("Rejected fixture authentication."));
        }
        let dir = json!({"id":1,"name":"putio-sync","content_type":"application/x-directory"});
        let response = match route.as_str() {
            DOWNLOAD_URL if self.interrupted => Response::data(
                json!({"status":"OK","url":format!("https://api.put.io/media/2?ticket={}", self.ticket)}),
            ),
            TOKEN
                if self
                    .grant
                    .as_ref()
                    .is_some_and(|code| body == code.as_bytes()) =>
            {
                self.grant = None;
                Response::data(json!({"access_token":self.token}))
            }
            TOKEN => Response::new(400, "", br#"{"error":"invalid_request"}"#),
            VALIDATE => Response::data(
                json!({"result":true,"token_id":1,"token_scope":"default","user_id":7}),
            ),
            ROOT => {
                Response::data(json!({"status":"OK","parent":null,"cursor":null,"files":[dir]}))
            }
            FOLDER => Response::data(json!({"status":"OK","file":dir})),
            LIST => Response::data(json!({"status":"OK","parent":dir,"cursor":null,"files":[{
                "id":2,"parent_id":1,"name":NAME,"size":self.bytes.len(),
                "crc32":format!("{:08x}",crc32fast::hash(&self.bytes))
            }]})),
            TRANSFERS => Response::data(
                json!({"status":"OK","transfers":[{"id":3,"file_id":2,"status":"COMPLETED"}]}),
            ),
            RANGE | MUSIC_RANGE => {
                let mut bytes = self.bytes.clone();
                if route == MUSIC_RANGE {
                    bytes.reverse();
                }
                let size = bytes.len();
                let start = value("Range").and_then(|s| {
                    s.strip_prefix("bytes=")?
                        .strip_suffix('-')?
                        .parse::<usize>()
                        .ok()
                });
                self.record.range_starts.extend(start);
                let limit = start.and_then(|_| self.limit_range.lock().unwrap().take());
                match (start, limit) {
                    (_, Some(RangeLimit::Reject)) => Response::new(429, "Retry-After: 60\r\n", &[]),
                    (Some(n), limit) if n < size => {
                        let mut headers =
                            format!("Content-Range: bytes {n}-{}/{size}\r\n", size - 1);
                        if let Some(RangeLimit::Last { reset }) = limit {
                            headers.push_str(&format!(
                                "X-RateLimit-Remaining: 0\r\nX-RateLimit-Reset: {reset}\r\n"
                            ));
                        }
                        Response::new(206, &headers, &bytes[n..])
                    }
                    _ => Response::new(416, &format!("Content-Range: bytes */{size}\r\n"), &[]),
                }
            }
            CREATE | OFFSET | APPEND if value("Tus-Resumable") == Some("1.0.0") => {
                let tus = "Tus-Resumable: 1.0.0\r\n";
                let offset = self.record.uploaded.len();
                match route.as_str() {
                    OFFSET | APPEND if self.expired => Response::new(410, tus, &[]),
                    CREATE
                        if self.length.is_none()
                            && number("Upload-Length").is_some_and(|n| n <= MAX_BODY) =>
                    {
                        self.length = number("Upload-Length");
                        self.record.upload_metadata = value("Upload-Metadata").map(str::to_owned);
                        Response::new(201, &format!("{tus}Location: /tus/1\r\n"), &[])
                    }
                    OFFSET if let Some(length) = self.length => Response::new(
                        200,
                        &format!("{tus}Upload-Length: {length}\r\nUpload-Offset: {offset}\r\n"),
                        &[],
                    ),
                    APPEND
                        if number("Upload-Offset") == Some(offset)
                            && value("Content-Type") == Some("application/offset+octet-stream")
                            && self.length.is_some_and(|n| offset + body.len() <= n) =>
                    {
                        self.record.uploaded.extend(body);
                        self.expired = value("X-Fixture-Expire") == Some("1")
                            && self.length == Some(self.record.uploaded.len());
                        Response::new(
                            204,
                            &format!("{tus}Upload-Offset: {}\r\n", offset + body.len()),
                            &[],
                        )
                    }
                    _ => Response::new(409, tus, &[]),
                }
            }
            _ => return Err(io::Error::other("Unexpected fixture route.")),
        };
        self.record.requests.push(route);
        Ok(response)
    }

    fn serve(&mut self, mut stream: TcpStream) -> io::Result<()> {
        stream.set_nonblocking(false)?;
        stream.set_read_timeout(Some(TIMEOUT))?;
        stream.set_write_timeout(Some(TIMEOUT))?;
        let mut bytes = [0; 8192];
        let mut used = 0;
        let deadline = Instant::now() + TIMEOUT;
        let (response, truncate) = loop {
            let count = stream.read(&mut bytes[used..])?;
            if count == 0 || Instant::now() >= deadline {
                return Err(io::Error::other("Incomplete or oversized fixture request."));
            }
            used += count;
            let mut headers = [httparse::EMPTY_HEADER; 32];
            let mut req = httparse::Request::new(&mut headers);
            if let httparse::Status::Complete(start) =
                req.parse(&bytes[..used]).map_err(io::Error::other)?
            {
                let len = req
                    .headers
                    .iter()
                    .find(|h| h.name.eq_ignore_ascii_case("content-length"))
                    .map(|h| String::from_utf8_lossy(h.value).parse::<usize>())
                    .transpose()
                    .map_err(io::Error::other)?
                    .unwrap_or(0);
                if len > MAX_BODY {
                    return Err(io::Error::other("Fixture body too large."));
                }
                if used == start + len {
                    let response = self.route(&req, &bytes[start..used])?;
                    if matches!(response.status, 201 | 204 | 206)
                        && req.headers.iter().any(|header| {
                            header.name.eq_ignore_ascii_case("X-Fixture-Drop-Reply")
                                && header.value == b"1"
                        })
                    {
                        return Ok(());
                    }
                    let truncate = response.status == 206
                        && ((self.interrupted && self.record.range_starts.len() == 1)
                            || req.headers.iter().any(|header| {
                                header.name.eq_ignore_ascii_case("X-Fixture-Truncate-Range")
                                    && header.value == b"1"
                            }));
                    break (response, truncate);
                }
            }
        };
        write!(
            stream,
            "HTTP/1.1 {} Fixture\r\n{}Content-Length: {}\r\nConnection: close\r\n\r\n",
            response.status,
            response.headers,
            response.body.len()
        )?;
        let body = &response.body;
        let sent = if truncate {
            &body[..body.len() / 2]
        } else {
            body
        };
        stream.write_all(sent)?;
        if response.status == 206 {
            self.record.range_sent.push(sent.len());
        }
        Ok(())
    }
}

pub enum RangeLimit {
    Reject,
    Last { reset: u64 },
}

pub struct Fixture {
    limit_range: Arc<Mutex<Option<RangeLimit>>>,
    pub address: String,
    pub token: String,
    pub grant: String,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<io::Result<Record>>>,
}

impl Fixture {
    pub fn limit_next_range(&self, limit: RangeLimit) {
        *self.limit_range.lock().unwrap() = Some(limit);
    }

    pub fn start(seed: u64) -> io::Result<Self> {
        Self::launch(seed, false)
    }

    pub fn interrupted_download(seed: u64) -> io::Result<Self> {
        Self::launch(seed, true)
    }

    fn launch(seed: u64, interrupted: bool) -> io::Result<Self> {
        reject_ambient_auth()?;
        let listener = TcpListener::bind(("127.0.0.1", 0))?;
        let address = listener.local_addr()?.to_string();
        listener.set_nonblocking(true)?;
        let nonce = || -> io::Result<String> {
            let mut bytes = [0; 16];
            getrandom::fill(&mut bytes)
                .map_err(|_| io::Error::other("Fixture randomness unavailable."))?;
            Ok(format!("{:032x}", u128::from_be_bytes(bytes)))
        };
        let token = nonce()?;
        let grant = format!("grant_type=authorization_code&code={}", nonce()?);
        let limit_range = Arc::new(Mutex::new(None));
        let mut api = Api {
            ticket: nonce()?,
            interrupted,
            limit_range: limit_range.clone(),
            token: token.clone(),
            grant: Some(grant.clone()),
            bytes: seed.to_be_bytes().into(),
            length: None,
            expired: false,
            record: Record::default(),
        };
        let stop = Arc::new(AtomicBool::new(false));
        let stopping = stop.clone();
        let worker = thread::spawn(move || {
            while !stopping.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((stream, _)) if api.record.requests.len() < 64 => api.serve(stream)?,
                    Ok(_) => return Err(io::Error::other("Fixture request budget exhausted.")),
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2))
                    }
                    Err(e) => return Err(e),
                }
            }
            Ok(api.record)
        });
        Ok(Self {
            limit_range,
            address,
            token,
            grant,
            stop,
            worker: Some(worker),
        })
    }

    pub fn finish(mut self) -> io::Result<Record> {
        self.stop.store(true, Ordering::Release);
        self.worker
            .take()
            .ok_or_else(|| io::Error::other("Missing fixture worker."))?
            .join()
            .map_err(|_| io::Error::other("Fixture worker stopped."))?
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interruption_counts_only_payload_sent_and_only_once() -> io::Result<()> {
        let fixture = Fixture::interrupted_download(42)?;
        let client = Client::new(&fixture.address, fixture.token.clone())?;
        let url = client.request(DOWNLOAD_URL, "", &[])?.json()?;
        let route = url["url"]
            .as_str()
            .unwrap()
            .strip_prefix("https://api.put.io")
            .unwrap();
        assert!(!route.contains(&fixture.token));
        let first = client.request(&format!("GET {route}"), "Range: bytes=0-\r\n", &[]);
        assert_eq!(first?.body, 42u64.to_be_bytes()[..4]);
        let next = client.request(RANGE, "Range: bytes=4-\r\n", &[])?;
        assert_eq!(next.body, 42u64.to_be_bytes()[4..]);
        let record = fixture.finish()?;
        assert_eq!(record.requests, [DOWNLOAD_URL, RANGE, RANGE]);
        assert_eq!(record.range_starts, [0, 4]);
        assert_eq!(record.range_sent, [4, 4]);
        Ok(())
    }

    #[test]
    fn range_reports_complete_headers_before_the_next_read() -> io::Result<()> {
        let seen = std::cell::Cell::new(false);
        let mut parts = [
            &b"HTTP/1.1 206 Fixture\r\nContent-Length: 3\r\n\r"[..],
            b"\na",
            b"bc",
            b"",
        ]
        .into_iter();
        let (status, bytes) = read_range(
            || Duration::ZERO,
            |buf, _| {
                let part = parts.next().unwrap();
                assert_eq!(seen.get(), parts.len() < 2);
                buf[..part.len()].copy_from_slice(part);
                Ok(part.len())
            },
            || false,
            |head| {
                assert!(!seen.replace(true));
                assert!(head.headers.ends_with("Content-Length: 3\r\n\r\n"));
                Ok(head.status)
            },
        )?;
        assert_eq!(status, 206);
        assert_eq!(bytes, b"abc");
        Ok(())
    }

    #[test]
    fn queued_control_wins_the_last_range_timeout() {
        for queued in [false, true] {
            let clock = std::cell::Cell::new(Duration::ZERO);
            let error = read_range(
                || clock.get(),
                |_, wait| {
                    clock.set(clock.get() + wait);
                    Err(io::ErrorKind::TimedOut.into())
                },
                || queued && clock.get() == TIMEOUT,
                |_| -> io::Result<()> { panic!("unexpected headers") },
            )
            .unwrap_err();
            assert_eq!(clock.get(), TIMEOUT);
            assert_eq!(
                error.kind(),
                if queued {
                    io::ErrorKind::Interrupted
                } else {
                    io::ErrorKind::TimedOut
                }
            );
        }
    }

    #[test]
    fn continuous_range_fragments_cannot_starve_controls() {
        let clock = std::cell::Cell::new(Duration::ZERO);
        let mut checks = Vec::new();
        let result = read_range(
            || clock.get(),
            |buf, wait| {
                let elapsed = wait.min(Duration::from_millis(7));
                clock.set(clock.get() + elapsed);
                buf[0] = b'H';
                Ok(1)
            },
            || {
                checks.push(clock.get().as_millis());
                checks.len() == 2
            },
            |_| -> io::Result<()> { panic!("unexpected headers") },
        );
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::Interrupted);
        assert_eq!(checks, [25, 50]);
    }

    #[test]
    fn range_fragments_and_signals_share_one_deadline() {
        let clock = std::cell::Cell::new(Duration::ZERO);
        let mut waits = Vec::new();
        let result = read_range(
            || clock.get(),
            |buf, wait| {
                waits.push(wait.as_millis());
                let [first, second, last] = [10, 15, 20].map(Duration::from_millis);
                let most = TIMEOUT - first - second - last;
                clock.set(clock.get() + [first, second, most, last][waits.len() - 1]);
                if waits.len() == 1 {
                    return Err(io::ErrorKind::Interrupted.into());
                }
                buf[0] = b'H';
                Ok(1)
            },
            || {
                assert!(clock.get() >= Duration::from_millis(25));
                false
            },
            |_| -> io::Result<()> { panic!("unexpected headers") },
        );
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
        assert_eq!(waits, [25, 15, 25, 20]);
    }

    #[test]
    fn accept_headers_across_reads() -> io::Result<()> {
        let fixture = Fixture::start(42)?;
        let mut stream = TcpStream::connect(endpoint(&fixture.address)?)?;
        stream.set_read_timeout(Some(Duration::from_millis(50)))?;
        write!(stream, "{VALIDATE} HTTP/1.1\r\n")?;
        assert!(
            matches!(stream.read(&mut [0]), Err(error) if matches!(error.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut))
        );
        stream.set_read_timeout(Some(TIMEOUT))?;
        write!(stream, "Authorization: Bearer {}\r\n\r\n", fixture.token)?;
        let mut response = String::new();
        stream.read_to_string(&mut response)?;
        assert!(response.starts_with("HTTP/1.1 200 "));
        assert_eq!(fixture.finish()?.requests, [VALIDATE]);
        Ok(())
    }

    #[test]
    fn no_dns_or_external_connections() {
        for target in [
            "example.invalid:443",
            "192.0.2.1:8080",
            "127.0.0.1:0",
            "127.0.0.1:1@192.0.2.1",
        ] {
            assert!(endpoint(target).is_err());
        }
    }
}
