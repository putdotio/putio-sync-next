#![cfg(any(target_os = "macos", target_os = "linux"))]

#[path = "events/returning.rs"]
mod returning;

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};
use sync_client::{Command, LOG};
use sync_lab::installed::{Installed, wait};
use sync_lab::{ACCOUNT, Daemon, Fault, Frame, Lab, Library};

const DAEMON: &str = env!("CARGO_BIN_EXE_lab-daemon");
const CLI: &str = env!("CARGO_BIN_EXE_lab-cli");
/// Keep scheduled checks out of tests of individual messages.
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

/// Wait until one connection is open and the check that it causes is over.
fn settled(lab: &Lab) -> io::Result<()> {
    wait("no connection", || Ok(lab.cloud.listeners() == 1))?;
    wait("checks did not settle", || {
        lab.cloud.take_requests();
        thread::sleep(QUIET);
        Ok(!lab.cloud.was_asked())
    })?;
    lab.cloud.take_opened();
    Ok(())
}

impl Case {
    fn new() -> io::Result<Self> {
        let mut library = Library::new(31);
        let remotes = ["Films", "Shows"].map(|name| {
            let folder = library.folder(0, name);
            library.file(folder, "first.mkv", 1000);
            folder
        });
        Self::start(Lab::new(DAEMON, library)?, remotes)
    }

