use super::{CREATED, DATA, Endpoint, FINISHED, Https, LOCATION, Reply, client, exercise_bytes};
use crate::service::auth::vault::{Failure, upload::Location};
use crate::service::auth::{Auth, storage};
use putio_sdk::{Append, ErrorKind, FileId, Upload, UploadState};
use restart::authenticated;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use std::{fs, io};
use sync_core::folders::{Catalog, Entry, PlanItem};
use sync_core::planner::Action;
use sync_core::profile::upload::{Acknowledgment, Completion, Phase, Progress};
use sync_core::profile::{Goal, Outcome, Profile, RemoteDecision, Source};

pub(in crate::service::auth) mod restart;
mod retry;
mod timeout;

const REQUEST: &str = "00000000000000000000000000000002";
const OTHER: &str = "00000000000000000000000000000003";
const NAME: &str = "test";

fn listing(id: u64, bytes: &[u8]) -> io::Result<Source> {
    files([(id, NAME, bytes)])
}

fn files<const N: usize>(items: [(u64, &str, &[u8]); N]) -> io::Result<Source> {
    let entries = items.map(|(id, name, _)| Entry {
        id: FileId::new(id),
        parent: FileId::ROOT,
        name: name.into(),
        directory: false,
        version: None,
    });
    let catalog = Catalog::new(7, entries)?.with_complete_trees(&[FileId::ROOT])?;
    let bytes = items.map(|(id, _, bytes)| (id, bytes.to_vec()));
    Source::new(catalog, bytes.into())
}

fn download(
    profile: &mut Profile,
    id: u64,
    request: &str,
    read: impl Fn() -> io::Result<Source>,
) -> io::Result<()> {
    profile.prepare_local(&read()?, 3, "files", id, request, |_| Ok(()))?;
    for goal in [Goal::Stage, Goal::Verify, Goal::Commit] {
        profile.advance(7, request, goal, UNIX_EPOCH, &read, |_| Ok(()))?;
    }
    Ok(())
}

fn seed(scratch: &Path) -> io::Result<(PathBuf, PathBuf)> {
    let base = scratch.canonicalize()?;
    let root = base.join("profile");
    let local = base.join("files");
    fs::create_dir(&root)?;
    fs::create_dir(&local)?;
    let initial = "download_limit_kib = 100\n";
    fs::write(root.join("config.toml"), initial)?;
    let config = |mode: &str| {
        format!(
            "{initial}[folders.7.pairs.files]\nlocal = {local:?}\nremote = 0\nmode = '{mode}'\n"
        )
    };
    let mut profile = Profile::open(&root)?;
    let read = || listing(2, b"old");
    let source = read()?;
    let token = profile
        .preview(&source.catalog, 1, config("download"))?
        .token
        .clone();
    profile.apply(&source.catalog, &token, |_| Ok(()))?;
    let download = profile
        .rescan_local(7, 2, "files", UNIX_EPOCH, read, |_| Ok(()))?
        .unwrap();
    assert!(matches!(download.outcome, Outcome::Committed(_)));
    assert_eq!(fs::read(local.join(NAME))?, b"old");
    let token = profile
        .preview(&source.catalog, 2, config("two-way"))?
        .token
        .clone();
    profile.apply(&source.catalog, &token, |_| Ok(()))?;
    fs::write(local.join(NAME), DATA)?;
    Ok((root, local))
}

