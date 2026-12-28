use super::*;
use crate::service::Inbox;
use crate::service::auth::{Auth, Owner, State, transport::Https};
use crate::service::downloads::{Downloads, Schedule};
use putio_sdk::{FileId, Session};
use std::path::PathBuf;
use std::{fs, io};
use sync_core::folders::{Catalog, Entry};
use sync_core::planner::Version;
use sync_core::profile::{Goal, Next, Profile, Source, Started};

const HOUR: Duration = Duration::from_secs(3600);

#[test]
fn only_a_local_clock_that_agrees_with_put_io_is_trusted() {
    let (time, date, arrived) = (ServerTime::default(), SystemTime::now(), Instant::now());
    assert_eq!(time.trusted(date, arrived), None);
    time.heard(date, arrived);
    for local in [date - DAY, date, date + DAY] {
        assert_eq!(time.trusted(local, arrived), Some(date));
    }
    let second = Duration::from_secs(1);
    for local in [
        date - 31 * DAY,
        date - DAY - second,
        date + DAY + second,
        date + 31 * DAY,
    ] {
        assert_eq!(time.trusted(local, arrived), None);
    }
    let later = arrived + 3 * HOUR;
    assert_eq!(time.trusted(date + 3 * HOUR, later), Some(date + 3 * HOUR));
    assert_eq!(time.trusted(date + 31 * DAY, later), None);
    let old = arrived + DAY + second;
    assert_eq!(time.trusted(date + DAY + second, old), None);
}

#[test]
fn sleep_only_delays_the_trusted_time() {
    let (time, date, arrived) = (ServerTime::default(), SystemTime::now(), Instant::now());
    time.heard(date, arrived);
    assert_eq!(time.trusted(date + 9 * HOUR, arrived), Some(date));
    assert_eq!(time.trusted(date + 30 * DAY, arrived), None);
}

struct Pair {
    _temp: tempfile::TempDir,
    root: PathBuf,
    profile: Profile,
}

impl Pair {
    fn catalog(bytes: &[u8]) -> io::Result<Catalog> {
        let file = Entry {
            id: FileId::new(2),
            parent: FileId::ROOT,
            name: "a".into(),
            directory: false,
            version: Some(Version::of(bytes)),
        };
        Catalog::new(7, [file])?.with_complete_trees(&[FileId::ROOT])
    }

    /// One file that an update replaced while the local clock showed this time.
    fn updated(clock: SystemTime) -> io::Result<Self> {
        let temp = tempfile::tempdir()?;
        let base = temp.path().canonicalize()?;
        let (root, local) = (base.join("profile"), base.join("films"));
        fs::create_dir(&root)?;
        fs::create_dir(&local)?;
        let limit = "download_limit_kib = 100\n";
        fs::write(root.join("config.toml"), limit)?;
        let mut profile = Profile::open(&root)?;
        let config = format!(
            "{limit}[folders.7.pairs.films]\nlocal = {local:?}\nremote = 0\nmode = 'download'\n"
        );
        let catalog = Self::catalog(b"old")?;
        let token = profile.preview(&catalog, 1, config)?.token.clone();
        profile.apply(&catalog, &token, |_| Ok(()))?;
        for bytes in [&b"old"[..], b"new"] {
            let source = Source::new(Self::catalog(bytes)?, Default::default())?;
            let read = || Ok(source.clone());
            let survey = profile.survey(7, "films", &source, read, |_| Ok(()))?;
            assert_eq!(survey.next, [Next::Download(2)]);
            let request = profile.request_download(&source, "films", 2, |_| Ok(()))?;
            let request = request.expect("a request");
            let started = profile.start_fetch(7, &request, clock, read, |_| Ok(()))?;
            let Started::Fetch(fetch) = started else {
                panic!("nothing to fetch");
            };
            let fetched = fetch.run(|| false, |_, _, stage| io::Write::write_all(stage, bytes));
            profile.finish_fetch(fetched, clock, |_| Ok(()))?;
            for goal in [Goal::Verify, Goal::Commit] {
                profile.advance(7, &request, goal, clock, read, |_| Ok(()))?;
            }
        }
        Ok(Self {
            _temp: temp,
            root,
            profile,
        })
    }

    fn kept(&self) -> io::Result<bool> {
        let names = fs::read_dir(&self.root)?.map(|entry| Ok(entry?.file_name()));
        let names = names.collect::<io::Result<Vec<_>>>()?;
        let old = |name: &std::ffi::OsString| name.to_string_lossy().ends_with(".previous");
        Ok(names.iter().any(old))
    }

