use super::{CREATED, DATA, Endpoint, FINISHED, LOCATION, Reply, client, exercise};
use crate::service::auth::vault::{Failure, upload::Location};
use putio_sdk::{Append, ErrorKind, FileId, UploadState};
use std::path::Path;
use std::time::UNIX_EPOCH;
use std::{fs, io};
use sync_core::folders::{Catalog, Entry, PlanItem};
use sync_core::planner::Action;
use sync_core::profile::upload::{Acknowledgment, Completion, Phase};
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

fn seed(root: &Path, local: &Path) -> io::Result<()> {
    fs::create_dir(root)?;
    fs::create_dir(local)?;
    let initial = "download_limit_kib = 100\n";
    fs::write(root.join("config.toml"), initial)?;
    let config = format!(
        "{initial}[folders.7.pairs.files]\nlocal = {local:?}\nremote = 0\nmode = 'two-way'\n"
    );
    let mut profile = Profile::open(root)?;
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
    fs::write(local.join(NAME), DATA)
}

fn upload(root: &Path, server: Endpoint) -> io::Result<()> {
    let runtime = Handle::current();
    let slot = Location::mock(root, 7, REQUEST, 9);
    assert!(matches!(slot.load(), Err(Failure::Missing)));
    let attempt = |expected_offset, chunk| {
        let mut profile = Profile::open(root)?;
        let source = listing(2, b"old")?;
        let transport = server.transport();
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
                let UploadState::ResumeAt(offset) = state else {
                    panic!("expected an incomplete upload");
                };
                assert_eq!(offset, expected_offset);
                Ok(offset)
            },
            |session, offset, bytes| {
                assert_eq!(offset, expected_offset);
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
    };
    let lost = attempt(0, 4).unwrap_err();
    assert_eq!(
        lost.downcast::<putio_sdk::Error>().unwrap().kind,
        ErrorKind::Transport
    );
    let db = fs::read(root.join("runtime.sqlite"))?;
    let marker = b"fixture-private";
    assert!(!db.windows(marker.len()).any(|part| part == marker));
    assert_eq!(attempt(4, 9)?, Phase::Confirmed(Completion::File(42)));
    Ok(())
}

#[test]
fn lost_patch_restarts_from_the_vault_and_rebinds_only_verified_bytes() -> io::Result<()> {
    let scratch = tempfile::tempdir()?;
    let base = scratch.path().canonicalize()?;
    let root = base.join("profile");
    let local = base.join("files");
    seed(&root, &local)?;
    let owner = root.clone();
    let stored = exercise(
        [
            ("POST", Reply::Headers(CREATED)),
            ("HEAD", Reply::Offset),
            ("PATCH", Reply::Lost),
            ("HEAD", Reply::Offset),
            ("PATCH", Reply::Headers(FINISHED)),
        ],
        async move |server| {
            tokio::task::spawn_blocking(move || upload(&owner, server))
                .await
                .unwrap()
                .unwrap();
        },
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