fn journey<const N: usize>(
    root: &Path,
    script: [(&'static str, Reply); N],
    run: impl FnOnce(&Path, Endpoint) -> io::Result<()> + Send + 'static,
) -> Vec<u8> {
    journey_bytes(root, DATA, script, run)
}

fn journey_bytes<const N: usize>(
    root: &Path,
    data: &[u8],
    script: [(&'static str, Reply); N],
    run: impl FnOnce(&Path, Endpoint) -> io::Result<()> + Send + 'static,
) -> Vec<u8> {
    let owner = root.to_owned();
    exercise_bytes(data, script, async move |server| {
        tokio::task::spawn_blocking(move || run(&owner, server))
            .await
            .unwrap()
            .unwrap();
    })
}

fn attempts(root: &Path, server: Endpoint) -> impl Fn(u64) -> io::Result<Phase> + '_ {
    let attempt = timed_attempts(root, server);
    let now = std::cell::Cell::new(100);
    move |chunk| {
        let time = now.get();
        now.set(time + 10);
        attempt(chunk, time)
    }
}

fn owner_runtime() -> io::Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
}

fn prepare_upload() -> sync_client::Command {
    prepare_upload_at(3)
}

fn prepare_upload_at(revision: u64) -> sync_client::Command {
    sync_client::Command::PrepareLocal {
        account: 7,
        revision,
        name: "files".into(),
        remote: 2,
        request: REQUEST.into(),
    }
}

fn begin(
    profile: &mut Profile,
    source: &Source,
    auth: &mut Auth,
    slot: &Location,
) -> io::Result<RemoteDecision> {
    begin_on(&owner_runtime()?, profile, source, auth, slot)
}

fn begin_on(
    runtime: &tokio::runtime::Runtime,
    profile: &mut Profile,
    source: &Source,
    auth: &mut Auth,
    slot: &Location,
) -> io::Result<RemoteDecision> {
    auth.begin_upload(
        profile,
        &source.catalog,
        &prepare_upload(),
        runtime,
        |_, account, request, _| {
            assert_eq!((account, request), (7, REQUEST));
            Ok(slot)
        },
    )
}

fn timed_attempts(root: &Path, server: Endpoint) -> impl Fn(u64, u64) -> io::Result<Phase> + '_ {
    let slot = Location::mock(root, 7, REQUEST, server.length);
    assert!(matches!(slot.load(), Err(Failure::Missing)));
    attempts_with_slot(root, server, slot)
}

fn attempts_with_slot(
    root: &Path,
    server: Endpoint,
    slot: Location,
) -> impl Fn(u64, u64) -> io::Result<Phase> + '_ {
    let run = worker_attempts(root, server, slot);
    move |chunk, now| run(chunk, now, false)
}

fn worker_attempts(
    root: &Path,
    server: Endpoint,
    slot: Location,
) -> impl Fn(u64, u64, bool) -> io::Result<Phase> + '_ {
    move |chunk, now, explicit| {
        let runtime = tokio::runtime::Handle::current();
        let mut profile = Profile::open(root)?;
        let source = listing(2, b"old")?;
        let connect = || -> io::Result<Https> {
            let transport = server.transport();
            transport.set_time(now);
            transport.attach(profile.deadlines())?;
            Ok(transport)
        };
        let mut creator = authenticated(connect()?);
        let transport = connect()?;
        let decision = begin(&mut profile, &source, &mut creator, &slot)?;
        assert_eq!(decision, RemoteDecision::Inspect);
        let mut auth = authenticated(transport.clone());
        let session = slot.load().unwrap();
        assert!(session.location() == LOCATION);
        let worker = profile.upload_worker(|| UNIX_EPOCH + Duration::from_secs(now));
        let worker = if explicit {
            worker.after_inspection()
        } else {
            worker
        };
        worker.step(
            &source,
            REQUEST,
            &session,
            chunk,
            |session| {
                let state = runtime
                    .block_on(auth.client.upload_offset(session))
                    .map_err(io::Error::other)?;
                Ok(match state {
                    UploadState::ResumeAt(offset) => offset,
                    UploadState::ReceiptUnknown => session.length(),
                })
            },
            |session, offset, bytes| {
                let reply = runtime
                    .block_on(client(transport).append(session, offset, bytes))
                    .map_err(io::Error::other)?;
                let (offset, receipt) = match reply {
                    Append::Continue(offset) => (offset, None),
                    Append::File(id, crc) => {
                        assert_eq!(crc, Some(server.crc));
                        (session.length(), Some(Completion::File(id.get())))
                    }
                    Append::Transfer(_) => panic!("expected a file receipt"),
                };
                Ok(Acknowledgment { offset, receipt })
            },
        )
    }
}

