//! How the service gets signed in, and why it is not. Nothing here reads a clock, the credential
//! store or the network.

use super::{Pending, Unreadable, refused};
use putio_sdk::Session;
use std::io;
use std::time::{Duration, Instant};

pub(super) const LEFT: &str = "The saved credential is still in secure storage.";
pub(super) const LOGOUT: &str = "Run \"putio-sync logout\" again.";
pub(super) const LOGIN: &str = "Run \"putio-sync login\".";
pub(super) const LONGEST: Duration = Duration::from_secs(60);

pub(super) struct Wait {
    failures: u32,
    until: Instant,
    reason: String,
    /// The reason names the only step that helps.
    complete: bool,
}

pub(super) enum State {
    /// A try with the saved sign-in is due, after this many failures in a row.
    Trying(u32),
    Waiting(Wait),
    /// An unused link code. The state before it returns when the code expires.
    Linking(Pending, Box<State>),
    Active(Session),
    /// put.io refused the credential, or it is not usable. Only the user can continue.
    Refused(String),
    /// The user signed out before this start, but the credential can still be in the store. One
    /// quiet removal is due.
    Removing,
    /// Signed out, with what is left to do for a complete sign-out.
    Out(Option<String>),
}

impl State {
    /// Forget an unused link code.
    pub(super) fn unlink(&mut self) {
        if let Self::Linking(_, before) = self {
            *self = std::mem::replace(before, Self::Out(None));
        }
    }

    pub(super) fn link(&mut self, pending: Pending) {
        self.unlink();
        let before = std::mem::replace(self, Self::Out(None));
        *self = Self::Linking(pending, Box::new(before));
    }

    /// Whether its next step needs no put.io.
    pub(super) fn runs_while_stopped(&self) -> bool {
        matches!(self, Self::Linking(..) | Self::Removing)
    }

    /// Forget a link code that nobody used in time.
    pub(super) fn expire(&mut self, now: Instant) {
        if matches!(self, Self::Linking(pending, _) if now >= pending.expires) {
            self.unlink();
        }
    }

    /// Whether the saved sign-in can still work without the user.
    pub(super) fn hopeful(&self) -> bool {
        matches!(self, Self::Trying(_) | Self::Waiting(_))
    }

    /// Whether a start is enough to sign in, as far as Sync knows.
    pub(super) fn needs_only_start(&self) -> bool {
        self.hopeful() && !matches!(self, Self::Waiting(wait) if wait.complete)
    }

    /// How long until the next automatic try or the end of a link code. `None` waits for the user.
    pub(super) fn wait(&self, now: Instant) -> Option<Duration> {
        match self {
            Self::Trying(_) | Self::Removing => Some(Duration::ZERO),
            Self::Waiting(wait) => Some(wait.until.saturating_duration_since(now)),
            Self::Linking(pending, _) => Some(pending.expires.saturating_duration_since(now)),
            Self::Active(_) | Self::Refused(_) | Self::Out(_) => None,
        }
    }

    /// Start the next automatic try if its time has come.
    pub(super) fn begin(&mut self, now: Instant) -> bool {
        self.expire(now);
        if self.wait(now) != Some(Duration::ZERO) {
            return false;
        }
        if let Self::Waiting(wait) = self {
            *self = Self::Trying(wait.failures);
        }
        true
    }

    /// A try with the saved sign-in failed. A try by the user keeps the time of the next one.
    pub(super) fn missed(&mut self, error: &io::Error, now: Instant) {
        let reason = error.to_string();
        let complete = error
            .get_ref()
            .is_some_and(|cause| cause.is::<Unreadable>());
        if refused(error) {
            *self = Self::Refused(reason);
        } else if error.kind() == io::ErrorKind::NotFound {
            if !matches!(self, Self::Refused(_)) {
                *self = Self::Out(None);
            }
        } else if let Self::Waiting(wait) = self {
            wait.reason = reason;
            wait.complete = complete;
        } else {
            let failures = match self {
                Self::Trying(failures) => *failures,
                _ => 0,
            };
            *self = Self::Waiting(Wait {
                failures: failures.saturating_add(1),
                until: now + Duration::from_secs(1 << failures.min(16)).min(LONGEST),
                reason,
                complete,
            });
        }
    }

    /// Why nobody is signed in. `piped` when the credential came from standard input.
    pub(super) fn why(&self, piped: bool) -> Option<String> {
        Some(match self {
            Self::Active(_) => return None,
            Self::Trying(_) => "Signing in.".into(),
            Self::Waiting(wait) if wait.complete => wait.reason.clone(),
            Self::Waiting(Wait { reason, .. }) => format!(
                "Sign-in not checked yet. {reason} Sync tries again by itself. To try now, run \"putio-sync login\" or \"putio-sync restore\"."
            ),
            Self::Linking(..) => "Not signed in. The link code waits for your approval.".into(),
            Self::Refused(reason) if piped => format!(
                "Token validation failed: {reason} Restart the daemon to supply a credential."
            ),
            Self::Refused(reason) => format!("Not signed in. {reason} {LOGIN}"),
            Self::Removing => format!("Not signed in. {LEFT} {LOGOUT}"),
            Self::Out(Some(rest)) => format!("Not signed in. {rest}"),
            Self::Out(None) if piped => {
                "Not signed in. Restart the daemon to supply a credential.".into()
            }
            Self::Out(None) => format!("Not signed in. {LOGIN}"),
        })
    }
}
