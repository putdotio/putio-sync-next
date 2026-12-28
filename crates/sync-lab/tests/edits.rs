//! What Sync does when the user edits `config.toml`.
#![cfg(any(target_os = "macos", target_os = "linux"))]

use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command as Process, Stdio};
use std::time::{Duration, Instant, SystemTime};
use std::{fs, io, thread};
use sync_client::{Command, State};
use sync_lab::installed::{Answer, answer, done};
use sync_lab::{Daemon, Lab, Library, Link, meter};

const DAEMON: &str = env!("CARGO_BIN_EXE_lab-daemon");
const CLI: &str = env!("CARGO_BIN_EXE_lab-cli");
const HOUR: Duration = Duration::from_secs(3600);
const OFTEN: Duration = Duration::from_millis(300);
const FOLDERS: &str = "config.toml has folder changes. Sync keeps the old settings until you run \"putio-sync apply\".";
const UNUSABLE: &str = "Sync cannot use config.toml and keeps the old settings. ";
const CONFLICT: &str = "A command and an edit saved config.toml at the same moment. Sync keeps the old settings. Put the text that you want in config.toml, then remove config.pending.";
const LIMIT: &str = "download_limit_kib = 90000";

struct Case {
    lab: Lab,
    local: PathBuf,
    films: u64,
    shows: u64,
}

impl Case {
    /// One folder pair whose files already arrived.
    fn new(files: usize, every: Duration) -> io::Result<(Self, Daemon)> {
        Self::new_in(&std::env::temp_dir(), files, every)
    }

    fn new_in(parent: &Path, files: usize, every: Duration) -> io::Result<(Self, Daemon)> {
        let mut library = Library::new(31);
        let films = library.folder(0, "Films");
        let shows = library.folder(0, "Shows");
        library.file(shows, "show.mkv", 1_000);
        for at in 0..files {
            library.file(films, format!("{at}.mkv"), 1_000);
        }
        let mut lab = Lab::new_in(parent, DAEMON, library)?;
        lab.downloads = Some((2, every));
        lab.cloud.set_name("altay");
        let local = lab.local("films")?;
        let case = Self {
            lab,
            local,
            films,
            shows,
        };
        let daemon = case.start()?;
        daemon.pair("films", &case.local, films)?;
        case.settle(&daemon)?;
        Ok((case, daemon))
    }

    fn start(&self) -> io::Result<Daemon> {
        self.lab.headless(&self.lab.cloud.token())
    }

    fn config(&self) -> PathBuf {
        self.lab.profile().join("config.toml")
    }

    fn text(&self) -> io::Result<String> {
        fs::read_to_string(self.config())
    }

    /// The last settings that Sync took. Reading them is no client command.
    fn taken(&self) -> String {
        fs::read_to_string(self.lab.profile().join("sync.db")).unwrap_or_default()
    }

    fn arrive(&self, name: &str) -> u64 {
        let film = |library: &mut Library| library.file(self.films, name, 1_000);
        self.lab.cloud.library(film)
    }

    fn has(&self, name: &str) -> bool {
        self.local.join(name).exists()
    }

    fn cli(&self, args: &[&str]) -> io::Result<Answer> {
        let mut command = Process::new(CLI);
        command.arg("--profile").arg(self.lab.profile()).args(args);
        let command = command.env_clear().stdin(Stdio::null());
        answer(
            command
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()?,
        )
    }

    fn settle(&self, daemon: &Daemon) -> io::Result<()> {
        until("settled", || {
            let seen = daemon.call(Command::Snapshot)?;
            let pairs = seen.folders.map(|folders| folders.pairs);
            Ok(pairs
                .is_some_and(|pairs| pairs.iter().all(|pair| pair.state == Some(State::UpToDate))))
        })
    }

    fn status(&self, wanted: &str) -> io::Result<()> {
        let mut last = None;
        let result = until(wanted, || {
            let now = self.cli(&["status"])?;
            let same = now == done(wanted);
            last = Some(now);
            Ok(same)
        });
        assert!(result.is_ok(), "{last:?}, not {wanted:?}");
        Ok(())
    }
}

fn until(what: &str, mut ready: impl FnMut() -> io::Result<bool>) -> io::Result<()> {
    let end = Instant::now() + Duration::from_secs(20);
    while !ready()? {
        if Instant::now() >= end {
            return Err(io::Error::other(format!("Never: {what}")));
        }
        thread::sleep(Duration::from_millis(20));
    }
    Ok(())
}

fn refused(error: &str) -> Answer {
    Answer {
        code: Some(1),
        out: String::new(),
        err: format!("{error}\n"),
    }
}

/// The first text with another one in its place.
fn with(text: &str, from: &str, to: &str) -> String {
    assert_eq!(text.matches(from).count(), 1, "{from} in {text}");
    text.replace(from, to)
}