fn failure(result: io::Result<impl std::fmt::Debug>, expected: ErrorKind) {
    let error = result.unwrap_err().downcast::<putio_sdk::Error>().unwrap();
    assert_eq!(error.kind, expected);
}

fn check_private(root: &Path) -> io::Result<()> {
    let marker = b"fixture-private";
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let path = root.join(format!("runtime.sqlite{suffix}"));
        let bytes = match fs::read(path) {
            Err(error) if !suffix.is_empty() && error.kind() == io::ErrorKind::NotFound => continue,
            result => result?,
        };
        if bytes.windows(marker.len()).any(|part| part == marker) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Private upload location in SQLite storage.",
            ));
        }
    }
    Ok(())
}

#[test]
fn privacy_check_catches_an_uncheckpointed_location() -> io::Result<()> {
    let scratch = tempfile::tempdir()?;
    let root = scratch.path();
    let db = rusqlite::Connection::open(root.join("runtime.sqlite")).map_err(io::Error::other)?;
    db.execute_batch(
        "PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0; CREATE TABLE probe(value TEXT);",
    )
    .map_err(io::Error::other)?;
    check_private(root)?;
    db.execute("INSERT INTO probe VALUES (?1)", [LOCATION])
        .map_err(io::Error::other)?;
    let contains = |bytes: Vec<u8>| {
        bytes
            .windows(LOCATION.len())
            .any(|part| part == LOCATION.as_bytes())
    };
    assert!(!contains(fs::read(root.join("runtime.sqlite"))?));
    assert!(contains(fs::read(root.join("runtime.sqlite-wal"))?));
    assert_eq!(
        check_private(root).unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );
    Ok(())
}

#[test]
fn creation_requires_isolation_account_and_a_due_deadline_before_reservation() -> io::Result<()> {
    let scratch = tempfile::tempdir()?;
    let (root, _) = seed(scratch.path())?;
    let stored = journey(&root, [], |root, server| {
        let slot = Location::mock(root, 7, REQUEST, 9);
        let mut profile = Profile::open(root)?;
        let before = profile.runtime()?;
        let source = listing(2, b"old")?;
        let transport = server.transport();
        transport.attach(profile.deadlines())?;
        transport.set_time(100);
        let mut wrong = authenticated(transport.clone());
        wrong.state = crate::service::auth::State::Active(putio_sdk::Session {
            user_id: 8,
            token_id: 42,
        });
        for mut auth in [
            wrong,
            authenticated(Https::new(reqwest::Client::builder())?),
        ] {
            let error = begin(&mut profile, &source, &mut auth, &slot).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        }
        let error = authenticated(transport.clone())
            .begin_upload(
                &mut profile,
                &source.catalog,
                &prepare_upload_at(2),
                &owner_runtime()?,
                |_, _, _, _| -> io::Result<Location> { panic!("stale revision opened storage") },
            )
            .unwrap_err();
        assert!(error.to_string().contains("Operation changed"), "{error}");
        profile
            .deadlines()
            .record_api(UNIX_EPOCH + Duration::from_secs(120), SystemTime::now())?;
        let error = begin(&mut profile, &source, &mut authenticated(transport), &slot).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
        assert!(error.to_string().contains("asked for a pause"));
        assert_eq!(profile.runtime()?, before);
        assert!(profile.operation(7, REQUEST).is_err());
        assert!(matches!(slot.load(), Err(Failure::Missing)));
        Ok(())
    });
    assert!(stored.is_empty());
    Ok(())
}

