use super::{Activity, Window, view::Filter};
use rune::Tx;
use std::time::Instant;
use sync_client::{Action, Command, Mode, Plan, Snapshot, State};

#[derive(Default)]
pub(super) enum Recovery {
    #[default]
    Idle,
    // The single command channel still owes a reply for a previous selection.
    Abandoned,
    Loading {
        review: bool,
        previous: Option<Plan>,
        checking: bool,
        retries: u8,
    },
    Checking {
        review: bool,
        retries: u8,
    },
    Ready {
        plan: Plan,
        review: bool,
        checking: bool,
    },
    Restoring,
    Failed,
}

impl Recovery {
    pub fn invalidate(&mut self) {
        *self = if self.reading() {
            Self::Abandoned
        } else {
            Self::Idle
        };
    }

    pub fn reading(&self) -> bool {
        matches!(self, Self::Loading { .. } | Self::Abandoned)
    }

    pub fn waiting(&self) -> bool {
        matches!(self, Self::Loading { .. } | Self::Restoring)
    }

    pub fn title(&self) -> Option<&'static str> {
        match self {
            Self::Loading { .. } | Self::Abandoned => Some("Checking files"),
            Self::Ready { review: true, .. } => Some("Review files again"),
            Self::Ready { plan, .. } if !plan.items.is_empty() => Some("Restore files"),
            _ => None,
        }
    }
}

fn append_files(previous: Option<Plan>, mut page: Plan) -> Option<(Plan, bool)> {
    page.items.retain(|r| {
        r.remote.is_some() && matches!(r.action, Action::Deleted | Action::CancelledUpdate)
    });
    let empty = page.items.is_empty();
    let Some(mut old) = previous else {
        return Some((page, empty));
    };
    let after = old.next?;
    if old.token != page.token || page.next.is_some_and(|offset| offset <= after) {
        return None;
    }
    old.items.append(&mut page.items);
    old.next = page.next;
    Some((old, empty))
}

impl Window {
    pub(super) fn repeated_file_action(&self, tx: &Tx) -> bool {
        tx.press_clicks() > 1
            || self.last_file_action.is_some_and(|at| {
                tx.press_clicks() > 0 && at.elapsed().as_secs_f64() < tx.double_click_interval()
            })
    }

    fn recovery_request(&mut self, command: Command, state: Recovery) {
        self.pending = self
            .commands
            .as_ref()
            .is_some_and(|tx| tx.try_send(command).is_ok());
        self.recovery = if self.pending {
            state
        } else {
            Recovery::Failed
        };
    }

    pub(super) fn select_filter(&mut self, filter: Filter, tx: &mut Tx) {
        if self.pending && !self.recovery.reading() {
            return;
        }
        self.filter = filter;
        self.recovery.invalidate();
        let Activity::Folders { account, pairs, .. } = &self.activity else {
            return;
        };
        let pair = &pairs[self.index];
        if filter == Filter::Issues
            && pair.mode == Mode::Download
            && pair.unavailable.is_none()
            && pair.state != Some(State::Unavailable)
        {
            tx.set_title("put.io Sync · Checking files");
            if !self.pending {
                self.load_files(*account, pair.name.clone(), false, 5);
            }
        } else if pairs.len() == 1 {
            tx.set_title(format!("put.io Sync · {}", super::status(pair)));
        } else {
            tx.set_title("put.io Sync · Activity");
        }
    }

    pub(super) fn load_files(&mut self, account: u64, name: String, review: bool, retries: u8) {
        self.recovery_request(
            Command::Plan { account, name },
            Recovery::Loading {
                review,
                previous: None,
                checking: false,
                retries,
            },
        );
    }

