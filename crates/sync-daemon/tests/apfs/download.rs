use super::{FILE, FILMS, MARKER, manifest, mount, no_clobber, pair_plan, start, tree};
use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;
use std::time::SystemTime;
use sync_client::{Command, Outcome, Step, call};
use sync_core::folders::{Catalog, Entry, FileId};
use sync_core::planner::{Receipt, Verified};
use sync_core::profile::{Boundary, Outcome as State, Profile, Source};
use sync_testkit::api::{Client, Fixture, NAME, RANGE, VALIDATE};

pub(super) const COMPLETE: &str =
    "APFS download=published ranges=0,3 replacement=unchanged restart=committed next_plan=empty";
pub(super) const AUTOMATIC: &str =
    "APFS automatic=committed replacement=unchanged ranges=0,3 inode=preserved";
pub(super) const FIRST: &str = "APFS first=committed absent=blocked replacement=unchanged restart=unchanged next_plan=empty competing=blocked rollback=restored";
const DATA: &[u8; 8] = b"abcdefgh";
const PREFIX: &[u8] = b"abc";

fn catalog(extra: Option<&str>) -> io::Result<Catalog> {
    Catalog::new(
        7,
        [
            (1, 0, "Films", true),
            (2, 1, NAME, false),
            (3, 0, "Music", true),
        ]
        .into_iter()
        .chain(extra.map(|name| (4, 1, name, false)))
        .map(|(id, parent, name, directory)| Entry {
            id: FileId::new(id),
            parent: FileId::new(parent),
            name: name.into(),
            directory,
            version: None,
        }),
    )?
    .with_complete_trees(&[FileId::new(1), FileId::new(3)])
}

fn source() -> io::Result<Source> {
    let mut catalog = catalog(None)?;
    catalog.verify_bytes(2, DATA)?;
    Source::new(catalog, Default::default())
}

struct Partial<'a> {
    profile: &'a Path,
    fixture: Fixture,
    request: String,
    receipt: Receipt,
}

fn range(fixture: &Fixture, offset: u64) -> io::Result<Vec<u8>> {
    let client = Client::new(&fixture.address, fixture.token.clone())?;
    let reply = client.request(RANGE, &format!("Range: bytes={offset}-\r\n"), &[])?;
    assert_eq!(reply.status, 206);
    assert!(
        reply
            .headers
            .contains(&format!("Content-Range: bytes {offset}-7/8\r\n"))
    );
    Ok(reply.body)
}