#[test]
fn deadline_during_storage_lookup_leaves_no_upload_claim() -> io::Result<()> {
    let scratch = tempfile::tempdir()?;
    let (root, _) = seed(scratch.path())?;
    let stored = journey(
        &root,
        [("POST", Reply::Headers(CREATED))],
        |root, server| {
            let mut profile = Profile::open(root)?;
            let before = profile.runtime()?;
            let limits = profile.deadlines();
            let transport = server.transport();
            transport.attach(profile.deadlines())?;
            transport.set_time(100);
            let mut auth = authenticated(transport.clone());
            let source = listing(2, b"old")?;
            let slot = Location::mock(root, 7, REQUEST, 9);
            let error = auth
                .begin_upload(
                    &mut profile,
                    &source.catalog,
                    &prepare_upload(),
                    &owner_runtime()?,
                    |_, _, _, _| {
                        limits
                            .record_api(UNIX_EPOCH + Duration::from_secs(120), SystemTime::now())?;
                        Ok(&slot)
                    },
                )
                .unwrap_err();
            assert_eq!(profile.runtime()?, before);
            assert!(profile.operation(7, REQUEST).is_err());
            assert!(matches!(slot.load(), Err(Failure::Missing)));
            assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
            assert!(error.to_string().contains("asked for a pause"));
            transport.set_time(120);
            begin(&mut profile, &source, &mut auth, &slot)?;
            assert!(slot.load().unwrap().location() == LOCATION);
            Ok(())
        },
    );
    assert!(stored.is_empty());
    Ok(())
}

#[test]
fn edit_while_opening_private_storage_blocks_creation() -> io::Result<()> {
    let scratch = tempfile::tempdir()?;
    let (root, local) = seed(scratch.path())?;
    let stored = journey(&root, [], move |root, server| {
        let mut profile = Profile::open(root)?;
        let before = profile.runtime()?;
        let mut auth = authenticated(server.transport());
        let error = auth
            .begin_upload(
                &mut profile,
                &listing(2, b"old")?.catalog,
                &prepare_upload(),
                &owner_runtime()?,
                |path, account, request, length| {
                    fs::write(local.join(NAME), b"new bytes")?;
                    Ok(Location::mock(path, account, request, length))
                },
            )
            .unwrap_err();
        assert!(error.to_string().contains("Operation changed"), "{error}");
        assert_eq!(profile.runtime()?, before);
        assert!(profile.operation(7, REQUEST).is_err());
        Ok(())
    });
    assert!(stored.is_empty());
    Ok(())
}

#[test]
fn private_storage_can_recover_before_a_single_creation() -> io::Result<()> {
    let scratch = tempfile::tempdir()?;
    let (root, _) = seed(scratch.path())?;
    let stored = journey(
        &root,
        [("POST", Reply::Headers(CREATED))],
        |root, server| {
            let mut profile = Profile::open(root)?;
            let before = profile.runtime()?;
            let source = listing(2, b"old")?;
            let mut auth = authenticated(server.transport());
            let error = auth
                .begin_upload(
                    &mut profile,
                    &source.catalog,
                    &prepare_upload(),
                    &owner_runtime()?,
                    |path, account, request, length| -> io::Result<Location> {
                        assert_eq!(path, root);
                        assert_eq!((account, request, length), (7, REQUEST, 9));
                        Err(storage(Failure::Locked))
                    },
                )
                .unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains(&storage(Failure::Locked).to_string())
            );
            assert_eq!(profile.runtime()?, before);
            assert!(profile.operation(7, REQUEST).is_err());
            drop(profile);
            let mut profile = Profile::open(root)?;
            let slot = Location::mock(root, 7, REQUEST, 9);
            assert_eq!(
                begin(&mut profile, &source, &mut auth, &slot)?,
                RemoteDecision::Inspect
            );
            assert!(slot.load().unwrap().location() == LOCATION);
            assert_eq!(
                auth.begin_upload(
                    &mut profile,
                    &source.catalog,
                    &prepare_upload(),
                    &owner_runtime()?,
                    |_, _, _, _| -> io::Result<Location> { panic!("reopened a bound slot") },
                )?,
                RemoteDecision::Inspect
            );
            drop(profile);
            check_pending(root, Phase::Bound, (0, 0))
        },
    );
    assert!(stored.is_empty());
    check_private(&root)
}