    pub(super) fn recovery_reply(&mut self, next: &Activity, result: std::io::Result<Snapshot>) {
        let Activity::Folders {
            account,
            revision,
            pairs,
            ..
        } = next
        else {
            return;
        };
        let pair = &pairs[self.index];
        if pair.unavailable.is_some() || pair.state == Some(State::Unavailable) {
            self.recovery = Recovery::Idle;
            return;
        }
        if matches!(self.recovery, Recovery::Restoring) {
            // A lost reply can still mean acceptance. Refresh, never replay the click.
            self.load_files(*account, pair.name.clone(), result.is_err(), 5);
            return;
        }
        let Recovery::Loading {
            review,
            previous,
            checking,
            retries,
        } = std::mem::take(&mut self.recovery)
        else {
            return;
        };
        let plan = result
            .ok()
            .filter(|s| s.account == Some(*account) && s.revision == *revision)
            .and_then(|s| s.folders)
            .filter(|f| f.account == *account)
            .and_then(|f| f.plan)
            .filter(|p| p.name == pair.name);
        let Some(page) = plan else {
            self.recovery = Recovery::Failed;
            return;
        };
        let checking = checking
            || page
                .items
                .iter()
                .any(|item| item.action == Action::Checking);
        let Some((plan, empty)) = append_files(previous, page) else {
            self.recovery = Recovery::Failed;
            return;
        };
        if empty && let Some(after) = plan.next {
            self.recovery_request(
                Command::More {
                    token: plan.token.clone(),
                    after,
                },
                Recovery::Loading {
                    review,
                    previous: Some(plan),
                    checking,
                    retries,
                },
            );
        } else if checking && plan.items.is_empty() {
            self.recovery = Recovery::Checking { review, retries };
        } else {
            // Refreshing the plan would invalidate the buttons already on screen.
            self.recovery = Recovery::Ready {
                plan,
                review,
                checking,
            };
        }
    }

    pub(super) fn more_files(&mut self) {
        if self.pending {
            return;
        }
        if let Recovery::Ready {
            plan,
            review,
            checking,
        } = std::mem::take(&mut self.recovery)
            && let Some(after) = plan.next
        {
            self.recovery_request(
                Command::More {
                    token: plan.token.clone(),
                    after,
                },
                Recovery::Loading {
                    review,
                    previous: Some(plan),
                    checking,
                    retries: 5,
                },
            );
        }
    }

    pub(super) fn restore_file(&mut self, token: &str, remote: u64, tx: &mut Tx) {
        let Recovery::Ready { plan, .. } = &self.recovery else {
            return;
        };
        let Activity::Folders { account, pairs, .. } = &self.activity else {
            return;
        };
        let pair = &pairs[self.index];
        if self.pending
            || plan.name != pair.name
            || plan.token != token
            || !plan.items.iter().any(|r| r.remote == Some(remote))
            || pair.unavailable.is_some()
            || pair.state == Some(State::Unavailable)
            || self.repeated_file_action(tx)
        {
            return;
        }
        self.last_file_action = (tx.press_clicks() > 0).then(Instant::now);
        tx.blur();
        self.recovery_request(
            Command::RestoreFile {
                account: *account,
                name: pair.name.clone(),
                remote,
                token: token.into(),
            },
            Recovery::Restoring,
        );
    }
}

#[test]
fn paging_keeps_earlier_files_and_skips_folder_only_pages() {
    let page = |id, action, next| Plan {
        name: "Dives".into(),
        token: "reviewed".into(),
        total: 0,
        items: vec![sync_client::PlanItem {
            path: format!("Reef/{id}").into(),
            remote: Some(id),
            action,
        }],
        next,
    };
    let mut mixed = page(1, Action::Deleted, Some(1));
    mixed.items.extend(page(4, Action::Checking, None).items);
    let (first, empty) = append_files(None, mixed).unwrap();
    assert!(!empty);
    let folders = page(2, Action::DeletedInside, Some(2));
    let (prior, empty) = append_files(Some(first), folders.clone()).unwrap();
    assert!(empty);
    assert!(append_files(Some(prior.clone()), folders).is_none());
    let mut last = page(3, Action::CancelledUpdate, None);
    last.token = "replaced".into();
    assert!(append_files(Some(prior.clone()), last).is_none());
    let (all, empty) = append_files(Some(prior), page(3, Action::CancelledUpdate, None)).unwrap();
    assert!(!empty);
    assert_eq!(all.next, None);
    assert_eq!(
        all.items
            .iter()
            .filter_map(|r| r.remote)
            .collect::<Vec<_>>(),
        [1, 3]
    );
}
