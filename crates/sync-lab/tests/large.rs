//! Folders at their limits. Small limits stand in for the shipped ones.
#![cfg(any(target_os = "macos", target_os = "linux"))]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use std::{fs, io, thread};
use sync_client::{Answer, Command, Found, Pair, Problem, Reason, Refusal, State};
use sync_lab::installed::{Answer as Output, answer, wait};
use sync_lab::{ACCOUNT, Daemon, Lab, Library};

const DAEMON: &str = env!("CARGO_BIN_EXE_lab-daemon");
const CLI: &str = env!("CARGO_BIN_EXE_lab-cli");
const EVERY: Duration = Duration::from_millis(300);
/// Items and folders of a new folder pair, then of a synced one.
const LIMITS: [usize; 4] = [10, 3, 20, 3];
const STOPPED: &str = "Stopped, too large. Run \"putio-sync problems\".";
const ADD: &str = "Then Sync continues by itself. To sync what you moved, add the new folder. It must fit the limits of \"putio-sync add\".";
const STAYS: &str = "Files that are here stay, but no new files arrive.";

struct Case {
    lab: Lab,
    films: u64,
    music: u64,
    home: PathBuf,
}

impl Case {
    /// The folders Films and Music.
    fn new(limits: [usize; 4], fill: impl FnOnce(&mut Library, u64)) -> io::Result<Self> {
        let mut library = Library::new(31);
        let films = library.folder(0, "Films");
        let music = library.folder(0, "Music");
        fill(&mut library, films);
        let mut lab = Lab::new(DAEMON, library)?;
        lab.downloads = Some((4, EVERY));
        lab.limits = Some(limits);
        let home = lab.local("home")?;
        Ok(Self {
            lab,
            films,
            music,
            home,
        })
    }

    fn start(&self) -> io::Result<Daemon> {
        self.lab.headless(&self.lab.cloud.token())
    }

    /// Both pairs, with every file here.
    fn synced(&self) -> io::Result<Daemon> {
        let daemon = self.start()?;
        for (remote, name) in [(self.films, "Films"), (self.music, "Music")] {
            apply(&daemon, remote, &self.home.join(name))?;
        }
        up_to_date(&daemon, "Films")?;
        Ok(daemon)
    }

    fn put(&self, folder: u64, names: impl IntoIterator<Item = String>) -> Vec<u64> {
        self.lab.cloud.library(|library| {
            let names = names.into_iter();
            names.map(|name| library.file(folder, name, 5)).collect()
        })
    }

    fn remove(&self, id: u64) -> io::Result<()> {
        self.lab.cloud.library(|library| library.remove(id))
    }

    /// Music still gets new files.
    fn others_go_on(&self, name: &str) {
        self.put(self.music, [name.to_owned()]);
        let file = self.home.join("Music").join(name);
        until("the other folder stopped", || file.exists());
    }

    fn run(&self, args: &[&str]) -> io::Result<Output> {
        let mut process = std::process::Command::new(CLI);
        let process = process.arg("--profile").arg(self.lab.profile());
        let process = process.args(args).env_clear();
        let process = process.stdin(std::process::Stdio::null());
        let process = process.stdout(std::process::Stdio::piped());
        answer(process.stderr(std::process::Stdio::piped()).spawn()?)
    }

    fn cli(&self, command: &str) -> io::Result<String> {
        let Output { code, out, err } = self.run(&[command])?;
        assert_eq!((code, err.as_str()), (Some(0), ""), "{out}");
        Ok(out)
    }

    /// Write these download-only pairs to the settings file, and run `apply`.
    fn edit(&self, pairs: &[(&str, &str, u64)]) -> io::Result<Output> {
        self.write_pairs(pairs)?;
        self.run(&["apply", "--yes"])
    }

    fn write_pairs(&self, pairs: &[(&str, &str, u64)]) -> io::Result<()> {
        let mut text = "download_limit_kib = 1048576\n".to_owned();
        for (name, local, remote) in pairs {
            let local = self.home.join(local);
            text += &format!(
                "[folders.{ACCOUNT}.pairs.{name}]\nlocal = {local:?}\nremote = {remote}\nmode = 'download'\n"
            );
        }
        fs::write(self.lab.profile().join("config.toml"), text)
    }

    /// `apply` accepts these pairs, and the text has this line.
    fn accepts(&self, pairs: &[(&str, &str, u64)], line: &str) -> io::Result<()> {
        let Output { code, out, err } = self.edit(pairs)?;
        assert_eq!((code, err.as_str()), (Some(0), ""), "{out}");
        assert!(out.contains(line) && out.contains("\nApplied."), "{out}");
        Ok(())
    }