#[test]
fn occupied_private_slot_prevents_creation() -> io::Result<()> {
    let scratch = tempfile::tempdir()?;
    let (root, _) = seed(scratch.path())?;
    let stored = journey(&root, [], |root, server| {
        let slot = Location::mock(root, 7, REQUEST, 9);
        slot.save(&Upload::restore(LOCATION, 9).unwrap()).unwrap();
        let before = Profile::open(root)?.runtime()?;
        let mut auth = authenticated(server.transport());
        for _ in 0..2 {
            let mut profile = Profile::open(root)?;
            let error = begin(&mut profile, &listing(2, b"old")?, &mut auth, &slot).unwrap_err();
            let message = error.to_string();
            assert!(message.contains("already saved"));
            assert!(message.contains("Check the destination folder"));
            assert!(message.contains("Do not resubmit"));
            assert!(!message.contains(LOCATION));
            assert_eq!(profile.runtime()?, before);
            assert!(profile.operation(7, REQUEST).is_err());
            assert!(slot.load().unwrap().location() == LOCATION);
            assert!(profile.upload_wakeups(7)?.is_empty());
        }
        check_private(root)
    });
    assert!(stored.is_empty());
    Ok(())
}

fn interrupted_creation(reply: Reply) -> io::Result<()> {
    let scratch = tempfile::tempdir()?;
    let (root, local) = seed(scratch.path())?;
    let lost = matches!(reply, Reply::Lost);
    let stored = journey(&root, [("POST", reply)], move |root, server| {
        let slot = if lost {
            Location::mock(root, 7, REQUEST, 9)
        } else {
            Location::mock_read_only(root, 7, REQUEST, 9)
        };
        let attempt = |profile: &mut Profile| {
            let transport = server.transport();
            transport.attach(profile.deadlines())?;
            begin(
                profile,
                &listing(2, b"old")?,
                &mut authenticated(transport),
                &slot,
            )
        };
        let result = attempt(&mut Profile::open(root)?);
        if lost {
            failure(result, ErrorKind::Transport);
        } else {
            let expected = storage(Failure::Unavailable);
            assert_eq!(result.unwrap_err().to_string(), expected.to_string());
        }
        check_private(root)?;
        let mut profile = Profile::open(root)?;
        assert!(matches!(slot.load(), Err(Failure::Missing)));
        assert_eq!(attempt(&mut profile)?, RemoteDecision::Inspect);
        let (op, warning) = profile.inspect_operation(7, REQUEST)?;
        assert!(matches!(op.outcome, Outcome::Ambiguous(_)));
        let warning = warning.expect("missing session guidance");
        assert!(warning.contains("cannot confirm the upload session"));
        assert!(warning.contains("Do not resubmit"));
        assert!(!warning.contains("https:"));
        assert!(profile.upload_wakeups(7)?.is_empty());
        let error = profile
            .resume_upload(
                &listing(2, b"old")?,
                REQUEST,
                &Upload::restore(LOCATION, 9).unwrap(),
                9,
                |_| panic!("unbound HEAD"),
                |_, _, _| panic!("unbound PATCH"),
            )
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        download(&mut profile, 3, OTHER, || {
            files([(2, NAME, b"old"), (3, "other", b"independent")])
        })
    });
    assert!(stored.is_empty());
    let pending = Profile::open(&root)?.operation(7, REQUEST)?;
    assert_eq!(pending.mapping.id, 2);
    assert!(matches!(pending.outcome, Outcome::Ambiguous(_)));
    assert!(serde_json::to_value(&pending)?.get("upload").is_none());
    assert_eq!(fs::read(local.join(NAME))?, DATA);
    assert_eq!(fs::read(local.join("other"))?, b"independent");
    check_private(&root)
}

#[test]
fn lost_post_requires_inspection_after_reopen() -> io::Result<()> {
    interrupted_creation(Reply::Lost)
}

#[test]
fn vault_write_failure_after_post_requires_inspection_after_reopen() -> io::Result<()> {
    interrupted_creation(Reply::Headers(CREATED))
}

fn upload(root: &Path, server: Endpoint) -> io::Result<()> {
    let attempt = attempts(root, server);
    failure(attempt(4), ErrorKind::Transport);
    check_private(root)?;
    failure(attempt(9), ErrorKind::Api);
    check_pending(root, Phase::Bound, (0, 4))?;
    assert_eq!(attempt(9)?, Phase::Confirmed(Completion::File(42)));
    Ok(())
}