impl<'a> Partial<'a> {
    fn interrupt(profile: &'a Path) -> io::Result<Self> {
        let mut owner = Profile::open(profile)?;
        let fixture = Fixture::start(u64::from_be_bytes(*DATA))?;
        fs::write(profile.join("endpoint"), &fixture.address)?;
        fs::write(profile.join("credential"), &fixture.token)?;
        fs::write(
            profile.join("replica.json"),
            serde_json::to_vec(&[(2, NAME, DATA)])?,
        )?;
        let request = owner
            .request_download(&source()?, "films", 2, |_| Ok(()))?
            .expect("missing download request");
        assert_eq!(owner.operation(7, &request)?.outcome, State::Intent);
        let error = owner
            .stage_with(
                7,
                &request,
                SystemTime::now(),
                source,
                |_, offset, stage| {
                    assert_eq!(offset, 0);
                    let body = range(&fixture, offset)?;
                    assert_eq!(body, DATA);
                    stage.write_all(&body[..PREFIX.len()])?;
                    Err(io::ErrorKind::ConnectionReset.into())
                },
                |_| Ok(()),
            )
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::ConnectionReset);
        let State::Allocated(identity) = owner.operation(7, &request)?.outcome else {
            panic!("missing partial download receipt")
        };
        Ok(Self {
            profile,
            fixture,
            request,
            receipt: Receipt {
                identity,
                content: Verified::of(DATA),
            },
        })
    }

    fn refuse(&self, problem: &str) -> io::Result<()> {
        let mut owner = Profile::open(self.profile)?;
        let before = owner.runtime()?;
        let error = owner
            .stage_with(
                7,
                &self.request,
                SystemTime::now(),
                source,
                |_, _, _| panic!("opened media without the original drive"),
                |_| panic!("changed operation without the original drive"),
            )
            .unwrap_err();
        assert!(error.to_string().contains(problem));
        let scan = owner
            .rescan_local(
                7,
                owner.current()?.0,
                "films",
                SystemTime::now(),
                source,
                |_| panic!("recorded a change without the original drive"),
            )
            .unwrap_err();
        assert!(scan.to_string().contains(problem));
        assert_eq!(
            owner.operation(7, &self.request)?.outcome,
            State::Allocated(self.receipt.identity)
        );
        assert_eq!(owner.runtime()?, before);
        Ok(())
    }

    fn publish(self, films: &Path, stage: &Path) -> io::Result<()> {
        let target = films.join(NAME);
        assert!(!target.try_exists()?);
        assert_eq!(stage.metadata()?.ino(), self.receipt.identity);
        let staged = Profile::open(self.profile)?.stage_with(
            7,
            &self.request,
            SystemTime::now(),
            source,
            |_, offset, stream| {
                assert_eq!(offset, 3);
                let mut prefix = [0; PREFIX.len()];
                stream.read_exact(&mut prefix)?;
                assert_eq!(prefix, PREFIX);
                stream.write_all(&range(&self.fixture, offset)?)
            },
            |_| Ok(()),
        )?;
        assert_eq!(staged.outcome, State::Staged(self.receipt));
        eprintln!("APFS download=resumed prefix=verified offset=3");
        let step = |step| -> io::Result<Outcome> {
            let command = Command::Operation {
                account: 7,
                request: self.request.clone(),
                step,
            };
            let op = call(self.profile, command)?
                .operation
                .expect("download receipt");
            assert_eq!(op.request, self.request);
            assert_eq!(op.remote, 2);
            Ok(op.outcome)
        };
        let daemon = start(self.profile)?;
        assert_eq!(step(Step::Verify)?, Outcome::Verified);
        assert!(!target.try_exists()?);
        assert_eq!(step(Step::Commit)?, Outcome::Committed);
        drop(daemon);
        assert!(!stage.try_exists()?);
        assert_eq!(target.metadata()?.ino(), self.receipt.identity);
        assert_eq!(fs::read(&target)?, DATA);
        eprintln!("APFS download=committed bytes=verified inode=preserved");
        let published = tree(films)?;
        let daemon = start(self.profile)?;
        assert_eq!(step(Step::Inspect)?, Outcome::Committed);
        assert!(pair_plan(self.profile, "films")?.items.is_empty());
        let snapshot = call(self.profile, Command::Snapshot)?;
        let scan = call(
            self.profile,
            Command::RescanLocal {
                account: 7,
                revision: snapshot.revision,
                name: "films".into(),
            },
        )?;
        assert!(scan.operation.is_none());
        assert_eq!(scan.cursor, snapshot.cursor);
        drop(daemon);
        assert!(tree(films)? == published);
        assert_eq!(
            sync_testkit::replica(self.profile)?,
            [(2, NAME.to_owned(), DATA.to_vec())]
        );
        let record = self.fixture.finish()?;
        assert_eq!(record.requests, [RANGE, RANGE, VALIDATE, VALIDATE]);
        assert!(record.uploaded.is_empty());
        Ok(())
    }
}

fn interrupted_refresh(profile: &Path, films: &Path, name: &str) -> io::Result<String> {
    let mut owner = Profile::open(profile)?;
    let revision = owner.current()?.0;
    let refresh = || Source::new(catalog(None)?, [(2, b"replaced".to_vec())].into());
    let error = owner
        .rescan_local(7, revision, "films", SystemTime::now(), refresh, |at| {
            if at == Boundary::Installed {
                return Err(io::ErrorKind::Interrupted.into());
            }
            Ok(())
        })
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::Interrupted);
    let pending = owner.latest(7)?.unwrap();
    assert!(matches!(pending.outcome, State::Ambiguous(_)));
    assert_eq!(fs::read(films.join(NAME))?, b"replaced");
    let competing = Source::new(
        catalog(Some(name))?,
        [(2, DATA.to_vec()), (4, b"new film".to_vec())].into(),
    )?;
    let before = owner.runtime()?;
    let request = "00000000000000000000000000000002";
    let error = owner
        .prepare_local(&competing, revision, "films", 4, request, |_| {
            panic!("competing claim")
        })
        .unwrap_err();
    assert!(error.to_string().contains(&pending.id), "{error}");
    assert!(owner.operation(7, request).is_err());
    assert_eq!(owner.runtime()?, before);
    Ok(pending.id)
}