    /// `apply` refuses these pairs with exactly this text.
    fn refuses(&self, pairs: &[(&str, &str, u64)], text: &str) -> io::Result<()> {
        let Output { code, out, err } = self.edit(pairs)?;
        assert_eq!((code, out.as_str()), (Some(1), ""), "{err}");
        assert_eq!(err.trim_end(), text);
        Ok(())
    }

    /// Wait until Films says that it stopped, and check every word of it. It had some problems
    /// before.
    fn stops(&self, daemon: &Daemon, before: u64, text: &str) -> io::Result<()> {
        let stopped = pair(daemon, "Films", |pair| {
            assert_eq!(pair.too_large, pair.problems > before, "{pair:?}");
            pair.too_large
        })?;
        assert_eq!(stopped.state, Some(State::Unavailable), "{stopped:?}");
        let found = problems(daemon)?;
        assert_eq!(found.len() as u64, before + 1, "{found:?}");
        let problem = &found[0];
        assert_eq!(problem.text, text);
        assert!(problem.again.is_some());
        let shown = self.cli("status")?;
        assert!(shown.contains(&format!("Films   {STOPPED}\n")), "{shown}");
        assert!(shown.contains("Music   "), "{shown}");
        let shown = self.cli("problems")?;
        assert!(shown.contains(text), "{shown}");
        Ok(())
    }
}

fn names(range: std::ops::Range<usize>) -> impl Iterator<Item = String> {
    range.map(|at| format!("{at:05}.mkv"))
}

fn until(what: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(40);
    while !done() {
        assert!(Instant::now() < deadline, "{what}");
        thread::sleep(Duration::from_millis(20));
    }
}

fn ask(daemon: &Daemon, remote: u64, local: &Path) -> io::Result<Answer> {
    let (account, local) = (ACCOUNT, local.to_owned());
    let command = Command::Add {
        account,
        remote,
        local,
    };
    let answer = daemon.call(command)?.answer;
    answer.ok_or_else(|| io::Error::other("The daemon gave no answer."))
}

fn apply(daemon: &Daemon, remote: u64, local: &Path) -> io::Result<()> {
    let Answer::Add(added) = ask(daemon, remote, local)? else {
        return Err(io::Error::other("The folder was refused."));
    };
    daemon.call(Command::Apply { token: added.token }).map(drop)
}

fn pair(daemon: &Daemon, name: &str, done: impl Fn(&Pair) -> bool) -> io::Result<Pair> {
    let deadline = Instant::now() + Duration::from_secs(40);
    loop {
        let snapshot = daemon.call(Command::Snapshot)?;
        let pairs = snapshot.folders.into_iter().flat_map(|all| all.pairs);
        let pair = pairs.into_iter().find(|pair| pair.name == name);
        if let Some(pair) = pair.clone().filter(|pair| done(pair)) {
            return Ok(pair);
        }
        assert!(Instant::now() < deadline, "{pair:?} {:?}", snapshot.warning);
        thread::sleep(Duration::from_millis(10));
    }
}

fn up_to_date(daemon: &Daemon, name: &str) -> io::Result<Pair> {
    pair(daemon, name, |pair| {
        assert!(!pair.too_large, "{pair:?}");
        pair.state == Some(State::UpToDate)
    })
}

/// Wait for a file, while the folder never stops.
fn arrives(daemon: &Daemon, name: &str, file: &Path) -> io::Result<()> {
    pair(daemon, name, |pair| {
        assert!(!pair.too_large, "{pair:?}");
        file.exists()
    })
    .map(drop)
}

fn problems(daemon: &Daemon) -> io::Result<Vec<Problem>> {
    let seen = daemon.call(Command::Problems { account: ACCOUNT })?;
    let list = seen.folders.and_then(|folders| folders.problems);
    Ok(list.map(|list| list.items).unwrap_or_default())
}

/// Every file below a folder with its bytes.
fn contents(folder: &Path) -> io::Result<BTreeMap<PathBuf, Vec<u8>>> {
    let mut found = BTreeMap::new();
    let mut pending = vec![folder.to_owned()];
    while let Some(next) = pending.pop() {
        for entry in fs::read_dir(next)? {
            let path = entry?.path();
            if path.is_dir() {
                pending.push(path);
            } else {
                found.insert(path.clone(), fs::read(path)?);
            }
        }
    }
    Ok(found)
}