fn limited(text: &str) -> String {
    let old = text.lines().find(|line| line.starts_with("download_limit"));
    with(text, old.expect("a limit"), LIMIT)
}

/// Every edit that Sync must not use, with what it says about it.
fn waiting(case: &Case, text: &str) -> io::Result<Vec<(&'static str, Option<String>, String)>> {
    let here = |name: &str| case.local.with_file_name(name);
    fs::create_dir(here("shows"))?;
    fs::create_dir(here("other"))?;
    fs::write(here("other").join("0.mkv"), "mine")?;
    let local = format!("{:?}", case.local);
    let remote = format!("remote = {}", case.films);
    let first = text.lines().next().expect("a line");
    let more = format!(
        "{text}\n[folders.7.pairs.shows]\nlocal = {:?}\nremote = {}\nmode = 'download'\n",
        here("shows"),
        case.shows
    );
    let missing = "config.toml is missing. Sync keeps the old settings. Run \"putio-sync apply\" to write it back.".to_owned();
    let folders = |name, text| (name, Some(text), FOLDERS.to_owned());
    let unusable = |name, text, why: &str| (name, Some(text), format!("{UNUSABLE}{why}"));
    let last = text.lines().count() + 1;
    let limit = "Set download_limit_kib to an integer from 1 to 1048576.";
    Ok(vec![
        folders("a new pair", more),
        folders("a removed pair", format!("{first}\n")),
        folders("a new name", with(text, "pairs.films", "pairs.cinema")),
        folders(
            "another local folder",
            with(text, &local, &format!("{:?}", here("other"))),
        ),
        folders(
            "a missing local folder",
            with(text, &local, &format!("{:?}", here("nowhere"))),
        ),
        folders(
            "another put.io folder",
            with(text, &remote, &format!("remote = {}", case.shows)),
        ),
        folders("two ways", with(text, "download'", "two-way'")),
        folders(
            "a folder change with a limit",
            limited(&with(text, "pairs.films", "pairs.cinema")),
        ),
        unusable(
            "an unknown pair key",
            format!("{text}paused = true\n"),
            "films: \"paused\" is not a setting.",
        ),
        unusable(
            "an unknown key",
            format!("# mine\nspeed = 3\n{text}"),
            "Line 2: \"speed\" is not a setting.",
        ),
        unusable(
            "broken",
            format!("{text}exclude = [\n"),
            &format!("Line {last}: this is not valid TOML."),
        ),
        unusable(
            "a wrong limit",
            with(text, first, "download_limit_kib = 0"),
            limit,
        ),
        unusable("empty", String::new(), limit),
        ("deleted", None, missing),
    ])
}

fn save(case: &Case, text: Option<&String>) -> io::Result<()> {
    match text {
        Some(text) => fs::write(case.config(), text),
        None => fs::remove_file(case.config()),
    }
}

#[test]
fn an_edit_never_stops_downloads_and_says_what_waits() -> io::Result<()> {
    let (case, daemon) = Case::new(1, OFTEN)?;
    let text = case.text()?.replace("\"download\"", "'download'");
    fs::write(case.config(), &text)?;
    daemon.call(Command::Snapshot)?;
    let taken = case.taken();
    let more = case.local.with_file_name("more");
    let more = more.to_str().expect("a path");
    let mut files = 1;
    for (name, edit, notice) in waiting(&case, &text)? {
        println!("{name}");
        save(&case, edit.as_ref())?;
        let file = format!("{name}.mkv");
        case.arrive(&file);
        until(name, || Ok(case.has(&file)))?;
        files += 1;
        let shown = |all: &str| format!("films   {all}\n{notice}\nSigned in as altay.\n");
        case.status(&shown(&format!("{files} files, up to date")))?;
        assert_eq!(case.cli(&["problems"])?, done(&format!("{notice}\n")));
        for command in ["status", "problems"] {
            let json = case.cli(&[command, "--json"])?.out;
            let json: serde_json::Value = serde_json::from_str(&json)?;
            assert_eq!(json["message"], *notice, "{command}");
            assert_ne!(json["problems"], serde_json::Value::Null);
        }

        assert_eq!(
            case.cli(&["plan", "films"])?,
            done("No changes for films.\n")
        );
        for action in ["pause", "resume", "retry"] {
            let answer = case.cli(&["folders", action, "films"])?;
            assert_eq!(answer.code, Some(0), "{action} {answer:?}");
        }
        let revision = daemon.call(Command::Snapshot)?.revision.to_string();
        for args in [
            &["add", "/Shows", more, "--yes"][..],
            &["remove", "films", "--yes"],
            &["set-limit", "50", &revision],
        ] {
            assert_eq!(case.cli(args)?, refused(&notice), "{args:?}");
        }
        assert_eq!(case.text().ok(), edit, "the file of the user");
        assert!(!Path::new(more).exists());
        // What Sync knows changed only by the pause.
        let settings = |text: &str| text.split_once('\n').map(|(_, rest)| rest.to_owned());
        fs::write(case.config(), &text)?;
        case.status(
            &shown(&format!("{files} files, up to date")).replace(&format!("{notice}\n"), ""),
        )?;
        assert_eq!(settings(&case.taken()), settings(&taken));
    }
    assert_eq!(
        fs::read(case.local.with_file_name("other").join("0.mkv"))?,
        b"mine"
    );
    assert_eq!(fs::read_dir(case.local.with_file_name("shows"))?.count(), 0);
    assert_eq!(case.lab.cloud.take_unexpected(), [""; 0]);
    Ok(())
}

