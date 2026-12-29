use rune::{App, AppSpec, Key, Tx};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, sync_channel};
use std::time::{Duration, Instant};
use sync_client::{Command, Mode, Pair, Snapshot, State, call};

#[path = "onboarding.rs"]
mod onboarding;
#[path = "restore.rs"]
mod restore;
#[path = "signin.rs"]
mod signin;
#[path = "transfer.rs"]
mod transfer;
#[path = "view.rs"]
mod view;
use onboarding::Draft;
use view::network::Network;

const SIZE: (f32, f32) = (564.0, 386.0);
const OFFLINE: &str = "Can’t reach the Sync service";

#[derive(PartialEq)]
enum Activity {
    SignedOut,
    Empty {
        account: u64,
        revision: u64,
    },
    Message(&'static str),
    Offline,
    Stopped(Option<String>),
    Folders {
        account: u64,
        revision: u64,
        limit: u32,
        pairs: Vec<Pair>,
        files: Vec<sync_client::ActivityFile>,
        warning: Option<String>,
    },
}

fn activity(snapshot: Snapshot) -> Activity {
    if snapshot.stopped {
        return Activity::Stopped(snapshot.warning);
    }
    let Some(account) = snapshot.account else {
        return Activity::SignedOut;
    };
    let Some(folders) = snapshot.folders.filter(|f| f.account == account) else {
        return Activity::Message("Waiting for folder information");
    };
    if folders.pairs.is_empty() {
        return Activity::Empty {
            account,
            revision: snapshot.revision,
        };
    }
    Activity::Folders {
        account,
        revision: snapshot.revision,
        limit: snapshot.download_limit_kib,
        pairs: folders.pairs,
        files: folders.activity,
        warning: snapshot.warning,
    }
}

fn read(profile: &Path) -> Activity {
    match call(profile, Command::Snapshot) {
        Ok(snapshot) => activity(snapshot),
        Err(e) if e.kind() == std::io::ErrorKind::Unsupported => {
            Activity::Message("Sync versions don’t match")
        }
        Err(_) => Activity::Offline,
    }
}

struct Update {
    activity: Activity,
    sampled: Instant,
    reply: Option<std::io::Result<Snapshot>>,
}

struct Window {
    network: Network,
    recovery: restore::Recovery,
    last_file_action: Option<Instant>,
    sampled: Option<Instant>,
    rates: transfer::Rates,
    reveal: Option<transfer::Reveal>,
    sign_in: signin::SignIn,
    draft: Draft,
    filter: view::Filter,
    activity: Activity,
    index: usize,
    commands: Option<SyncSender<Command>>,
    updates: Option<Receiver<Update>>,
    pending: bool,
    failed: bool,
}

impl Default for Window {
    fn default() -> Self {
        Self {
            network: Network::default(),
            recovery: restore::Recovery::default(),
            last_file_action: None,
            sampled: None,
            rates: transfer::Rates::default(),
            reveal: None,
            sign_in: signin::SignIn::Welcome,
            draft: Draft::default(),
            filter: view::Filter::All,
            activity: Activity::Message("Connecting to Sync…"),
            index: 0,
            commands: None,
            updates: None,
            pending: false,
            failed: false,
        }
    }
}

fn setup(window: &mut Window, wake: rune::Waker) {
    let Some(profile) = std::env::var_os("SYNC_ACTIVITY_PROFILE")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
    else {
        window.activity = Activity::Message("Set SYNC_ACTIVITY_PROFILE to a private test folder");
        return;
    };
    // Headless replay advances virtual time. Capture one real reply before frame one.
    if rune::is_headless() {
        window.activity = read(&profile);
        return;
    }
    let (send, commands) = sync_channel(1);
    let (updates, receive) = sync_channel(1);
    window.commands = Some(send);
    window.updates = Some(receive);
    std::thread::spawn(move || {
        let mut reply = None;
        loop {
            if updates
                .send(Update {
                    activity: read(&profile),
                    sampled: Instant::now(),
                    reply,
                })
                .is_err()
            {
                return;
            }
            wake();
            reply = match commands.recv_timeout(Duration::from_secs(1)) {
                Ok(command) => Some(call(&profile, command)),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => return,
            };
        }
    });
}

fn poll(window: &mut Window, _: f64, tx: &mut Tx) -> bool {
    const RATE: rune::WakeKey = rune::WakeKey::new(1);
    const REVEAL: rune::WakeKey = rune::WakeKey::new(2);
    let now = Instant::now();
    let mut changed = window.poll_reveal(now, |delay| tx.wake_after_key(REVEAL, delay));
    if let Some(sampled) = window.sampled {
        changed |= window
            .rates
            .expire(sampled, now, |delay| tx.wake_after_key(RATE, delay));
    }
    let Some(Update {
        activity: next,
        sampled,
        reply,
    }) = window.updates.as_ref().and_then(|r| r.try_recv().ok())
    else {
        return changed;
    };
    // A sign-out snapshot can precede the last folder read's reply.
    if next == Activity::SignedOut
        && window.activity == next
        && !window.recovery.reading()
        && !window.network.saving
    {
        return window.link_update(reply, tx);
    }
    let interval = window
        .sampled
        .replace(sampled)
        .map(|last| sampled.duration_since(last));
    let mut rates = transfer::Rates::between(&window.activity, &next, interval);
    rates.expire(sampled, now, |delay| tx.wake_after_key(RATE, delay));
    let changed = changed || window.rates != rates;
    window.rates = rates;
    // A failed read says nothing about the selected folder or the draft's revision.
    if window.network.open() && next == Activity::Offline {
        window.network.offline = true;
        window.sampled = None;
        if let Some(result) = reply {
            window.pending = false;
            window.network.confirm(&next, result, tx);
        }
        window.update_title(tx);
        return true;
    }
    let reconnected = std::mem::take(&mut window.network.offline);
    if reply.is_none()
        && !reconnected
        && next == window.activity
        && !matches!(
            window.recovery,
            restore::Recovery::Checking { retries: 1.., .. }
        )
    {
        return changed;
    }
    window.network.observe(&next);
    window.index = match (&window.activity, &next) {
        (
            Activity::Folders {
                account,
                pairs,
                revision,
                ..
            },
            Activity::Folders {
                account: new,
                pairs: after,
                revision: updated,
                ..
            },
        ) if account == new => {
            let selected = &pairs[window.index];
            let index = after.iter().position(|p| {
                p.name == selected.name && p.remote == selected.remote && p.local == selected.local
            });
            if index.is_none() || revision != updated {
                window.recovery.invalidate();
                if index.is_none() {
                    window.network.lost_selection();
                    window.filter = view::Filter::All;
                }
                window.reveal = None;
            }
            index.unwrap_or(0)
        }
        _ => {
            window.recovery.invalidate();
            window.filter = view::Filter::All;
            window.reveal = None;
            0
        }
    };
    if let Activity::Empty { account, .. } = window.activity {
        if matches!(next, Activity::Empty { account: new, .. } if account == new) {
            if next != window.activity {
                window.draft.settings_changed();
            }
        } else {
            window.draft = Draft::default();
        }
    }
    if window.activity == Activity::SignedOut {
        window.sign_in = signin::SignIn::Welcome;
    }
    if reconnected {
        window.network.reconnected(&next, tx);
    }
    let periodic = reply.is_none();
    if let Some(result) = reply {
        window.pending = false;
        if window.network.saving {
            window.network.confirm(&next, result, tx);
        } else if matches!(window.recovery, restore::Recovery::Abandoned) {
            window.recovery = restore::Recovery::Idle;
        } else if let Activity::Empty { account, revision } = next {
            if matches!(window.activity, Activity::Empty { account: old, .. } if account == old) {
                window.draft.receive(account, revision, result);
            }
        } else if window.recovery.waiting() {
            window.recovery_reply(&next, result);
        } else {
            window.failed = result.is_err();
        }
    }
    if window.filter == view::Filter::Issues
        && !window.pending
        && let Activity::Folders { pairs, account, .. } = &next
    {
        let selected = &pairs[window.index];
        if selected.unavailable.is_some() || selected.state == Some(State::Unavailable) {
            window.recovery = restore::Recovery::Idle;
        } else if !window.network.open()
            && periodic
            && let restore::Recovery::Checking {
                review,
                retries: retries @ 1..,
            } = window.recovery
        {
            window.load_files(*account, selected.name.clone(), review, retries - 1);
        } else if !window.network.open()
            && matches!(window.recovery, restore::Recovery::Idle)
            && selected.mode == Mode::Download
        {
            window.load_files(*account, selected.name.clone(), false, 5);
        }
    }
    window.activity = next;
    window.update_title(tx);
    true
}

impl Window {
    fn update_title(&self, tx: &mut Tx) {
        let title = self
            .network
            .title()
            .unwrap_or_else(|| match &self.activity {
                Activity::SignedOut => "Sign in",
                Activity::Folders { pairs, .. } => self
                    .recovery
                    .title()
                    .filter(|_| self.filter == view::Filter::Issues)
                    .unwrap_or_else(|| {
                        if pairs.len() == 1 {
                            status(&pairs[0])
                        } else {
                            "Activity"
                        }
                    }),
                Activity::Stopped(_) => "Stopped",
                Activity::Empty { .. } => self.draft.title(),
                Activity::Message(_) | Activity::Offline => "Activity",
            });
        tx.set_title(format!("put.io Sync · {title}"));
    }
}

fn can_toggle(pair: &Pair) -> bool {
    pair.mode == Mode::Download
        && pair.state != Some(State::Stopped)
        && (!pair.paused || (pair.unavailable.is_none() && pair.state != Some(State::Unavailable)))
}

fn status(pair: &Pair) -> &'static str {
    if pair.unavailable.is_some() {
        return "Folder unavailable";
    }
    if pair.paused {
        return "Paused";
    }
    match pair.state {
        Some(State::Looking) => "Looking for files",
        Some(State::Checking) => "Checking files",
        Some(State::Downloading) => "Downloading",
        Some(State::Waiting) => "Waiting",
        Some(State::UpToDate) if pair.problems == 0 => "Up to date",
        Some(State::UpToDate | State::UpToDateWithProblems) => "Needs attention",
        Some(State::Paused) => "Paused",
        Some(State::Unavailable) => "Folder unavailable",
        Some(State::Stopped) => "Stopped",
        None => "Status unavailable",
    }
}