#[test]
fn lost_patch_resumes_after_profile_reopen_and_rebinds_only_verified_bytes() -> io::Result<()> {
    let scratch = tempfile::tempdir()?;
    let (root, local) = seed(scratch.path())?;
    let stored = journey(
        &root,
        [
            ("POST", Reply::Headers(CREATED)),
            ("HEAD", Reply::Offset),
            ("PATCH", Reply::Lost),
            ("HEAD", Reply::Headers("503 Unavailable")),
            ("HEAD", Reply::Offset),
            ("PATCH", Reply::Headers(FINISHED)),
        ],
        upload,
    );
    assert_eq!(stored, DATA);
    let file = local.join(NAME);
    fs::write(&file, b"later")?;
    let reconcile = |source: &Source| {
        Profile::open(&root)?
            .begin_upload(source, 3, "files", 2, REQUEST, |_| panic!("duplicate POST"))
    };
    for wrong in [listing(2, &stored)?, listing(42, b"123456780")?] {
        assert_eq!(reconcile(&wrong)?, RemoteDecision::Inspect);
    }
    let pending = Profile::open(&root)?.operation(7, REQUEST)?;
    assert_eq!(pending.mapping.id, 2);
    let Outcome::Ambiguous(uploaded) = pending.outcome else {
        panic!("unverified receipt advanced the baseline");
    };
    let verified = listing(42, &stored)?;
    assert_eq!(reconcile(&verified)?, RemoteDecision::Recovered);
    let profile = Profile::open(&root)?;
    let recovered = profile.operation(7, REQUEST)?;
    assert_eq!(recovered.mapping.id, 42);
    assert_eq!(recovered.outcome, Outcome::Recovered(uploaded));
    assert_eq!(fs::read(file)?, b"later");
    assert_eq!(
        profile.plan(&verified.catalog, "files")?,
        [PlanItem {
            path: NAME.into(),
            remote: Some(42),
            action: Action::Upload,
        }]
    );
    Ok(())
}

fn check_pending(root: &Path, phase: Phase, bounds: (u64, u64)) -> io::Result<()> {
    let op = Profile::open(root)?.operation(7, REQUEST)?;
    assert_eq!(op.mapping.id, 2);
    let progress: Progress = serde_json::from_value(serde_json::to_value(&op)?["upload"].take())?;
    assert_eq!(op.outcome, Outcome::Ambiguous(progress.source()));
    assert_eq!(progress.phase(), phase);
    assert_eq!(progress.bounds(), bounds);
    Ok(())
}

#[test]
fn disconnected_patch_reopens_at_the_prefix_read_by_the_server() -> io::Result<()> {
    use sync_core::profile::upload::MAX_CHUNK;
    let scratch = tempfile::tempdir()?;
    let (root, local) = seed(scratch.path())?;
    let size = usize::try_from(MAX_CHUNK).unwrap();
    let data: Vec<_> = (0u64..).flat_map(u64::to_le_bytes).take(size).collect();
    fs::write(local.join(NAME), &data)?;
    let stored = journey_bytes(
        &root,
        &data,
        [
            ("POST", Reply::Headers(CREATED)),
            ("HEAD", Reply::Offset),
            (
                "PATCH",
                Reply::DisconnectAfterRead {
                    declared: 0..size,
                    read: 4097,
                },
            ),
            ("HEAD", Reply::Offset),
            (
                "PATCH",
                Reply::DisconnectAfterRead {
                    declared: 4097..4097 + size / 2,
                    read: 8193,
                },
            ),
            ("HEAD", Reply::Offset),
            ("PATCH", Reply::Complete),
        ],
        |root, server| {
            let attempt = attempts(root, server);
            failure(attempt(MAX_CHUNK), ErrorKind::Transport);
            check_pending(root, Phase::Bound, (0, MAX_CHUNK))?;
            failure(attempt(MAX_CHUNK / 2), ErrorKind::Transport);
            check_pending(root, Phase::Bound, (4097, 4097 + MAX_CHUNK / 2))?;
            let confirmed = Phase::Confirmed(Completion::File(42));
            assert_eq!(attempt(MAX_CHUNK)?, confirmed);
            check_pending(root, confirmed, (MAX_CHUNK, MAX_CHUNK))
        },
    );
    assert!(stored == data);
    assert!(fs::read(local.join(NAME))? == data);
    check_private(&root)
}

