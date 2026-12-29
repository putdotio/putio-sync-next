use rune::{App, AppSpec, Key, Tx};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, sync_channel};
use std::time::Duration;
use sync_client::{Command, Mode, Pair, Snapshot, State, call};

#[path = "view.rs"]
mod view;

const SIZE: (f32, f32) = (564.0, 386.0);

#[derive(PartialEq)]
enum Activity {
    Message(&'static str),
    Stopped(Option<String>),
    Folders {
        account: u64,
        revision: u64,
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
        return Activity::Message("Not signed in");
    };
    let Some(folders) = snapshot.folders.filter(|f| f.account == account) else {
        return Activity::Message("Waiting for folder information");
    };
    if folders.pairs.is_empty() {
        return Activity::Message("No folders paired");
    }
    Activity::Folders {
        account,
        revision: snapshot.revision,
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
        Err(_) => Activity::Message("Can’t reach the Sync service"),
    }
}

struct Window {
    filter: view::Filter,
    activity: Activity,
    index: usize,
    commands: Option<SyncSender<Command>>,
    updates: Option<Receiver<(Activity, Option<bool>)>>,
    pending: bool,
    failed: bool,
}

impl Default for Window {
    fn default() -> Self {
        Self {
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
            if updates.send((read(&profile), reply)).is_err() {
                return;
            }
            wake();
            reply = match commands.recv_timeout(Duration::from_secs(1)) {
                Ok(command) => Some(call(&profile, command).is_ok()),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => return,
            };
        }
    });
}

fn poll(window: &mut Window, _: f64, tx: &mut Tx) -> bool {
    let Some((next, reply)) = window.updates.as_ref().and_then(|r| r.try_recv().ok()) else {
        return false;
    };
    if reply.is_none() && next == window.activity {
        return false;
    }
    window.index = match (&window.activity, &next) {
        (
            Activity::Folders { account, pairs, .. },
            Activity::Folders {
                account: new,
                pairs: after,
                ..
            },
        ) if account == new => {
            let selected = &pairs[window.index];
            after
                .iter()
                .position(|p| p.name == selected.name && p.remote == selected.remote)
                .unwrap_or(0)
        }
        _ => 0,
    };
    if let Some(ok) = reply {
        window.pending = false;
        window.failed = !ok;
    }
    let title = match &next {
        Activity::Folders { pairs, .. } if pairs.len() == 1 => status(&pairs[0]),
        Activity::Stopped(_) => "Stopped",
        _ => "Activity",
    };
    tx.set_title(format!("put.io Sync · {title}"));
    window.activity = next;
    true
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
        on_key: Some(|_, event, tx| {
            if event.key == Key::Command('q') {
                tx.quit();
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

    #[test]
    fn a_stopped_service_can_still_have_an_unfinished_move() {
        let snapshot = Snapshot {
            stopped: true,
            warning: Some(sync_client::MOVE_PENDING.into()),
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
        };
        assert!(
            matches!(activity(snapshot), Activity::Stopped(Some(w)) if w == sync_client::MOVE_PENDING)
        );
    }

    #[test]
    fn a_disconnected_folder_can_pause_but_cannot_resume() {
        let mut pair = Pair {
            name: "Films".into(),
            local: "/media/Films".into(),
            remote: 2,
            remote_path: None,
            mode: Mode::Download,
            download_limit_kib: None,
            exclude: vec![],
            paused: false,
            unavailable: Some("Reconnect the drive".into()),
            waiting_for_open: false,
            too_large: false,
            state: Some(State::Unavailable),
            files: None,
            problems: 1,
            downloads: None,
        };
        assert!(can_toggle(&pair));
        pair.paused = true;
        pair.state = Some(State::Paused);
        assert!(!can_toggle(&pair));
        pair.unavailable = None;
        assert!(can_toggle(&pair));
    }
}