#[test]
fn add_warns_at_four_fifths_of_the_limits_it_enforces() -> io::Result<()> {
    let case = Case::new(LIMITS, |library, films| {
        library.folder(films, "One");
        library.folder(films, "Two");
    })?;
    case.put(case.films, names(0..5));
    let here = case.home.join("Films");
    fs::create_dir(&here)?;
    for name in names(0..7) {
        fs::write(here.join(name), b"local")?;
    }
    let daemon = case.start()?;
    let preview = || {
        let Answer::Add(added) = ask(&daemon, case.films, &here)? else {
            return Err(io::Error::other("The folder was refused."));
        };
        Ok(added.warnings)
    };
    assert!(preview()?.is_empty());
    case.lab
        .cloud
        .library(|library| library.folder(case.films, "Three"));
    fs::create_dir(here.join("Eight"))?;
    assert_eq!(
        preview()?,
        [
            "On put.io: 8 items. The limit for add is 10.",
            "Here: 8 items. The limit for add is 10.",
            "On put.io: 3 folders. The limit for add is 3.",
        ]
    );
    Ok(())
}

#[test]
fn a_synced_folder_outgrows_the_limit_of_add_and_stops_only_above_its_own() -> io::Result<()> {
    let mut inside = 0;
    let case = Case::new(LIMITS, |library, films| {
        inside = library.folder(films, "Shows");
        library.folder(films, "Old");
    })?;
    let mut ids = case.put(inside, names(0..8));
    let daemon = case.start()?;
    let here = case.home.join("Films");
    let extra = case.put(inside, names(8..9));
    let refused = |answer| matches!(answer, Answer::Refused(Refusal::TooLarge { .. }));
    assert!(refused(ask(&daemon, case.films, &here)?), "11 items");
    case.remove(extra[0])?;
    drop(daemon);
    let daemon = case.synced()?;

    ids.extend(case.put(inside, names(8..18)));
    arrives(&daemon, "Films", &here.join("Shows/00017.mkv"))?;
    let all = up_to_date(&daemon, "Films")?.files.expect("counts");
    assert_eq!((all.total, all.here, all.deleted), (18, 18, 0));
    fs::write(here.join("Shows/00003.mkv"), "mine")?;
    fs::remove_file(here.join("Shows/00004.mkv"))?;
    pair(&daemon, "Films", |pair| {
        pair.problems == 1 && pair.files.is_some_and(|files| files.deleted == 1)
    })?;
    let before = contents(&here)?;

    // More than fit, so the listing ends before all of the known files.
    let more: Vec<_> = (0..30).map(|at| format!("-{at}.mkv")).collect();
    let more = case.put(case.films, more);
    let text = format!(
        "The put.io folder /Films has more than 20 items, so Sync stopped it. {STAYS} Move items out of it, on put.io and here. {ADD}"
    );
    pair(&daemon, "Films", |pair| {
        let files = pair.files.expect("counts");
        assert_eq!((files.total, files.deleted), (17, 1), "a cut listing");
        assert_eq!(pair.too_large, pair.problems > 1, "{pair:?}");
        pair.too_large
    })?;
    case.stops(&daemon, 1, &text)?;
    case.others_go_on("a.mp3");
    assert_eq!(contents(&here)?, before);

    drop(daemon);
    let daemon = case.start()?;
    case.stops(&daemon, 0, &text)?;
    case.others_go_on("b.mp3");
    assert_eq!(contents(&here)?, before);

    // A file that put.io removed stays here, and counts here.
    for id in more[1..].iter().chain(&ids[..1]) {
        case.remove(*id)?;
    }
    let new = here.join("-0.mkv");
    until("20 items stopped", || new.exists());
    pair(&daemon, "Films", |pair| {
        !pair.too_large && pair.state == Some(State::UpToDateWithProblems)
    })?;
    let mut after = contents(&here)?;
    after.remove(&new);
    assert_eq!(after, before);
    Ok(())
}

#[test]
fn a_folder_that_will_not_open_and_an_oversized_pair_resume_independently() -> io::Result<()> {
    for films_first in [false, true] {
        let case = Case::new(LIMITS, |_, _| ())?;
        let daemon = case.synced()?;
        let music = case.home.join("Music");
        up_to_date(&daemon, "Music")?;
        case.lab.hold(&music, 0)?;
        let song = case.put(case.music, ["song.mp3".into()])[0];
        let films = case.put(case.films, names(0..21));
        let advice = if cfg!(target_os = "macos") {
            "If macOS asks about \"sync-daemon\" on the screen, answer it. Otherwise check the drive or network share."
        } else {
            "Check the drive or network share."
        };
        let waiting = format!("{} does not open yet. {advice}", music.display());
        let large = format!(
            "The put.io folder /Films has more than 20 items, so Sync stopped it. {STAYS} Move items out of it, on put.io and here. {ADD}"
        );
        let movie = case.home.join("Films/00000.mkv");
        let track = music.join("song.mp3");
        let mut order = [
            ("Music", Reason::Unreadable, waiting, track, song),
            ("Films", Reason::CannotCheck, large, movie, films[0]),
        ];
        if films_first {
            order.reverse();
        }
        wait(
            "both pairs must pause",
            || Ok(problems(&daemon)?.len() == 2),
        )?;
        let mut held = order.as_slice();
        while let Some((name, _, _, file, id)) = held.first() {
            let found = problems(&daemon)?;
            assert_eq!(found.len(), held.len(), "{found:?}");
            for (pair, reason, text, file, _) in held {
                let problem = found.iter().find(|p| p.pair.as_deref() == Some(*pair));
                let problem = problem.unwrap_or_else(|| panic!("{pair}: {found:?}"));
                assert_eq!(&problem.reason, reason);
                assert_eq!(&problem.text, text);
                assert!(!file.try_exists()?, "{}", file.display());
            }
            if *name == "Music" {
                case.lab.release()?;
            } else {
                case.lab
                    .cloud
                    .library(|library| films[1..].iter().try_for_each(|&id| library.remove(id)))?;
            }
            wait(name, || file.try_exists())?;
            let expected = case.lab.cloud.library(|library| library.bytes(*id))?;
            assert_eq!(fs::read(file)?, expected);
            up_to_date(&daemon, name)?;
            held = &held[1..];
        }
        assert!(problems(&daemon)?.is_empty());
    }
    Ok(())
}