#[test]
fn a_harmless_edit_applies_without_a_command() -> io::Result<()> {
    let (case, daemon) = Case::new(2, HOUR)?;
    let text = case.text()?;
    let account = |text: &str| {
        let pairs = "[folders.7.pairs.films]";
        with(
            text,
            pairs,
            &format!("[folders.7]\nexclude = ['b*']\n{pairs}"),
        )
    };
    for (name, edit) in [
        ("a comment", format!("# mine\n{text}")),
        ("the limit", limited(&text)),
        ("the limit of a pair", format!("{text}{LIMIT}\n")),
        ("a pattern of a pair", format!("{text}exclude = ['a*']\n")),
        ("a pattern of an account", account(&text)),
    ] {
        let start = Instant::now();
        fs::write(case.config(), &edit)?;
        let saved = serde_json::to_string(&edit)?;
        until(name, || Ok(case.taken().contains(&saved)))?;
        let took = start.elapsed();
        assert!(took < Duration::from_secs(4), "{name} took {took:?}");
        assert_eq!(case.text()?, edit);
    }
    case.settle(&daemon)?;
    // A command that needs the settings does not wait for the second look.
    fs::write(case.config(), limited(&text))?;
    let list = case.cli(&["folders"])?.out;
    assert!(list.contains("Download limit: 90000 "), "{list}");
    fs::write(case.config(), format!("{text}exclude = ['0.mkv']\n"))?;
    let plan = case.cli(&["plan", "films"])?;
    assert_eq!(plan, done("No changes for films.\n"));
    case.status("films   1 file, up to date\nSigned in as altay.\n")?;
    Ok(())
}

/// The size of the largest unfinished file below the private and the local folder.
fn partial(case: &Case) -> io::Result<u64> {
    let (mut largest, mut left) = (0, vec![case.lab.profile(), case.local.clone()]);
    while let Some(dir) = left.pop() {
        for entry in fs::read_dir(dir)?.flatten() {
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if meta.is_dir() {
                left.push(entry.path());
            } else if !entry.file_name().to_string_lossy().contains("sqlite") {
                largest = largest.max(meta.len());
            }
        }
    }
    Ok(largest)
}

#[test]
fn a_pattern_stops_its_running_download_until_it_is_gone() -> io::Result<()> {
    const SIZE: u64 = 8_000_000;
    for account in [false, true] {
        let (case, _daemon) = Case::new(1, OFTEN)?;
        let text = case.text()?;
        let excluded = match account {
            false => format!("{text}exclude = ['big*']\n"),
            true => with(
                &text,
                "[folders.7.pairs.films]",
                "[folders.7]\nexclude = ['big*']\n[folders.7.pairs.films]",
            ),
        };
        // The file needs about ten seconds.
        case.lab.cloud.set_link(Link {
            delay: Duration::ZERO,
            pace: Duration::from_millis(20),
        });
        let big = |library: &mut Library| library.file(case.films, "big.mkv", SIZE);
        case.lab.cloud.library(big);
        until("the transfer runs", || {
            Ok(partial(&case)? > 1_000_000 && case.lab.cloud.open() == 1)
        })?;
        fs::write(case.config(), excluded)?;
        let start = Instant::now();
        until("the transfer ends", || Ok(case.lab.cloud.open() == 0))?;
        let took = start.elapsed();
        assert!(took < Duration::from_secs(4), "{account} took {took:?}");
        until("no partial file", || Ok(partial(&case)? < 1_000_000))?;
        case.status("films   1 file, up to date\nSigned in as altay.\n")?;
        assert_eq!(case.cli(&["problems"])?, done("No problems.\n"));
        case.lab.cloud.set_link(Link::default());
        case.arrive("next.mkv");
        until("another file", || Ok(case.has("next.mkv")))?;
        assert!(!case.has("big.mkv"));

        fs::write(case.config(), &text)?;
        until("the file", || Ok(case.has("big.mkv")))?;
        assert_eq!(fs::metadata(case.local.join("big.mkv"))?.len(), SIZE);
        case.status("films   3 files, up to date\nSigned in as altay.\n")?;
    }
    Ok(())
}

