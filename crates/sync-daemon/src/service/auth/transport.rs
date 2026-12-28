use super::clock::ServerTime;
use crate::service::downloads::Schedule;
use crate::timeline::Point;
use putio_sdk::{RateLimit, Request, Response, Transport, Upload};
use reqwest::{Client, ClientBuilder, Method, Url, redirect, retry};
use rustls::{ClientConfig, RootCertStore};
use std::collections::VecDeque;
use std::io;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime};
use sync_core::folders::Limits;
use sync_core::profile::{Deadlines, limit_wait};
use tokio::time::Instant;

#[cfg(test)]
mod tests;
#[cfg(test)]
pub(super) use tests::restart;

pub(super) const MAX_BODY: usize = 8 * 1024 * 1024;
const PACED: [(&str, usize); 2] = [
    ("https://api.put.io/v2/files/list?", 900),
    ("https://api.put.io/v2/files/list/continue?", 270),
];
pub(super) const PATIENCE: Duration = Duration::from_secs(120);
const UPLOADS: &str = "https://upload.put.io/files/";

/// A client that trusts the bundled Mozilla roots. It ignores the certificate store of the system.
pub fn client() -> ClientBuilder {
    trusting(webpki_roots::TLS_SERVER_ROOTS.iter().cloned().collect())
}

/// A client that trusts only this DER certificate.
pub fn client_for(certificate: &[u8]) -> io::Result<ClientBuilder> {
    let mut roots = RootCertStore::empty();
    let certificate = certificate.to_vec().into();
    roots.add(certificate).map_err(io::Error::other)?;
    Ok(trusting(roots))
}

fn trusting(roots: RootCertStore) -> ClientBuilder {
    #[expect(deprecated, reason = "aws-lc-rs would change the TLS handshake")]
    let provider = rustls::crypto::ring::default_provider();
    let mut tls = ClientConfig::builder_with_provider(Arc::new(provider))
        .with_protocol_versions(rustls::ALL_VERSIONS)
        .expect("ring supports every TLS version")
        .with_root_certificates(roots)
        .with_no_client_auth();
    tls.alpn_protocols = vec!["http/1.1".into()];
    Client::builder().tls_backend_preconfigured(tls)
}

/// How the service reaches put.io.
pub struct Network {
    /// Route and trust settings.
    pub client: ClientBuilder,
    /// Period over which put.io counts folder listings.
    pub window: Duration,
    /// When to download. `None` keeps folder pairs plan-only.
    pub downloads: Option<Schedule>,
    /// The clock for the waits of downloads.
    pub clock: fn() -> SystemTime,
    /// How large folder pairs can be.
    pub limits: Limits,
}

impl From<ClientBuilder> for Network {
    fn from(client: ClientBuilder) -> Self {
        Self {
            client,
            window: Duration::from_secs(60),
            downloads: (!cfg!(feature = "fixture")).then_some(Schedule::SHIPPED),
            clock: SystemTime::now,
            limits: Limits::SHIPPED,
        }
    }
}

#[derive(Clone)]
pub(super) struct Https {
    isolated: bool,
    client: Client,
    window: Duration,
    pub(super) limits: Limits,
    sent: Arc<Mutex<[VecDeque<Instant>; 2]>>,
    retry: Arc<Mutex<Option<SystemTime>>>,
    deadlines: Arc<OnceLock<Deadlines>>,
    pub(super) time: ServerTime,
    #[cfg(test)]
    clock: Arc<Mutex<SystemTime>>,
}

fn failed(error: reqwest::Error) -> io::Error {
    let kind = if error.is_timeout() {
        io::ErrorKind::TimedOut
    } else {
        io::ErrorKind::ConnectionAborted
    };
    kind.into()
}

/// Whether a request creates an upload or uses one. put.io names a server for each upload.
fn uploads(target: &str) -> bool {
    target.starts_with(UPLOADS) || Upload::restore(target, 0).is_ok()
}

