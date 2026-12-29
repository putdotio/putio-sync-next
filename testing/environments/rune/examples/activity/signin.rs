use super::{Activity, Window};
use rune::Tx;
use std::time::{Duration, Instant};
use sync_client::{Command, DeviceLink, Snapshot};

const POLL: Duration = Duration::from_secs(2);
const LIFETIME: Duration = Duration::from_secs(120);

pub(super) enum SignIn {
    Welcome,
    Requesting,
    FinishingCheck,
    Linking {
        link: DeviceLink,
        next: Instant,
        expires: Instant,
    },
    Expired,
    RetryLater,
    Failed,
}

impl SignIn {
    fn cancel(&mut self, pending: bool) {
        // A submitted Check may already have saved the account. Drop the ticket
        // but wait for the worker's authoritative snapshot before showing Welcome.
        *self = if pending && matches!(self, Self::Linking { .. } | Self::FinishingCheck) {
            Self::FinishingCheck
        } else {
            Self::Welcome
        };
    }

    fn receive(&mut self, reply: std::io::Result<Snapshot>, now: Instant) {
        if matches!(self, Self::FinishingCheck) {
            *self = Self::Welcome;
            return;
        }
        // Cancel drops the ticket. A late reply must not reopen the link screen.
        if !matches!(self, Self::Requesting | Self::Linking { .. }) {
            return;
        }
        match reply {
            Ok(snapshot) if matches!(self, Self::Requesting) => {
                *self = match snapshot.link {
                    Some(link)
                        if !link.ticket.is_empty()
                            && link.code.len() == 6
                            && link.code.bytes().all(|b| b.is_ascii_uppercase()) =>
                    {
                        Self::Linking {
                            link,
                            next: now + POLL,
                            expires: now + LIFETIME,
                        }
                    }
                    _ => Self::Failed,
                };
            }
            Ok(_) => (),
            Err(error)
                if error
                    .to_string()
                    .starts_with("Wait before starting another sign-in.") =>
            {
                *self = Self::RetryLater;
            }
            Err(error)
                if error
                    .to_string()
                    .starts_with("Link expired or already used.") =>
            {
                *self = Self::Expired;
            }
            Err(_) => *self = Self::Failed,
        }
    }

    fn due(&mut self, now: Instant) -> Option<Command> {
        let Self::Linking {
            link,
            next,
            expires,
        } = self
        else {
            return None;
        };
        if now >= *expires {
            *self = Self::Expired;
            return None;
        }
        if now < *next {
            return None;
        }
        *next = now + POLL;
        Some(Command::Check {
            ticket: link.ticket.clone(),
        })
    }
}

impl Window {
    pub(super) fn start_link(&mut self) {
        if self.activity != Activity::SignedOut
            || self.pending
            || !matches!(
                self.sign_in,
                SignIn::Welcome | SignIn::Expired | SignIn::Failed | SignIn::RetryLater
            )
        {
            return;
        }
        self.pending = self
            .commands
            .as_ref()
            .is_some_and(|tx| tx.try_send(Command::Login).is_ok());
        self.sign_in = if self.pending {
            SignIn::Requesting
        } else {
            SignIn::Failed
        };
    }

    pub(super) fn cancel_link(&mut self, tx: &mut Tx) {
        self.sign_in.cancel(self.pending);
        tx.set_title(if matches!(self.sign_in, SignIn::FinishingCheck) {
            "put.io Sync · Checking approval"
        } else {
            "put.io Sync · Sign in"
        });
    }

    pub(super) fn link_update(
        &mut self,
        reply: Option<std::io::Result<Snapshot>>,
        tx: &mut Tx,
    ) -> bool {
        let now = Instant::now();
        let changed = reply.is_some();
        if let Some(result) = reply {
            self.pending = false;
            self.sign_in.receive(result, now);
        }
        if !self.pending && matches!(self.sign_in, SignIn::Linking { .. }) {
            if let Some(check) = self.sign_in.due(now) {
                self.pending = self
                    .commands
                    .as_ref()
                    .is_some_and(|tx| tx.try_send(check).is_ok());
                if !self.pending {
                    self.sign_in = SignIn::Failed;
                }
            }
            if !changed && matches!(self.sign_in, SignIn::Linking { .. }) {
                return false;
            }
        } else if !changed {
            return false;
        }
        tx.set_title(match self.sign_in {
            SignIn::Linking { .. } => "put.io Sync · Link device",
            SignIn::Expired => "put.io Sync · Link expired",
            SignIn::Failed => "put.io Sync · Sign-in failed",
            _ => "put.io Sync · Sign in",
        });
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancelling_an_outstanding_check_waits_for_the_signed_out_snapshot() {
        let now = Instant::now();
        let mut page = SignIn::Linking {
            link: DeviceLink {
                ticket: "test".into(),
                code: "ABCDEF".into(),
            },
            next: now,
            expires: now + LIFETIME,
        };
        assert!(page.due(now).is_some());
        page.cancel(true);
        page.cancel(true);
        assert!(matches!(page, SignIn::FinishingCheck));
        assert!(page.due(now + POLL).is_none());
        page.receive(
            Err(std::io::Error::other("Link expired or already used.")),
            now,
        );
        assert!(matches!(page, SignIn::Welcome));
        assert!(page.due(now + POLL).is_none());
    }

    #[test]
    fn rapid_retry_explains_the_daemon_cooldown() {
        let mut page = SignIn::Requesting;
        page.receive(
            Err(std::io::Error::other(
                "Wait before starting another sign-in.",
            )),
            Instant::now(),
        );
        assert!(matches!(page, SignIn::RetryLater));
    }

    #[test]
    fn checks_are_spaced_and_stop_at_the_deadline() {
        let now = Instant::now();
        let mut page = SignIn::Linking {
            link: DeviceLink {
                ticket: "test".into(),
                code: "ABCDEF".into(),
            },
            next: now + POLL,
            expires: now + LIFETIME,
        };
        assert!(page.due(now + Duration::from_millis(1999)).is_none());
        assert!(
            matches!(page.due(now + Duration::from_secs(2)), Some(Command::Check { ticket }) if ticket == "test")
        );
        assert!(page.due(now + Duration::from_secs(3)).is_none());
        assert!(page.due(now + Duration::from_secs(120)).is_none());
        assert!(matches!(page, SignIn::Expired));
    }
}
