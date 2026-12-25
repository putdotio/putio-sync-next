use crate::{AccessToken, ApiCode, Cause, Error, ErrorKind, RateLimit, Result};
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use serde_json::Value;
use std::io;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// An HTTPS request for a trusted transport. All fields may contain private data.
pub struct Request {
    /// HTTP verb.
    pub method: &'static str,
    /// Absolute HTTPS URL.
    pub url: String,
    /// Send these headers once, without ambient authorization.
    pub headers: Vec<(&'static str, String)>,
    /// Encoded form or upload chunk.
    pub body: Vec<u8>,
}

impl Request {
    pub(crate) fn api(path: &str) -> Self {
        Self {
            method: "GET",
            url: format!("https://api.put.io/v2/{path}"),
            headers: vec![],
            body: vec![],
        }
    }

    pub(crate) fn form(path: &str, fields: &[(&str, &str)]) -> Self {
        let mut request = Self::api(path);
        request.method = "POST";
        request
            .headers
            .push(("Content-Type", "application/x-www-form-urlencoded".into()));
        request.body = fields
            .iter()
            .map(|(key, value)| format!("{key}={}", encode(value)))
            .collect::<Vec<_>>()
            .join("&")
            .into_bytes();
        request
    }
}

pub(crate) fn encode(value: &str) -> String {
    utf8_percent_encode(value, NON_ALPHANUMERIC).to_string()
}

/// Complete response from a single request.
pub struct Response {
    /// HTTP status.
    pub status: u16,
    /// Original header names or lowercase equivalents.
    pub headers: Vec<(String, String)>,
    /// Complete response body.
    pub body: Vec<u8>,
}

impl Response {
    pub(crate) fn header(&self, name: &str) -> Result<Option<&str>> {
        let mut values = self
            .headers
            .iter()
            .filter(|(key, _)| key.eq_ignore_ascii_case(name));
        let first = values
            .next()
            .map(|(_, value)| value.trim_matches([' ', '\t']));
        if values.next().is_some() {
            return Err(Error::contract());
        }
        Ok(first)
    }

    pub(crate) fn number(&self, name: &str) -> Result<Option<u64>> {
        self.header(name)?
            .map(|value| {
                if !value.bytes().all(|b| b.is_ascii_digit()) {
                    return Err(Error::contract());
                }
                value.parse().map_err(|_| Error::contract())
            })
            .transpose()
    }

    /// When the server sent this response, by its own clock. `None` without one valid `Date`.
    pub fn date(&self) -> Option<SystemTime> {
        httpdate::parse_http_date(self.header("date").ok().flatten()?).ok()
    }

    /// Derive the retry deadline from status and headers, even before reading the body.
    pub fn rate_limit(&self, now: SystemTime) -> Option<RateLimit> {
        let number = |name| self.number(name).ok().flatten();
        let remaining = number("x-ratelimit-remaining");
        let reset = number("x-ratelimit-reset")
            .and_then(|s| UNIX_EPOCH.checked_add(Duration::from_secs(s)));
        let retry_after = number("retry-after").map(Duration::from_secs).or_else(|| {
            let date = self.header("retry-after").ok().flatten()?;
            httpdate::parse_http_date(date)
                .ok()?
                .duration_since(now)
                .ok()
        });
        let retry = retry_after.and_then(|wait| now.checked_add(wait));
        let deadline = if self.status == 429 || remaining == Some(0) {
            reset
                .max(retry)
                .filter(|t| *t > now)
                .or_else(|| now.checked_add(Duration::from_secs(1)))
        } else if self.status >= 400 {
            retry.filter(|t| *t > now)
        } else {
            None
        };
        Some(RateLimit {
            retry_at: deadline?,
            reset,
            retry_after,
            remaining,
            limit: number("x-ratelimit-limit"),
        })
    }
}

/// Supply a trusted HTTPS adapter with timeouts and bounded response reads.
/// Do not follow redirects, log requests, retry or inject additional credentials.
pub trait Transport {
    /// Send exactly one request. Return an I/O error on interruption or truncation.
    fn send(&mut self, request: Request) -> impl Future<Output = io::Result<Response>> + Send;

    /// Clock used for server retry deadlines.
    fn now(&self) -> SystemTime {
        SystemTime::now()
    }

