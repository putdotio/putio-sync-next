use putio_sdk::{Request, Response, Transport};
use reqwest::header::ToStrError;
use reqwest::{ClientBuilder, redirect, retry};
use std::io;
use std::time::Duration;

/// Longer than any reply of the API.
const MAX_BODY: usize = 8 * 1024 * 1024;

/// Sends each SDK request exactly once. It follows no redirect, and its errors name no address.
#[derive(Clone)]
pub struct Https(reqwest::Client);

fn failed(error: reqwest::Error) -> io::Error {
    if error.is_timeout() {
        io::ErrorKind::TimedOut.into()
    } else {
        io::ErrorKind::ConnectionAborted.into()
    }
}

impl Https {
    /// Every request opens its own connection, so none is lost on one that the server closed.
    pub fn new(client: ClientBuilder) -> io::Result<Self> {
        client
            .no_proxy()
            .https_only(true)
            .redirect(redirect::Policy::none())
            .retry(retry::never())
            .referer(false)
            .pool_max_idle_per_host(0)
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(300))
            .build()
            .map(Self)
            .map_err(failed)
    }

    /// Send one request and leave the body to the caller.
    pub async fn start(&self, request: Request) -> io::Result<(Response, reqwest::Response)> {
        let method = request.method.parse().map_err(io::Error::other)?;
        let upload = request.method == "PATCH";
        let mut outgoing = self.0.request(method, request.url).body(request.body);
        if !upload {
            outgoing = outgoing.timeout(Duration::from_secs(60));
        }
        for (name, value) in request.headers {
            outgoing = outgoing.header(name, value);
        }
        let reply = outgoing.send().await.map_err(failed)?;
        let headers = reply
            .headers()
            .iter()
            .map(|(name, value)| Ok((name.to_string(), value.to_str()?.to_owned())))
            .collect::<Result<_, ToStrError>>()
            .map_err(|_| io::ErrorKind::InvalidData)?;
        let head = Response {
            status: reply.status().as_u16(),
            headers,
            body: Vec::new(),
        };
        Ok((head, reply))
    }
}

impl Transport for Https {
    async fn send(&mut self, request: Request) -> io::Result<Response> {
        let (mut head, mut reply) = self.start(request).await?;
        while let Some(chunk) = reply.chunk().await.map_err(failed)? {
            if chunk.len() > MAX_BODY - head.body.len() {
                return Err(io::ErrorKind::InvalidData.into());
            }
            head.body.extend_from_slice(&chunk);
        }
        Ok(head)
    }
}