/// With a worker for each file, Sync always has a file to start or to record, on every machine.
#[test]
fn an_edit_applies_while_many_small_files_arrive() -> io::Result<()> {
    const FILES: usize = 1_500;
    let mut library = Library::new(31);
    let films = library.folder(0, "Films");
    for at in 0..FILES {
        library.file(films, format!("n{at}.mkv"), 1_000);
    }
    let mut lab = Lab::new(DAEMON, library)?;
    lab.downloads = Some((FILES, HOUR));
    let local = lab.local("films")?;
    let case = Case {
        lab,
        local,
        films,
        shows: 0,
    };
    let daemon = case.start()?;
    daemon.pair("films", &case.local, films)?;
    let text = case.text()?;
    let count = || fs::read_dir(&case.local).map_or(0, Iterator::count);
    until("the queue runs", || Ok(count() > 5))?;
    fs::write(case.config(), format!("{text}exclude = ['n*']\n"))?;
    until("taken", || Ok(case.taken().contains("n*")))?;
    case.settle(&daemon)?;
    let here = count();
    assert!(here < 1_000, "{here} files arrived");
    Ok(())
}

fn unsaved(case: &Case, help: &str) -> String {
    let help = help.replace("PATH", &format!("{:?}", case.lab.profile()));
    format!("Sync cannot save your change of config.toml and keeps the old settings. {help}")
}

#[test]
fn an_edit_that_sync_cannot_save_is_named_and_tried_again() -> io::Result<()> {
    let (case, _daemon) = Case::new(1, OFTEN)?;
    let text = case.text()?;
    let block = case.lab.profile().join("sync.db.new");
    fs::create_dir(&block)?;
    fs::write(case.config(), format!("{text}exclude = ['a*']\n"))?;
    // macOS and Linux refuse to delete a folder as a file with different errors.
    let help = match cfg!(target_os = "macos") {
        true => "Restore write access to PATH.",
        false => "Check the folder PATH and its drive.",
    };
    let notice = unsaved(&case, help);
    case.status(&format!(
        "films   1 file, up to date\n{notice}\nSigned in as altay.\n"
    ))?;
    assert_eq!(case.cli(&["problems"])?, done(&format!("{notice}\n")));
    fs::remove_dir(&block)?;
    // Clients that ask often cause no write.
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(5) {
        assert!(case.cli(&["status"])?.out.contains(&notice));
        thread::sleep(Duration::from_millis(100));
    }
    until("taken", || Ok(case.taken().contains("a*")))?;
    case.status("films   1 file, up to date\nSigned in as altay.\n")?;
    assert_eq!(case.cli(&["problems"])?, done("No problems.\n"));
    case.arrive("a.mkv");
    case.arrive("next.mkv");
    until("next.mkv", || Ok(case.has("next.mkv")))?;
    assert!(!case.has("a.mkv"));

    // A command tries at once.
    fs::create_dir(&block)?;
    fs::write(case.config(), &text)?;
    until("named", || Ok(case.cli(&["status"])?.out.contains(&notice)))?;
    fs::remove_dir(&block)?;
    assert_eq!(case.cli(&["folders", "retry", "films"])?.code, Some(0));
    assert!(!case.taken().contains("a*"));
    Ok(())
}

/// Without a free file descriptor, Sync sees that the file changed, but cannot open it.
#[cfg(target_os = "linux")]
#[test]
fn an_edit_that_sync_cannot_read_for_a_moment_is_tried_again() -> io::Result<()> {
    let (case, daemon) = Case::new(1, HOUR)?;
    let text = case.text()?;
    case.settle(&daemon)?;
    let files = |limit: libc::rlim_t| {
        let pid = libc::pid_t::try_from(daemon.id()).expect("a process ID");
        let mut old = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        let kind = libc::RLIMIT_NOFILE;
        // SAFETY: the structure lives through both calls.
        let result = unsafe {
            let read = libc::prlimit(pid, kind, std::ptr::null(), &raw mut old);
            let before = old.rlim_cur;
            old.rlim_cur = limit;
            let set = libc::prlimit(pid, kind, &raw const old, std::ptr::null_mut());
            (read | set == 0).then_some(before)
        };
        result.ok_or_else(io::Error::last_os_error)
    };
    let before = files(0)?;
    fs::write(case.config(), format!("{text}exclude = ['a*']\n"))?;
    thread::sleep(Duration::from_secs(4));
    files(before)?;
    let notice = "Sync cannot read config.toml at the moment and keeps the old settings. It tries again by itself.\n";
    let status = case.cli(&["status"])?.out;
    assert!(status.contains(notice), "{status}");
    assert_eq!(case.cli(&["problems"])?, done(notice));
    until("taken", || Ok(case.taken().contains("a*")))?;
    case.status("films   1 file, up to date\nSigned in as altay.\n")
}

