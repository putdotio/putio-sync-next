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
        more_failed: bool,
    },
    Restoring,
    Failed,
}

impl Recovery {
    fn failed_page(previous: Option<Plan>, review: bool, checking: bool) -> Self {
        match previous {
            Some(plan) if !plan.items.is_empty() => Self::Ready {
                plan,
                review,
                checking,
                more_failed: true,
            },
            _ => Self::Failed,
        }
    }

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

fn append_files(previous: Option<Plan>, mut page: Plan) -> Result<(Plan, bool), Plan> {
    page.items.retain(|r| {
        r.remote.is_some() && matches!(r.action, Action::Deleted | Action::CancelledUpdate)
    });
    let empty = page.items.is_empty();
    let Some(mut old) = previous else {
        return Ok((page, empty));
    };
    let Some(after) = old.next else {
        return Err(old);
    };
    if old.token != page.token || page.next.is_some_and(|offset| offset <= after) {
        return Err(old);
    }
    old.items.append(&mut page.items);
    old.next = page.next;
    Ok((old, empty))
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
        } else if let Recovery::Loading {
            previous,
            review,
            checking,
            ..
        } = state
        {
            Recovery::failed_page(previous, review, checking)
        } else {
            Recovery::Failed
        };
    }

    pub(super) fn select_filter(&mut self, filter: Filter, tx: &mut Tx) {
        let title = self.change_filter(filter);
        tx.set_title(format!("put.io Sync · {title}"));
    }

    fn change_filter(&mut self, filter: Filter) -> &'static str {
        self.filter = filter;
        if !matches!(self.recovery, Recovery::Restoring) {
            self.recovery.invalidate();
        }
        let Activity::Folders { account, pairs, .. } = &self.activity else {
            return "Activity";
        };
        let pair = &pairs[self.index];
        if filter == Filter::Issues
            && pair.mode == Mode::Download
            && pair.unavailable.is_none()
            && pair.state != Some(State::Unavailable)
        {
            if !self.pending {
                self.load_files(*account, pair.name.clone(), false, 5);
            }
            "Checking files"
        } else if pairs.len() == 1 {
            super::status(pair)
        } else {
            "Activity"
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
        let unavailable = pair.unavailable.is_some() || pair.state == Some(State::Unavailable);
        let restoring = matches!(self.recovery, Recovery::Restoring);
        if restoring {
            self.failed = result.is_err() && !unavailable && self.filter != Filter::Issues;
        }
        if unavailable {
            self.recovery = Recovery::Idle;
            return;
        }
        if restoring {
            // A lost reply can still mean acceptance. Refresh, never replay the click.
            if self.filter == Filter::Issues {
                self.load_files(*account, pair.name.clone(), result.is_err(), 5);
            } else {
                self.recovery = Recovery::Idle;
            }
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
            self.recovery = Recovery::failed_page(previous, review, checking);
            return;
        };
        let checking = checking
            || page
                .items
                .iter()
                .any(|item| item.action == Action::Checking);
        let (plan, empty) = match append_files(previous, page) {
            Ok(result) => result,
            Err(previous) => {
                self.recovery = Recovery::failed_page(Some(previous), review, checking);
                return;
            }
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
                more_failed: false,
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
            ..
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
fn filters_change_without_consuming_an_outstanding_command() {
    let mut window = Window {
        pending: true,
        ..Window::default()
    };
    for filter in [Filter::Issues, Filter::Progress, Filter::All] {
        window.change_filter(filter);
        assert!(window.filter == filter);
        assert!(window.pending);
        assert!(matches!(window.recovery, Recovery::Idle));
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
    let mut window = Window {
        recovery: Recovery::Ready {
            plan: first.clone(),
            review: false,
            checking: true,
            more_failed: false,
        },
        ..Window::default()
    };
    // No command channel: even a failed submission must keep the current rows.
    window.more_files();
    assert!(
        matches!(&window.recovery, Recovery::Ready { plan, more_failed: true, .. } if plan == &first)
    );
    let folders = page(2, Action::DeletedInside, Some(2));
    let (prior, empty) = append_files(Some(first), folders.clone()).unwrap();
    assert!(empty);
    assert!(append_files(Some(prior.clone()), folders).is_err());
    let mut last = page(3, Action::CancelledUpdate, None);
    last.token = "replaced".into();
    let retained = append_files(Some(prior.clone()), last).unwrap_err();
    assert_eq!(retained.items[0].remote, Some(1));
    assert_eq!(retained.next, Some(2));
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
