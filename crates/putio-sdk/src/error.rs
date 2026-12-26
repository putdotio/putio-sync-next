use std::time::{Duration, SystemTime};
use std::{fmt, io};

/// Result of a single SDK operation.
pub type Result<T> = std::result::Result<T, Error>;

/// Stable classifications for request handling.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ErrorKind {
    /// Invalid input; no request was sent.
    Validation,
    /// Missing, expired or insufficient authorization.
    Auth,
    /// The service rejected the operation.
    Api,
    /// A request failed before a complete response arrived.
    Transport,
    /// The service returned an invalid success response.
    Contract,
    /// The server's retry deadline has not elapsed.
    RateLimited,
    /// A listing repeated a cursor.
    RepeatedCursor,
    /// The listing exceeded its page budget.
    PageLimit,
}

/// Recognized server errors. Unknown response text stays private.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ApiCode {
    /// The token is invalid or expired.
    InvalidToken,
    /// The token cannot perform this operation.
    InvalidScope,
    /// No item that this user can read has the requested ID.
    FileNotFound,
    /// The requested file is unavailable.
    FileLost,
    /// The server is still preparing the file.
    FileNotReady,
    /// The TUS server rejected a stale offset.
    OffsetMismatch,
    /// The session may have expired or already completed.
    UploadMissing,
    /// An unrecognized error.
    Other,
}

/// Server guidance. `retry_at` includes the most restrictive applicable deadline.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RateLimit {
    /// First permitted retry time.
    pub retry_at: SystemTime,
    /// Absolute reset timestamp from X-RateLimit-Reset.
    pub reset: Option<SystemTime>,
    /// Wait requested by Retry-After.
    pub retry_after: Option<Duration>,
    /// Requests remaining in the window.
    pub remaining: Option<u64>,
    /// Requests allowed per window.
    pub limit: Option<u64>,
}

impl RateLimit {
    /// Whether the server gave no usable time, so `retry_at` is only a default.
    pub fn unspecified(&self, now: SystemTime) -> bool {
        !self.reset.is_some_and(|reset| reset > now)
            && !self
                .retry_after
                .is_some_and(|wait| now.checked_add(wait).is_some_and(|retry| retry > now))
    }
}

/// Underlying failure. Display and Debug omit raw input and transport details.
pub enum Cause {
    /// Original transport error. Its message may contain private data.
    Transport(io::Error),
    /// Original JSON error. Its message may contain private data.
    Json(serde_json::Error),
}

impl fmt::Display for Cause {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Transport(e) => write!(f, "transport: {:?}", e.kind()),
            Self::Json(e) => write!(f, "invalid JSON at {}:{}", e.line(), e.column()),
        }
    }
}

impl fmt::Debug for Cause {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl std::error::Error for Cause {}

/// Redacted failure. Inspect the structured fields before deciding whether to retry.
#[derive(Debug)]
pub struct Error {
    /// Category for control flow.
    pub kind: ErrorKind,
    /// HTTP status when the server rejected the request.
    pub status: Option<u16>,
    /// Recognized service error, if present.
    pub code: Option<ApiCode>,
    /// Active server retry deadline.
    pub rate_limit: Option<RateLimit>,
    /// Private underlying failure, when available.
    pub cause: Option<Cause>,
}

impl Error {
    pub(crate) fn new(kind: ErrorKind) -> Self {
        Self {
            kind,
            status: None,
            code: None,
            rate_limit: None,
            cause: None,
        }
    }

    fn disconnected(&self) -> bool {
        use io::ErrorKind as Io;
        matches!(&self.cause, Some(Cause::Transport(error)) if matches!(
            error.kind(),
            Io::TimedOut
                | Io::ConnectionAborted
                | Io::ConnectionRefused
                | Io::ConnectionReset
                | Io::NotConnected
                | Io::BrokenPipe
                | Io::UnexpectedEof
        ))
    }

    pub(crate) fn contract() -> Self {
        Self::new(ErrorKind::Contract)
    }

    pub(crate) fn invalid() -> Self {
        Self::new(ErrorKind::Validation)
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match (self.kind, self.status) {
            (ErrorKind::Validation, _) => "The put.io request was invalid",
            (ErrorKind::Auth, Some(403)) => "put.io refused the request",
            (ErrorKind::Auth, _) => "put.io refused the credential",
            (ErrorKind::Api, Some(500..=599)) => "put.io is unavailable",
            (ErrorKind::Api, _) => "put.io refused the request",
            (ErrorKind::Transport, _) if self.disconnected() => "The connection to put.io failed",
            (ErrorKind::Transport, _) => "The put.io request did not complete",
            (ErrorKind::Contract | ErrorKind::RepeatedCursor, _) => {
                "put.io sent an incomplete or unexpected reply"
            }
            (ErrorKind::RateLimited, _) => "Rate limited by put.io",
            (ErrorKind::PageLimit, _) => "The put.io list has too many pages",
        })?;
        if let Some(status) = self.status {
            write!(f, " (HTTP {status})")?;
        }
        f.write_str(".")
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.cause.as_ref().map(|cause| cause as _)
    }
}