fn destination(method: &str, target: &str) -> io::Result<(Method, Url)> {
    let invalid = || io::Error::from(io::ErrorKind::InvalidInput);
    let url = Url::parse(target).map_err(|_| invalid())?;
    let api = target.starts_with("https://api.put.io/v2/")
        && url.path().starts_with("/v2/")
        && url.fragment().is_none();
    let session = || Upload::restore(target, 0).is_ok();
    let method = match method {
        "GET" if api => Method::GET,
        "POST" if api || target == UPLOADS => Method::POST,
        "HEAD" if session() => Method::HEAD,
        "PATCH" if session() => Method::PATCH,
        "DELETE" if session() => Method::DELETE,
        _ => return Err(invalid()),
    };
    Ok((method, url))
}

impl Https {
    pub(super) fn media(
        &self,
        deadlines: Deadlines,
    ) -> super::media::Media<impl Fn() -> SystemTime> {
        super::media::Media::new(self.client.clone(), deadlines, || self.now())
    }

    /// The client itself, with its trust, timeouts and rule against redirects.
    pub(super) fn client(&self) -> Client {
        self.client.clone()
    }

    pub(super) fn uploads_allowed(&self) -> bool {
        self.isolated
    }

    pub(super) fn new(network: impl Into<Network>) -> io::Result<Self> {
        let Network {
            client,
            window,
            limits,
            ..
        } = network.into();
        client
            .no_proxy()
            .https_only(true)
            .redirect(redirect::Policy::none())
            .retry(retry::never())
            .referer(false)
            .timeout(Duration::from_secs(10))
            .read_timeout(Duration::from_secs(10))
            .connect_timeout(Duration::from_secs(5))
            .build()
            .map(|client| Self {
                isolated: false,
                client,
                window,
                limits,
                sent: Arc::default(),
                retry: Arc::default(),
                deadlines: Arc::default(),
                time: ServerTime::default(),
                #[cfg(test)]
                clock: Arc::new(Mutex::new(SystemTime::now())),
            })
            .map_err(failed)
    }

    pub(super) fn attach(&self, deadlines: Deadlines) -> io::Result<()> {
        self.deadlines
            .set(deadlines)
            .map_err(|_| io::Error::other("Transport already assigned."))
    }

    /// The time by the clock of put.io, while the local clock agrees with it.
    pub(super) fn trusted_time(&self) -> Option<SystemTime> {
        self.time.trusted(self.now(), Instant::now())
    }

    fn defer(&self, until: SystemTime) {
        let mut retry = self.retry.lock().unwrap_or_else(|e| e.into_inner());
        *retry = (*retry).max(Some(until));
    }

    async fn pace(&self, url: &str) {
        let Some(kind) = PACED.iter().position(|(path, _)| url.starts_with(path)) else {
            return;
        };
        let limit = PACED[kind].1;
        loop {
            let free = {
                let mut sent = self.sent.lock().unwrap_or_else(|e| e.into_inner());
                let sent = &mut sent[kind];
                let now = Instant::now();
                while sent.front().is_some_and(|at| *at + self.window <= now) {
                    sent.pop_front();
                }
                match sent.front() {
                    Some(at) if sent.len() >= limit => *at + self.window,
                    _ => {
                        sent.push_back(now);
                        return;
                    }
                }
            };
            tokio::time::sleep_until(free).await;
        }
    }

    /// Wait out a short server deadline. Refuse a longer one.
    pub(super) async fn settle(&self) -> io::Result<()> {
        while let Err(limited) = self.ready() {
            let wait = self
                .deadline()?
                .and_then(|at| at.duration_since(self.now()).ok())
                .unwrap_or_default();
            if wait > PATIENCE {
                return Err(limited);
            }
            tokio::time::sleep(wait).await;
        }
        Ok(())
    }