#[test]
fn a_folder_that_moves_out_continues_as_its_own_pair_without_a_download() -> io::Result<()> {
    for (what, limit, here_first) in [("items", 20, false), ("folders", 3, true)] {
        let mut parts = Vec::new();
        let case = Case::new(LIMITS, |library, films| {
            parts.extend(["A", "B"].map(|name| library.folder(films, name)));
        })?;
        let [part, other] = parts[..] else {
            panic!("two folders");
        };
        case.put(part, names(0..4));
        case.put(other, names(4..8));
        let daemon = case.synced()?;
        let here = case.home.join("Films");
        case.put(part, names(10..14));
        arrives(&daemon, "Films", &here.join("A/00013.mkv"))?;
        up_to_date(&daemon, "Films")?;
        if what == "items" {
            case.put(other, names(15..22));
        } else {
            case.lab.cloud.library(|library| {
                let inner = library.folder(part, "1");
                library.folder(inner, "2");
                library.file(other, "00020.mkv", 5);
            });
        }
        let text = format!(
            "The put.io folder /Films has more than {limit} {what}, so Sync stopped it. {STAYS} Move {what} out of it, on put.io and here. {ADD}"
        );
        case.stops(&daemon, 0, &text)?;

        let moved = case.home.join("A");
        let before = contents(&here.join("A"))?;
        if here_first {
            fs::rename(here.join("A"), &moved)?;
        }
        case.lab.cloud.library(|library| library.move_to(part, 0))?;
        if !here_first {
            fs::rename(here.join("A"), &moved)?;
        }
        let last = here.join("B/00020.mkv");
        until("the folder did not go on", || last.exists());
        up_to_date(&daemon, "Films")?;

        case.lab.cloud.take_requests();
        let answer = ask(&daemon, part, &moved)?;
        let Answer::Add(added) = answer else {
            panic!("{what}: {answer:?}");
        };
        assert_eq!((added.present.files, added.download.files), (8, 0));
        daemon.call(Command::Apply { token: added.token })?;
        up_to_date(&daemon, "A")?;
        let mut requests = case.lab.cloud.take_requests().into_iter();
        assert!(!requests.any(|line| line.contains("/download")), "{what}");
        for (path, bytes) in before {
            let name = path
                .strip_prefix(here.join("A"))
                .map_err(io::Error::other)?;
            assert_eq!(fs::read(moved.join(name))?, bytes, "{name:?}");
        }
        case.put(part, ["new.mkv".into()]);
        arrives(&daemon, "A", &moved.join("new.mkv"))?;
    }
    Ok(())
}

