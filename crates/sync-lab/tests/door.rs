#![cfg(any(target_os = "macos", target_os = "linux"))]
//! Folders whose open does not come back, as while macOS asks the user or a network share hangs.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Child, Command as Process, Stdio};
use std::time::{Duration, Instant, SystemTime};
use std::{fs, io, thread};
use sync_client::{Addition, Answer, Command, NOT_OPEN, Problem, Reason, Refusal, Snapshot};
use sync_lab::installed::{answer, wait};
use sync_lab::{ACCOUNT, Daemon, Lab, Library, Link};

const DAEMON: &str = env!("CARGO_BIN_EXE_lab-daemon");
const CLI: &str = env!("CARGO_BIN_EXE_lab-cli");
/// One second for the open, and time for a busy machine.
const SOON: Duration = Duration::from_secs(5);

/// Every reply comes soon, also when it is a refusal.
fn call(daemon: &Daemon, command: Command) -> io::Result<Snapshot> {
    let start = Instant::now();
    let reply = daemon.call(command.clone());
    assert!(start.elapsed() < SOON, "{command:?}: {:?}", start.elapsed());
    reply
}

fn problems(daemon: &Daemon) -> io::Result<Vec<Problem>> {
    let folders = call(daemon, Command::Problems { account: ACCOUNT })?.folders;
    Ok(folders
        .and_then(|all| all.problems)
        .map_or(Vec::new(), |list| list.items))
}

/// The pairs that wait. Apart from files that the user changed, nothing else may be wrong.
fn waiting(daemon: &Daemon) -> io::Result<Vec<String>> {
    let found = problems(daemon)?.into_iter();
    let found = found.filter(|problem| problem.reason != Reason::OwnVersion);
    let found = found.map(|problem| {
        assert_eq!(problem.reason, Reason::Unreadable, "{problem:?}");
        assert!(problem.text.contains(NOT_OPEN), "{problem:?}");
        problem.pair.expect("a pair")
    });
    Ok(found.collect())
}

fn retry(daemon: &Daemon, name: &str) -> io::Result<()> {
    let (account, name) = (ACCOUNT, name.into());
    call(daemon, Command::Retry { account, name }).map(drop)
}

/// `None` while a folder waits.
fn add(daemon: &Daemon, remote: u64, local: &Path) -> io::Result<Option<Addition>> {
    let (account, local) = (ACCOUNT, local.to_owned());
    let command = Command::Add {
        account,
        remote,
        local,
    };
    match call(daemon, command)?.answer {
        Some(Answer::Add(added)) => Ok(Some(added)),
        Some(Answer::Refused(Refusal::Waiting { .. })) => Ok(None),
        Some(Answer::Refused(Refusal::Pair { name, reason })) => {
            assert_eq!(name, "films");
            assert!(matches!(*reason, Refusal::Waiting { .. }), "{reason:?}");
            Ok(None)
        }
        other => panic!("{other:?}"),
    }
}

fn apply(daemon: &Daemon, token: String) -> io::Result<()> {
    call(daemon, Command::Apply { token }).map(drop)
}

fn remove(daemon: &Daemon, name: &str) -> io::Result<()> {
    let (account, name) = (Some(ACCOUNT), name.into());
    match call(daemon, Command::Remove { account, name })?.answer {
        Some(Answer::Remove(removal)) => apply(daemon, removal.token),
        other => panic!("{other:?}"),
    }
}

/// Every file and folder here with its bytes.
fn tree(folder: &Path) -> io::Result<BTreeMap<PathBuf, Vec<u8>>> {
    let mut found = BTreeMap::new();
    for entry in fs::read_dir(folder)? {
        let path = entry?.path();
        if path.is_dir() {
            found.extend(tree(&path)?);
            found.insert(path, Vec::new());
        } else if path.is_file() {
            found.insert(path.clone(), fs::read(path)?);
        }
    }
    Ok(found)
}