    fn deadline(&self) -> io::Result<Option<SystemTime>> {
        let now = self.now();
        let local = {
            let mut retry = self.retry.lock().unwrap_or_else(|e| e.into_inner());
            *retry = retry.map(|at| limit_wait(at, now));
            *retry
        };
        let saved = self
            .deadlines
            .get()
            .map(|deadlines| deadlines.api(now))
            .transpose()?
            .flatten();
        Ok(local.max(saved))
    }

    pub(super) fn ready(&self) -> io::Result<()> {
        let now = self.now();
        if let Some(at) = self.deadline()?
            && at > now
        {
            let wait = at.duration_since(now).map_err(io::Error::other)?;
            let text = crate::service::problems::asked(wait);
            return Err(io::Error::new(io::ErrorKind::WouldBlock, text));
        }
        Ok(())
    }

    #[cfg(test)]
    pub(super) fn set_time(&self, seconds: u64) {
        *self.clock.lock().unwrap() = SystemTime::UNIX_EPOCH + Duration::from_secs(seconds);
    }

    #[cfg(test)]
    pub(super) fn advance(&self, duration: Duration) {
        *self.clock.lock().unwrap() += duration;
    }

    #[cfg(test)]
    pub(super) fn loopback(addr: std::net::SocketAddr, der: &[u8]) -> Self {
        assert!(addr.ip().is_loopback());
        let mut transport = Self::new(
            client_for(der)
                .expect("certificate")
                .resolve("api.put.io", addr)
                .resolve(super::media::MEDIA, addr)
                .resolve("upload.put.io", addr)
                .resolve("s98.put.io", addr),
        )
        .expect("loopback adapter");
        transport.isolated = true;
        transport
    }
}

impl Transport for Https {
    #[cfg(test)]
    fn now(&self) -> SystemTime {
        *self.clock.lock().unwrap()
    }

    /// `send` already noted this limit, so the shared deadline can end it.
    fn holds(&self, limit: &RateLimit) -> bool {
        limit.retry_at > self.now() && self.ready().is_err()
    }

    async fn send(&mut self, request: Request) -> io::Result<Response> {
        if uploads(&request.url) && !self.uploads_allowed() {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        self.pace(&request.url).await;
        self.ready()?;
        let (method, url) = destination(request.method, &request.url)?;
        let mut outgoing = self.client.request(method, url);
        if !uploads(&request.url) {
            outgoing = outgoing.timeout(Duration::from_secs(60));
        }
        for (name, value) in request.headers {
            outgoing = outgoing.header(name, value);
        }
        if request.url.starts_with(PACED[0].0) {
            Point::List.record(1);
        } else if request.url.starts_with(PACED[1].0) {
            Point::Continue.record(1);
        }
        let mut reply = outgoing.body(request.body).send().await.map_err(failed)?;
        let status = reply.status().as_u16();
        let mut invalid_header = false;
        let headers = reply
            .headers()
            .iter()
            .map(|(name, value)| {
                let value = value.to_str().unwrap_or_else(|_| {
                    invalid_header = true;
                    ""
                });
                (name.to_string(), value.into())
            })
            .collect();
        let mut response = Response {
            status,
            headers,
            body: Vec::new(),
        };
        if request.url.starts_with("https://api.put.io/")
            && let Some(date) = response.date()
        {
            self.time.heard(date, Instant::now());
        }
        let now = self.now();
        if let Some(limit) = response.rate_limit(now) {
            self.defer(limit_wait(limit.retry_at, now));
            if let Some(deadlines) = self.deadlines.get() {
                deadlines.record_api(limit.retry_at, now)?;
            }
        }
        if invalid_header {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        if reply.content_length().is_some_and(|n| n > MAX_BODY as u64) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        while let Some(chunk) = reply.chunk().await.map_err(failed)? {
            if chunk.len() > MAX_BODY - response.body.len() {
                return Err(io::ErrorKind::InvalidData.into());
            }
            response.body.extend_from_slice(&chunk);
        }
        Ok(response)
    }
}