/// Nothing can move out of the whole account.
#[test]
fn a_whole_account_that_is_too_large_can_be_split() -> io::Result<()> {
    let case = Case::new(LIMITS, |_, _| ())?;
    let daemon = case.start()?;
    let here = case.home.join("all");
    case.put(case.films, names(0..7));
    let loose = case.put(0, ["loose.mkv".into()])[0];
    apply(&daemon, 0, &here)?;
    arrives(&daemon, "putio", &here.join("Films/00006.mkv"))?;
    up_to_date(&daemon, "putio")?;
    case.put(case.films, names(7..10));
    case.put(case.music, names(10..20));
    pair(&daemon, "putio", |pair| pair.too_large)?;
    let text = format!(
        "The put.io folder / has more than 20 items, so Sync stopped it. {STAYS} You can sync its folders one by one, but files directly in / then stop syncing. First divide any folder with more than 10 items on either side or 3 folders on put.io. Divide it the same way on put.io and here to avoid downloading files again. Then run \"putio-sync remove putio\" and add each folder at the place that it has here. Files that you deleted here can come back."
    );
    assert_eq!(problems(&daemon)?[0].text, text);

    let remove = Command::Remove {
        account: Some(ACCOUNT),
        name: "putio".into(),
    };
    let Some(Answer::Remove(removal)) = daemon.call(remove)?.answer else {
        panic!("not removed");
    };
    let token = removal.token;
    daemon.call(Command::Apply { token })?;
    let parts = [(case.films, "Films"), (case.music, "Music")];
    for ((part, name), last) in parts.into_iter().zip(["00009.mkv", "00019.mkv"]) {
        apply(&daemon, part, &here.join(name))?;
        arrives(&daemon, name, &here.join(name).join(last))?;
    }
    let old = fs::read(here.join("loose.mkv"))?;
    case.lab
        .cloud
        .library(|library| library.rewrite(loose, 7))?;
    case.put(case.music, ["a.mp3".into()]);
    arrives(&daemon, "Music", &here.join("Music/a.mp3"))?;
    assert_eq!(fs::read(here.join("loose.mkv"))?, old);
    Ok(())
}

#[test]
fn own_files_can_fill_a_folder_and_leave_it_again() -> io::Result<()> {
    let case = Case::new(LIMITS, |_, _| ())?;
    case.put(case.films, names(0..10));
    let daemon = case.start()?;
    let here = case.home.join("Films");
    fs::create_dir(&here)?;
    let own: Vec<_> = (0..11).map(|at| here.join(format!("{at}.txt"))).collect();
    for file in &own {
        fs::write(file, "mine")?;
    }
    let Answer::Refused(refusal) = ask(&daemon, case.films, &here)? else {
        panic!("11 local items were accepted");
    };
    let text = "Sync cannot use this local folder. There are more than 10 items here. Choose a smaller folder, or move files out of it.";
    assert_eq!(refusal.to_string(), text);
    fs::remove_file(&own[10])?;
    drop(daemon);
    let daemon = case.synced()?;
    assert_eq!(contents(&here)?.len(), 21, "20 items and the marker");

    fs::write(&own[10], "mine")?;
    let late = case.put(case.films, ["late.mkv".into()]);
    case.remove(late[0] - 1)?;
    let text = format!(
        "There are more than 20 items in {}, your own files included, so Sync stopped this folder. {STAYS} Move files that are not on put.io out of it. Then Sync continues by itself.",
        here.display()
    );
    case.stops(&daemon, 0, &text)?;
    // Sync checks put.io several times meanwhile.
    let end = Instant::now() + 6 * EVERY;
    while Instant::now() < end {
        pair(&daemon, "Films", |pair| {
            assert!(pair.too_large && pair.problems == 1, "{pair:?}");
            true
        })?;
    }
    case.others_go_on("a.mp3");
    assert!(!here.join("late.mkv").exists());
    assert_eq!(contents(&here)?.len(), 22);
    let aside = case.home.join("mine.txt");
    fs::rename(&own[10], &aside)?;
    fs::rename(&own[9], case.home.join("other.txt"))?;
    until("it did not go on", || here.join("late.mkv").exists());
    assert_eq!(fs::read(aside)?, b"mine");
    Ok(())
}

#[test]
fn browsing_names_the_folder_that_exceeds_the_limit() -> io::Result<()> {
    let case = Case::new(LIMITS, |_, _| ())?;
    let parent = case.lab.cloud.library(|library| {
        let other = library.folder(0, "Other");
        let parent = library.folder(other, "Shows");
        for index in 0..11 {
            library.folder(parent, format!("Season {index}"));
        }
        parent
    });
    let daemon = case.synced()?;
    let browse = || {
        daemon.call(Command::Browse {
            account: ACCOUNT,
            parent,
            after: None,
        })
    };
    let text = "The put.io folder /Other/Shows has more than 10 items.";
    assert_eq!(browse().unwrap_err().to_string(), text);
    case.lab
        .cloud
        .library(|library| library.grow(parent, 0, 1_000));
    assert_eq!(browse().unwrap_err().to_string(), text);
    Ok(())
}