    /// Whether requests must still wait for this limit. A transport with its own wait policy can
    /// end the wait earlier. Errors still carry the limit as the server sent it.
    fn holds(&self, limit: &RateLimit) -> bool {
        limit.retry_at > self.now()
    }
}

/// A single account's request stream, including its server retry deadline.
pub struct Client<T> {
    transport: T,
    pub(crate) token: Option<AccessToken>,
    blocked: Option<RateLimit>,
}

impl<T: Transport> Client<T> {
    /// Start signed out, or supply an API token from secure storage.
    pub fn new(transport: T, token: Option<AccessToken>) -> Self {
        Self {
            transport,
            token,
            blocked: None,
        }
    }

    /// Open another request stream for the same account, to run requests in parallel.
    /// Streams do not see each other's later deadlines. Share those in the transport.
    pub fn fork(&self) -> Self
    where
        T: Clone,
    {
        Self {
            transport: self.transport.clone(),
            token: self
                .token
                .as_ref()
                .map(|token| AccessToken(token.0.clone())),
            blocked: self.blocked,
        }
    }

    /// Return the active deadline, including one received with a successful response.
    pub fn rate_limit(&self) -> Option<RateLimit> {
        self.blocked.filter(|limit| self.transport.holds(limit))
    }

    pub(crate) async fn send(
        &mut self,
        mut request: Request,
        authenticated: bool,
    ) -> Result<Response> {
        if let Some(limit) = self.rate_limit() {
            return Err(Error {
                rate_limit: Some(limit),
                ..Error::new(ErrorKind::RateLimited)
            });
        }
        if authenticated {
            let token = self
                .token
                .as_ref()
                .ok_or_else(|| Error::new(ErrorKind::Auth))?;
            request
                .headers
                .push(("Authorization", format!("Token {}", token.0)));
        }
        let response = self.transport.send(request).await.map_err(|cause| Error {
            cause: Some(Cause::Transport(cause)),
            ..Error::new(ErrorKind::Transport)
        })?;
        self.blocked = response.rate_limit(self.transport.now());
        let status = response.status;
        if (200..300).contains(&status) {
            return Ok(response);
        }
        let body = serde_json::from_slice::<Value>(&response.body);
        let kind = match status {
            401 => ErrorKind::Auth,
            // A server between here and put.io can send its own 403.
            403 if body
                .as_ref()
                .is_ok_and(|json| json["error_type"].is_string()) =>
            {
                ErrorKind::Auth
            }
            429 => ErrorKind::RateLimited,
            _ => ErrorKind::Api,
        };
        let code = match body
            .as_ref()
            .ok()
            .and_then(|json| json["error_type"].as_str())
        {
            Some("invalid_token" | "INVALID_TOKEN" | "TOKEN_EXPIRED") => ApiCode::InvalidToken,
            Some("invalid_scope") => ApiCode::InvalidScope,
            Some("FileNotFound" | "NotFound") => ApiCode::FileNotFound,
            Some("FILE_LOST") => ApiCode::FileLost,
            Some("FILE_NOT_READY") => ApiCode::FileNotReady,
            _ => ApiCode::Other,
        };
        Err(Error {
            kind,
            status: Some(status),
            code: Some(code),
            rate_limit: self.blocked,
            cause: body.err().map(Cause::Json),
        })
    }

    pub(crate) async fn json(&mut self, request: Request, authenticated: bool) -> Result<Value> {
        let response = self.send(request, authenticated).await?;
        if response.status != 200 {
            return Err(Error::contract());
        }
        let data: Value = serde_json::from_slice(&response.body).map_err(|cause| Error {
            cause: Some(Cause::Json(cause)),
            ..Error::contract()
        })?;
        Ok(data)
    }

    pub(crate) async fn api(&mut self, request: Request) -> Result<Value> {
        envelope(self.json(request, true).await?)
    }
}

pub(crate) fn envelope(data: Value) -> Result<Value> {
    if data["status"] != "OK" {
        return Err(Error::contract());
    }
    Ok(data)
}

pub(crate) fn text(value: &Value) -> Result<&str> {
    value
        .as_str()
        .filter(|v| !v.is_empty())
        .ok_or_else(Error::contract)
}

pub(crate) fn number(value: &Value) -> Result<u64> {
    value.as_u64().ok_or_else(Error::contract)
}

pub(crate) fn positive(value: &Value) -> Result<u64> {
    value
        .as_u64()
        .filter(|id| *id > 0)
        .ok_or_else(Error::contract)
}