fn stages(lab: &Lab, larger_than: u64) -> io::Result<Vec<PathBuf>> {
    let mut found = Vec::new();
    for entry in fs::read_dir(lab.profile())? {
        let entry = entry?;
        let path = entry.path();
        if path.extension().is_some_and(|end| end == "stage") {
            let meta = entry.metadata()?;
            if meta.is_file() && meta.len() > larger_than {
                found.push(path);
            }
        }
    }
    Ok(found)
}

fn here(path: &Path) -> io::Result<()> {
    wait(&format!("no {}", path.display()), || Ok(path.exists()))
}

fn client(lab: &Lab, args: &[&str]) -> io::Result<Child> {
    let mut command = Process::new(CLI);
    let command = command.arg("--profile").arg(lab.profile()).args(args);
    let command = command.env_clear().env("HOME", lab.profile());
    let command = command.stdin(Stdio::null()).stdout(Stdio::piped());
    command.stderr(Stdio::piped()).spawn()
}

#[test]
fn many_waiting_folders_pause_only_their_own_pairs() -> io::Result<()> {
    let mut library = Library::new(51);
    let names: Vec<String> = (0..12).map(|n| format!("p{n}")).collect();
    let remotes: Vec<u64> = names.iter().map(|name| library.folder(0, name)).collect();
    for remote in &remotes {
        library.file(*remote, "a.mkv", 1_000);
    }
    let mut lab = Lab::new(DAEMON, library)?;
    lab.downloads = Some((2, Duration::from_secs(3600)));
    let (asked, free) = (lab.local("asked")?, lab.local("free")?);
    let mut daemon = lab.headless(&lab.cloud.token())?;
    let mut locals = Vec::new();
    for (name, remote) in names.iter().zip(&remotes) {
        let parent = if name == "p0" { &free } else { &asked };
        let local = parent.join(name);
        let added = add(&daemon, *remote, &local)?.expect("an open folder");
        assert_eq!(&added.name, name);
        apply(&daemon, added.token)?;
        here(&local.join("a.mkv"))?;
        locals.push(local);
    }

    // The same wait again after a restart.
    for round in 0..2 {
        lab.hold(&asked, 0)?;
        if round == 1 {
            daemon.kill()?;
            daemon = lab.headless(&lab.cloud.token())?;
        }
        let new = format!("{round}.mkv");
        lab.cloud.library(|library| {
            for remote in &remotes {
                library.file(*remote, &new, 1_000);
            }
        });
        for name in &names {
            retry(&daemon, name)?;
        }
        wait("not every folder waits", || {
            Ok(waiting(&daemon)?.len() == 11)
        })?;
        here(&locals[0].join(&new))?;
        assert!(!waiting(&daemon)?.contains(&names[0]));
        let start = Instant::now();
        call(&daemon, Command::Snapshot)?;
        assert!(
            start.elapsed() < Duration::from_secs(1),
            "{:?}",
            start.elapsed()
        );

        if round == 1 {
            call(&daemon, Command::Stop)?;
            remove(&daemon, "p11")?;
            call(&daemon, Command::Start)?;
            wait("not every folder waits", || {
                Ok(waiting(&daemon)?.len() == 10)
            })?;
        }
        // The next try of one pair must be far away, so that only the opened folder can wake it.
        // A pair that has not failed yet names its hourly check instead.
        let mut late = None;
        for pause in [10, 18] {
            wait("the pairs try again too often", || {
                let now = SystemTime::now();
                let far = now + Duration::from_secs(pause)..now + Duration::from_secs(120);
                let mut found = problems(&daemon)?.into_iter();
                late =
                    found.find(|problem| problem.again.is_some_and(|again| far.contains(&again)));
                Ok(late.is_some())
            })?;
        }
        lab.release()?;
        let released = Instant::now();
        let late = late.and_then(|problem| problem.pair).expect("a pair");
        here(&asked.join(late).join(&new))?;
        let took = released.elapsed();
        assert!(took < Duration::from_secs(16), "{took:?}");
        for local in &locals[..11] {
            here(&local.join(&new))?;
        }
        wait("a problem stays", || Ok(problems(&daemon)?.is_empty()))?;
    }
    assert!(!locals[11].join("1.mkv").exists());
    Ok(())
}