    /// Work like the daemon until the pass ends or the clock is not trusted.
    fn clean(&mut self, time: &ServerTime, local: SystemTime, now: Instant) -> io::Result<()> {
        while let Some(now) = time.trusted(local, now)
            && self.profile.clean_previous(now)?
        {
            std::thread::sleep(Duration::from_millis(1));
        }
        Ok(())
    }
}

#[test]
fn retained_problems_follow_the_signed_in_account_after_removal() -> io::Result<()> {
    let now = SystemTime::now();
    let mut pair = Pair::updated(now)?;
    let profile = &mut pair.profile;
    let request = profile.latest(7)?.expect("an update").id;
    let copy = pair.root.join(format!("{request}.previous"));
    fs::write(&copy, b"my edit")?;
    let token = profile.remove(None, "films")?.0.token.clone();
    profile.apply_removal(&token, |_| Ok(()))?;
    assert!(!profile.clean_previous(now)?);
    let downloads = Downloads::new(None);
    for user_id in [7, 8] {
        let mut auth = Auth::new(Https::new(crate::client())?, None);
        auth.state = State::Active(Session {
            user_id,
            token_id: 1,
        });
        let owner = Owner::new(auth);
        let mut snapshot = owner.peek(profile)?;
        let warning = downloads.show(profile, &mut snapshot);
        assert_eq!(snapshot.problems, u64::from(user_id == 7));
        if user_id == 7 {
            let warning = warning.expect("a private copy");
            assert!(warning.contains(copy.to_str().unwrap()));
            assert!(!warning.contains("films:"));
        } else {
            assert!(warning.is_none());
        }
    }
    Ok(())
}

#[test]
fn a_wrong_local_clock_never_deletes_an_old_version_early() -> io::Result<()> {
    let start = SystemTime::now();
    for error in [0, 60, 400] {
        let mut pair = Pair::updated(start - error * DAY)?;
        let (time, now) = (ServerTime::default(), Instant::now());
        pair.clean(&time, start + 60 * DAY, now)?;
        time.heard(start, now);
        pair.clean(&time, start, now)?;
        pair.clean(&time, start + 31 * DAY, now)?;
        assert!(pair.kept()?);
        time.heard(start + DAY, now);
        pair.clean(&time, start + 32 * DAY, now)?;
        pair.clean(&time, start + DAY, now)?;
        time.heard(start + 29 * DAY, now);
        pair.clean(&time, start + 29 * DAY, now)?;
        assert!(pair.kept()?);
        time.heard(start + 30 * DAY, now);
        pair.clean(&time, start + 30 * DAY, now)?;
        assert!(!pair.kept()?);
    }
    Ok(())
}

#[test]
fn the_daemon_deletes_an_old_version_only_by_the_clock_of_put_io() -> io::Result<()> {
    let now = SystemTime::now();
    let mut pair = Pair::updated(now)?;
    let revision = pair.profile.current()?.0;
    let catalog = Pair::catalog(b"new")?;
    pair.profile.pause(&catalog, revision, "films", true)?;
    let initial = ServerTime::default();
    let arrived = Instant::now();
    initial.heard(now - 40 * DAY, arrived);
    pair.clean(&initial, now - 40 * DAY, arrived)?;

    let runtime = tokio::runtime::Runtime::new()?;
    let inbox = {
        let _guard = runtime.enter();
        let socket = pair.root.with_file_name("socket");
        Inbox::new(tokio::net::UnixListener::bind(socket)?)
    };
    let transport = Https::new(crate::client())?;
    let time = transport.time.clone();
    let mut auth = Auth::new(transport, None);
    auth.state = State::Active(Session {
        user_id: 7,
        token_id: 1,
    });
    let mut owner = Owner::new(auth);
    let mut downloads = Downloads::new(Some(Schedule {
        at_once: 1,
        every: HOUR,
        events: None,
    }));
    for (date, kept) in [
        (None, true),
        (Some(now - 2 * DAY), true),
        (Some(now + 2 * DAY), true),
        (Some(now), false),
    ] {
        if let Some(date) = date {
            time.heard(date, Instant::now());
        }
        let deadline = Instant::now() + Duration::from_secs(10);
        let profile = &mut pair.profile;
        while downloads
            .step(&mut owner, profile, &runtime, &inbox)?
            .is_some()
        {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(pair.kept()?, kept, "{date:?}");
    }
    Ok(())
}