#[test]
#[ignore = "needs SYNC_LAB_SMALL_DRIVE, an empty drive of 4 MiB"]
fn an_edit_on_a_full_drive_waits_for_space() -> io::Result<()> {
    let drive = std::env::var_os("SYNC_LAB_SMALL_DRIVE").ok_or(io::ErrorKind::NotFound)?;
    let (case, daemon) = Case::new_in(Path::new(&drive), 1, OFTEN)?;
    let text = case.text()?;
    let filler = case.local.with_file_name("filler");
    let mut file = fs::File::create(&filler)?;
    while io::Write::write_all(&mut file, &[1; 512]).is_ok() {}
    drop(file);
    fs::write(case.config(), format!("{text}exclude = ['big*']\n"))?;
    let notice = unsaved(&case, "Free up space on the drive with PATH.");
    until("named", || Ok(case.cli(&["status"])?.out.contains(&notice)))?;
    assert!(case.cli(&["problems"])?.out.contains(&notice));
    fs::remove_file(&filler)?;
    until("taken", || Ok(case.taken().contains("big*")))?;
    case.arrive("big.mkv");
    case.arrive("next.mkv");
    until("next.mkv", || Ok(case.has("next.mkv")))?;
    assert!(!case.has("big.mkv"));
    case.status("films   2 files, up to date\nSigned in as altay.\n")?;
    drop(daemon);
    Ok(())
}

/// An app asks for the state all the time, and an editor saves in two steps.
#[test]
fn a_client_that_asks_often_takes_no_half_saved_file() -> io::Result<()> {
    let (case, daemon) = Case::new(1, OFTEN)?;
    let text = case.text()?;
    let full = format!("{text}exclude = ['a*']\n");
    fs::write(case.config(), &full)?;
    until("taken", || Ok(case.taken().contains("a*")))?;
    case.arrive("a.mkv");
    let revision = daemon.call(Command::Snapshot)?.revision;
    for _ in 0..20 {
        fs::write(case.config(), &text)?;
        for _ in 0..10 {
            assert_eq!(daemon.call(Command::Snapshot)?.revision, revision);
            assert_eq!(case.cli(&["problems"])?, done("No problems.\n"));
        }
        fs::write(case.config(), &full)?;
        thread::sleep(Duration::from_millis(50));
    }
    assert!(!case.has("a.mkv"));
    // A pause right after an edit takes it, and does not call it a conflict.
    fs::write(case.config(), limited(&text))?;
    let paused = case.cli(&["folders", "pause", "films"])?;
    assert_eq!(paused.code, Some(0), "{paused:?}");
    assert_eq!(daemon.call(Command::Snapshot)?.download_limit_kib, 90_000);
    Ok(())
}

#[test]
fn an_excluded_file_belongs_to_the_user() -> io::Result<()> {
    let (case, daemon) = Case::new(4, OFTEN)?;
    let text = case.text()?;
    fs::write(case.config(), format!("{text}exclude = ['[012].mkv']\n"))?;
    let one = "films   1 file, up to date\nSigned in as altay.\n";
    case.status(one)?;
    for name in ["0.mkv", "1.mkv", "2.mkv"] {
        assert!(case.has(name), "{name} stays");
    }
    fs::write(case.local.join("0.mkv"), "mine")?;
    fs::remove_file(case.local.join("1.mkv"))?;
    for round in 0..3 {
        case.arrive(&format!("late {round}.mkv"));
        until("a late file", || Ok(case.has(&format!("late {round}.mkv"))))?;
    }
    case.status("films   4 files, up to date\nSigned in as altay.\n")?;
    assert_eq!(case.cli(&["problems"])?, done("No problems.\n"));
    assert_eq!(
        case.cli(&["plan", "films"])?,
        done("No changes for films.\n")
    );
    assert_eq!(fs::read(case.local.join("0.mkv"))?, b"mine");
    assert!(!case.has("1.mkv"));

    fs::write(case.config(), &text)?;
    until("taken", || Ok(!case.taken().contains("[012]")))?;
    let held = "films   5 of 6 files, 1 held back\nProblems: 1. Run \"putio-sync problems\".\n";
    case.status(&format!("{held}Signed in as altay.\n"))?;
    let plan = case.cli(&["plan", "films"])?.out;
    assert!(plan.contains("Conflict   0.mkv"), "{plan}");
    let (_, deleted) = plan.split_once("Deleted here").expect("a deleted file");
    assert!(deleted.contains("1.mkv"), "{plan}");
    assert_eq!(fs::read(case.local.join("0.mkv"))?, b"mine");
    assert!(!case.has("1.mkv"), "a deleted file came back");
    drop(daemon);
    Ok(())
}

