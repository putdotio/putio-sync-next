#![cfg(any(target_os = "macos", target_os = "linux"))]

use std::fs;
use std::io;
use std::path::PathBuf;
use std::thread;
use std::time::{Duration, Instant};
use sync_client::{Command, LOG};
use sync_lab::installed::{Installed, wait};
use sync_lab::{ACCOUNT, Daemon, Fault, Frame, Lab, Library};

const DAEMON: &str = env!("CARGO_BIN_EXE_lab-daemon");
const CLI: &str = env!("CARGO_BIN_EXE_lab-cli");
/// No check on schedule happens in a test.
const HOUR: Duration = Duration::from_secs(3600);
/// Long enough for every short wait of the lab to end several times.
const QUIET: Duration = Duration::from_secs(2);

/// Two folder pairs that are in sync, with a connection for messages.
struct Case {
    daemon: Daemon,
    lab: Lab,
    locals: [PathBuf; 2],
    remotes: [u64; 2],
}

fn message(kind: &str, value: &str) -> Frame {
    Frame::Text(format!(r#"{{"type":"{kind}","value":{value}}}"#))
}

impl Case {
    fn new() -> io::Result<Self> {
        let mut library = Library::new(31);
        let remotes = ["Films", "Shows"].map(|name| {
            let folder = library.folder(0, name);
            library.file(folder, "first.mkv", 1000);
            folder
        });
        let mut lab = Lab::new(DAEMON, library)?;
        (lab.downloads, lab.events) = (Some((2, HOUR)), true);
        let locals = [lab.local("films")?, lab.local("shows")?];
        let daemon = lab.headless(&lab.cloud.token())?;
        let case = Self {
            lab,
            daemon,
            locals,
            remotes,
        };
        case.keep(2)?;
        for pair in 0..2 {
            case.arrives(pair, "first.mkv")?;
        }
        case.settled()?;
        Ok(case)
    }

    /// Apply settings with only the first folder pairs.
    fn keep(&self, count: usize) -> io::Result<()> {
        let mut config = String::from("download_limit_kib = 1048576\n");
        for (local, remote) in self.locals.iter().zip(self.remotes).take(count) {
            config += &format!(
                "[folders.{ACCOUNT}.pairs.pair-{remote}]\nlocal = {local:?}\nremote = {remote}\nmode = 'download'\n"
            );
        }
        let revision = self.daemon.call(Command::Snapshot)?.revision;
        let preview = self.daemon.call(Command::Preview {
            account: ACCOUNT,
            revision,
            config,
        })?;
        let preview = preview.folders.and_then(|folders| folders.preview);
        let token = preview.ok_or(io::ErrorKind::NotFound)?.token;
        self.daemon.call(Command::Apply { token }).map(drop)
    }

    fn arrives(&self, pair: usize, name: &str) -> io::Result<()> {
        let path = self.locals[pair].join(name);
        let start = Instant::now();
        wait(&format!("{name} did not arrive"), || Ok(path.exists()))?;
        assert!(start.elapsed() < Duration::from_secs(10), "{name} was late");
        Ok(())
    }

    /// Wait until one connection is open and the check that it causes is over.
    fn settled(&self) -> io::Result<()> {
        wait("no connection", || Ok(self.lab.cloud.listeners() == 1))?;
        loop {
            self.lab.cloud.take_requests();
            thread::sleep(QUIET);
            if !self.lab.cloud.was_asked() {
                self.lab.cloud.take_opened();
                return Ok(());
            }
        }
    }

    fn add(&self, pair: usize, name: &str) -> u64 {
        let folder = self.remotes[pair];
        self.lab
            .cloud
            .library(|library| library.file(folder, name, 1000))
    }

    /// How often each folder pair was listed since the last call.
    fn listed(&self) -> [usize; 2] {
        let requests = self.lab.cloud.take_requests();
        self.remotes.map(|folder| {
            let asked = format!("parent_id={folder}&");
            let asks = |line: &&String| line.replace(' ', "&").contains(&asked);
            requests
                .iter()
                .map(|line| format!("{line}&"))
                .filter(|line| asks(&line))
                .count()
        })
    }

    /// The same, once a check has started and nothing follows it.
    fn checked(&self) -> io::Result<[usize; 2]> {
        wait("no check", || Ok(self.lab.cloud.was_asked()))?;
        thread::sleep(QUIET);
        Ok(self.listed())
    }

    fn ends(&self) -> io::Result<()> {
        wait("the connection stays", || {
            Ok(self.lab.cloud.listeners() == 0)
        })?;
        self.lab.cloud.take_opened();
        thread::sleep(QUIET);
        assert_eq!(self.lab.cloud.take_opened(), 0);
        Ok(())
    }
}

#[test]
fn a_new_file_arrives_without_a_command_and_only_its_folder_is_listed() -> io::Result<()> {
    let case = Case::new()?;
    let id = case.add(0, "new.mkv");
    let value = format!(r#"{{"id":{id},"parent_id":{}}}"#, case.remotes[0]);
    case.lab.cloud.tell(message("file_create", &value));
    case.arrives(0, "new.mkv")?;
    thread::sleep(QUIET);
    assert_eq!(case.listed(), [1, 0]);
    case.lab
        .cloud
        .library(|library| library.rename(id, "renamed.mkv"))?;
    let value = format!(r#"{{"id":{id}}}"#);
    case.lab.cloud.tell(message("file_update", &value));
    case.arrives(0, "renamed.mkv")?;
    assert_eq!(case.listed(), [1, 0]);
    Ok(())
}

/// The message lies about the file. Only the listing counts.
#[test]
fn a_message_that_sync_cannot_place_checks_every_folder_and_changes_nothing() -> io::Result<()> {
    let case = Case::new()?;
    for (kind, value) in [
        ("file_create", "{}"),
        ("file_move", r#"{"id":1}"#),
        ("file_delete", r#"{"id":987654321}"#),
        ("file_create", r#"{"id":987654321,"parent_id":987654322}"#),
        ("file_unknown", "null"),
    ] {
        case.lab.cloud.tell(message(kind, value));
        assert_eq!(case.checked()?, [1, 1], "{kind} {value}");
    }
    let first = case
        .lab
        .cloud
        .library(|library| library.tree(case.remotes[0])["first.mkv".as_ref() as &std::path::Path]);
    let value = format!(r#"{{"id":{first}}}"#);
    case.lab.cloud.tell(message("file_delete", &value));
    assert_eq!(case.checked()?, [1, 0]);
    assert!(case.locals[0].join("first.mkv").exists());
    Ok(())
}

#[test]
fn a_lost_connection_returns_and_checks_what_it_missed() -> io::Result<()> {
    let case = Case::new()?;
    for (index, end) in [Frame::Drop, Frame::Close(1001), Frame::Silence]
        .into_iter()
        .enumerate()
    {
        let name = format!("missed-{index}.mkv");
        case.lab.cloud.tell(end);
        case.add(1, &name);
        case.arrives(1, &name)?;
        thread::sleep(QUIET);
        assert_eq!(case.lab.cloud.take_opened(), 1);
        assert_eq!(case.listed(), [1, 1]);
    }
    Ok(())
}

#[test]
fn a_failed_check_after_a_message_is_repeated() -> io::Result<()> {
    let case = Case::new()?;
    case.add(0, "new.mkv");
    case.lab.cloud.fail_call(1, Fault::Unavailable);
    case.lab.cloud.tell(message("file_create", "{}"));
    case.arrives(0, "new.mkv")
}

/// The time also shows that no limit for normal requests ends the connection.
#[test]
fn a_storm_of_messages_causes_few_checks_and_status_answers() -> io::Result<()> {
    let case = Case::new()?;
    let storm = |count| {
        for id in 0..count {
            let value = format!(r#"{{"id":{id},"parent_id":{id}}}"#);
            case.lab.cloud.tell(message("file_create", &value));
        }
    };
    storm(5000);
    let start = Instant::now();
    let mut slowest = Duration::ZERO;
    while start.elapsed() < Duration::from_secs(10) {
        storm(20);
        let asked = Instant::now();
        case.daemon.call(Command::Snapshot)?;
        slowest = slowest.max(asked.elapsed());
        thread::sleep(Duration::from_millis(20));
    }
    let checks = case.listed();
    assert!(
        checks.iter().all(|count| (3..=8).contains(count)),
        "{checks:?}"
    );
    assert!(slowest < Duration::from_secs(1), "{slowest:?}");
    case.add(0, "last.mkv");
    case.lab.cloud.tell(message("file_create", "{}"));
    case.arrives(0, "last.mkv")?;
    assert_eq!(case.lab.cloud.take_opened(), 0);
    Ok(())
}

#[test]
fn slow_messages_without_end_make_checks_rare_and_never_late() -> io::Result<()> {
    let case = Case::new()?;
    for _ in 0..12 {
        case.lab.cloud.tell(message("file_create", "{}"));
        thread::sleep(Duration::from_secs(1));
    }
    let checks = case.listed();
    assert!(
        checks.iter().all(|count| (3..=7).contains(count)),
        "{checks:?}"
    );
    case.add(0, "new.mkv");
    case.lab.cloud.tell(message("file_create", "{}"));
    case.arrives(0, "new.mkv")
}

/// Settings without a change list the only folder pair, but start no check. That listing is older
/// than the file.
#[test]
fn a_message_after_new_settings_never_uses_their_listing() -> io::Result<()> {
    let case = Case::new()?;
    case.keep(1)?;
    case.settled()?;
    case.keep(1)?;
    case.add(0, "new.mkv");
    case.lab.cloud.tell(message("file_create", "{}"));
    case.arrives(0, "new.mkv")
}

#[test]
fn messages_never_end_the_wait_of_a_refused_file() -> io::Result<()> {
    let case = Case::new()?;
    let id = case.add(0, "refused.mkv");
    case.lab.cloud.refuse_file(id, Some(500));
    for _ in 0..22 {
        case.lab.cloud.tell(message("file_create", "{}"));
        thread::sleep(Duration::from_millis(900));
    }
    let requests = case.lab.cloud.take_requests();
    let asked = format!("/files/{id}/download");
    let count = requests.iter().filter(|line| line.contains(&asked)).count();
    assert!((1..=5).contains(&count), "{count}");
    Ok(())
}

#[test]
fn garbage_does_no_harm() -> io::Result<()> {
    let case = Case::new()?;
    for text in [
        "",
        "o",
        "a[\"{}\"]",
        "{\"type\":",
        "{\"type\":\"transfer_update\",\"value\":{\"id\":1}}",
        "null",
    ] {
        case.lab.cloud.tell(Frame::Text(text.into()));
    }
    case.lab.cloud.tell(Frame::Text("[".repeat(100_000)));
    case.lab.cloud.tell(Frame::Binary(vec![0; 1000]));
    thread::sleep(QUIET);
    assert_eq!((case.lab.cloud.take_opened(), case.listed()), (0, [0, 0]));
    // A frame that claims 2^62 bytes, one with reserved bits, and a message above the limit.
    let huge = [&[0x81, 127, 0x40][..], &[0; 7]].concat();
    for (index, bad) in [
        Frame::Raw(huge),
        Frame::Raw(vec![0xff; 64]),
        Frame::Text("x".repeat(300_000)),
    ]
    .into_iter()
    .enumerate()
    {
        let name = format!("after-{index}.mkv");
        case.lab.cloud.tell(bad);
        case.add(0, &name);
        case.arrives(0, &name)?;
        wait("no new connection", || Ok(case.lab.cloud.listeners() == 1))?;
    }
    case.daemon.call(Command::Snapshot).map(drop)
}

#[test]
fn a_server_that_drops_every_connection_is_asked_less_and_less() -> io::Result<()> {
    let case = Case::new()?;
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(6) {
        case.lab.cloud.tell(Frame::Drop);
        thread::sleep(Duration::from_millis(10));
    }
    let opened = case.lab.cloud.take_opened();
    assert!((3..=8).contains(&opened), "{opened}");
    Ok(())
}

#[test]
fn stop_and_sign_out_end_the_connection() -> io::Result<()> {
    let case = Case::new()?;
    case.daemon.call(Command::Stop)?;
    case.ends()?;
    case.daemon.call(Command::Start)?;
    case.settled()?;
    case.add(0, "new.mkv");
    case.lab.cloud.tell(message("file_create", "{}"));
    case.arrives(0, "new.mkv")?;
    case.daemon.call(Command::Logout)?;
    case.ends()
}

#[test]
fn a_revoked_sign_in_ends_the_connection() -> io::Result<()> {
    for refused in [false, true] {
        let case = Case::new()?;
        case.lab.cloud.revoke();
        // put.io can refuse the token here first, or in the check that a message causes.
        let frame = if refused {
            Frame::Drop
        } else {
            message("file_create", "{}")
        };
        case.lab.cloud.tell(frame);
        case.ends()?;
        let status = case.daemon.call(Command::Snapshot)?;
        assert_eq!(status.account, None);
        let warning = status.warning.unwrap_or_default();
        assert!(warning.contains("Credential refused."), "{warning}");
    }
    Ok(())
}

#[test]
fn the_token_is_in_no_log() -> io::Result<()> {
    let mut library = Library::new(31);
    library.folder(0, "Films");
    let mut installed = Installed::new(CLI, DAEMON, library)?;
    installed.lab.events = true;
    installed.start()?;
    installed.sign_in()?;
    let cloud = &installed.lab.cloud;
    wait("no connection", || Ok(cloud.listeners() == 1))?;
    cloud.tell(Frame::Drop);
    let log = installed.profile().join(LOG);
    wait("no log", || {
        Ok(fs::read_to_string(&log)?.contains("connects again"))
    })?;
    wait("no connection", || Ok(cloud.listeners() == 1))?;
    assert!(!fs::read_to_string(&log)?.contains(&cloud.token()));
    installed.stop()?;
    wait("the connection stays", || Ok(cloud.listeners() == 0))
}
