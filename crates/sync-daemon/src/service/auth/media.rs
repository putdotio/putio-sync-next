mod tests;

use putio_sdk::{Account, FileId, RateLimit, Response};
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::header::{ACCEPT_ENCODING, AUTHORIZATION, LOCATION, RANGE};
use reqwest::{Certificate, Client, Url, redirect, retry};
use std::io::{self, ErrorKind, Write};
use std::net::SocketAddr;
use std::time::{Duration, SystemTime};

const ORIGIN: &str = "download.fixture.test";
const MEDIA: &str = "media.fixture.test";
const BLOCK: usize = 8192;

struct Loopback(SocketAddr);

impl Resolve for Loopback {
    fn resolve(&self, name: Name) -> Resolving {
        let addr = matches!(name.as_str(), ORIGIN | MEDIA).then_some(self.0);
        let addrs: Addrs = Box::new(addr.into_iter());
        Box::pin(std::future::ready(Ok(addrs)))
    }
}

struct Media {
    client: Client,
    limit: Option<RateLimit>,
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

fn check_destination(url: &Url, host: &str) -> io::Result<()> {
    if url.scheme() != "https"
        || url.host_str() != Some(host)
        || url.port().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
    {
        return Err(invalid());
    }
    Ok(())
}

impl Media {
    fn loopback(addr: SocketAddr, der: &[u8]) -> io::Result<Self> {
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
            .build()
            .map_err(interrupted)?;
        Ok(Self {
            client,
            limit: None,
        })
    }

    async fn send(
        &mut self,
        url: Url,
        authorization: Option<&str>,
        range: Option<&str>,
    ) -> io::Result<(Response, reqwest::Response)> {
        if self.limit.is_some_and(|l| l.retry_at > SystemTime::now()) {
            return Err(ErrorKind::WouldBlock.into());
        }
        check_destination(
            &url,
            if authorization.is_some() {
                ORIGIN
            } else {
                MEDIA
            },
        )?;
        let mut request = self.client.get(url).header(ACCEPT_ENCODING, "identity");
        if let Some(value) = authorization {
            request = request.header(AUTHORIZATION, value);
        }
        if let Some(value) = range {
            request = request.header(RANGE, value);
        }
        let reply = request.send().await.map_err(interrupted)?;
        let head = Response {
            status: reply.status().as_u16(),
            headers: reply
                .headers()
                .iter()
                .map(|(name, value)| {
                    Ok((
                        name.to_string(),
                        value.to_str().map_err(|_| invalid())?.into(),
                    ))
                })
                .collect::<io::Result<_>>()?,
            body: Vec::new(),
        };
        self.limit = head.rate_limit(SystemTime::now());
        if head.status == 429 {
            return Err(ErrorKind::WouldBlock.into());
        }
        Ok((head, reply))
    }

    async fn download(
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
        let mut origin = Url::parse(&format!("https://{ORIGIN}")).map_err(|_| invalid())?;
        origin.set_path(source.path());
        let (token, range) = match request.headers.as_slice() {
            [("Authorization", token), ("Range", range)]
            | [("Range", range), ("Authorization", token)] => (token, range),
            _ => return Err(invalid()),
        };
        let range = (size != 0).then_some(range.as_str());
        let (mut head, mut reply) = self.send(origin, Some(token), range).await?;
        if matches!(head.status, 302 | 307 | 308) {
            let mut locations = reply.headers().get_all(LOCATION).iter();
            let location = locations.next().ok_or_else(invalid)?;
            if locations.next().is_some() {
                return Err(invalid());
            }
            let url =
                Url::parse(location.to_str().map_err(|_| invalid())?).map_err(|_| invalid())?;
            (head, reply) = self.send(url, None, range).await?;
        }
        let mut body = head.download_body(offset, size).map_err(|_| invalid())?;
        while let Some(chunk) = reply.chunk().await.map_err(interrupted)? {
            for bytes in body.chunk(&chunk).map_err(|_| invalid())?.chunks(BLOCK) {
                stage.write_all(bytes)?;
            }
        }
        body.finish().map_err(|_| invalid())
    }
}