#[test]
fn a_small_folder_inside_a_very_large_one_can_be_added() -> io::Result<()> {
    let mut ids = [0; 3];
    let case = Case::new([10, 3, 3_000, 3], |library, _| {
        ids[0] = library.folder(0, "Wide");
        library.grow(ids[0], 0, 2_500);
        ids[1] = library.folder(ids[0], "Small");
        ids[2] = library.file(ids[1], "a.mkv", 5);
    })?;
    let [wide, small, _] = ids;
    let daemon = case.synced()?;
    let find = || {
        let path = "/Wide/Small".into();
        daemon.call(Command::Find { path })
    };
    let Some(Answer::Found(Found::Folder { id, .. })) = find()?.answer else {
        panic!("not found");
    };
    assert_eq!(id, small);
    let here = case.home.join("Small");
    apply(&daemon, small, &here)?;
    arrives(&daemon, "Small", &here.join("a.mkv"))?;

    case.lab
        .cloud
        .library(|library| library.grow(wide, 0, 2_000));
    case.lab.cloud.take_requests();
    let error = find().unwrap_err().to_string();
    assert_eq!(
        error,
        "The put.io folder /Wide has more than 3,000 items directly in it, so Sync cannot find a folder there. On put.io, move some of these items into another folder."
    );
    let pages = case.lab.cloud.take_requests();
    let pages = pages.iter().filter(|line| line.contains("list/continue"));
    assert!(pages.count() <= 2 * 3, "a search has no end");
    let stopped = pair(&daemon, "Small", |pair| pair.too_large)?;
    assert_eq!(stopped.problems, 1);
    let text = format!(
        "The put.io folder /Wide has more than 3,000 items directly in it, so Sync cannot find this folder there. {STAYS} On put.io, move some of these items into another folder. Then Sync continues by itself."
    );
    assert_eq!(problems(&daemon)?[0].text, text);

    apply(
        &daemon,
        case.lab.cloud.library(|library| library.folder(0, "New")),
        &case.home.join("New"),
    )?;
    up_to_date(&daemon, "New")?;

    drop(daemon);
    let daemon = case.start()?;
    case.others_go_on("a.mp3");
    pair(&daemon, "Small", |pair| pair.too_large)?;
    assert_eq!(fs::read(here.join("a.mkv"))?.len(), 5);
    Ok(())
}

fn swap() -> io::Result<(Case, Daemon, u64)> {
    let mut kept = 0;
    let mut case = Case::new(LIMITS, |library, _| {
        kept = library.folder(0, "Books");
    })?;
    case.lab.downloads = None;
    let daemon = case.start()?;
    for (name, id) in [
        ("Films", case.films),
        ("Music", case.music),
        ("Books", kept),
    ] {
        apply(&daemon, id, &case.home.join(name))?;
    }
    case.put(kept, names(0..21));
    Ok((case, daemon, kept))
}

fn swapped(case: &Case, kept: u64) -> [(&'static str, &'static str, u64); 3] {
    [
        ("Films", "Films", case.music),
        ("Music", "Music", case.films),
        ("Books", "Books", kept),
    ]
}

#[test]
fn an_already_paired_remote_is_refused_before_listing() -> io::Result<()> {
    let (case, daemon, _) = swap()?;
    case.put(case.films, names(0..11));
    let other = case.home.join("other");
    case.lab.cloud.take_requests();
    let answer = ask(&daemon, case.films, &other)?;
    let pair = "Films".to_owned();
    assert_eq!(answer, Answer::Refused(Refusal::RemoteOverlap { pair }));
    let requests = case.lab.cloud.take_requests();
    assert!(requests.is_empty(), "{requests:?}");
    let args = ["add", "/Films", &other.to_string_lossy(), "--yes"];
    let Output { code, out, err } = case.run(&args)?;
    assert_eq!((code, out.as_str()), (Some(1), ""), "{err}");
    assert_eq!(
        err,
        "This put.io folder is inside the one of Films, or holds it.\n"
    );
    let requests = case.lab.cloud.take_requests();
    assert!(!requests.iter().any(|line| line.contains("parent_id=-1")));
    assert!(!other.exists());
    Ok(())
}

#[test]
fn a_moved_folder_waits_before_listing_in_review() -> io::Result<()> {
    let (case, daemon, moved) = moved_pair()?;
    case.lab.hold(&moved, 0)?;
    case.lab.cloud.take_requests();
    let answer = daemon.call(Command::Review)?.answer;
    let requests = case.lab.cloud.take_requests();
    case.lab.release()?;
    assert!(waiting_for_move(answer.as_ref(), &moved), "{answer:?}");
    assert!(requests.is_empty(), "{requests:?}");
    apply_released_move(&daemon, &moved)
}

fn moved_pair() -> io::Result<(Case, Daemon, PathBuf)> {
    let (case, daemon, kept) = swap()?;
    case.put(case.films, names(0..11));
    let moved = case.home.join("moved");
    fs::rename(case.home.join("Films"), &moved)?;
    case.write_pairs(&[
        ("Films", "moved", case.films),
        ("Music", "Music", case.music),
        ("Books", "Books", kept),
    ])?;
    Ok((case, daemon, moved))
}

fn waiting_for_move(answer: Option<&Answer>, moved: &Path) -> bool {
    matches!(
        answer,
        Some(Answer::Refused(Refusal::Pair { name, reason }))
            if name == "Films"
                && matches!(reason.as_ref(), Refusal::Waiting { path, .. } if path == moved)
    )
}

