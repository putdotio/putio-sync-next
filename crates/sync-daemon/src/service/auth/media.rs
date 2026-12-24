#[cfg(test)]
mod tests;

use crate::service::pace::Pace;
use putio_sdk::{Account, FileId, RateLimit, Response};
#[cfg(test)]
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::header::{ACCEPT_ENCODING, AUTHORIZATION, LOCATION, RANGE};
#[cfg(test)]
use reqwest::{Certificate, redirect, retry};
use reqwest::{Client, Url};
#[cfg(test)]
use sha2::{Digest, Sha256};
use std::io::{self, ErrorKind, Write};
#[cfg(test)]
use std::io::{Read, Seek, SeekFrom};
#[cfg(test)]
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use sync_core::profile::{Deadlines, Refusal, limit_wait};
use tokio::sync::watch;

pub(super) const ORIGIN: &str = "api.put.io";
#[cfg(test)]
pub(super) const MEDIA: &str = "s1.put.io";
#[cfg(test)]
const OTHER_MEDIA: &str = "s2.put.io";
const BLOCK: usize = 8192;
/// A file can take days. A stalled transfer still ends by its read timeout.
const LONGEST: Duration = Duration::from_secs(30 * 24 * 3600);

#[cfg(test)]
struct Loopback(SocketAddr);

#[cfg(test)]
impl Resolve for Loopback {
    fn resolve(&self, name: Name) -> Resolving {
        let addr = matches!(name.as_str(), ORIGIN | MEDIA | OTHER_MEDIA).then_some(self.0);
        let addrs: Addrs = Box::new(addr.into_iter());
        Box::pin(std::future::ready(Ok(addrs)))
    }
}

pub(super) struct Media<C = fn() -> SystemTime> {
    client: Client,
    limit: Option<RateLimit>,
    origin_limit: Option<SystemTime>,
    deadlines: Deadlines,
    /// A request without any answer is a problem of the network, not of the file.
    shared_wait: bool,
    /// Every limit holds.
    paces: Vec<Pace>,
    clock: C,
}

#[cfg(test)]
struct FixtureSource<'a> {
    file: putio_sdk::File,
    bytes: &'a [u8],
}

#[cfg(test)]
impl FixtureSource<'_> {
    async fn recheck(
        &self,
        api: &mut putio_sdk::Client<impl putio_sdk::Transport>,
    ) -> io::Result<()> {
        let fresh = api.file(self.file.id).await.map_err(super::remote)?;
        if fresh != self.file {
            return Err(invalid());
        }
        Ok(())
    }
}

#[cfg(test)]
fn verify_stage(stage: &mut (impl Read + Seek + Write), expected: &[u8]) -> io::Result<u32> {
    stage.flush()?;
    if stage.seek(SeekFrom::End(0))? != expected.len() as u64 {
        return Err(invalid());
    }
    stage.rewind()?;
    let expected_sha256 = Sha256::digest(expected);
    let mut sha256 = Sha256::new();
    let mut crc32 = crc32fast::Hasher::new();
    let mut buffer = [0; BLOCK];
    for chunk in expected.chunks(BLOCK) {
        let bytes = &mut buffer[..chunk.len()];
        stage.read_exact(bytes)?;
        sha256.update(&*bytes);
        crc32.update(bytes);
    }
    if stage.read(&mut [0])? != 0 || sha256.finalize() != expected_sha256 {
        return Err(invalid());
    }
    Ok(crc32.finalize())
}

/// Where and with what credential one check allows downloads.
#[derive(Clone)]
pub(in crate::service) struct Route {
    pub(super) transport: super::Https,
    pub(super) account: Arc<Account>,
}

impl Route {
    /// Append the bytes after `offset` to the staged file, until `cancelled`.
    pub(in crate::service) async fn fetch(
        self,
        deadlines: Deadlines,
        file: u64,
        (offset, size): (u64, u64),
        stage: &mut impl Write,
        paces: [Pace; 2],
        cancelled: watch::Receiver<bool>,
    ) -> io::Result<()> {
        let mut media = self.transport.media(deadlines);
        media.shared_wait = true;
        media.paces = paces.into();
        let file = FileId::new(file);
        let work = media.stream(&self.account, file, offset, size, stage);
        unless(cancelled, work).await
    }
}

async fn unless(
    mut cancelled: watch::Receiver<bool>,
    work: impl Future<Output = io::Result<()>>,
) -> io::Result<()> {
    use std::task::Poll;
    let mut work = std::pin::pin!(work);
    let mut cancel = std::pin::pin!(cancelled.wait_for(|cancelled| *cancelled));
    std::future::poll_fn(|cx| {
        if cancel.as_mut().poll(cx).is_ready() {
            return Poll::Ready(Err(ErrorKind::Interrupted.into()));
        }
        work.as_mut().poll(cx)
    })
    .await
}

fn invalid() -> io::Error {
    ErrorKind::InvalidData.into()
}

