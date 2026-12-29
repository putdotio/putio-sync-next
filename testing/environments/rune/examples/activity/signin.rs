use super::{Activity, Window};
use rune::Tx;
use std::time::{Duration, Instant};
use sync_client::{Command, DeviceLink, Snapshot};

const POLL: Duration = Duration::from_secs(2);
const LIFETIME: Duration = Duration::from_secs(120);

pub(super) enum SignIn {
    Welcome,
    Requesting,
    CancellingRequest,
    FinishingCheck,
    Linking {
        link: DeviceLink,
        browser_failed: bool,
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
        *self = match self {
            Self::Requesting | Self::CancellingRequest if pending => Self::CancellingRequest,
            Self::Linking { .. } | Self::FinishingCheck if pending => Self::FinishingCheck,
            _ => Self::Welcome,
        };
    }

    pub(super) fn open_link<T, E>(&mut self, open: impl FnOnce(&'static str) -> Result<T, E>) {
        if let Self::Linking { browser_failed, .. } = self {
            *browser_failed = open("https://put.io/link").is_err();
        }
    }

    fn receive(&mut self, reply: std::io::Result<Snapshot>, now: Instant) {
        if matches!(self, Self::CancellingRequest | Self::FinishingCheck) {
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
                            browser_failed: false,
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
            ..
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

    fn ticket() -> Snapshot {
        Snapshot {
            stopped: false,
            warning: None,
            cursor: 1,
            operation: None,
            account: None,
            user: None,
            link: Some(DeviceLink {
                ticket: "test".into(),
                code: "ABCDEF".into(),
            }),
            revision: 1,
            download_limit_kib: 0,
            notice: None,
            problems: 0,
            folders: None,
            answer: None,
        }
    }

    #[test]
    fn cancelling_a_request_blocks_retries_and_discards_the_late_ticket() {
        let (send, commands) = std::sync::mpsc::sync_channel(1);
        let mut window = Window {
            activity: Activity::SignedOut,
            commands: Some(send),
            ..Window::default()
        };
        window.start_link();
        assert!(matches!(commands.try_recv(), Ok(Command::Login)));
        window.sign_in.cancel(window.pending);
        window.sign_in.cancel(window.pending);
        window.start_link();
        assert!(commands.try_recv().is_err());
        assert!(matches!(window.sign_in, SignIn::CancellingRequest));
        let now = Instant::now();
        window.pending = false;
        window.sign_in.receive(Ok(ticket()), now);
        assert!(matches!(window.sign_in, SignIn::Welcome));
        assert!(window.sign_in.due(now + POLL).is_none());
        window.start_link();
        assert!(matches!(commands.try_recv(), Ok(Command::Login)));
    }

    #[test]
    fn browser_failure_preserves_polling_and_retry_clears_the_warning() {
        let now = Instant::now();
        let mut page = SignIn::Requesting;
        page.receive(Ok(ticket()), now);
        page.open_link(|url| {
            assert_eq!(url, "https://put.io/link");
            Err::<(), _>(())
        });
        assert!(matches!(
            &page,
            SignIn::Linking { link, browser_failed: true, .. } if link.code == "ABCDEF"
        ));
        assert!(page.due(now + POLL).is_some());
        page.open_link(|_| Ok::<_, ()>(()));
        assert!(matches!(
            page,
            SignIn::Linking {
                browser_failed: false,
                ..
            }
        ));
    }

    #[test]
    fn cancelling_an_outstanding_check_waits_for_the_signed_out_snapshot() {
        let now = Instant::now();
        let mut page = SignIn::Linking {
            link: DeviceLink {
                ticket: "test".into(),
                code: "ABCDEF".into(),
            },
            next: now,
            browser_failed: false,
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
            browser_failed: false,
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
