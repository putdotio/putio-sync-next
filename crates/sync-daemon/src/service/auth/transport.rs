use putio_sdk::{Request, Response, Transport};
use reqwest::{Client, ClientBuilder, Method, Url, redirect, retry};
use std::io;
use std::time::Duration;

pub(super) const MAX_BODY: usize = 8 * 1024 * 1024;

#[derive(Clone)]
pub(super) struct Https {
    client: Client,
    #[cfg(test)]
    clock: std::sync::Arc<std::sync::Mutex<std::time::SystemTime>>,
}

fn failed(error: reqwest::Error) -> io::Error {
    let kind = if error.is_timeout() {
        io::ErrorKind::TimedOut
    } else {
        io::ErrorKind::ConnectionAborted
    };
    kind.into()
}

impl Https {
    pub(super) fn new() -> io::Result<Self> {
        Self::build(Client::builder())
    }

    fn build(builder: ClientBuilder) -> io::Result<Self> {
        builder
            .no_proxy()
            .https_only(true)
            .redirect(redirect::Policy::none())
            .retry(retry::never())
            .referer(false)
            .timeout(Duration::from_secs(10))
            .connect_timeout(Duration::from_secs(5))
            .build()
            .map(|client| Self {
                client,
                #[cfg(test)]
                clock: std::sync::Arc::new(std::sync::Mutex::new(std::time::SystemTime::now())),
            })
            .map_err(failed)
    }

    #[cfg(test)]
    pub(super) fn advance(&self, duration: Duration) {
        *self.clock.lock().unwrap() += duration;
    }

    #[cfg(test)]
    pub(super) fn loopback(addr: std::net::SocketAddr, der: &[u8]) -> Self {
        assert!(addr.ip().is_loopback());
        Self::build(
            Client::builder()
                .tls_built_in_root_certs(false)
                .add_root_certificate(reqwest::Certificate::from_der(der).expect("certificate"))
                .resolve("api.put.io", addr),
        )
        .expect("loopback adapter")
    }
}

impl Transport for Https {
    #[cfg(test)]
    fn now(&self) -> std::time::SystemTime {
        *self.clock.lock().unwrap()
    }

    async fn send(&mut self, request: Request) -> io::Result<Response> {
        let invalid = || io::Error::from(io::ErrorKind::InvalidInput);
        let url = Url::parse(&request.url).map_err(|_| invalid())?;
        if !request.url.starts_with("https://api.put.io/v2/")
            || !url.path().starts_with("/v2/")
            || url.fragment().is_some()
        {
            return Err(invalid());
        }
        let method = match request.method {
            "GET" => Method::GET,
            "POST" => Method::POST,
            _ => return Err(invalid()),
        };
        let mut outgoing = self.client.request(method, url);
        for (name, value) in request.headers {
            outgoing = outgoing.header(name, value);
        }
        let mut reply = outgoing.body(request.body).send().await.map_err(failed)?;
        if reply.content_length().is_some_and(|n| n > MAX_BODY as u64) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let status = reply.status().as_u16();
        let headers = reply
            .headers()
            .iter()
            .map(|(name, value)| {
                let value = value.to_str().map_err(|_| invalid())?;
                Ok((name.to_string(), value.into()))
            })
            .collect::<io::Result<_>>()?;
        let mut body = Vec::new();
        while let Some(chunk) = reply.chunk().await.map_err(failed)? {
            if chunk.len() > MAX_BODY - body.len() {
                return Err(io::ErrorKind::InvalidData.into());
            }
            body.extend_from_slice(&chunk);
        }
        Ok(Response {
            status,
            headers,
            body,
        })
    }
}