fn interrupted(error: reqwest::Error) -> io::Error {
    if error.is_timeout() {
        ErrorKind::TimedOut.into()
    } else {
        ErrorKind::ConnectionAborted.into()
    }
}

fn request_failure(error: reqwest::Error) -> io::Error {
    use std::error::Error;
    use sync_core::profile::Retry;

    if error.is_timeout() {
        return Retry::stream_error(ErrorKind::TimedOut.into());
    }
    let mut cause = error.source();
    while let Some(inner) = cause {
        if inner
            .downcast_ref::<hyper::Error>()
            .is_some_and(hyper::Error::is_incomplete_message)
        {
            return Retry::stream_error(ErrorKind::UnexpectedEof.into());
        }
        if let Some(io) = inner.downcast_ref::<io::Error>() {
            return Retry::stream_error(io.kind().into());
        }
        cause = inner.source();
    }
    interrupted(error)
}

const REDIRECTS: usize = 3;

/// An unusual status. A failing server or sign-in is not a problem of this file.
fn check_status(status: u16, api: bool) -> io::Result<()> {
    let refusal = match status {
        401 if api => {
            let text = "put.io did not accept the sign-in for this download.";
            return Err(io::Error::new(ErrorKind::InvalidData, text));
        }
        500..=599 => {
            let text = format!("put.io has a problem (HTTP {status}).");
            return Err(io::Error::new(ErrorKind::InvalidData, text));
        }
        300..=399 => Refusal::Redirect,
        403 => Refusal::Forbidden,
        404 | 410 => Refusal::Missing,
        400..=499 => Refusal::Status(status),
        _ => return Ok(()),
    };
    Err(refusal.into())
}

/// Whether the host sits directly under `put.io` and is not the API.
fn serves_media(host: &str) -> bool {
    host != ORIGIN
        && host
            .strip_suffix(".put.io")
            .is_some_and(|name| !name.is_empty() && !name.contains('.'))
}

/// The API answers a download with a redirect to a media host, which can redirect to another
/// one. The `Authorization` header goes only to the API.
fn check_destination(url: &Url, authorized: bool) -> io::Result<()> {
    let allowed = |host| {
        if authorized {
            host == ORIGIN
        } else {
            serves_media(host)
        }
    };
    if url.scheme() != "https"
        || !url.host_str().is_some_and(allowed)
        || url.port().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
    {
        return Err(Refusal::Redirect.into());
    }
    Ok(())
}

#[cfg(test)]
impl Media {
    fn loopback(addr: SocketAddr, der: &[u8], deadlines: Deadlines) -> io::Result<Self> {
        if !addr.ip().is_loopback() || addr.port() == 0 {
            return Err(ErrorKind::InvalidInput.into());
        }
        let client = Client::builder()
            .no_proxy()
            .https_only(true)
            .tls_built_in_root_certs(false)
            .add_root_certificate(Certificate::from_der(der).map_err(|_| invalid())?)
            .dns_resolver2(Loopback(addr))
            .no_gzip()
            .no_brotli()
            .no_deflate()
            .no_zstd()
            .redirect(redirect::Policy::none())
            .retry(retry::never())
            .referer(false)
            .timeout(Duration::from_secs(5))
            .read_timeout(Duration::from_secs(5))
            .build()
            .map_err(interrupted)?;
        Ok(Self {
            client,
            limit: None,
            origin_limit: None,
            deadlines,
            shared_wait: false,
            paces: Vec::new(),
            clock: SystemTime::now,
        })
    }
}

impl<C: Fn() -> SystemTime> Media<C> {
    pub(super) fn new(client: Client, deadlines: Deadlines, clock: C) -> Self {
        Self {
            client,
            deadlines,
            shared_wait: false,
            paces: Vec::new(),
            clock,
            limit: None,
            origin_limit: None,
        }
    }

    fn metadata_ready(&self) -> io::Result<()> {
        self.deadlines.require_running()?;
        let now = (self.clock)();
        if self
            .deadlines
            .api(now)?
            .max(self.origin_limit)
            .is_some_and(|after| after > now)
        {
            return Err(ErrorKind::WouldBlock.into());
        }
        Ok(())
    }

    fn ready(&self) -> io::Result<()> {
        self.metadata_ready()?;
        let after = self
            .deadlines
            .media((self.clock)())?
            .max(self.limit.map(|limit| limit.retry_at));
        if after.is_some_and(|deadline| deadline > (self.clock)()) {
            return Err(ErrorKind::WouldBlock.into());
        }
        Ok(())
    }

    #[cfg(test)]
    fn stage_ready(&self, offset: u64, size: u64) -> io::Result<()> {
        if offset > 0 && offset == size {
            self.metadata_ready()
        } else {
            self.ready()
        }
    }