#[test]
fn a_nested_exclusion_keeps_both_copies_across_a_restart() -> io::Result<()> {
    let (case, daemon) = Case::new(1, OFTEN)?;
    let text = case.text()?;
    let (feature, extras, film) = case.lab.cloud.library(|library| {
        let feature = library.folder(case.films, "Feature");
        let extras = library.folder(feature, "Extras");
        (feature, extras, library.file(extras, "first.mkv", 1_000))
    });
    let first = Path::new("Feature/Extras/first.mkv");
    let local = case.local.join(first);
    let remote = |path: &Path, id| {
        case.lab.cloud.library(|library| {
            assert_eq!(library.tree(case.films)[path], id);
            library.bytes(id)
        })
    };
    let original = remote(first, film)?;
    until("first.mkv", || local.try_exists())?;
    case.settle(&daemon)?;
    let inode = local.metadata()?.ino();
    let intact = || -> io::Result<()> {
        assert_eq!(local.metadata()?.ino(), inode);
        assert_eq!(fs::read(&local)?, original);
        assert_eq!(remote(first, film)?, original);
        Ok(())
    };
    intact()?;
    fs::write(
        case.config(),
        format!("{text}exclude = ['Feature/Extras/**']\n"),
    )?;
    case.status("films   1 file, up to date\nSigned in as altay.\n")?;
    intact()?;
    daemon.kill()?;

    let late = case
        .lab
        .cloud
        .library(|library| library.file(extras, "late.mkv", 500));
    let second = Path::new("Feature/Extras/late.mkv");
    let expected = remote(second, late)?;
    let nested = case.local.join(second);
    case.lab.cloud.take_requests();
    let daemon = case.start()?;
    // Sync asks for Feature only after it has read the listing of Films.
    let list = format!("GET /v2/files/list?parent_id={feature}&");
    until("listing Feature after restart", || {
        let requests = case.lab.cloud.take_requests();
        Ok(requests.iter().any(|line| line.starts_with(&list)))
    })?;
    let settled = |files: &str| {
        let line = format!("films   {files}, up to date\n");
        until(&line, || Ok(case.cli(&["status"])?.out.starts_with(&line)))
    };
    settled("1 file")?;
    case.arrive("outside.mkv");
    until("outside.mkv", || Ok(case.has("outside.mkv")))?;
    settled("2 files")?;
    assert!(!nested.try_exists()?);
    assert_eq!(remote(second, late)?, expected);
    intact()?;

    fs::write(case.config(), text)?;
    until("late.mkv", || nested.try_exists())?;
    case.settle(&daemon)?;
    assert_eq!(fs::read(nested)?, expected);
    assert_eq!(remote(second, late)?, expected);
    assert_eq!(
        case.cli(&["plan", "films"])?,
        done("No changes for films.\n")
    );
    intact()
}

#[test]
fn a_half_saved_file_changes_no_folder_and_the_next_look_repairs_the_rest() -> io::Result<()> {
    let (case, _daemon) = Case::new(1, OFTEN)?;
    let text = case.text()?;
    let full = format!("{text}exclude = [\n  'a*',\n  'b*',\n]\n");
    fs::write(case.config(), &full)?;
    until("taken", || Ok(case.taken().contains("b*")))?;
    case.arrive("a.mkv");
    case.arrive("b.mkv");

    // A save in two steps, faster than two looks.
    for end in (0..full.len()).step_by(7).chain([text.len(); 14]) {
        let step = Duration::from_millis(if end == text.len() { 400 } else { 30 });
        fs::write(case.config(), &full[..end])?;
        thread::sleep(step);
        assert!(case.taken().contains("b*"), "{end}");
        fs::write(case.config(), &full)?;
        thread::sleep(step);
    }
    // The first part alone names no folder, or no pattern. It stays longer than two looks.
    let first = text.lines().next().expect("a line");
    for (half, taken) in [(format!("{first}\n"), false), (text.clone(), true)] {
        fs::write(case.config(), &half)?;
        thread::sleep(Duration::from_secs(3));
        assert_eq!(case.has("a.mkv"), taken);
        let status = case.cli(&["status"])?.out;
        assert_eq!(status.contains(FOLDERS), !taken, "{status}");
        assert!(status.starts_with("films "), "{status}");
        fs::write(case.config(), &full)?;
        until("repaired", || Ok(case.taken().contains("b*")))?;
    }
    case.arrive("a late one.mkv");
    case.arrive("late.mkv");
    until("a late file", || Ok(case.has("late.mkv")))?;
    case.status("films   2 files, up to date\nSigned in as altay.\n")?;
    assert!(!case.has("a late one.mkv"));
    // A file that arrived meanwhile stays, as every excluded file does.
    assert!(case.has("a.mkv"));
    Ok(())
}