#[test]
fn partial_patches_resume_with_smaller_then_larger_chunks_after_reopen() -> io::Result<()> {
    let scratch = tempfile::tempdir()?;
    let (root, _) = seed(scratch.path())?;
    let stored = journey(
        &root,
        [
            ("POST", Reply::Headers(CREATED)),
            ("HEAD", Reply::Offset),
            (
                "PATCH",
                Reply::LostAfterPrefix {
                    sent: 0..6,
                    accepted: 3,
                },
            ),
            ("HEAD", Reply::Offset),
            (
                "PATCH",
                Reply::LostAfterPrefix {
                    sent: 3..8,
                    accepted: 0,
                },
            ),
            ("HEAD", Reply::Offset),
            (
                "PATCH",
                Reply::LostAfterPrefix {
                    sent: 3..5,
                    accepted: 1,
                },
            ),
            ("HEAD", Reply::Offset),
            (
                "PATCH",
                Reply::Headers("204 No Content\r\nUpload-Offset: 8"),
            ),
            ("HEAD", Reply::Offset),
            ("PATCH", Reply::Headers(FINISHED)),
        ],
        |root, server| {
            let attempt = attempts(root, server);
            failure(attempt(6), ErrorKind::Transport);
            check_pending(root, Phase::Bound, (0, 6))?;
            failure(attempt(5), ErrorKind::Transport);
            check_pending(root, Phase::Bound, (3, 8))?;
            failure(attempt(2), ErrorKind::Transport);
            check_pending(root, Phase::Bound, (3, 5))?;
            assert_eq!(attempt(4)?, Phase::Bound);
            assert_eq!(
                Profile::open(root)?
                    .operation(7, REQUEST)?
                    .upload_schedule(),
                Some(sync_core::profile::upload::Schedule::Ready)
            );
            check_pending(root, Phase::Bound, (8, 8))?;
            let confirmed = Phase::Confirmed(Completion::File(42));
            assert_eq!(attempt(7)?, confirmed);
            check_pending(root, confirmed, (9, 9))
        },
    );
    assert_eq!(stored, DATA);
    Ok(())
}

#[test]
fn missing_out_of_bounds_and_full_heads_stop_resume_without_a_receipt() -> io::Result<()> {
    let full = "200 OK\r\nUpload-Length: 9\r\nUpload-Offset: 9";
    for (end, probe, phase) in [
        (6, Reply::Headers("404 Missing"), Phase::Review),
        (6, Reply::Headers("410 Gone"), Phase::Review),
        (9, Reply::Headers("404 Missing"), Phase::Review),
        (9, Reply::Headers("410 Gone"), Phase::Review),
        (
            6,
            Reply::Headers("200 OK\r\nUpload-Length: 9\r\nUpload-Offset: 3"),
            Phase::Review,
        ),
        (
            6,
            Reply::Headers("200 OK\r\nUpload-Length: 9\r\nUpload-Offset: 7"),
            Phase::Review,
        ),
        (6, Reply::Headers(full), Phase::Review),
        (9, Reply::Offset, Phase::ReceiptUnknown),
    ] {
        let scratch = tempfile::tempdir()?;
        let (root, _) = seed(scratch.path())?;
        let stored = journey(
            &root,
            [
                ("POST", Reply::Headers(CREATED)),
                ("HEAD", Reply::Offset),
                ("PATCH", Reply::Lost),
                ("HEAD", Reply::Offset),
                ("PATCH", Reply::Lost),
                ("HEAD", probe),
            ],
            move |root, server| {
                let attempt = attempts(root, server);
                failure(attempt(4), ErrorKind::Transport);
                failure(attempt(end - 4), ErrorKind::Transport);
                check_pending(root, Phase::Bound, (4, end))?;
                assert_eq!(attempt(9)?, phase);
                assert_eq!(attempt(9).unwrap_err().kind(), io::ErrorKind::InvalidData);
                Ok(())
            },
        );
        assert_eq!(stored, DATA[..usize::try_from(end).unwrap()]);
        let bounds = if phase == Phase::ReceiptUnknown {
            (9, 9)
        } else {
            (4, end)
        };
        check_pending(&root, phase, bounds)?;
        for id in [42, 2] {
            let decision = Profile::open(&root)?.begin_upload(
                &listing(id, DATA)?,
                3,
                "files",
                2,
                REQUEST,
                |_| panic!("duplicate POST"),
            )?;
            if id == 2 && phase == Phase::ReceiptUnknown {
                assert_eq!(decision, RemoteDecision::Recovered);
            } else {
                assert_eq!(decision, RemoteDecision::Inspect);
                check_pending(&root, phase, bounds)?;
            }
        }
    }
    Ok(())
}