    async fn send(
        &mut self,
        url: Url,
        authorization: Option<&str>,
        range: Option<&str>,
    ) -> io::Result<(Response, reqwest::Response)> {
        let ticket = self.deadlines.media_ticket();
        self.ready()?;
        check_destination(&url, authorization.is_some())?;
        let mut request = self.client.get(url).header(ACCEPT_ENCODING, "identity");
        if let Some(value) = authorization {
            request = request.header(AUTHORIZATION, value);
        }
        if let Some(value) = range {
            request = request.header(RANGE, value);
        }
        if authorization.is_none() {
            request = request.timeout(LONGEST);
        }
        let reply = request.send().await.map_err(|error| {
            if self.shared_wait {
                return io::Error::new(ErrorKind::NotConnected, "put.io does not answer.");
            }
            request_failure(error)
        })?;
        let mut invalid_header = false;
        let head = Response {
            status: reply.status().as_u16(),
            headers: reply
                .headers()
                .iter()
                .map(|(name, value)| {
                    let value = value.to_str().unwrap_or_else(|_| {
                        invalid_header = true;
                        ""
                    });
                    (name.to_string(), value.into())
                })
                .collect(),
            body: Vec::new(),
        };
        let now = (self.clock)();
        self.limit = head.rate_limit(now);
        let refused = head.status == 429;
        if let Some(limit) = &mut self.limit {
            let unspecified = limit.unspecified(now);
            limit.retry_at = limit_wait(limit.retry_at, now);
            if refused && unspecified {
                limit.retry_at = self.deadlines.refuse_media(ticket, now)?;
            } else if authorization.is_some() {
                self.origin_limit = Some(limit.retry_at);
                self.deadlines.record_api(limit.retry_at, now)?;
            } else {
                self.deadlines.record_media(limit.retry_at, now)?;
            }
        }
        if invalid_header {
            return Err(Refusal::Reply.into());
        }
        if refused {
            return Err(ErrorKind::WouldBlock.into());
        }
        if matches!(head.status, 200 | 206) {
            self.deadlines.accept_media(ticket);
        }
        Ok((head, reply))
    }

    #[cfg(test)]
    async fn download(
        &mut self,
        account: &Account,
        api: &mut putio_sdk::Client<impl putio_sdk::Transport>,
        source: &FixtureSource<'_>,
        offset: u64,
        stage: &mut (impl Write + Read + Seek),
    ) -> io::Result<()> {
        let file = &source.file;
        let checksum = file.crc32.ok_or_else(invalid)?;
        if file.folder || file.updated_at.is_none() || file.size != source.bytes.len() as u64 {
            return Err(invalid());
        }
        let start = usize::try_from(offset).map_err(|_| invalid())?;
        verify_stage(stage, source.bytes.get(..start).ok_or_else(invalid)?)?;
        if offset != 0 {
            self.stage_ready(offset, file.size)?;
            source.recheck(api).await?;
        }
        if offset == 0 || offset < file.size {
            self.stream(account, file.id, offset, file.size, stage)
                .await?;
        }
        if verify_stage(stage, source.bytes)? != checksum {
            return Err(invalid());
        }
        self.metadata_ready()?;
        source.recheck(api).await
    }

    pub(super) async fn stream(
        &mut self,
        account: &Account,
        file: FileId,
        offset: u64,
        size: u64,
        stage: &mut impl Write,
    ) -> io::Result<()> {
        if offset > size || (offset == size && size != 0) {
            return Err(ErrorKind::InvalidInput.into());
        }
        let request = account.download(file, offset).map_err(super::remote)?;
        let source = Url::parse(&request.url).map_err(|_| invalid())?;
        let (token, range) = match request.headers.as_slice() {
            [("Authorization", token), ("Range", range)]
            | [("Range", range), ("Authorization", token)] => (token, range),
            _ => return Err(invalid()),
        };
        let range = (size != 0).then_some(range.as_str());
        let (mut head, mut reply) = self.send(source, Some(token), range).await?;
        let mut api = true;
        for _ in 0..REDIRECTS {
            if !matches!(head.status, 302 | 307 | 308) {
                break;
            }
            let mut locations = reply.headers().get_all(LOCATION).iter();
            let location = locations.next().ok_or(Refusal::Redirect)?;
            if locations.next().is_some() {
                return Err(Refusal::Redirect.into());
            }
            let location = location.to_str().map_err(|_| Refusal::Redirect)?;
            let url = Url::parse(location).map_err(|_| Refusal::Redirect)?;
            (head, reply) = self.send(url, None, range).await?;
            api = false;
        }
        check_status(head.status, api)?;
        let mut body = head
            .download_body(offset, size)
            .map_err(|_| Refusal::Reply)?;
        while let Some(chunk) = reply
            .chunk()
            .await
            .map_err(interrupted)
            .map_err(sync_core::profile::Retry::stream_error)?
        {
            for bytes in body
                .chunk(&chunk)
                .map_err(|_| Refusal::Reply)?
                .chunks(BLOCK)
            {
                for pace in &self.paces {
                    pace.spend(bytes.len()).await;
                }
                stage.write_all(bytes)?;
            }
            // A cancel is only noticed between two polls, and a fast source never makes one wait.
            tokio::task::yield_now().await;
        }
        Ok(body.finish().map_err(|_| Refusal::Reply)?)
    }
}