#[test]
fn a_restart_goes_on_with_the_last_settings() -> io::Result<()> {
    let (case, mut daemon) = Case::new(1, OFTEN)?;
    let text = case.text()?.replace("\"download\"", "'download'");
    fs::write(case.config(), &text)?;
    daemon.call(Command::Snapshot)?;
    for (round, (name, edit, notice)) in waiting(&case, &text)?.into_iter().enumerate() {
        println!("{name}");
        let stop = round % 2 == 1;
        if stop {
            daemon.call(Command::Stop)?;
        }
        daemon.kill()?;
        save(&case, edit.as_ref())?;
        let file = format!("{name}.mkv");
        case.arrive(&file);
        daemon = case.start()?;
        if stop {
            daemon.call(Command::Start)?;
        }
        until(name, || Ok(case.has(&file)))?;
        let files = round + 2;
        let shown = format!("films   {files} files, up to date\n{notice}\nSigned in as altay.\n");
        until(name, || {
            let status = case.cli(&["status"])?.out;
            Ok(status.replace("Signed in.", "Signed in as altay.") == shown)
        })?;
        assert_eq!(case.text().ok(), edit);
        fs::write(case.config(), &text)?;
    }
    // An edit while Sync is off applies without a command.
    daemon.kill()?;
    fs::write(case.config(), format!("{text}exclude = ['a*']\n"))?;
    case.arrive("a.mkv");
    case.arrive("last.mkv");
    let daemon = case.start()?;
    until("last.mkv", || Ok(case.has("last.mkv")))?;
    case.settle(&daemon)?;
    assert!(!case.has("a.mkv"));
    Ok(())
}

#[test]
fn a_kept_edit_beside_the_settings_never_stops_downloads() -> io::Result<()> {
    let (case, daemon) = Case::new(1, OFTEN)?;
    let text = case.text()?;
    let pending = case.lab.profile().join("config.pending");
    let mine = format!("{text}exclude = ['a*']\n");
    fs::write(case.config(), limited(&text))?;
    fs::write(&pending, &mine)?;
    case.arrive("one.mkv");
    until("one.mkv", || Ok(case.has("one.mkv")))?;
    let shown = format!("films   2 files, up to date\n{CONFLICT}\nSigned in as altay.\n");
    case.status(&shown)?;
    assert_eq!(case.cli(&["problems"])?, done(&format!("{CONFLICT}\n")));
    assert_eq!(case.cli(&["remove", "films", "--yes"])?, refused(CONFLICT));

    daemon.kill()?;
    let _daemon = case.start()?;
    case.arrive("two.mkv");
    until("two.mkv", || Ok(case.has("two.mkv")))?;
    assert_eq!(fs::read_to_string(&pending)?, mine);
    assert_eq!(case.text()?, limited(&text));
    fs::rename(&pending, case.config())?;
    until("taken", || Ok(case.taken().contains("a*")))?;
    case.arrive("a.mkv");
    case.arrive("three.mkv");
    until("three.mkv", || Ok(case.has("three.mkv")))?;
    assert!(!case.has("a.mkv"));
    Ok(())
}

#[test]
fn each_advice_works_as_printed() -> io::Result<()> {
    let (case, _daemon) = Case::new(1, HOUR)?;
    let text = case.text()?;
    let more = case.local.with_file_name("more");
    let first = text.lines().next().expect("a line");
    let follow = || -> io::Result<String> {
        let mut advice = None;
        until("a command", || {
            let status = case.cli(&["status"])?.out;
            let rest = status.split("\"putio-sync ").nth(1);
            advice = rest.and_then(|rest| Some(rest.split('"').next()?.to_owned()));
            Ok(advice.is_some())
        })?;
        let answer = case.cli(&[advice.as_deref().expect("a command"), "--yes"])?;
        assert_eq!(answer.code, Some(0), "{answer:?}");
        Ok(answer.out)
    };
    let shows = format!(
        "{first} # mine\n[folders.7.pairs.shows]\nlocal = {more:?}\nremote = {}\nmode = 'download'\n",
        case.shows
    );
    fs::write(case.config(), &shows)?;
    let shown = follow()?;
    assert!(shown.contains("New: shows\n") && shown.contains("Removed: films\n"));
    until("shows", || Ok(more.join("show.mkv").exists()))?;
    fs::remove_file(case.config())?;
    follow()?;
    assert_eq!(case.text()?, shows);
    case.status("shows   1 file, up to date\nSigned in as altay.\n")
}