fn apply_released_move(daemon: &Daemon, moved: &Path) -> io::Result<()> {
    wait("the released folder still waits", || {
        let answer = daemon.call(Command::Review)?.answer;
        if waiting_for_move(answer.as_ref(), moved) {
            return Ok(false);
        }
        daemon.call(confirm_move(answer))?;
        Ok(true)
    })
}

fn confirm_move(answer: Option<Answer>) -> Command {
    let Some(Answer::Review(review)) = answer else {
        panic!("{answer:?}");
    };
    Command::Apply {
        token: review.token,
    }
}

#[test]
fn a_moved_folder_waits_before_listing_at_confirmation() -> io::Result<()> {
    let (case, daemon, moved) = moved_pair()?;
    let command = confirm_move(daemon.call(Command::Review)?.answer);
    case.lab.hold(&moved, 0)?;
    case.lab.cloud.take_requests();
    let error = daemon.call(command.clone()).unwrap_err().to_string();
    let requests = case.lab.cloud.take_requests();
    case.lab.release()?;
    let wait = format!("Films: {} does not open yet.", moved.display());
    assert!(error.starts_with(&wait), "{error}");
    assert!(requests.is_empty(), "{requests:?}");
    let expired = daemon.call(command).unwrap_err().to_string();
    assert!(expired.starts_with("Preview expired."), "{expired}");
    apply_released_move(&daemon, &moved)
}

#[test]
fn only_the_moved_folder_keeps_its_limit_even_when_the_marker_is_copied() -> io::Result<()> {
    let (case, _daemon, kept) = swap()?;
    case.put(case.films, names(0..11));
    let moved = case.home.join("moved");
    fs::rename(case.home.join("Films"), &moved)?;
    let copy = case.home.join("copy");
    fs::create_dir(&copy)?;
    for entry in fs::read_dir(&moved)? {
        let entry = entry?;
        fs::copy(entry.path(), copy.join(entry.file_name()))?;
    }
    assert!(copy.join(".putio-sync-root").is_file());
    let mut pairs = [
        ("Films", "copy", case.films),
        ("Music", "Music", case.music),
        ("Books", "Books", kept),
    ];
    case.refuses(
        &pairs,
        "Films: The put.io folder /Films has more than 10 items. Choose a smaller one, or move items out of it on put.io.",
    )?;
    pairs[0].1 = "moved";
    case.accepts(&pairs, "Changed: Films")
}

#[test]
fn swap_limits_the_new_remote_folder() -> io::Result<()> {
    let (case, _daemon, kept) = swap()?;
    case.put(case.films, names(0..11));
    let text = "Music: The put.io folder /Films has more than 10 items. Choose a smaller one, or move items out of it on put.io.";
    let mut pairs = swapped(&case, kept);
    case.refuses(&pairs, text)?;
    pairs[1].1 = "different";
    case.refuses(&pairs, text)
}

#[test]
fn swap_limits_the_local_folder() -> io::Result<()> {
    let (case, _daemon, kept) = swap()?;
    for name in names(0..11) {
        fs::write(case.home.join("Films").join(name), b"local")?;
    }
    let text = "Films: Sync cannot use this local folder. There are more than 10 items here. Choose a smaller folder, or move files out of it.";
    let mut pairs = swapped(&case, kept);
    case.refuses(&pairs, text)?;
    fs::rename(case.home.join("Films"), case.home.join("moved"))?;
    pairs[0].1 = "moved";
    case.refuses(&pairs, text)
}

#[test]
fn swap_rechecks_both_limits_at_confirmation() -> io::Result<()> {
    let (case, daemon, kept) = swap()?;
    let here = case.home.join("Films");
    for name in names(0..10) {
        fs::write(here.join(name), b"local")?;
    }
    case.put(case.films, names(0..10));
    let pairs = swapped(&case, kept);
    case.write_pairs(&pairs)?;
    let preview = || {
        let Some(Answer::Review(review)) = daemon.call(Command::Review)?.answer else {
            panic!("swap refused at the limit");
        };
        assert_eq!(review.changed.len(), 2);
        Ok::<_, io::Error>(Command::Apply {
            token: review.token,
        })
    };
    let command = preview()?;
    let extra = case.put(case.films, names(10..11));
    let remote = daemon.call(command).unwrap_err().to_string();
    case.remove(extra[0])?;
    let command = preview()?;
    fs::write(here.join("extra"), b"local")?;
    let local = daemon.call(command).unwrap_err().to_string();
    fs::remove_file(here.join("extra"))?;
    case.accepts(&pairs, "Changed: Music")?;
    assert!(
        remote.contains("/Films has more than 10 items")
            && local.contains("more than 10 items here"),
        "remote: {remote}, local: {local}"
    );
    Ok(())
}