#[test]
fn missing_patch_preserves_the_attempt_for_review_after_reopen() -> io::Result<()> {
    for status in [
        "404 Missing\r\nContent-Length: 0",
        "410 Gone\r\nContent-Length: 0",
    ] {
        for end in [6, 9] {
            let scratch = tempfile::tempdir()?;
            let (root, _) = seed(scratch.path())?;
            let stored = journey(
                &root,
                [
                    ("POST", Reply::Headers(CREATED)),
                    ("HEAD", Reply::Offset),
                    ("PATCH", Reply::Lost),
                    ("HEAD", Reply::Offset),
                    ("PATCH", Reply::Headers(status)),
                ],
                move |root, server| {
                    let attempt = attempts(root, server);
                    failure(attempt(4), ErrorKind::Transport);
                    assert_eq!(attempt(end - 4)?, Phase::Review);
                    check_pending(root, Phase::Review, (4, end))?;
                    assert_eq!(attempt(9).unwrap_err().kind(), io::ErrorKind::InvalidData);
                    check_pending(root, Phase::Review, (4, end))
                },
            );
            assert_eq!(stored, DATA[..4]);
        }
    }
    Ok(())
}

#[test]
fn rate_limited_patch_reopens_and_probes_before_retrying_the_suffix() -> io::Result<()> {
    let scratch = tempfile::tempdir()?;
    let (root, _) = seed(scratch.path())?;
    let stored = journey(
        &root,
        [
            ("POST", Reply::Headers(CREATED)),
            ("HEAD", Reply::Offset),
            ("PATCH", Reply::Lost),
            ("HEAD", Reply::Offset),
            (
                "PATCH",
                Reply::Headers("429 Busy\r\nRetry-After: 15\r\nContent-Length: 0"),
            ),
            ("HEAD", Reply::Offset),
            ("PATCH", Reply::Headers(FINISHED)),
        ],
        |root, server| {
            let attempt = timed_attempts(root, server);
            failure(attempt(4, 90), ErrorKind::Transport);
            failure(attempt(9, 100), ErrorKind::RateLimited);
            assert_eq!(
                Profile::open(root)?
                    .operation(7, REQUEST)?
                    .upload_schedule(),
                Some(sync_core::profile::upload::Schedule::Waiting {
                    failures: 2,
                    after: UNIX_EPOCH + Duration::from_secs(115),
                })
            );
            check_pending(root, Phase::Bound, (4, 9))?;
            assert_eq!(
                Profile::open(root)?.deadlines().api(SystemTime::now())?,
                Some(UNIX_EPOCH + Duration::from_secs(115))
            );
            assert_eq!(
                attempt(9, 114).unwrap_err().kind(),
                io::ErrorKind::WouldBlock
            );
            check_pending(root, Phase::Bound, (4, 9))?;
            let confirmed = Phase::Confirmed(Completion::File(42));
            assert_eq!(attempt(9, 115)?, confirmed);
            check_pending(root, confirmed, (9, 9))
        },
    );
    assert_eq!(stored, DATA);
    Ok(())
}