#[test]
fn an_expired_preview_says_so_while_sync_is_stopped() -> io::Result<()> {
    let (case, daemon) = Case::new(1, OFTEN)?;
    let text = case.text()?;
    daemon.call(Command::Stop)?;
    let remove = || {
        let answer = daemon.call(Command::Remove {
            account: None,
            name: "films".into(),
        })?;
        let Some(sync_client::Answer::Remove(removal)) = answer.answer else {
            panic!("{answer:?}");
        };
        Ok::<_, io::Error>(removal.token)
    };
    let token = remove()?;
    fs::write(case.config(), format!("{text}# mine\n"))?;
    until("taken", || Ok(case.taken().contains("# mine")))?;
    let error = daemon.call(Command::Apply { token }).unwrap_err();
    assert!(
        error.to_string().starts_with(sync_client::EXPIRED),
        "{error}"
    );
    assert!(case.text()?.contains("pairs.films"));
    let token = remove()?;
    daemon.call(Command::Apply { token })?;
    assert!(!case.text()?.contains("pairs.films"));
    Ok(())
}

/// A command that writes the file, and an edit at the same moment.
#[test]
fn a_command_never_writes_over_an_edit() -> io::Result<()> {
    let (case, daemon) = Case::new(1, HOUR)?;
    let text = case.text()?;
    let pending = case.lab.profile().join("config.pending");
    let mut conflicts = 0;
    for round in 0..200_u32 {
        let revision = daemon.call(Command::Snapshot)?.revision;
        let edit = format!("# edit {round}\n{text}");
        let new = case.lab.profile().join("editor");
        let kib = 5_000 + round;
        thread::scope(|scope| {
            scope.spawn(|| daemon.call(Command::SetLimit { revision, kib }));
            thread::sleep(Duration::from_micros(u64::from(round % 100) * 150));
            fs::write(&new, &edit)?;
            fs::rename(&new, case.config())
        })?;
        let kept = fs::read_to_string(&pending).ok();
        if kept.is_some() {
            assert_eq!(kept.as_ref(), Some(&edit));
            fs::rename(&pending, case.config())?;
            conflicts += 1;
        }
        assert_eq!(case.text()?, edit);
    }
    println!("{conflicts} edits were kept in config.pending");
    Ok(())
}

#[test]
fn an_idle_sync_writes_nothing() -> io::Result<()> {
    type Seen = Vec<(PathBuf, u64, u64, i64, i64)>;
    let (case, _daemon) = Case::new(2, HOUR)?;
    let profile = case.lab.profile();
    let seen = || -> io::Result<Seen> {
        let mut all = vec![profile.clone(), case.local.clone()];
        for folder in [&profile, &case.local] {
            for entry in fs::read_dir(folder)? {
                all.push(entry?.path());
            }
        }
        all.sort();
        let one = |path: PathBuf| {
            let meta = fs::symlink_metadata(&path)?;
            Ok((
                path,
                meta.ino(),
                meta.len(),
                meta.ctime(),
                meta.ctime_nsec(),
            ))
        };
        all.into_iter().map(one).collect()
    };
    for notice in [false, true] {
        if notice {
            fs::write(case.config(), "broken")?;
        }
        thread::sleep(Duration::from_secs(3));
        let before = (seen()?, meter::read(&case.lab.meter())?.allocations);
        let start = SystemTime::now();
        thread::sleep(Duration::from_secs(6));
        assert_eq!(seen()?, before.0, "a write since {start:?}");
        let after = meter::read(&case.lab.meter())?.allocations;
        assert_eq!(after, before.1, "allocations of an idle daemon");
    }
    assert_eq!(case.lab.cloud.take_unexpected(), [""; 0]);
    Ok(())
}

#[test]
fn a_queue_goes_on_during_an_edit() -> io::Result<()> {
    let (case, _daemon) = Case::new(1, OFTEN)?;
    let text = case.text()?;
    case.lab.cloud.set_link(Link {
        delay: Duration::from_millis(400),
        pace: Duration::ZERO,
    });
    let count = || fs::read_dir(&case.local).map_or(0, Iterator::count);
    let start = count();
    for at in 0..12 {
        case.arrive(&format!("queued {at}.mkv"));
    }
    until("the first files", || Ok(count() > start + 1))?;
    fs::write(case.config(), format!("{text}exclude = [\n"))?;
    let left = 12 - (count() - start);
    until("the whole queue", || Ok(count() == start + 12))?;
    println!("{left} files after the edit");
    assert!(left > 2, "{left}");
    Ok(())
}
