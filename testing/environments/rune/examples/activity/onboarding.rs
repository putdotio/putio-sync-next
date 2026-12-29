use super::{Activity, Window};
use rune::{Key, KeyEvent, Tx};
use std::path::PathBuf;
use sync_client::{Addition, Answer, Command, Snapshot};

#[derive(Default)]
pub(super) enum Page {
    #[default]
    Choose,
    Browse {
        parent: u64,
        choices: Vec<(u64, PathBuf)>,
        next: Option<(u64, u64)>,
    },
    Confirm(Box<Addition>, Option<std::time::Instant>),
}

enum Request {
    Browse(u64),
    Preview { id: u64, pointer: bool },
    Apply,
}

pub(super) struct Draft {
    pub page: Page,
    pub remote: Option<(u64, PathBuf)>,
    pub local: Option<PathBuf>,
    pub error: Option<String>,
    request: Option<Request>,
}

impl Default for Draft {
    fn default() -> Self {
        Self {
            page: Page::Choose,
            remote: None,
            local: std::env::var_os("SYNC_ACTIVITY_DESTINATION")
                .map(PathBuf::from)
                .filter(|p| p.is_absolute()),
            error: None,
            request: None,
        }
    }
}

impl Draft {
    pub fn settings_changed(&mut self) {
        if matches!(self.page, Page::Confirm(..)) {
            self.page = Page::Choose;
            self.error = Some("Sync settings changed. Review the folders again.".into());
        }
    }

    pub fn title(&self) -> &'static str {
        match self.page {
            Page::Choose => "Choose folders",
            Page::Browse { .. } => "Choose on put.io",
            Page::Confirm(..) => "Confirm folders",
        }
    }

    pub fn receive(&mut self, account: u64, revision: u64, reply: std::io::Result<Snapshot>) {
        let Some(request) = self.request.take() else {
            return;
        };
        self.page = Page::Choose;
        let response = match reply {
            Err(error) => {
                self.error = Some(if matches!(request, Request::Apply) {
                    format!("Couldn’t confirm setup. Review the folders again. {error}")
                } else {
                    error.to_string()
                });
                return;
            }
            Ok(value) => value,
        };
        let Some(folders) = response.folders.filter(|f| {
            f.account == account
                && response.account == Some(account)
                && !response.stopped
                && response.revision == revision
                && f.pairs.is_empty()
        }) else {
            self.error = Some("Sync changed. Review the folders again.".into());
            return;
        };
        match (request, response.answer) {
            (_, Some(Answer::Refused(reason))) => self.error = Some(reason.to_string()),
            (Request::Browse(parent), None) => {
                self.page = Page::Browse {
                    parent,
                    choices: folders.choices,
                    next: folders.next,
                };
            }
            (Request::Preview { id, pointer }, Some(Answer::Add(add)))
                if add.remote == id && !add.token.is_empty() =>
            {
                self.page = Page::Confirm(Box::new(add), pointer.then(std::time::Instant::now));
            }
            _ => {
                self.error = Some("Sync couldn’t confirm these folders. Review them again.".into())
            }
        }
    }
}

// A new control under the pointer can start its own click count.
fn repeats_continue(clicks: u32, since_pointer_preview: Option<f64>, interval: f64) -> bool {
    clicks > 1 || (clicks == 1 && since_pointer_preview.is_some_and(|age| age < interval))
}

#[test]
fn only_a_pointer_preview_can_swallow_the_first_click() {
    assert!(!repeats_continue(1, None, 0.5));
    assert!(repeats_continue(1, Some(0.0), 0.5));
    assert!(!repeats_continue(1, Some(0.5), 0.5));
    assert!(repeats_continue(2, Some(0.6), 0.5));
    assert!(!repeats_continue(0, Some(0.0), 0.5));
}

impl Window {
    fn submit(&mut self, command: Command, request: Request) {
        if self.pending {
            return;
        }
        self.pending = self
            .commands
            .as_ref()
            .is_some_and(|tx| tx.try_send(command).is_ok());
        if self.pending {
            self.draft.request = Some(request);
            self.draft.error = None;
        } else {
            self.draft.error = Some("Can’t reach the Sync service.".into());
        }
    }

    pub(super) fn browse(&mut self, parent: u64, after: Option<u64>) {
        if let Activity::Empty { account, .. } = self.activity {
            self.submit(
                Command::Browse {
                    account,
                    parent,
                    after,
                },
                Request::Browse(parent),
            );
        }
    }

    pub(super) fn choose(&mut self, tx: &mut Tx) {
        if !self.pending {
            self.draft.page = Page::Choose;
            self.draft.error = None;
            tx.set_title("put.io Sync · Choose folders");
        }
    }

    pub(super) fn preview(&mut self, pointer: bool) {
        if self.pending || !matches!(self.draft.page, Page::Choose) {
            return;
        }
        let Activity::Empty { account, .. } = self.activity else {
            return;
        };
        let (Some((id, _)), Some(local)) = (&self.draft.remote, &self.draft.local) else {
            self.draft.error = Some("Choose both folders to continue.".into());
            return;
        };
        self.submit(
            Command::Add {
                account,
                remote: *id,
                local: local.clone(),
            },
            Request::Preview { id: *id, pointer },
        );
    }

    pub(super) fn apply(&mut self, tx: &Tx) {
        if self.pending || !matches!(self.activity, Activity::Empty { .. }) {
            return;
        }
        let Page::Confirm(add, shown) = &self.draft.page else {
            return;
        };
        if repeats_continue(
            tx.press_clicks(),
            shown.map(|at| at.elapsed().as_secs_f64()),
            tx.double_click_interval(),
        ) {
            return;
        }
        if add.fits {
            self.submit(
                Command::Apply {
                    token: add.token.clone(),
                },
                Request::Apply,
            );
        }
    }

    pub(super) fn setup_key(&mut self, event: &KeyEvent, tx: &mut Tx) -> bool {
        if event.key == Key::Escape {
            self.choose(tx);
            return true;
        }
        if event.key == Key::Enter && event.mods.cmd {
            // A held Continue shortcut must never accept a preview that just arrived.
            self.preview(false);
            return true;
        }
        false
    }
}