fn automatic_return(
    profile: &Path,
    folder: &Path,
    unplug: impl FnOnce() -> io::Result<()>,
    replace: impl FnOnce() -> io::Result<()>,
    reconnect: impl FnOnce() -> io::Result<()>,
) -> io::Result<()> {
    let fixture = Fixture::start(u64::from_be_bytes(*DATA))?;
    fs::create_dir(profile)?;
    fs::set_permissions(profile, fs::Permissions::from_mode(0o700))?;
    fs::create_dir(folder)?;
    fs::write(profile.join("endpoint"), &fixture.address)?;
    fs::write(profile.join("credential"), &fixture.token)?;
    fs::write(profile.join("config.toml"), "download_limit_kib = 100\n")?;
    fs::write(
        profile.join("replica.json"),
        serde_json::to_vec(&[(2, NAME, DATA)])?,
    )?;
    let config = format!(
        "download_limit_kib = 100\n[folders.7.pairs.films]\nlocal = {:?}\nremote = 1\nmode = 'download'\n",
        folder.canonicalize()?
    );
    let mut owner = Profile::open(profile)?;
    let catalog = source()?.catalog;
    let token = owner.preview(&catalog, 1, config)?.token.clone();
    owner.apply(&catalog, &token, |_| Ok(()))?;
    drop(owner);
    for marker in ["range-download", "resume-downloads", "interrupt-range"] {
        fs::write(profile.join(marker), [])?;
    }
    let daemon = start(profile)?;
    let error = call(
        profile,
        Command::RescanLocal {
            account: 7,
            revision: 2,
            name: "films".into(),
        },
    )
    .unwrap_err();
    assert!(error.to_string().contains("interrupted range"), "{error}");
    let saved = call(profile, Command::Snapshot)?;
    let op = saved.operation.unwrap();
    assert_eq!(op.outcome, Outcome::Allocated);
    drop(daemon);
    fs::remove_file(profile.join("interrupt-range"))?;
    let State::Allocated(identity) = Profile::open(profile)?.operation(7, &op.request)?.outcome
    else {
        panic!("missing automatic stage")
    };
    let marker = fs::read(folder.join(".putio-sync-root"))?;
    let advance = |ms: &str| {
        let temp = profile.join("next-clock");
        fs::write(&temp, ms)?;
        fs::rename(temp, profile.join("clock-ms"))
    };
    advance("100000")?;
    unplug()?;
    assert!(!folder.try_exists()?);
    let daemon = start(profile)?;
    assert_eq!(call(profile, Command::Snapshot)?.cursor, saved.cursor);
    replace()?;
    fs::create_dir(folder)?;
    fs::write(folder.join(".putio-sync-root"), marker)?;
    let before = tree(folder)?;
    advance("130000")?;
    call(profile, Command::Snapshot)?;
    assert_eq!(call(profile, Command::Snapshot)?.cursor, saved.cursor);
    assert!(tree(folder)? == before);
    reconnect()?;
    let target = folder.join(NAME);
    advance("159900")?;
    call(profile, Command::Snapshot)?;
    assert_eq!(call(profile, Command::Snapshot)?.cursor, saved.cursor);
    assert!(!target.try_exists()?);
    advance("160000")?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !target.try_exists()? {
        if std::time::Instant::now() >= deadline {
            return Err(io::Error::other("automatic folder return timed out"));
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let finished = call(profile, Command::Snapshot)?.operation.unwrap();
    assert_eq!(finished.request, op.request);
    assert_eq!(finished.outcome, Outcome::Committed);
    assert_eq!(target.metadata()?.ino(), identity);
    assert_eq!(fs::read(target)?, DATA);
    drop(daemon);
    let record = fixture.finish()?;
    assert_eq!(record.range_starts, [0, 3]);
    assert!(record.uploaded.is_empty());
    eprintln!("{AUTOMATIC}");
    Ok(())
}

fn first_download(
    profile: &Path,
    films: &Path,
    unplug: impl FnOnce() -> io::Result<()>,
    replace: impl FnOnce() -> io::Result<()>,
    reconnect: impl FnOnce() -> io::Result<()>,
) -> io::Result<()> {
    let fixture = Fixture::start(42)?;
    fs::write(profile.join("endpoint"), &fixture.address)?;
    fs::write(profile.join("credential"), &fixture.token)?;
    let name = "Southbound.mkv";
    let target = films.join(name);
    let marker = fs::read(films.join(".putio-sync-root"))?;
    let previous = films.join(NAME).metadata()?.ino();
    let pending = interrupted_refresh(profile, films, name)?;
    let replica = serde_json::to_vec(&[(2, NAME, DATA), (4, name, b"new film")])?;
    fs::write(profile.join("replica.json"), &replica)?;
    let (cursor, revision) = {
        let owner = Profile::open(profile)?;
        (owner.runtime()?.0, owner.current()?.0)
    };
    let scan = || {
        call(
            profile,
            Command::RescanLocal {
                account: 7,
                revision,
                name: "films".into(),
            },
        )
    };
    let refuse = |problem: &str| -> io::Result<()> {
        {
            let mut owner = Profile::open(profile)?;
            let before = owner.operation(7, &pending)?.outcome;
            assert!(
                owner
                    .rollback(7, &pending, |_| panic!("rollback on unverified volume"))
                    .is_err()
            );
            assert_eq!(owner.operation(7, &pending)?.outcome, before);
            assert_eq!(owner.runtime()?.0, cursor);
        }
        let _daemon = start(profile)?;
        assert!(scan().unwrap_err().to_string().contains(problem));
        let snapshot = call(profile, Command::Snapshot)?;
        assert_eq!(snapshot.cursor, cursor);
        assert!(!snapshot.stopped);
        assert_eq!(snapshot.revision, revision);
        Ok(())
    };
    automatic_return(
        &profile.with_file_name("retry"),
        &films.with_file_name("Auto"),
        || {
            unplug()?;
            refuse("Reconnect the original folder")?;
            assert!(!films.try_exists()?);
            Ok(())
        },
        || {
            replace()?;
            assert_eq!(fs::read(films.join(".putio-sync-root"))?, marker);
            let replacement = tree(films)?;
            refuse("Restore the original drive")?;
            assert!(tree(films)? == replacement);
            Ok(())
        },
        reconnect,
    )?;
    assert_eq!(fs::read(films.join(NAME))?, b"replaced");
    let cursor = {
        let mut owner = Profile::open(profile)?;
        assert_eq!(
            owner.rollback(7, &pending, |_| Ok(()))?.outcome,
            State::RolledBack
        );
        assert_eq!(films.join(NAME).metadata()?.ino(), previous);
        assert_eq!(fs::read(films.join(NAME))?, DATA);
        owner.runtime()?.0
    };
    assert!(!target.try_exists()?);
    let before = tree(films)?;
    let daemon = start(profile)?;
    let result = scan()?;
    let op = result.operation.expect("missing first download");
    assert_eq!(op.remote, 4);
    assert_eq!(op.outcome, Outcome::Committed);
    assert!(result.cursor > cursor);
    drop(daemon);
    assert_eq!(fs::read(&target)?, b"new film");
    assert_eq!(fs::read(films.join(NAME))?, DATA);
    assert_eq!(films.join(NAME).metadata()?.ino(), previous);
    assert_eq!(fs::read(films.join(".putio-sync-root"))?, marker);
    let published = tree(films)?;
    assert_eq!(published.len(), before.len() + 1);
    assert!(before.keys().all(|path| published.contains_key(path)));
    assert!(published.contains_key(&target));
    let daemon = start(profile)?;
    let repeated = scan()?;
    assert!(repeated.operation.is_none());
    assert_eq!(repeated.cursor, result.cursor);
    assert!(pair_plan(profile, "films")?.items.is_empty());
    drop(daemon);
    assert!(tree(films)? == published);
    assert_eq!(fs::read(profile.join("replica.json"))?, replica);
    let record = fixture.finish()?;
    assert_eq!(record.requests, [VALIDATE; 4]);
    assert!(record.uploaded.is_empty());
    Ok(())
}

pub(super) fn run(profile: &Path, original: &str, other: &str) -> io::Result<()> {
    let films = Path::new(FILMS);
    let folder = films.metadata()?;
    assert_ne!(folder.dev(), profile.metadata()?.dev());
    let marker = fs::read(MARKER)?;
    eprintln!("APFS download=prepare profile_volume=separate");
    let partial = Partial::interrupt(profile)?;
    let name = format!("{}.stage", partial.request);
    let entries = manifest()?;
    let mut stages = entries
        .keys()
        .filter(|path| path.file_name() == Some(name.as_ref()));
    let stage = stages.next().expect("missing destination stage");
    assert!(stages.next().is_none());
    assert_eq!(stage.metadata()?.dev(), folder.dev());
    assert_eq!(stage.metadata()?.ino(), partial.receipt.identity);
    let private = stage.parent().unwrap();
    assert!(private.parent() == Some(films));
    assert_eq!(private.metadata()?.mode() & 0o777, 0o700);
    assert_eq!(entries[stage].bytes, PREFIX);
    assert!(!profile.join(name).try_exists()?);
    assert!(!films.join(NAME).try_exists()?);
    eprintln!("APFS download=interrupted staged=3 volume=destination");

    mount("unplug")?;
    partial.refuse("Reconnect the original folder")?;
    assert!(!Path::new("drive").try_exists()?);
    assert_eq!(mount("other")?, other);
    assert_eq!(films.metadata()?.ino(), folder.ino());
    assert_eq!(fs::read(MARKER)?, marker);
    let replacement = manifest()?;
    partial.refuse("Restore the original drive")?;
    no_clobber(&replacement)?;
    eprintln!("APFS download=blocked absent=unchanged replacement=unchanged");

    assert_eq!(mount("original")?, original);
    assert_eq!(stage.metadata()?.dev(), films.metadata()?.dev());
    partial.publish(films, stage)?;
    assert_eq!(fs::read(MARKER)?, marker);
    assert_eq!(fs::read(FILE)?, b"original");
    eprintln!("{COMPLETE}");
    first_download(
        profile,
        films,
        || mount("unplug").map(drop),
        || {
            assert_eq!(mount("other")?, other);
            assert_eq!(films.metadata()?.ino(), folder.ino());
            Ok(())
        },
        || {
            assert_eq!(mount("original")?, original);
            Ok(())
        },
    )?;
    eprintln!("{FIRST}");
    Ok(())
}

#[test]
fn replay_stream_and_restart_with_directories_on_one_volume() -> io::Result<()> {
    let scratch = tempfile::tempdir()?;
    let base = scratch.path().canonicalize()?;
    let profile = base.join("profile");
    let films = base.join("Films");
    let music = base.join("Music");
    let away = base.join("away");
    fs::create_dir(&profile)?;
    fs::set_permissions(&profile, fs::Permissions::from_mode(0o700))?;
    fs::create_dir(&films)?;
    fs::create_dir(&music)?;
    fs::write(films.join("Northbound.mkv"), b"original")?;
    fs::write(profile.join("config.toml"), "download_limit_kib = 100\n")?;
    let mut owner = Profile::open(&profile)?;
    let config = format!(
        "download_limit_kib = 100\n\
         [folders.7.pairs.films]\nlocal = {films:?}\nremote = 1\nmode = 'download'\n\
         [folders.7.pairs.music]\nlocal = {music:?}\nremote = 3\nmode = 'two-way'\n"
    );
    let catalog = source()?.catalog;
    let token = owner.preview(&catalog, 1, config)?.token.clone();
    owner.apply(&catalog, &token, |_| Ok(()))?;
    drop(owner);
    let partial = Partial::interrupt(&profile)?;
    let stage = profile.join(format!("{}.stage", partial.request));
    assert_eq!(fs::read(&stage)?, PREFIX);
    fs::rename(&films, &away)?;
    partial.refuse("Reconnect the original folder")?;
    fs::create_dir(&films)?;
    fs::copy(
        away.join(".putio-sync-root"),
        films.join(".putio-sync-root"),
    )?;
    let replacement = tree(&films)?;
    partial.refuse("Restore the original drive")?;
    assert!(tree(&films)? == replacement);
    fs::rename(&films, base.join("replacement"))?;
    fs::rename(&away, &films)?;
    partial.publish(&films, &stage)?;
    first_download(
        &profile,
        &films,
        || {
            fs::rename(base.join("Auto"), base.join("auto-away"))?;
            fs::rename(&films, &away)
        },
        || fs::rename(base.join("replacement"), &films),
        || {
            fs::rename(base.join("Auto"), base.join("auto-other"))?;
            fs::rename(base.join("auto-away"), base.join("Auto"))?;
            fs::rename(&films, base.join("replacement"))?;
            fs::rename(&away, &films)
        },
    )
}
