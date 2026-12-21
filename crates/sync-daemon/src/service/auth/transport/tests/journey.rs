use super::{CREATED, DATA, Endpoint, FINISHED, LOCATION, Reply, client, exercise};
use crate::service::auth::vault::{Failure, upload::Location};
use putio_sdk::{Append, ErrorKind, FileId, UploadState};
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};
use std::{fs, io};
use sync_core::folders::{Catalog, Entry, PlanItem};
use sync_core::planner::Action;
use sync_core::profile::upload::{Acknowledgment, Completion, Phase, Progress};
use sync_core::profile::{Goal, Outcome, Profile, RemoteDecision, Source};
use tokio::runtime::Handle;

const DOWNLOAD: &str = "00000000000000000000000000000001";
const REQUEST: &str = "00000000000000000000000000000002";
const NAME: &str = "test";

fn listing(id: u64, bytes: &[u8]) -> io::Result<Source> {
    let file = Entry {
        id: FileId::new(id),
        parent: FileId::ROOT,
        name: NAME.into(),
        directory: false,
    };
    let catalog = Catalog::new(7, [file])?.with_complete_trees(&[FileId::ROOT])?;
    Source::new(catalog, [(id, bytes.to_vec())].into())
}

fn seed(scratch: &Path) -> io::Result<(PathBuf, PathBuf)> {
    let base = scratch.canonicalize()?;
    let root = base.join("profile");
    let local = base.join("files");
    fs::create_dir(&root)?;
    fs::create_dir(&local)?;
    let initial = "download_limit_kib = 100\n";
    fs::write(root.join("config.toml"), initial)?;
    let config = format!(
        "{initial}[folders.7.pairs.files]\nlocal = {local:?}\nremote = 0\nmode = 'two-way'\n"
    );
    let mut profile = Profile::open(&root)?;
    let source = listing(2, b"old")?;
    let token = profile.preview(&source.catalog, 1, config)?.token.clone();
    profile.apply(&source.catalog, &token, |_| Ok(()))?;
    profile.prepare_local(&source, 2, "files", 2, DOWNLOAD, |_| Ok(()))?;
    for goal in [Goal::Stage, Goal::Verify, Goal::Commit] {
        profile.advance(
            7,
            DOWNLOAD,
            goal,
            UNIX_EPOCH,
            || listing(2, b"old"),
            |_| Ok(()),
        )?;
    }
    assert_eq!(fs::read(local.join(NAME))?, b"old");
    fs::write(local.join(NAME), DATA)?;
    Ok((root, local))
}

fn journey<const N: usize>(
    root: &Path,
    script: [(&'static str, Reply); N],
    run: impl FnOnce(&Path, Endpoint) -> io::Result<()> + Send + 'static,
) -> Vec<u8> {
    let owner = root.to_owned();
    exercise(script, async move |server| {
        tokio::task::spawn_blocking(move || run(&owner, server))
            .await
            .unwrap()
            .unwrap();
    })
}

fn attempts(root: &Path, server: Endpoint) -> impl Fn(u64) -> io::Result<Phase> + '_ {
    let attempt = timed_attempts(root, server);
    move |chunk| attempt(chunk, 100)
}

fn timed_attempts(root: &Path, server: Endpoint) -> impl Fn(u64, u64) -> io::Result<Phase> + '_ {
    let runtime = Handle::current();
    let slot = Location::mock(root, 7, REQUEST, 9);
    assert!(matches!(slot.load(), Err(Failure::Missing)));
    move |chunk, now| {
        let mut profile = Profile::open(root)?;
        let source = listing(2, b"old")?;
        let transport = server.transport();
        transport.set_time(now);
        transport.attach(profile.deadlines())?;
        let mut sdk = client(transport.clone());
        let decision = profile.begin_upload(&source, 2, "files", 2, REQUEST, |file| {
            let session = runtime
                .block_on(sdk.create_upload(NAME, FileId::ROOT, file.content.size))
                .map_err(io::Error::other)?;
            slot.save(&session).unwrap();
            Ok(session)
        })?;
        assert_eq!(decision, RemoteDecision::Inspect);
        let session = slot.load().unwrap();
        assert!(session.location() == LOCATION);
        profile.resume_upload(
            &source,
            REQUEST,
            &session,
            chunk,
            |session| {
                let state = runtime
                    .block_on(sdk.upload_offset(session))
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
                let Append::File(id, crc) = reply else {
                    panic!("expected a file receipt");
                };
                assert_eq!(crc, Some(0xcbf43926));
                Ok(Acknowledgment {
                    offset: session.length(),
                    receipt: Some(Completion::File(id.get())),
                })
            },
        )
    }
}

fn failure(result: io::Result<Phase>, expected: ErrorKind) {
    let error = result.unwrap_err().downcast::<putio_sdk::Error>().unwrap();
    assert_eq!(error.kind, expected);
}

fn upload(root: &Path, server: Endpoint) -> io::Result<()> {
    let attempt = attempts(root, server);
    failure(attempt(4), ErrorKind::Transport);
    let db = fs::read(root.join("runtime.sqlite"))?;
    let marker = b"fixture-private";
    assert!(!db.windows(marker.len()).any(|part| part == marker));
    failure(attempt(9), ErrorKind::Api);
    failure(attempt(9), ErrorKind::Contract);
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
            (
                "HEAD",
                Reply::Headers("200 OK\r\nUpload-Length: 8\r\nUpload-Offset: 4"),
            ),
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
            .begin_upload(source, 2, "files", 2, REQUEST, |_| panic!("duplicate POST"))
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
fn missing_and_full_heads_stop_resume_without_a_receipt() -> io::Result<()> {
    let full = "200 OK\r\nUpload-Length: 9\r\nUpload-Offset: 9";
    for (end, probe, phase) in [
        (6, Reply::Headers("404 Missing"), Phase::Review),
        (6, Reply::Headers("410 Gone"), Phase::Review),
        (9, Reply::Headers("404 Missing"), Phase::Review),
        (9, Reply::Headers("410 Gone"), Phase::Review),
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
                2,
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
            failure(attempt(4, 100), ErrorKind::Transport);
            failure(attempt(9, 100), ErrorKind::RateLimited);
            check_pending(root, Phase::Bound, (4, 9))?;
            assert_eq!(
                Profile::open(root)?.deadlines().api()?,
                Some(UNIX_EPOCH + Duration::from_secs(115))
            );
            failure(attempt(9, 114), ErrorKind::Transport);
            check_pending(root, Phase::Bound, (4, 9))?;
            let confirmed = Phase::Confirmed(Completion::File(42));
            assert_eq!(attempt(9, 115)?, confirmed);
            check_pending(root, confirmed, (9, 9))
        },
    );
    assert_eq!(stored, DATA);
    Ok(())
}