    fn start(mut lab: Lab, remotes: [u64; 2]) -> io::Result<Self> {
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
        settled(&case.lab)?;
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
fn a_second_batch_during_a_listing_delays_only_affected_publications() -> io::Result<()> {
    let case = Case::new()?;
    let cloud = &case.lab.cloud;
    let parent = case.remotes[0];
    let tell = |id| {
        let value = format!(r#"{{"id":{id},"parent_id":{parent}}}"#);
        cloud.tell(message("file_create", &value));
    };
    let deadline = Duration::from_secs(10);
    let (listed, release) = cloud.hold_listing(parent);
    let early = case.add(0, "early");
    case.add(0, "unaffected");
    let start = Instant::now();
    tell(early);
    listed.recv_timeout(deadline).map_err(io::Error::other)?;
    let snapshot = start.elapsed();
    assert_eq!(case.listed(), [1, 0]);
    let late = case.add(0, "late");
    tell(early);
    tell(late);
    let (sent, heard) = std::sync::mpsc::channel();
    cloud.tell(Frame::Barrier(sent));
    heard.recv_timeout(QUIET).map_err(io::Error::other)?;
    let (again, resume) = cloud.hold_listing(parent);
    drop(release);
    let requested = |id| {
        let path = format!("/files/{id}/download");
        wait("no download request", || {
            Ok(cloud
                .take_requests()
                .iter()
                .any(|line| line.contains(&path)))
        })?;
        Ok::<_, io::Error>(start.elapsed())
    };
    let fetched = requested(early)?;
    again.recv_timeout(deadline).map_err(io::Error::other)?;
    let second = start.elapsed();
    case.arrives(0, "unaffected")?;
    assert!(!case.locals[0].join("early").try_exists()?);
    assert!(!case.locals[0].join("late").try_exists()?);
    drop(resume);
    let next = requested(late)?;
    case.arrives(0, "early")?;
    case.arrives(0, "late")?;
    eprintln!(
        "list {snapshot:?}, early request {fetched:?}, relist {second:?}, late request {next:?}, both published by {:?}",
        start.elapsed()
    );
    Ok(())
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
    settled(&case.lab)?;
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
    case.lab.cloud.tell(Frame::Close(4001));
    let disconnected = || {
        let snapshot = case.daemon.call(Command::Snapshot)?;
        Ok::<_, io::Error>(snapshot.notice.unwrap_or_default().contains("on a timer"))
    };
    wait("no notice before stop", disconnected)?;
    case.daemon.call(Command::Stop)?;
    case.ends()?;
    assert!(!disconnected()?);
    case.daemon.call(Command::Start)?;
    settled(&case.lab)?;
    assert!(!disconnected()?);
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
fn status_explains_scheduled_checks_until_messages_return() -> io::Result<()> {
    let mut installed = Installed::new(CLI, DAEMON, Library::new(31))?;
    installed.lab.events = true;
    installed.start()?;
    installed.sign_in()?;
    let cloud = &installed.lab.cloud;
    wait("no connection", || Ok(cloud.listeners() == 1))?;
    let notice = "Change notifications are unavailable. Sync still checks for changes on a timer.";
    let status = || {
        let answer = installed.cli(&["status"])?;
        assert_eq!(answer.code, Some(0), "{answer:?}");
        Ok::<_, io::Error>(answer.out)
    };
    assert!(!status()?.contains(notice));
    wait("no notice after disconnect", || {
        cloud.tell(Frame::Drop);
        Ok(status()?.contains(notice))
    })?;
    wait("notice after reconnect", || {
        Ok(cloud.listeners() == 1 && !status()?.contains(notice))
    })?;
    cloud.tell(Frame::Close(4001));
    wait("no notice after refusal", || Ok(status()?.contains(notice)))?;
    cloud.take_requests();
    let answer = installed.cli(&["status", "--json"])?;
    let json: serde_json::Value = serde_json::from_str(&answer.out)?;
    assert_eq!(json["signed_in"], true);
    assert_eq!(json["message"], notice);
    assert!(!cloud.was_asked());
    let config = installed.profile().join("config.toml");
    fs::write(&config, "broken")?;
    wait("missing settings warning", || {
        let text = status()?;
        Ok(text.contains("Sync cannot use config.toml") && text.contains(notice))
    })?;
    assert_eq!(installed.cli(&["logout"])?.code, Some(0));
    assert!(!status()?.contains(notice));
    installed.stop()?;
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

/// One nested folder pair. "Media" is the pair root; "Films" and "Shows" are its children. A
/// message that names a child must list that child only, never the pair root, its ancestors or a
/// sibling.
struct Nested {
    daemon: Daemon,
    lab: Lab,
    local: PathBuf,
    media: u64,
    films: u64,
    shows: u64,
}

impl Nested {
    fn new() -> io::Result<Self> {
        Self::scheduled(HOUR)
    }

    fn scheduled(every: Duration) -> io::Result<Self> {
        let mut library = Library::new(41);
        let media = library.folder(0, "Media");
        let films = library.folder(media, "Films");
        let shows = library.folder(media, "Shows");
        library.file(films, "film.mkv", 1000);
        library.file(shows, "show.mkv", 1000);
        let mut lab = Lab::new(DAEMON, library)?;
        (lab.downloads, lab.events) = (Some((2, every)), true);
        let local = lab.local("media")?;
        let daemon = lab.headless(&lab.cloud.token())?;
        let nested = Self {
            lab,
            daemon,
            local,
            media,
            films,
            shows,
        };
        nested.keep()?;
        nested.arrives("Films/film.mkv")?;
        nested.arrives("Shows/show.mkv")?;
        settled(&nested.lab)?;
        Ok(nested)
    }

    /// Apply settings with only the "Media" folder pair.
    fn keep(&self) -> io::Result<()> {
        let mut config = String::from("download_limit_kib = 1048576\n");
        config += &format!(
            "[folders.{ACCOUNT}.pairs.pair-{}]\nlocal = {:?}\nremote = {}\nmode = 'download'\n",
            self.media, self.local, self.media
        );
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

    fn arrives(&self, path: &str) -> io::Result<()> {
        let path = self.local.join(path);
        let start = Instant::now();
        wait(&format!("{path:?} did not arrive"), || Ok(path.exists()))?;
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "{path:?} was late"
        );
        Ok(())
    }

    fn goes(&self, path: &str) -> io::Result<()> {
        let path = self.local.join(path);
        wait(&format!("{path:?} stays"), || Ok(!path.exists()))
    }

    /// The ID of `film.mkv` inside `folder`.
    fn film(&self, folder: u64) -> u64 {
        self.lab
            .cloud
            .library(|library| library.tree(folder)[Path::new("film.mkv")])
    }

    fn move_film(&self, from: u64, to: u64) -> io::Result<()> {
        let id = self.film(from);
        self.lab.cloud.library(|library| library.move_to(id, to))?;
        let value = format!(r#"{{"id":{id},"parent_id":{to},"old_parent_id":{from}}}"#);
        self.lab.cloud.tell(message("file_move", &value));
        Ok(())
    }

    /// How often each folder was listed since the last call.
    fn listed(&self) -> BTreeMap<u64, usize> {
        listings(&self.lab)
    }
}

fn listings(lab: &Lab) -> BTreeMap<u64, usize> {
    let mut counts = BTreeMap::new();
    for line in lab.cloud.take_requests() {
        if !line.starts_with("GET /v2/files/list?") {
            continue;
        }
        let id = line
            .split(['?', '&', ' '])
            .find_map(|field| field.strip_prefix("parent_id="))
            .and_then(|value| value.parse::<u64>().ok())
            .unwrap_or_else(|| panic!("missing or invalid folder: {line}"));
        *counts.entry(id).or_insert(0) += 1;
    }
    counts
}

#[test]
fn a_silent_change_arrives_while_the_connection_stays_open() -> io::Result<()> {
    let case = Nested::scheduled(Duration::from_secs(1))?;
    let cloud = &case.lab.cloud;
    cloud.library(|library| library.file(case.shows, "silent.mkv", 1000));
    case.arrives("Shows/silent.mkv")?;
    assert_eq!(cloud.take_opened(), 0);
    assert_eq!(
        case.listed(),
        BTreeMap::from([(0, 1), (case.media, 1), (case.films, 1), (case.shows, 1)])
    );
    Ok(())
}

#[test]
fn a_disconnect_restores_frequent_checks_without_a_command() -> io::Result<()> {
    let case = Nested::scheduled(Duration::from_secs(3))?;
    let cloud = &case.lab.cloud;
    thread::sleep(Duration::from_secs(4));
    assert!(case.listed().is_empty());
    cloud.tell(Frame::Close(4001));
    cloud.library(|library| library.file(case.shows, "missed.mkv", 1000));
    case.arrives("Shows/missed.mkv")?;
    assert_eq!(cloud.take_opened(), 0);
    assert_eq!(
        case.listed(),
        BTreeMap::from([(0, 1), (case.media, 1), (case.films, 1), (case.shows, 1)])
    );
    Ok(())
}

#[test]
fn an_oversized_child_outside_the_pair_requires_a_full_check() -> io::Result<()> {
    let mut library = Library::new(31);
    let [films, shows] = ["Films", "Shows"].map(|name| {
        let folder = library.folder(0, name);
        library.file(folder, "first.mkv", 1000);
        folder
    });
    let child = library.folder(films, "Old");
    let kept = library.folder(films, "New");
    let mut lab = Lab::new(DAEMON, library)?;
    lab.limits = Some([3, 2, 4, 2]);
    let case = Case::start(lab, [films, shows])?;
    let cloud = &case.lab.cloud;
    let id = cloud.library(|library| {
        let id = library.file(child, "late", 1000);
        library.move_to(child, 0)?;
        library.grow(child, 0, 5);
        library.file(kept, "next", 1000);
        Ok::<_, io::Error>(id)
    })?;
    let value = format!(r#"{{"id":{id},"parent_id":{child}}}"#);
    cloud.tell(message("file_create", &value));
    wait("the surviving folder was not checked", || {
        let snapshot = case.daemon.call(Command::Snapshot)?;
        let folders = snapshot.folders.unwrap();
        let pair = folders.pairs.iter().find(|p| p.remote == films).unwrap();
        assert!(!pair.too_large, "the moved child stopped Films");
        Ok(case.locals[0].join("New/next").exists())
    })?;
    thread::sleep(QUIET);
    assert_eq!(
        listings(&case.lab),
        BTreeMap::from([(0, 1), (films, 1), (kept, 1)])
    );
    assert!(!case.locals[0].join("Old/late").exists());
    let id = cloud.library(|library| {
        library.grow(kept, 0, 5);
        library.file(kept, "extra", 1000)
    });
    let value = format!(r#"{{"id":{id},"parent_id":{kept}}}"#);
    cloud.tell(message("file_create", &value));
    wait("the oversized pair did not stop", || {
        let folders = case.daemon.call(Command::Snapshot)?.folders.unwrap();
        Ok(folders
            .pairs
            .iter()
            .any(|p| p.remote == films && p.too_large))
    })?;
    assert_eq!(listings(&case.lab), BTreeMap::from([(kept, 1)]));
    assert!(!case.locals[0].join("New/extra").exists());
    Ok(())
}

#[test]
fn a_targeted_listing_counts_the_whole_pair_and_only_stops_that_pair() -> io::Result<()> {
    let paths = [
        "/Films/first.mkv",
        "/Films/New",
        "/Films/Old",
        "/Films/New/ok",
    ]
    .map(str::len)
    .into_iter()
    .sum();
    for (items, bytes, excess) in [
        (4, None, "4 items"),
        (10, Some(paths), "0 MiB of file paths"),
        (10, None, "2 folders"),
    ] {
        let mut library = Library::new(31);
        let [films, shows] = ["Films", "Shows"].map(|name| {
            let folder = library.folder(0, name);
            library.file(folder, "first.mkv", 1000);
            folder
        });
        let new = library.folder(films, "New");
        let old = library.folder(films, "Old");
        let mut lab = Lab::new(DAEMON, library)?;
        lab.limits = Some([3, 2, items, 2]);
        lab.synced_paths = bytes;
        let case = Case::start(lab, [films, shows])?;
        let cloud = &case.lab.cloud;
        let created = |parent, id| {
            let value = format!(r#"{{"id":{id},"parent_id":{parent}}}"#);
            cloud.tell(message("file_create", &value));
        };
        let ok = cloud.library(|library| library.file(new, "ok", 1000));
        created(new, ok);
        case.arrives(0, "New/ok")?;
        assert_eq!(listings(&case.lab), BTreeMap::from([(new, 1)]));

        let before = fs::read(case.locals[0].join("New/ok"))?;
        let extra = cloud.library(|library| {
            if excess == "2 folders" {
                ["a", "b", "c"]
                    .map(|name| library.folder(new, name))
                    .to_vec()
            } else {
                vec![library.file(new, "a", 1000)]
            }
        });
        let (retry, release) = cloud.hold_listing(0);
        created(new, extra[0]);
        wait("pair did not stop", || {
            assert!(!case.locals[0].join("New/a").exists());
            let snapshot = case.daemon.call(Command::Snapshot)?;
            let folders = snapshot.folders.unwrap();
            let pair = |id| folders.pairs.iter().find(|pair| pair.remote == id).unwrap();
            assert!(!pair(shows).too_large);
            Ok(pair(films).too_large)
        })?;
        // Start the full retry of Films before sending the hint for Shows.
        retry
            .recv_timeout(Duration::from_secs(5))
            .map_err(io::Error::other)?;
        assert_eq!(listings(&case.lab), BTreeMap::from([(new, 1), (0, 1)]));
        drop(release);
        let problems = case.daemon.call(Command::Problems { account: ACCOUNT })?;
        let problems = problems.folders.unwrap().problems.unwrap().items;
        assert_eq!(problems.len(), 1);
        let text = &problems[0].text;
        assert!(
            text.contains(&format!("/Films has more than {excess}")),
            "{text}"
        );
        assert_eq!(fs::read(case.locals[0].join("New/ok"))?, before);
        created(shows, case.add(1, "next"));
        case.arrives(1, "next")?;
        assert!(!case.locals[0].join("New/a").exists());
        cloud.library(|library| {
            for id in extra {
                library.remove(id)?;
            }
            library.rename(ok, "up")
        })?;
        case.arrives(0, "New/up")?;
        assert_eq!(fs::read(case.locals[0].join("New/up"))?, before);
        let mut counts = listings(&case.lab);
        let attempts = counts.remove(&films).unwrap();
        assert!((2..=4).contains(&attempts), "{counts:?}");
        // A failed listing of New can cancel the parallel request for Old.
        let siblings = counts.remove(&old).unwrap();
        assert!(
            (1..=attempts).contains(&siblings),
            "{siblings} of {attempts}"
        );
        assert_eq!(
            counts,
            BTreeMap::from([(0, attempts - 1), (new, attempts), (shows, 1)])
        );
        assert_eq!(case.daemon.call(Command::Snapshot)?.problems, 0);
    }
    Ok(())
}

#[test]
fn a_root_update_and_a_new_child_arrive_in_either_order() -> io::Result<()> {
    let nested = Nested::new()?;
    let cloud = &nested.lab.cloud;
    let root = nested.media;
    for (index, parent) in ["", "", ",\"parent_id\":0", ",\"parent_id\":0"]
        .into_iter()
        .enumerate()
    {
        let name = format!("new-{index}");
        let id = cloud.library(|library| library.file(root, &name, 1000));
        let folder = format!(r#"{{"id":{root}{parent}}}"#);
        let child = format!(r#"{{"id":{id},"parent_id":{root}}}"#);
        let mut frames = [
            message("file_update", &folder),
            message("file_create", &child),
        ];
        if index % 2 == 1 {
            frames.reverse();
        }
        for frame in frames {
            cloud.tell(frame);
        }
        nested.arrives(&name)?;
        assert_eq!(fs::metadata(nested.local.join(name))?.len(), 1000);
    }
    Ok(())
}

#[test]
fn a_root_update_and_a_child_in_separate_checks_each_find_their_change() -> io::Result<()> {
    let nested = Nested::new()?;
    let cloud = &nested.lab.cloud;
    let root = nested.media;
    // Wait for publication before the next frame so the listener must split them.
    for (index, folder) in [true, false, false, true].into_iter().enumerate() {
        let name = format!("split-{index}");
        if folder {
            cloud.library(|library| library.file(nested.shows, &name, 1000));
            cloud.tell(message("file_update", &format!(r#"{{"id":{root}}}"#)));
            nested.arrives(&format!("Shows/{name}"))?;
            assert_eq!(
                nested.listed(),
                BTreeMap::from([(0, 1), (root, 1), (nested.films, 1), (nested.shows, 1)])
            );
        } else {
            let id = cloud.library(|library| library.file(root, &name, 1000));
            let value = format!(r#"{{"id":{id},"parent_id":{root}}}"#);
            cloud.tell(message("file_create", &value));
            nested.arrives(&name)?;
            assert_eq!(nested.listed(), BTreeMap::from([(root, 1)]));
        }
    }
    Ok(())
}

#[test]
fn a_root_hint_with_two_pairs_still_checks_both() -> io::Result<()> {
    let case = Case::new()?;
    let id = case.add(0, "new");
    case.add(1, "silent");
    root_and_child(&case.lab, case.remotes[0], id);
    case.arrives(0, "new")?;
    case.arrives(1, "silent")?;
    let [first, second] = case.listed();
    assert!(first >= 1 && second >= 1);
    Ok(())
}

fn root_and_child(lab: &Lab, root: u64, id: u64) {
    let child = format!(r#"{{"id":{id},"parent_id":{root}}}"#);
    lab.cloud.tell(message("file_create", &child));
    let folder = format!(r#"{{"id":{root}}}"#);
    lab.cloud.tell(message("file_update", &folder));
}

#[test]
fn a_changed_root_or_ancestor_requires_a_full_check() -> io::Result<()> {
    let nested = Nested::new()?;
    let cloud = &nested.lab.cloud;
    let root = nested.media;
    let above = cloud.library(|library| library.folder(0, "Above"));
    for name in ["renamed", "moved", "ancestor"] {
        let id = cloud.library(|library| {
            match name {
                "renamed" => library.rename(root, "Renamed")?,
                "moved" => library.move_to(root, above)?,
                _ => library.rename(above, "Changed")?,
            }
            library.file(nested.shows, name, 1000);
            Ok::<_, io::Error>(library.file(root, name, 1000))
        })?;
        root_and_child(&nested.lab, root, id);
        nested.arrives(name)?;
        nested.arrives(&format!("Shows/{name}"))?;
        let full = nested.listed();
        for id in [0, root, nested.films, nested.shows] {
            assert!(full.contains_key(&id), "{name}: {full:?}");
        }
        if name != "renamed" {
            assert!(full.contains_key(&above), "{name}: {full:?}");
        }
    }
    Ok(())
}

#[test]
fn a_root_hint_cannot_verify_an_escaped_ancestor_by_display_name() -> io::Result<()> {
    let nested = Nested::new()?;
    let cloud = &nested.lab.cloud;
    let root = nested.media;
    let above = cloud.library(|library| library.folder(0, "A/B"));
    cloud.library(|library| library.move_to(root, above))?;
    for (name, folder) in [("before", "A/B"), ("after", "A\nB")] {
        let id = cloud.library(|library| {
            library.rename(above, folder)?;
            library.file(nested.shows, name, 1000);
            Ok::<_, io::Error>(library.file(root, name, 1000))
        })?;
        root_and_child(&nested.lab, root, id);
        nested.arrives(name)?;
        nested.arrives(&format!("Shows/{name}"))?;
        let full = nested.listed();
        for id in [0, above, root, nested.films, nested.shows] {
            assert!(full.contains_key(&id), "{name}: {full:?}");
        }
    }
    Ok(())
}

#[test]
fn a_missing_root_with_a_child_hint_reports_the_missing_folder() -> io::Result<()> {
    let nested = Nested::new()?;
    nested
        .lab
        .cloud
        .library(|library| library.remove(nested.media))?;
    root_and_child(&nested.lab, nested.media, 999);
    wait("missing folder was not reported", || {
        let snapshot = nested.daemon.call(Command::Problems { account: ACCOUNT })?;
        let problems = snapshot.folders.unwrap().problems.unwrap().items;
        Ok(problems
            .iter()
            .any(|p| p.reason == sync_client::Reason::FolderMissing))
    })?;
    assert!(nested.listed().is_empty());
    Ok(())
}

#[test]
fn a_file_created_in_a_nested_child_lists_only_that_child() -> io::Result<()> {
    let nested = Nested::new()?;
    let id = nested
        .lab
        .cloud
        .library(|library| library.file(nested.films, "new.mkv", 1000));
    let value = format!(r#"{{"id":{id},"parent_id":{}}}"#, nested.films);
    nested.lab.cloud.tell(message("file_create", &value));
    nested.arrives("Films/new.mkv")?;
    thread::sleep(QUIET);
    assert_eq!(nested.listed(), BTreeMap::from([(nested.films, 1)]));
    Ok(())
}

#[test]
fn a_subfolder_move_checks_only_its_pair_until_it_crosses_pairs() -> io::Result<()> {
    let mut library = Library::new(31);
    let [films, shows] = ["Films", "Shows"].map(|name| {
        let folder = library.folder(0, name);
        library.file(folder, "first.mkv", 1000);
        folder
    });
    let clips = library.folder(films, "Clips");
    let archive = library.folder(films, "Archive");
    let case = Case::start(Lab::new(DAEMON, library)?, [films, shows])?;
    let cloud = &case.lab.cloud;
    cloud.library(|library| {
        library.file(clips, "new.mkv", 1000);
        library.move_to(clips, archive)
    })?;
    let value = format!(r#"{{"id":{clips},"parent_id":{archive},"old_parent_id":{films}}}"#);
    cloud.tell(message("file_move", &value));
    case.arrives(0, "Archive/Clips/new.mkv")?;
    assert!(!case.locals[0].join("Clips/new.mkv").try_exists()?);
    assert_eq!(
        listings(&case.lab),
        BTreeMap::from([(0, 1), (films, 1), (clips, 1), (archive, 1)])
    );

    cloud.library(|library| library.move_to(clips, shows))?;
    case.add(0, "after.mkv");
    let value = format!(r#"{{"id":{clips},"parent_id":{shows}}}"#);
    cloud.tell(message("file_move", &value));
    case.arrives(0, "after.mkv")?;
    case.arrives(1, "Clips/new.mkv")?;
    assert_eq!(
        listings(&case.lab),
        BTreeMap::from([(0, 2), (films, 1), (shows, 1), (clips, 1), (archive, 1)])
    );
    Ok(())
}

#[test]
fn moving_an_ancestor_while_downloading_keeps_the_old_path_private() -> io::Result<()> {
    let nested = Nested::new()?;
    let cloud = &nested.lab.cloud;
    cloud.hold();
    let id = cloud.library(|library| library.file(nested.films, "late.mkv", 200_000));
    let value = format!(r#"{{"id":{id},"parent_id":{}}}"#, nested.films);
    cloud.tell(message("file_create", &value));
    wait("the worker did not start", || {
        let folders = nested.daemon.call(Command::Snapshot)?.folders.unwrap();
        Ok(folders.pairs[0]
            .downloads
            .as_ref()
            .is_some_and(|d| d.received > 0))
    })?;
    cloud.library(|library| library.move_to(nested.films, nested.shows))?;
    let value = format!(
        r#"{{"id":{},"parent_id":{},"old_parent_id":{}}}"#,
        nested.films, nested.shows, nested.media
    );
    cloud.tell(message("file_move", &value));
    let (sent, heard) = std::sync::mpsc::channel();
    cloud.tell(Frame::Barrier(sent));
    heard.recv_timeout(QUIET).map_err(io::Error::other)?;
    cloud.release();
    wait("the file did not follow its folder", || {
        assert!(!nested.local.join("Films/late.mkv").exists());
        nested.local.join("Shows/Films/late.mkv").try_exists()
    })
}

#[test]
fn a_file_moved_between_nested_siblings_lists_both_parents_once() -> io::Result<()> {
    let nested = Nested::new()?;
    nested.move_film(nested.films, nested.shows)?;
    nested.arrives("Shows/film.mkv")?;
    nested.goes("Films/film.mkv")?;
    thread::sleep(QUIET);
    assert_eq!(
        nested.listed(),
        BTreeMap::from([(nested.films, 1), (nested.shows, 1)])
    );
    Ok(())
}

#[test]
fn moving_out_of_the_pair_and_back_checks_every_folder_both_ways() -> io::Result<()> {
    let nested = Nested::new()?;
    let outside = nested
        .lab
        .cloud
        .library(|library| library.folder(0, "Other"));
    let path = nested.local.join("Films/film.mkv");
    let before = fs::read(&path)?;
    for (from, to, count) in [(nested.films, outside, 1), (outside, nested.films, 2)] {
        nested.move_film(from, to)?;
        wait("pair did not reflect the move", || {
            let folders = nested.daemon.call(Command::Snapshot)?.folders;
            let files = folders.and_then(|folders| folders.pairs.first()?.files);
            Ok(files.is_some_and(|files| files.total == count && files.here == count))
        })?;
        thread::sleep(QUIET);
        assert_eq!(fs::read(&path)?, before);
        assert_eq!(
            nested.listed(),
            BTreeMap::from([
                (0, 1),
                (nested.media, 1),
                (nested.films, 1),
                (nested.shows, 1)
            ])
        );
    }
    Ok(())
}

#[test]
fn moving_between_the_pair_root_and_child_lists_each_once() -> io::Result<()> {
    let nested = Nested::new()?;
    let child = "Films/film.mkv";
    let root = "film.mkv";
    let before = fs::read(nested.local.join(child))?;
    for (from, to, old, new) in [
        (nested.films, nested.media, child, root),
        (nested.media, nested.films, root, child),
    ] {
        nested.move_film(from, to)?;
        nested.arrives(new)?;
        nested.goes(old)?;
        thread::sleep(QUIET);
        assert_eq!(fs::read(nested.local.join(new))?, before);
        assert_eq!(
            nested.listed(),
            BTreeMap::from([(nested.media, 1), (nested.films, 1)])
        );
    }
    Ok(())
}

#[test]
fn an_id_only_update_lists_only_the_known_parent() -> io::Result<()> {
    let nested = Nested::new()?;
    let id = nested.film(nested.films);
    nested
        .lab
        .cloud
        .library(|library| library.rename(id, "renamed.mkv"))?;
    let value = format!(r#"{{"id":{id}}}"#);
    nested.lab.cloud.tell(message("file_update", &value));
    nested.arrives("Films/renamed.mkv")?;
    thread::sleep(QUIET);
    assert_eq!(nested.listed(), BTreeMap::from([(nested.films, 1)]));
    Ok(())
}

#[test]
fn an_id_only_delete_lists_only_the_known_parent_and_preserves_local_bytes() -> io::Result<()> {
    let nested = Nested::new()?;
    let file = nested.local.join("Films/film.mkv");
    let before = fs::read(&file)?;
    let id = nested.film(nested.films);
    nested.lab.cloud.library(|library| library.remove(id))?;
    let value = format!(r#"{{"id":{id}}}"#);
    nested.lab.cloud.tell(message("file_delete", &value));
    wait("no check", || Ok(nested.lab.cloud.was_asked()))?;
    thread::sleep(QUIET);
    // A published file is never deleted here. The listing only records that it left put.io.
    assert_eq!(fs::read(file)?, before);
    assert_eq!(nested.listed(), BTreeMap::from([(nested.films, 1)]));
    Ok(())
}

#[test]
fn a_lost_nested_connection_returns_and_checks_everything() -> io::Result<()> {
    let nested = Nested::new()?;
    nested.lab.cloud.tell(Frame::Drop);
    nested.lab.cloud.library(|library| {
        library.file(nested.films, "missed.mkv", 1000);
    });
    nested.arrives("Films/missed.mkv")?;
    thread::sleep(QUIET);
    // A new connection causes a full check of every folder, root and ancestors included.
    assert_eq!(nested.lab.cloud.take_opened(), 1);
    assert_eq!(
        nested.listed(),
        BTreeMap::from([
            (0, 1),
            (nested.media, 1),
            (nested.films, 1),
            (nested.shows, 1)
        ])
    );
    Ok(())
}

#[test]
fn repeated_moves_list_the_named_and_known_parents_once_across_pages() -> io::Result<()> {
    let nested = Nested::new()?;
    let cloud = &nested.lab.cloud;
    cloud.set_page(1);
    let id = nested.film(nested.films);
    cloud.library(|library| library.move_to(id, nested.shows))?;
    let value = format!(
        r#"{{"id":{id},"parent_id":{},"old_parent_id":{}}}"#,
        nested.shows, nested.media
    );
    for _ in 0..3 {
        cloud.tell(message("file_move", &value));
    }
    nested.arrives("Shows/film.mkv")?;
    nested.goes("Films/film.mkv")?;
    thread::sleep(QUIET);
    assert_eq!(
        nested.listed(),
        BTreeMap::from([(nested.media, 1), (nested.films, 1), (nested.shows, 1)])
    );
    Ok(())
}

#[test]
fn a_short_page_cannot_publish_a_partial_change() -> io::Result<()> {
    let nested = Nested::new()?;
    let cloud = &nested.lab.cloud;
    cloud.set_page(1);
    let id = cloud.library(|library| library.file(nested.films, "a.mkv", 1000));
    cloud.fail_call(0, Fault::ShortListing);
    let value = format!(r#"{{"id":{id},"parent_id":{}}}"#, nested.films);
    cloud.tell(message("file_create", &value));
    wait("no failed check", || {
        Ok(nested.daemon.call(Command::Snapshot)?.problems > 0)
    })?;
    assert_eq!(nested.listed(), BTreeMap::from([(nested.films, 1)]));
    assert!(!nested.local.join("Films/a.mkv").exists());
    cloud.library(|library| {
        library.remove(id)?;
        library.file(nested.shows, "retry.mkv", 1000);
        Ok::<_, io::Error>(())
    })?;
    nested.arrives("Shows/retry.mkv")?;
    assert!(!nested.local.join("Films/a.mkv").exists());
    Ok(())
}

#[test]
fn a_file_already_in_an_unlisted_folder_requires_a_full_check() -> io::Result<()> {
    let nested = Nested::new()?;
    let id = nested.film(nested.films);
    let other = nested.lab.cloud.library(|library| {
        library.move_to(id, nested.shows)?;
        Ok::<_, io::Error>(library.file(nested.shows, "other.mkv", 1000))
    })?;
    let value = format!(r#"{{"id":{other},"parent_id":{}}}"#, nested.shows);
    nested.lab.cloud.tell(message("file_create", &value));
    nested.arrives("Shows/film.mkv")?;
    nested.goes("Films/film.mkv")?;
    assert_eq!(
        nested.listed(),
        BTreeMap::from([
            (0, 1),
            (nested.media, 1),
            (nested.films, 1),
            (nested.shows, 2)
        ])
    );
    Ok(())
}

#[test]
fn a_missing_child_requires_a_full_check_without_reporting_the_pair_missing() -> io::Result<()> {
    let nested = Nested::new()?;
    let cloud = &nested.lab.cloud;
    let id = nested.film(nested.films);
    cloud.library(|library| {
        library.remove(nested.films)?;
        library.file(nested.shows, "new.mkv", 1000);
        Ok::<_, io::Error>(())
    })?;
    cloud.tell(message("file_delete", &format!(r#"{{"id":{id}}}"#)));
    wait("the surviving folder was not checked", || {
        let snapshot = nested.daemon.call(Command::Snapshot)?;
        assert_eq!(snapshot.problems, 0, "{:?}", snapshot.warning);
        Ok(nested.local.join("Shows/new.mkv").exists())
    })?;
    assert_eq!(
        nested.listed(),
        BTreeMap::from([(0, 1), (nested.media, 1), (nested.shows, 1)])
    );
    Ok(())
}

#[test]
fn a_moved_pair_root_requires_a_full_check_even_for_a_child_hint() -> io::Result<()> {
    let nested = Nested::new()?;
    let (above, id) = nested.lab.cloud.library(|library| {
        let above = library.folder(0, "Elsewhere");
        library.move_to(nested.media, above)?;
        Ok::<_, io::Error>((above, library.file(nested.shows, "after.mkv", 1000)))
    })?;
    let value = format!(r#"{{"id":{id},"parent_id":{}}}"#, nested.shows);
    nested.lab.cloud.tell(message("file_create", &value));
    nested.arrives("Shows/after.mkv")?;
    assert_eq!(
        nested.listed(),
        BTreeMap::from([
            (0, 1),
            (above, 1),
            (nested.media, 1),
            (nested.films, 1),
            (nested.shows, 2)
        ])
    );
    Ok(())
}