/// Hold the folder after each number of opens, so that every one of them waits once.
#[test]
fn a_wait_at_any_open_never_looks_like_another_folder() -> io::Result<()> {
    let mut library = Library::new(52);
    let films = library.folder(0, "Films");
    for name in ["kept.mkv", "deleted.mkv", "edited.mkv"] {
        library.file(films, name, 1_000);
    }
    let mut lab = Lab::new(DAEMON, library)?;
    lab.downloads = Some((2, Duration::from_secs(3600)));
    let local = lab.local("films")?;
    let token = lab.cloud.token();
    let mut daemon = lab.headless(&token)?;
    daemon.pair("films", &local, films)?;
    for name in ["kept.mkv", "deleted.mkv", "edited.mkv"] {
        here(&local.join(name))?;
    }
    fs::remove_file(local.join("deleted.mkv"))?;
    fs::write(local.join("edited.mkv"), "mine")?;
    let half = lab
        .cloud
        .library(|library| library.file(films, "half.mkv", 9_000_000));
    lab.cloud.hold_file("half.mkv");
    retry(&daemon, "films")?;
    let stage = || stages(&lab, 0);
    wait("no half file", || Ok(stage()?.len() == 1))?;
    let (half_here, before) = (stage()?, tree(&local)?);

    let mut waits = 0;
    for after in 0.. {
        daemon.kill()?;
        lab.hold(&local, after)?;
        daemon = lab.headless(&token)?;
        let deadline = Instant::now() + Duration::from_millis(1_500);
        let mut waited = false;
        while !waited && Instant::now() < deadline {
            waited = !waiting(&daemon)?.is_empty();
            thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(tree(&local)?, before, "after {after} opens");
        assert_eq!(stage()?, half_here, "after {after} opens");
        lab.release()?;
        if !waited {
            break;
        }
        waits += 1;
    }
    assert!(waits > 3, "only {waits} opens");
    lab.cloud.hold_file("");
    retry(&daemon, "films")?;
    here(&local.join("half.mkv"))?;
    let bytes = lab.cloud.library(|library| library.bytes(half))?;
    assert_eq!(fs::read(local.join("half.mkv"))?, bytes);
    assert!(!local.join("deleted.mkv").exists());

    // The same folder again: its name and its deleted files must survive every wait.
    remove(&daemon, "films")?;
    let shown = |added: Addition| (added.name, added.create, added.present, added.skipped);
    let expected = shown(add(&daemon, films, &local)?.expect("an open folder"));
    assert_eq!(expected.0, "films");
    let config = lab.profile().join("config.toml");
    let (saved, before) = (fs::read(&config)?, tree(&local)?);
    let mut waits = 0;
    for after in 0.. {
        lab.hold(&local, after)?;
        let found = add(&daemon, films, &local)?;
        lab.release()?;
        assert_eq!(
            (fs::read(&config)?, tree(&local)?),
            (saved.clone(), before.clone())
        );
        if let Some(found) = found {
            assert_eq!(shown(found), expected, "after {after} opens");
            break;
        }
        waits += 1;
        wait("the folder does not open", || {
            Ok(add(&daemon, films, &local)?.is_some())
        })?;
    }
    assert!(waits > 3, "only {waits} opens");

    // Nor may a preview be applied halfway.
    for after in 0.. {
        let added = add(&daemon, films, &local)?.expect("an open folder");
        lab.hold(&local, after)?;
        let done = apply(&daemon, added.token);
        lab.release()?;
        match done {
            Ok(()) => break,
            Err(error) => assert!(error.to_string().contains(NOT_OPEN), "{after}: {error}"),
        }
        assert_eq!(
            (fs::read(&config)?, tree(&local)?),
            (saved.clone(), before.clone())
        );
        wait("the folder does not open", || {
            Ok(add(&daemon, films, &local)?.is_some())
        })?;
    }
    retry(&daemon, "films")?;
    wait("a folder still waits", || Ok(waiting(&daemon)?.is_empty()))?;
    assert_eq!(tree(&local)?, before);
    Ok(())
}

#[test]
fn a_file_that_finishes_during_the_wait_arrives_after_it() -> io::Result<()> {
    let mut library = Library::new(54);
    let films = library.folder(0, "Films");
    library.file(films, "a.mkv", 2_000_000);
    let mut lab = Lab::new(DAEMON, library)?;
    lab.downloads = Some((1, Duration::from_secs(3600)));
    lab.cloud.set_link(Link {
        delay: Duration::ZERO,
        pace: Duration::from_millis(20),
    });
    let local = lab.local("films")?;
    let daemon = lab.headless(&lab.cloud.token())?;
    daemon.pair("films", &local, films)?;
    wait("no download", || Ok(!stages(&lab, 100_000)?.is_empty()))?;
    lab.hold(&local, 0)?;
    wait("the folder does not wait", || {
        Ok(!waiting(&daemon)?.is_empty())
    })?;
    thread::sleep(Duration::from_secs(3));
    assert_eq!(waiting(&daemon)?, ["films"]);
    assert!(!local.join("a.mkv").exists());
    lab.release()?;
    here(&local.join("a.mkv"))?;
    wait("a problem stays", || Ok(problems(&daemon)?.is_empty()))
}

#[test]
fn a_slow_folder_goes_on_while_another_one_waits() -> io::Result<()> {
    let mut library = Library::new(56);
    let remotes = ["Slow", "Asked"].map(|name| library.folder(0, name));
    let mut lab = Lab::new(DAEMON, library)?;
    lab.downloads = Some((2, Duration::from_secs(3600)));
    let locals = [lab.local("Slow")?, lab.local("Asked")?];
    lab.slow = Some(locals[0].clone());
    let mut daemon = lab.headless(&lab.cloud.token())?;
    for (remote, local) in remotes.iter().zip(&locals) {
        let added = add(&daemon, *remote, local)?.expect("an open folder");
        apply(&daemon, added.token)?;
    }
    lab.hold(&locals[1], 0)?;
    for restart in [false, true] {
        if restart {
            daemon.kill()?;
            daemon = lab.headless(&lab.cloud.token())?;
        }
        let new = format!("{restart}.mkv");
        let add = |library: &mut Library| remotes.map(|remote| library.file(remote, &new, 1_000));
        lab.cloud.library(add);
        retry(&daemon, "Asked")?;
        wait("the folder does not wait", || {
            Ok(waiting(&daemon)?.contains(&"Asked".into()))
        })?;
        retry(&daemon, "Slow")?;
        here(&locals[0].join(&new))?;
        wait("the slow folder waits too", || {
            Ok(waiting(&daemon)? == ["Asked"])
        })?;
    }
    lab.release()
}

#[test]
fn a_file_name_cannot_make_add_wait_for_a_drive() -> io::Result<()> {
    let mut library = Library::new(54);
    library.folder(0, "Films");
    let lab = Lab::new(DAEMON, library)?;
    let file = lab.local("here")?.join("does not open yet.");
    fs::write(&file, "mine")?;
    let _daemon = lab.headless(&lab.cloud.token())?;
    let mut add = client(&lab, &["add", "/Films", file.to_str().unwrap(), "--yes"])?;
    let deadline = Instant::now() + Duration::from_secs(10);
    while add.try_wait()?.is_none() {
        if Instant::now() >= deadline {
            add.kill()?;
            panic!("add waited for a regular file: {:?}", answer(add)?);
        }
        thread::sleep(Duration::from_millis(10));
    }
    let refused = answer(add)?;
    assert_eq!(refused.code, Some(1), "{refused:?}");
    assert!(refused.err.contains("is not a folder"), "{refused:?}");
    assert!(!refused.out.contains("Waiting for"), "{refused:?}");
    assert_eq!(fs::read_to_string(file)?, "mine");
    Ok(())
}

#[test]
fn a_retained_pair_can_delay_both_previews() -> io::Result<()> {
    use std::io::{BufRead, BufReader};
    use std::sync::mpsc;

    for apply in [false, true] {
        let mut library = Library::new(55);
        let films = library.folder(0, "Films");
        let music = library.folder(0, "Music");
        let lab = Lab::new(DAEMON, library)?;
        let old = lab.local("old")?;
        let new = lab.local("new")?;
        let daemon = lab.headless(&lab.cloud.token())?;
        daemon.pair("films", &old, films)?;
        let config = lab.profile().join("config.toml");
        let add = ["add", "/Music", new.to_str().unwrap(), "--yes"];
        let args: &[&str] = if apply {
            let text = fs::read_to_string(&config)?;
            let extra = format!(
                "\n[folders.{ACCOUNT}.pairs.music]\nlocal = {new:?}\nremote = {music}\nmode = 'download'\n"
            );
            fs::write(&config, text + &extra)?;
            &["apply", "--yes"]
        } else {
            &add
        };
        let saved = fs::read(&config)?;
        lab.hold(&old, 0)?;
        let mut child = client(&lab, args)?;
        let stdout = child.stdout.take().unwrap();
        let (send, receive) = mpsc::channel();
        let reader = thread::spawn(move || {
            let mut lines = BufReader::new(stdout).lines();
            let _ = send.send(lines.next().transpose());
            lines.collect::<io::Result<Vec<_>>>()
        });
        let first = receive.recv_timeout(Duration::from_secs(10));
        let unchanged = fs::read(&config)?;
        lab.release()?;
        let done = answer(child)?;
        let rest = reader.join().unwrap()?;
        assert_eq!(done.code, Some(0), "{args:?}: {done:?}");
        assert_eq!(unchanged, saved);
        let expected = if cfg!(target_os = "macos") {
            "macOS may ask about \"sync-daemon\" on the screen. Waiting for your answer...".into()
        } else {
            format!(
                "films: {} does not open yet. Waiting for the drive or network share...",
                old.display()
            )
        };
        assert_eq!(first.unwrap()?, Some(expected));
        assert!(!rest.iter().any(|line| line.contains("Waiting for ")));
        assert!(fs::read_to_string(config)?.contains(new.to_str().unwrap()));
    }
    Ok(())
}

#[test]
fn add_and_apply_wait_and_go_on_by_themselves() -> io::Result<()> {
    let mut library = Library::new(53);
    for name in ["Films", "Music"] {
        let folder = library.folder(0, name);
        library.file(folder, "a.mkv", 1_000);
    }
    let mut lab = Lab::new(DAEMON, library)?;
    lab.downloads = Some((2, Duration::from_secs(3600)));
    let asked = lab.local("asked")?;
    let config = lab.profile().join("config.toml");
    let daemon = lab.headless(&lab.cloud.token())?;
    let saved = fs::read(&config)?;
    let films = asked.join("films");
    let args = ["add", "/Films", films.to_str().unwrap(), "--yes"];

    lab.hold(&asked, 0)?;
    let mut left = client(&lab, &args)?;
    let adds = client(&lab, &args)?;
    thread::sleep(Duration::from_secs(4));
    assert_eq!(
        (left.try_wait()?, fs::read(&config)?),
        (None, saved.clone())
    );
    // SAFETY: kill takes no pointers, and the process belongs to this test.
    unsafe { libc::kill(i32::try_from(left.id()).unwrap(), libc::SIGINT) };
    assert_eq!(answer(left)?.code, None);
    call(&daemon, Command::Snapshot)?;
    assert_eq!((films.exists(), fs::read(&config)?), (false, saved));
    lab.release()?;
    let added = answer(adds)?;
    let first = if cfg!(target_os = "macos") {
        "macOS may ask about \"sync-daemon\" on the screen. Waiting for your answer...\n".into()
    } else {
        format!(
            "{} does not open yet. Waiting for the drive or network share...\n",
            films.display()
        )
    };
    assert_eq!((added.code, &*added.err), (Some(0), ""));
    assert!(
        added
            .out
            .starts_with(&format!("{first}Download /Films to ")),
        "{added:?}"
    );
    here(&films.join("a.mkv"))?;

    let moved = asked.join("moved");
    let text = fs::read_to_string(&config)?;
    fs::write(
        &config,
        text.replace(films.to_str().unwrap(), moved.to_str().unwrap()),
    )?;
    lab.hold(&moved, 0)?;
    let applies = client(&lab, &["apply", "--yes"])?;
    thread::sleep(Duration::from_secs(3));
    assert!(!moved.exists());
    lab.release()?;
    let applied = answer(applies)?;
    assert_eq!(applied.code, Some(0), "{applied:?}");
    assert!(applied.out.contains("Waiting for "), "{applied:?}");
    here(&moved.join("a.mkv"))
}

/// Hold every open on the way to a missing folder once, its parents included.
#[test]
fn a_missing_folder_that_does_not_open_yet_still_blocks() -> io::Result<()> {
    let mut library = Library::new(55);
    let films = library.folder(0, "Films");
    let docs = library.folder(0, "Docs");
    let lab = Lab::new(DAEMON, library)?;
    let (media, home) = (lab.local("media")?, lab.local("home")?);
    let daemon = lab.headless(&lab.cloud.token())?;
    let (gig, new) = (media.join("Gig"), home.join("docs"));
    let here = gig.join("films");
    let added = add(&daemon, films, &here)?.expect("an open folder");
    apply(&daemon, added.token)?;
    fs::rename(&gig, home.join("away"))?;
    let config = lab.profile().join("config.toml");
    let before = (fs::read(&config)?, tree(&media)?, tree(&home)?);
    let ask = || -> io::Result<Option<Addition>> {
        let command = Command::Add {
            account: ACCOUNT,
            remote: docs,
            local: new.clone(),
        };
        match call(&daemon, command)?.answer {
            Some(Answer::Add(added)) => Ok(Some(added)),
            Some(Answer::Refused(refusal)) => {
                assert!(refusal.to_string().contains(NOT_OPEN), "{refusal}");
                Ok(None)
            }
            other => panic!("{other:?}"),
        }
    };
    let opens = || wait("the folder does not open", || Ok(ask()?.is_some()));
    // Each open below `media` waits in turn: the folder itself first, then only a parent of it.
    for (folder, least) in [(&here, 3), (&media, 5)] {
        let mut waits = 0;
        for after in 0.. {
            lab.hold(folder, after)?;
            let found = ask()?;
            lab.release()?;
            assert_eq!((fs::read(&config)?, tree(&media)?, tree(&home)?), before);
            if found.is_some() {
                break;
            }
            waits += 1;
            opens()?;
        }
        assert!(waits >= least, "{folder:?}: only {waits} opens");
    }
    for after in 0.. {
        opens()?;
        let added = ask()?.expect("an open folder");
        lab.hold(&media, after)?;
        let done = apply(&daemon, added.token);
        lab.release()?;
        match done {
            Ok(()) => break,
            Err(error) => assert!(error.to_string().contains(NOT_OPEN), "{after}: {error}"),
        }
        assert_eq!((fs::read(&config)?, tree(&media)?, tree(&home)?), before);
    }
    assert!(new.is_dir());
    assert_eq!(tree(&media)?, before.1);
    Ok(())
}