fn bytes(n: u64) -> String {
    for (scale, unit) in [(1_000_000_000, "GB"), (1_000_000, "MB"), (1_000, "KB")] {
        if n >= scale {
            let amount = n as f64 / scale as f64;
            return if amount.fract() == 0.0 || amount >= 100.0 {
                format!("{amount:.0} {unit}")
            } else {
                format!("{amount:.1} {unit}")
            };
        }
    }
    format!("{n} B")
}

pub fn run() {
    App::new(AppSpec {
        min_size: Some(SIZE),
        setup: Some(setup),
        poll: Some(poll),
        on_key: Some(|window, event, tx| {
            if event.key == Key::Command('q') {
                tx.quit();
                return true;
            }
            if event.key == Key::Command(',') {
                window.open_network(tx);
                return true;
            }
            if window.network.open() {
                if event.key == Key::Escape {
                    window.cancel_network(tx);
                    return true;
                }
                if event.key == Key::Enter && event.mods.cmd {
                    window.save_network(tx);
                    return true;
                }
                return false;
            }
            if matches!(window.activity, Activity::Empty { .. }) {
                return window.setup_key(event, tx);
            }
            if window.activity == Activity::SignedOut && event.key == Key::Escape {
                window.cancel_link(tx);
                return true;
            }
            false
        }),
        #[cfg(target_os = "macos")]
        families: ("SF Pro, system-ui", "monospace"),
        ..AppSpec::new(
            "put.io Sync · Activity",
            SIZE,
            Window::default,
            view::activity,
        )
    })
    .run();
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(super) fn snapshot() -> Snapshot {
        Snapshot {
            stopped: false,
            warning: None,
            cursor: 1,
            operation: None,
            account: None,
            user: None,
            link: None,
            revision: 1,
            download_limit_kib: 0,
            notice: None,
            problems: 0,
            folders: None,
            answer: None,
        }
    }

    #[test]
    fn a_stopped_service_can_still_have_an_unfinished_move() {
        let snapshot = Snapshot {
            stopped: true,
            warning: Some(sync_client::MOVE_PENDING.into()),
            ..snapshot()
        };
        assert!(
            matches!(activity(snapshot), Activity::Stopped(Some(w)) if w == sync_client::MOVE_PENDING)
        );
    }

    pub(super) fn films() -> Pair {
        Pair {
            name: "Films".into(),
            local: "/media/Films".into(),
            remote: 2,
            remote_path: None,
            mode: Mode::Download,
            download_limit_kib: None,
            exclude: vec![],
            paused: false,
            unavailable: None,
            waiting_for_open: false,
            too_large: false,
            state: Some(State::UpToDate),
            files: None,
            problems: 0,
            downloads: None,
        }
    }

    #[test]
    fn a_confirmed_retry_clears_a_restore_warning_from_another_tab() {
        let next = Activity::Folders {
            account: 1,
            revision: 1,
            limit: 512,
            pairs: vec![films()],
            files: vec![],
            warning: None,
        };
        let (send, commands) = sync_channel(1);
        let mut window = Window {
            commands: Some(send),
            recovery: restore::Recovery::Restoring,
            filter: view::Filter::All,
            ..Window::default()
        };
        window.recovery_reply(&next, Err(std::io::Error::other("expired")));
        assert!(window.failed);
        assert!(commands.try_recv().is_err());

        window.filter = view::Filter::Issues;
        window.recovery = restore::Recovery::Restoring;
        window.recovery_reply(&next, Ok(snapshot()));
        assert!(!window.failed);
        assert!(
            matches!(commands.try_recv(), Ok(Command::Plan { account: 1, name }) if name == "Films")
        );

        let mut disconnected = next;
        let Activity::Folders { pairs, .. } = &mut disconnected else {
            unreachable!();
        };
        pairs[0].unavailable = Some("Reconnect the drive".into());
        window.pending = false;
        window.failed = true;
        window.recovery = restore::Recovery::Restoring;
        window.recovery_reply(&disconnected, Ok(snapshot()));
        assert!(!window.failed);
        assert!(commands.try_recv().is_err());
    }

    #[test]
    fn a_disconnected_folder_can_pause_but_cannot_resume() {
        let mut pair = Pair {
            unavailable: Some("Reconnect the drive".into()),
            state: Some(State::Unavailable),
            problems: 1,
            ..films()
        };
        assert!(can_toggle(&pair));
        pair.paused = true;
        pair.state = Some(State::Paused);
        assert!(!can_toggle(&pair));
        pair.unavailable = None;
        assert!(can_toggle(&pair));
    }
}