#[test]
fn apply_keeps_a_grown_folder_and_limits_every_new_one() -> io::Result<()> {
    let mut others = Vec::new();
    let case = Case::new(LIMITS, |library, _| {
        for (name, files) in [("Big", 11), ("One", 10), ("Two", 10)] {
            let folder = library.folder(0, name);
            library.grow(folder, 0, files);
            others.push(folder);
        }
    })?;
    let [big, one, two] = others[..] else {
        panic!("three folders");
    };
    let (films, music) = (case.films, case.music);
    let daemon = case.synced()?;
    case.put(films, names(0..10));
    let mut last = case.put(films, names(10..18));
    arrives(&daemon, "Films", &case.home.join("Films/00017.mkv"))?;
    up_to_date(&daemon, "Films")?;

    let kept = ("Music", "Music", music);
    let help = "Choose a smaller one, or move items out of it on put.io.";
    let above =
        |name: &str| format!("{name}: The put.io folder /Big has more than 10 items. {help}");
    let old = ("Films", "Films", films);
    case.refuses(&[old, kept, ("new", "new", big)], &above("new"))?;
    case.refuses(&[("Films", "Films", big), kept], &above("Films"))?;
    case.refuses(
        &[("Films", "Films", one), kept],
        "Films: Sync cannot use this local folder. There are more than 10 items here. Choose a smaller folder, or move files out of it.",
    )?;

    // Another name, then another place for the same files, then both beside new pairs.
    case.accepts(
        &[("cinema", "Films", films), kept],
        "Here already: 18 files",
    )?;
    last.extend(case.put(films, names(18..19)));
    arrives(&daemon, "cinema", &case.home.join("Films/00018.mkv"))?;
    fs::rename(case.home.join("Films"), case.home.join("moved"))?;
    let moved = ("cinema", "moved", films);
    case.accepts(&[moved, kept], "Here already: 19 files")?;
    last.extend(case.put(films, names(19..20)));
    arrives(&daemon, "cinema", &case.home.join("moved/00019.mkv"))?;
    let grown = ("films", "moved", films);
    let pairs = [grown, kept, ("one", "one", one), ("two", "two", two)];
    case.accepts(&pairs, "Here already: 20 files")?;
    for (name, _, _) in &pairs[2..] {
        up_to_date(&daemon, name)?;
        assert_eq!(
            contents(&case.home.join(name))?.len(),
            11,
            "10 and the marker"
        );
    }

    // Above its own limit, it keeps its name, and every other change still works.
    last.extend(case.put(films, names(20..21)));
    pair(&daemon, "films", |pair| pair.too_large)?;
    let before = contents(&case.home.join("moved"))?;
    case.refuses(
        &[moved, kept],
        &format!("cinema: The put.io folder /Films has more than 20 items. {help}"),
    )?;
    case.accepts(&[grown, ("songs", "Music", music)], "New: songs")?;
    case.others_go_on("late.mp3");
    pair(&daemon, "films", |pair| pair.too_large)?;
    assert_eq!(contents(&case.home.join("moved"))?, before);
    // It is gone in both places, so that 20 items stay.
    case.remove(last[0])?;
    fs::remove_file(case.home.join("moved/00010.mkv"))?;
    let file = case.home.join("moved/00020.mkv");
    until("it did not go on", || file.exists());
    pair(&daemon, "films", |pair| {
        !pair.too_large && pair.state == Some(State::UpToDate)
    })?;
    Ok(())
}

/// put.io ends such a listing after its pages, before Sync counts one item.
#[test]
fn a_folder_with_more_pages_than_its_limit_never_looks_empty() -> io::Result<()> {
    let case = Case::new([10, 3, 3_000, 3], |_, _| ())?;
    case.put(case.films, names(0..3));
    let daemon = case.synced()?;
    let before = contents(&case.home.join("Films"))?;
    case.lab
        .cloud
        .library(|library| library.grow(case.films, 0, 4_500));
    pair(&daemon, "Films", |pair| {
        let files = pair.files.expect("counts");
        assert_eq!((files.total, files.here), (3, 3), "an empty listing");
        pair.too_large
    })?;
    let found = problems(&daemon)?;
    assert_eq!(found.len(), 1, "{found:?}");
    let start = "The put.io folder /Films has more than 3,000 items, so Sync stopped it.";
    assert!(found[0].text.starts_with(start), "{found:?}");
    case.others_go_on("a.mp3");
    assert_eq!(contents(&case.home.join("Films"))?, before);

    drop(daemon);
    let daemon = case.start()?;
    pair(&daemon, "Films", |pair| {
        assert_ne!(pair.state, Some(State::UpToDate), "{pair:?}");
        pair.too_large
    })?;
    Ok(())
}
