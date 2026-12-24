use super::*;
use putio_sdk::Upload;
use sync_core::profile::upload::{Acknowledgment, Completion, Phase};
use sync_core::profile::{Profile, RemoteDecision, Source};
use sync_testkit::api::{APPEND, CREATE, Client, OFFSET};

fn submit(case: &Case, id: u64, request: &str, receipt: Option<Completion>) -> io::Result<()> {
    let source = upload_listing(case, true)?;
    let server = Fixture::start(42)?;
    let client = Client::new(&server.address, server.token.clone())?;
    let tus = "Tus-Resumable: 1.0.0\r\n";
    let session = || Upload::restore("https://upload.put.io/files/fixture", 3).unwrap();
    assert_eq!(
        Profile::open(&case.root)?.begin_upload(&source, 2, "films", id, request, |_| {
            let reply = client.request(CREATE, &format!("{tus}Upload-Length: 3\r\n"), &[])?;
            assert_eq!(reply.status, 201);
            Ok(session())
        })?,
        RemoteDecision::Inspect
    );
    let phase = Profile::open(&case.root)?.resume_upload(
        &source,
        request,
        &session(),
        3,
        |_| {
            let reply = client.request(OFFSET, tus, &[])?;
            assert_eq!(reply.status, 200);
            assert!(reply.headers.contains("Upload-Offset: 0\r\n"));
            Ok(0)
        },
        |_, offset, bytes| {
            let headers = format!(
                "{tus}Upload-Offset: {offset}\r\nContent-Type: application/offset+octet-stream\r\n"
            );
            let reply = client.request(APPEND, &headers, &bytes)?;
            assert_eq!(reply.status, 204);
            assert!(reply.headers.contains("Upload-Offset: 3\r\n"));
            Ok(Acknowledgment { offset: 3, receipt })
        },
    )?;
    assert_eq!(
        phase,
        receipt.map_or(Phase::ReceiptUnknown, Phase::Confirmed)
    );
    let record = server.finish()?;
    assert_eq!(record.requests, [CREATE, OFFSET, APPEND]);
    assert_eq!(record.uploaded, b"new");
    Ok(())
}

fn pending(receipt: Option<Completion>) -> io::Result<Case> {
    let case = Case::new()?;
    let owner = case.pair_with("two-way")?;
    case.commit(FIRST, 2)?;
    fs::write(case.local.join(MOVIE), b"new")?;
    drop(owner);
    submit(&case, 2, SECOND, receipt)?;
    Ok(case)
}

fn retry(case: &Case, source: &Source) -> io::Result<RemoteDecision> {
    let mut profile = Profile::open(&case.root)?;
    profile.begin_upload(source, profile.current()?.0, "films", 2, SECOND, |_| {
        panic!("duplicate POST")
    })
}

#[test]
fn stop_during_upload_preflight_prevents_reservation_and_post() -> io::Result<()> {
    let case = Case::new()?;
    let owner = case.pair_with("two-way")?;
    case.commit(FIRST, 2)?;
    fs::write(case.local.join(MOVIE), b"new")?;
    drop(owner);
    let source = upload_listing(&case, true)?;
    let mut profile = Profile::open(&case.root)?;
    let before = profile.runtime()?.0;
    let error = profile
        .begin_upload_with(&source, 2, "films", 2, SECOND, |_| {
            let db = Connection::open(case.root.join("runtime.sqlite")).unwrap();
            assert_eq!(
                db.execute(
                    "UPDATE runtime SET stopped=1,cursor=cursor+1 WHERE stopped=0",
                    []
                )
                .unwrap(),
                1
            );
            Ok(|_: sync_core::profile::upload::Creation<'_>| panic!("POST after Stop"))
        })
        .unwrap_err();
    assert!(error.to_string().contains("Sync stopped"), "{error}");
    drop(profile);
    let profile = Profile::open(&case.root)?;
    assert_eq!(profile.runtime()?, (before + 1, true));
    assert!(profile.operation(7, SECOND).is_err());
    profile.stop(false)?;
    drop(profile);
    submit(&case, 2, SECOND, Some(Completion::File(2)))?;
    Ok(())
}

#[test]
fn upload_claim_checks_the_saved_deadline_after_preflight() -> io::Result<()> {
    let case = Case::new()?;
    let owner = case.pair_with("two-way")?;
    case.commit(FIRST, 2)?;
    fs::write(case.local.join(MOVIE), b"new")?;
    drop(owner);
    let source = upload_listing(&case, true)?;
    let mut profile = Profile::open(&case.root)?;
    let before = profile.runtime()?;
    let deadline = SystemTime::now() + Duration::from_secs(600);
    let limits = profile.deadlines();
    let result = profile.begin_upload_with(&source, 2, "films", 2, SECOND, |_| {
        limits.record_api(deadline, SystemTime::now())?;
        Ok(|_: sync_core::profile::upload::Creation<'_>| panic!("POST during a saved API limit"))
    });
    assert_eq!(result.unwrap_err().kind(), io::ErrorKind::WouldBlock);
    drop(limits);
    drop(profile);
    let profile = Profile::open(&case.root)?;
    assert_eq!(profile.deadlines().api(SystemTime::now())?, Some(deadline));
    assert_eq!(profile.runtime()?, before);
    assert!(profile.operation(7, SECOND).is_err());
    Ok(())
}

#[test]
fn deadline_recorded_during_head_blocks_patch_and_the_next_probe() -> io::Result<()> {
    let case = Case::new()?;
    let owner = case.pair_with("two-way")?;
    case.commit(FIRST, 2)?;
    fs::write(case.local.join(MOVIE), b"new")?;
    drop(owner);
    let source = upload_listing(&case, true)?;
    let session = || Upload::restore("https://upload.put.io/files/fixture", 3).unwrap();
    let mut profile = Profile::open(&case.root)?;
    profile.begin_upload(&source, 2, "films", 2, SECOND, |_| Ok(session()))?;
    let deadlines = profile.deadlines();
    let deadline = SystemTime::now() + Duration::from_secs(600);
    let send = |_: &Upload, _: u64, _: Vec<u8>| panic!("PATCH during rate limit");
    let error = profile
        .resume_upload(
            &source,
            SECOND,
            &session(),
            3,
            |_| {
                deadlines.record_api(deadline, SystemTime::now())?;
                Ok(0)
            },
            send,
        )
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
    drop(deadlines);
    drop(profile);
    let mut reopened = Profile::open(&case.root)?;
    assert_eq!(reopened.deadlines().api(SystemTime::now())?, Some(deadline));
    let error = reopened
        .resume_upload(
            &source,
            SECOND,
            &session(),
            3,
            |_| panic!("HEAD during rate limit"),
            send,
        )
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
    assert!(matches!(
        reopened.operation(7, SECOND)?.outcome,
        sync_core::profile::Outcome::Ambiguous(_)
    ));
    Ok(())
}

#[test]
fn confirmed_file_cannot_be_recovered_from_identical_bytes_at_original_id() -> io::Result<()> {
    let case = pending(Some(Completion::File(9)))?;
    case.files(&[(2, MOVIE, b"new")])?;
    assert_eq!(
        retry(&case, &upload_listing(&case, true)?)?,
        RemoteDecision::Inspect
    );
    case.checkpoint(1, &[(2, MOVIE, MOVIE)])?;
    let _owner = case.start()?;
    assert_eq!(case.status(op(SECOND, Step::Inspect))?, Outcome::Ambiguous);
    Ok(())
}

#[test]
fn inspection_explains_missing_file_receipts_without_resubmitting() -> io::Result<()> {
    use sync_testkit::api::VALIDATE;
    for (receipt, reason) in [
        (None, "could not confirm"),
        (Some(Completion::Transfer(9)), "transfer ID"),
    ] {
        let case = pending(receipt)?;
        case.files(&[(9, MOVIE, b"new")])?;
        for _ in 0..2 {
            let owner = case.start()?;
            let snapshot = case.call(op(SECOND, Step::Inspect))?;
            let operation = snapshot.operation.unwrap();
            assert_eq!(operation.outcome, Outcome::Ambiguous);
            assert_eq!(operation.remote, 2);
            assert!(operation.retry.is_none());
            let warning = snapshot.warning.expect("missing file receipt guidance");
            assert!(warning.contains(reason));
            assert!(warning.contains("Do not resubmit"));
            assert!(!warning.contains("https:"));
            drop(owner);
            case.checkpoint(1, &[(2, MOVIE, MOVIE)])?;
            assert_eq!(
                retry(&case, &upload_listing(&case, true)?)?,
                RemoteDecision::Inspect
            );
        }
        assert_eq!(case._fixture.finish()?.requests, [VALIDATE; 3]);
    }
    Ok(())
}

#[test]
fn original_confirmation_rechecks_stop_and_account_after_readback() -> io::Result<()> {
    let case = pending(None)?;
    case.files(&[(2, MOVIE, b"new")])?;
    let source = upload_listing(&case, true)?;
    let mut profile = Profile::open(&case.root)?;
    let target = profile
        .upload_readback(&source.catalog, 2, "films", 2, SECOND, |_| {
            panic!("transfer lookup")
        })?
        .expect("original should qualify");
    assert!(target.missing_receipt());
    assert_eq!(target.id.get(), 2);
    let before = profile.runtime()?;
    profile.stop(true)?;
    let error = profile.confirm_original(SECOND, &source).unwrap_err();
    assert!(error.to_string().contains("Sync stopped"), "{error}");
    drop(profile);
    let mut profile = Profile::open(&case.root)?;
    assert_eq!(profile.runtime()?, (before.0 + 1, true));
    assert!(!profile.operation(7, SECOND)?.upload_cleanup_pending());
    profile.stop(false)?;
    let other = upload_listing_for(&case, true, 8)?;
    let error = profile.confirm_original(SECOND, &other).unwrap_err();
    assert!(
        error.to_string().starts_with("Operation changed"),
        "{error}"
    );
    assert_eq!(profile.runtime()?, (before.0 + 2, false));
    assert!(profile.upload_wakeups(7)?.is_empty());
    assert!(profile.upload_wakeups(8)?.is_empty());
    profile.confirm_original(SECOND, &upload_listing(&case, true)?)?;
    assert!(profile.operation(7, SECOND)?.upload_cleanup_pending());
    assert!(profile.confirm_original(SECOND, &source).is_err());
    assert_eq!(profile.runtime()?, (before.0 + 3, false));
    Ok(())
}

#[test]
fn stop_during_private_removal_keeps_cleanup_pending_until_start() -> io::Result<()> {
    let case = pending(None)?;
    case.files(&[(2, MOVIE, b"new")])?;
    let source = upload_listing(&case, true)?;
    let mut profile = Profile::open(&case.root)?;
    profile.confirm_original(SECOND, &source)?;
    let confirmed = profile.runtime()?.0;
    let mut present = true;
    let error = profile
        .retire_upload_location(7, SECOND, |progress| {
            assert_eq!(progress.phase(), Phase::Confirmed(Completion::File(2)));
            present = false;
            let db = Connection::open(case.root.join("runtime.sqlite")).unwrap();
            assert_eq!(
                db.execute(
                    "UPDATE runtime SET stopped=1,cursor=cursor+1 WHERE stopped=0",
                    []
                )
                .unwrap(),
                1
            );
            Ok(())
        })
        .unwrap_err();
    assert!(error.to_string().contains("Sync stopped"), "{error}");
    drop(profile);
    let mut profile = Profile::open(&case.root)?;
    assert_eq!(profile.runtime()?, (confirmed + 1, true));
    let op = profile.operation(7, SECOND)?;
    assert!(op.upload_cleanup_pending());
    assert!(profile.upload_wakeups(7)?.is_empty());
    profile.stop(false)?;
    assert_eq!(profile.upload_wakeups(7)?[0].0, SECOND);
    profile.retire_upload_location(7, SECOND, |progress| {
        assert_eq!(progress.phase(), Phase::Confirmed(Completion::File(2)));
        assert!(!present);
        Ok(())
    })?;
    assert_eq!(profile.runtime()?, (confirmed + 3, false));
    drop(profile);
    assert_eq!(retry(&case, &source)?, RemoteDecision::Recovered);
    case.checkpoint(2, &[(2, MOVIE, MOVIE)])?;
    Ok(())
}

#[test]
fn original_readback_requires_durable_bytes_before_private_retirement() -> io::Result<()> {
    let case = pending(None)?;
    let open = || Profile::open(&case.root);
    let mut profile = open()?;
    let before = profile.runtime()?;
    for (id, bytes) in [(9, b"new"), (2, b"bad")] {
        case.files(&[(id, MOVIE, bytes)])?;
        let source = upload_listing(&case, true)?;
        assert!(
            profile
                .upload_readback(&source.catalog, 2, "films", 2, SECOND, |_| panic!(
                    "transfer lookup"
                ))?
                .is_none()
        );
        profile.confirm_original(SECOND, &source)?;
        assert_eq!(profile.runtime()?, before);
    }
    case.files(&[(2, MOVIE, b"new")])?;
    let source = upload_listing(&case, true)?;
    profile.confirm_original(
        SECOND,
        &Source::new((*source.catalog).clone(), Default::default())?,
    )?;
    assert_eq!(profile.runtime()?, before);
    let db = Connection::open(case.root.join("runtime.sqlite")).unwrap();
    let interrupt = || {
        db.execute_batch(
            "CREATE TRIGGER interrupt BEFORE UPDATE OF cursor ON runtime
         BEGIN SELECT RAISE(ABORT, 'receipt interruption'); END;",
        )
        .unwrap()
    };
    interrupt();
    let error = profile.confirm_original(SECOND, &source).unwrap_err();
    assert!(
        error.to_string().contains("receipt interruption"),
        "{error}"
    );
    drop(profile);
    db.execute_batch("DROP TRIGGER interrupt").unwrap();
    let mut profile = open()?;
    assert_eq!(profile.runtime()?, before);
    assert!(profile.upload_wakeups(7)?.is_empty());
    assert!(
        profile
            .retire_upload_location(7, SECOND, |_| panic!("uncommitted receipt"))
            .is_err()
    );
    profile.confirm_original(SECOND, &source)?;
    drop(profile);
    assert_eq!(retry(&case, &source)?, RemoteDecision::Inspect);
    let mut profile = open()?;
    let confirmed = profile.runtime()?;
    assert_eq!(confirmed.0, before.0 + 1);
    interrupt();
    let mut present = true;
    let error = profile
        .retire_upload_location(7, SECOND, |progress| {
            assert_eq!(progress.phase(), Phase::Confirmed(Completion::File(2)));
            assert!(progress.matches_session(
                &Upload::restore("https://upload.put.io/files/fixture", 3).unwrap()
            ));
            present = false;
            Ok(())
        })
        .unwrap_err();
    assert!(!present);
    assert!(
        error.to_string().contains("receipt interruption"),
        "{error}"
    );
    drop(profile);
    db.execute_batch("DROP TRIGGER interrupt").unwrap();
    drop(db);
    let mut profile = open()?;
    assert_eq!(profile.runtime()?, confirmed);
    assert!(profile.operation(7, SECOND)?.upload_cleanup_pending());
    profile.retire_upload_location(7, SECOND, |progress| {
        assert_eq!(progress.phase(), Phase::Confirmed(Completion::File(2)));
        assert!(!present);
        Ok(())
    })?;
    drop(profile);
    assert_eq!(retry(&case, &source)?, RemoteDecision::Recovered);
    case.checkpoint(2, &[(2, MOVIE, MOVIE)])?;
    Ok(())
}

#[test]
fn recovered_original_explains_the_retained_binding_after_restart() -> io::Result<()> {
    for receipt in [None, Some(Completion::File(2))] {
        let case = pending(receipt)?;
        case.files(&[(2, MOVIE, b"new")])?;
        let source = upload_listing(&case, true)?;
        assert_eq!(retry(&case, &source)?, RemoteDecision::Recovered);
        let before = Profile::open(&case.root)?.runtime()?;
        for _ in 0..2 {
            let owner = case.start()?;
            let snapshot = case.call(op(SECOND, Step::Inspect))?;
            let operation = snapshot.operation.unwrap();
            assert_eq!(operation.outcome, Outcome::Recovered);
            assert_eq!(operation.remote, 2);
            assert!(operation.retry.is_none());
            if receipt.is_none() {
                let warning = snapshot.warning.expect("missing retained session guidance");
                assert!(warning.contains("upload session reference"));
                assert!(warning.contains("Do not resubmit"));
                assert!(!warning.contains("https:"));
            } else {
                assert!(snapshot.warning.is_none());
            }
            drop(owner);
            assert_eq!(retry(&case, &source)?, RemoteDecision::Recovered);
            assert_eq!(Profile::open(&case.root)?.runtime()?, before);
        }
        assert_eq!(
            case._fixture.finish()?.requests,
            [sync_testkit::api::VALIDATE; 3]
        );
    }
    Ok(())
}

#[test]
fn only_a_matching_file_receipt_can_identify_a_replacement() -> io::Result<()> {
    for receipt in [
        Some(Completion::Transfer(9)),
        Some(Completion::File(2)),
        None,
    ] {
        let case = pending(receipt)?;
        case.files(&[(9, MOVIE, b"new")])?;
        assert_eq!(
            retry(&case, &upload_listing(&case, true)?)?,
            RemoteDecision::Inspect
        );
        case.checkpoint(1, &[(2, MOVIE, MOVIE)])?;
        case.files(&[(2, MOVIE, b"new")])?;
        let expected = if matches!(receipt, Some(Completion::Transfer(_))) {
            RemoteDecision::Inspect
        } else {
            RemoteDecision::Recovered
        };
        assert_eq!(retry(&case, &upload_listing(&case, true)?)?, expected);
    }
    Ok(())
}

#[test]
fn wrong_scope_and_missing_or_inconsistent_bytes_keep_the_original_claim() -> io::Result<()> {
    use sync_core::folders::{Catalog, Entry, FileId};
    let case = pending(Some(Completion::File(9)))?;
    let listing = |account, parent| {
        Catalog::new(
            account,
            [(1, 0, "Films"), (5, 1, "Extras"), (9, parent, MOVIE)].map(|(id, parent, name)| {
                Entry {
                    id: FileId::new(id),
                    parent: FileId::new(parent),
                    name: name.into(),
                    directory: id != 9,
                    version: None,
                }
            }),
        )?
        .with_complete_trees(&[FileId::new(1)])
    };
    let bytes = || [(9, b"new".to_vec())].into();
    let foreign = Source::new(listing(8, 1)?, bytes())?;
    assert!(retry(&case, &foreign).is_err());
    let nested = Source::new(listing(7, 5)?, bytes())?;
    let missing = Source::new(listing(7, 1)?, Default::default())?;
    let mut inconsistent = Source::new(listing(7, 1)?, [(9, b"bad".to_vec())].into())?;
    std::sync::Arc::make_mut(&mut inconsistent.catalog).verify_bytes(9, b"new")?;
    for source in [nested, missing, inconsistent] {
        assert_eq!(retry(&case, &source)?, RemoteDecision::Inspect);
    }
    case.checkpoint(1, &[(2, MOVIE, MOVIE)])?;
    Ok(())
}

#[test]
fn replacement_cannot_take_another_files_binding_or_request() -> io::Result<()> {
    for committed in [false, true] {
        let case = Case::new()?;
        case.files(&[(2, MOVIE, b"old"), (9, "other", b"other")])?;
        let owner = case.pair_with("two-way")?;
        case.commit(FIRST, 2)?;
        fs::write(case.local.join(MOVIE), b"new")?;
        if committed {
            case.commit(THIRD, 9)?;
        } else {
            case.verify(THIRD, 9)?;
        }
        drop(owner);
        submit(&case, 2, SECOND, Some(Completion::File(9)))?;
        if !committed {
            let _owner = case.start()?;
            let error = case.call(commit(THIRD)).unwrap_err();
            assert!(error.to_string().contains(SECOND), "{error}");
            assert!(!case.local.join("other").try_exists()?);
        }
        case.files(&[(9, MOVIE, b"new")])?;
        let source = upload_listing(&case, true)?;
        assert_eq!(retry(&case, &source)?, RemoteDecision::Inspect);
        let owner = case.start()?;
        assert_eq!(case.status(op(SECOND, Step::Inspect))?, Outcome::Ambiguous);
        if committed {
            assert_eq!(fs::read(case.local.join("other"))?, b"other");
            case.checkpoint(2, &[(2, MOVIE, MOVIE), (9, "other", "other")])?;
        } else {
            case.checkpoint(1, &[(2, MOVIE, MOVIE)])?;
            assert_eq!(case.status(op(THIRD, Step::Cancel))?, Outcome::Cancelled);
            drop(owner);
            assert_eq!(retry(&case, &source)?, RemoteDecision::Recovered);
        }
    }
    Ok(())
}

#[test]
fn stop_during_failed_transfer_lookup_preserves_the_claim() -> io::Result<()> {
    let case = pending(Some(Completion::Transfer(55)))?;
    case.files(&[(9, MOVIE, b"new")])?;
    let source = upload_listing(&case, true)?;
    let profile = Profile::open(&case.root)?;
    let before = profile.runtime()?;
    let result = profile.upload_readback(&source.catalog, 2, "films", 2, SECOND, |id| {
        profile.stop(true)?;
        Ok(putio_sdk::Transfer {
            id,
            file: None,
            status: putio_sdk::TransferStatus::Failed,
        })
    });
    assert!(matches!(result, Err(error) if error.to_string().contains("Sync stopped")));
    drop(profile);
    let profile = Profile::open(&case.root)?;
    assert_eq!(profile.runtime()?, (before.0 + 1, true));
    let (op, warning) = profile.inspect_operation(7, SECOND)?;
    assert!(warning.unwrap().contains("received a transfer ID"));
    assert!(!op.upload_cleanup_pending());
    assert_eq!(op.mapping.id, 2);
    Ok(())
}

#[test]
fn stop_during_completed_transfer_lookup_blocks_media_until_start() -> io::Result<()> {
    use putio_sdk::{FileId, Transfer, TransferStatus};
    let case = pending(Some(Completion::Transfer(55)))?;
    case.files(&[(9, MOVIE, b"new")])?;
    let source = upload_listing(&case, true)?;
    let completed = |id| {
        assert_eq!(id, 55);
        Ok(Transfer {
            id,
            file: Some(FileId::new(9)),
            status: TransferStatus::Completed,
        })
    };
    let profile = Profile::open(&case.root)?;
    let before = profile.runtime()?;
    let result = profile.upload_readback(&source.catalog, 2, "films", 2, SECOND, |id| {
        profile.stop(true)?;
        completed(id)
    });
    assert!(
        matches!(result, Err(error) if error.to_string().contains("Sync stopped")),
        "completed lookup did not honor Stop before media readback"
    );
    drop(profile);
    let profile = Profile::open(&case.root)?;
    assert_eq!(profile.runtime()?, (before.0 + 1, true));
    let (op, warning) = profile.inspect_operation(7, SECOND)?;
    assert!(warning.unwrap().contains("received a transfer ID"));
    assert!(!op.upload_cleanup_pending());
    assert!(
        profile
            .upload_readback(&source.catalog, 2, "films", 2, SECOND, |_| {
                panic!("lookup while stopped")
            })
            .is_err()
    );
    profile.stop(false)?;
    let target = profile
        .upload_readback(&source.catalog, 2, "films", 2, SECOND, completed)?
        .unwrap();
    assert_eq!((target.transfer_id(), target.id.get()), (Some(55), 9));
    assert_eq!(profile.runtime()?, (before.0 + 2, false));
    Ok(())
}

#[test]
fn failed_transfer_survives_restart_until_fresh_confirmation() -> io::Result<()> {
    use putio_sdk::{FileId, Transfer, TransferStatus};
    for after_media in [false, true] {
        let case = pending(Some(Completion::Transfer(55)))?;
        case.files(&[(9, MOVIE, b"new")])?;
        let source = upload_listing(&case, true)?;
        let completed = || Transfer {
            id: 55,
            file: Some(FileId::new(9)),
            status: TransferStatus::Completed,
        };
        let failed = |id| Transfer {
            id,
            file: None,
            status: TransferStatus::Failed,
        };
        let lookup = |profile: &Profile, result| {
            profile.upload_readback(&source.catalog, 2, "films", 2, SECOND, |id| {
                assert_eq!(id, 55);
                Ok(result)
            })
        };
        let mut profile = Profile::open(&case.root)?;
        let before = profile.runtime()?;
        assert!(lookup(&profile, failed(56))?.is_none());
        assert_eq!(profile.runtime()?, before);
        let report = |profile: &mut Profile| -> io::Result<()> {
            if after_media {
                let target = lookup(profile, completed())?.unwrap();
                profile.confirm_transfer(SECOND, target, failed(55), &source)?;
            } else {
                assert!(lookup(profile, failed(55))?.is_none());
            }
            Ok(())
        };
        let db = Connection::open(case.root.join("runtime.sqlite")).unwrap();
        db.execute_batch(
            "CREATE TRIGGER interrupt BEFORE UPDATE OF cursor ON runtime
             BEGIN SELECT RAISE(ABORT, 'failed transfer interruption'); END;",
        )
        .unwrap();
        let error = report(&mut profile).unwrap_err();
        assert!(
            error.to_string().contains("failed transfer interruption"),
            "{error}"
        );
        drop(profile);
        db.execute_batch("DROP TRIGGER interrupt").unwrap();
        drop(db);
        let mut profile = Profile::open(&case.root)?;
        assert_eq!(profile.runtime()?, before);
        let (op, warning) = profile.inspect_operation(7, SECOND)?;
        assert!(warning.unwrap().contains("received a transfer ID"));
        assert!(!op.upload_cleanup_pending());
        assert!(profile.upload_wakeups(7)?.is_empty());
        report(&mut profile)?;
        drop(profile);
        assert_eq!(retry(&case, &source)?, RemoteDecision::Inspect);
        let mut profile = Profile::open(&case.root)?;
        let (op, warning) = profile.inspect_operation(7, SECOND)?;
        let warning = warning.unwrap();
        assert!(warning.contains("reported a failed transfer"), "{warning}");
        assert!(warning.contains("Do not resubmit"));
        assert_eq!(op.mapping.id, 2);
        assert!(!op.upload_cleanup_pending());
        assert!(profile.upload_wakeups(7)?.is_empty());
        let saved = profile.runtime()?;
        assert_eq!(saved.0, before.0 + 1);
        assert!(lookup(&profile, failed(55))?.is_none());
        assert_eq!(profile.runtime()?, saved);
        let target = lookup(&profile, completed())?.unwrap();
        profile.confirm_transfer(SECOND, target, completed(), &source)?;
        assert!(profile.operation(7, SECOND)?.upload_cleanup_pending());
        profile.retire_upload_location(7, SECOND, |_| Ok(()))?;
        drop(profile);
        assert_eq!(retry(&case, &source)?, RemoteDecision::Recovered);
        case.checkpoint(2, &[(9, MOVIE, MOVIE)])?;
    }
    Ok(())
}

#[test]
fn transfer_confirmation_rechecks_ownership_after_readback() -> io::Result<()> {
    let case = pending(Some(Completion::Transfer(55)))?;
    let completed = || putio_sdk::Transfer {
        id: 55,
        file: Some(putio_sdk::FileId::new(9)),
        status: putio_sdk::TransferStatus::Completed,
    };
    case.files(&[(9, MOVIE, b"new")])?;
    let source = upload_listing(&case, true)?;
    let readback = |profile: &Profile, source: &Source| {
        profile.upload_readback(&source.catalog, 2, "films", 2, SECOND, |id| {
            assert_eq!(id, 55);
            Ok(completed())
        })
    };
    let mut profile = Profile::open(&case.root)?;
    let target =
        readback(&profile, &source)?.expect("transfer should qualify before the competing claim");
    assert_eq!(target.id.get(), 9);
    case.files(&[(2, MOVIE, b"old"), (9, "other", b"other")])?;
    let other = upload_listing(&case, true)?;
    profile.prepare_local(&other, 2, "films", 9, THIRD, |_| Ok(()))?;
    let before = profile.runtime()?;
    profile.confirm_transfer(SECOND, target, completed(), &source)?;
    assert_eq!(
        profile.runtime()?,
        before,
        "competing claim allowed cleanup"
    );
    drop(profile);
    let mut profile = Profile::open(&case.root)?;
    assert!(!profile.operation(7, SECOND)?.upload_cleanup_pending());
    assert!(profile.upload_wakeups(7)?.is_empty());
    assert!(readback(&profile, &source)?.is_none());
    assert!(
        profile
            .retire_upload_location(7, SECOND, |_| panic!("premature cleanup"))
            .is_err()
    );
    profile.cancel(7, THIRD, || Ok(other), |_| Ok(()))?;
    case.files(&[(9, MOVIE, b"new")])?;
    let source = upload_listing(&case, true)?;
    let target = readback(&profile, &source)?.expect("cancel should release the competing claim");
    profile.confirm_transfer(SECOND, target, completed(), &source)?;
    drop(profile);
    let mut profile = Profile::open(&case.root)?;
    let op = profile.operation(7, SECOND)?;
    assert!(op.upload_cleanup_pending());
    assert_eq!(op.mapping.id, 2);
    assert_eq!(
        profile.upload_wakeups(7)?,
        [(SECOND.to_owned(), std::time::UNIX_EPOCH)]
    );
    profile.retire_upload_location(7, SECOND, |progress| {
        assert_eq!(progress.phase(), Phase::Confirmed(Completion::File(9)));
        Ok(())
    })?;
    assert!(profile.upload_wakeups(7)?.is_empty());
    drop(profile);
    assert_eq!(retry(&case, &source)?, RemoteDecision::Recovered);
    case.checkpoint(2, &[(9, MOVIE, MOVIE)])?;
    Ok(())
}

#[test]
fn shared_transfer_receipt_blocks_both_lookups_after_restart() -> io::Result<()> {
    let case = Case::new()?;
    case.files(&[(2, MOVIE, b"old"), (3, "other", b"old")])?;
    let owner = case.pair_with("two-way")?;
    case.commit(FIRST, 2)?;
    case.commit(THIRD, 3)?;
    for name in [MOVIE, "other"] {
        fs::write(case.local.join(name), b"new")?;
    }
    drop(owner);
    for (id, request) in [(2, SECOND), (3, FOURTH)] {
        submit(&case, id, request, Some(Completion::Transfer(55)))?;
    }
    for (id, name, request) in [(2, MOVIE, SECOND), (3, "other", FOURTH)] {
        case.files(&[(9, name, b"new")])?;
        let source = upload_listing(&case, true)?;
        let profile = Profile::open(&case.root)?;
        let before = profile.runtime()?;
        let target = profile.upload_readback(&source.catalog, 2, "films", id, request, |_| {
            panic!("lookup with conflicting transfer ownership")
        })?;
        assert!(target.is_none());
        assert_eq!(profile.runtime()?, before);
        assert!(!profile.operation(7, request)?.upload_cleanup_pending());
    }
    Ok(())
}

#[test]
fn conflicting_file_receipts_stay_pending_across_restart() -> io::Result<()> {
    let case = Case::new()?;
    case.files(&[(2, MOVIE, b"old"), (3, "other", b"old")])?;
    let owner = case.pair_with("two-way")?;
    case.commit(FIRST, 2)?;
    case.commit(THIRD, 3)?;
    for name in [MOVIE, "other"] {
        fs::write(case.local.join(name), b"new")?;
    }
    drop(owner);
    submit(&case, 2, SECOND, Some(Completion::File(9)))?;
    submit(&case, 3, FOURTH, Some(Completion::File(9)))?;
    for (id, name, request) in [(2, MOVIE, SECOND), (3, "other", FOURTH)] {
        case.files(&[(9, name, b"new")])?;
        let source = upload_listing(&case, true)?;
        assert_eq!(
            Profile::open(&case.root)?.remote_update(&source, 2, "films", id, request)?,
            RemoteDecision::Inspect
        );
    }
    case.checkpoint(2, &[(2, MOVIE, MOVIE), (3, "other", "other")])?;
    Ok(())
}

#[test]
fn replacement_requires_unique_verified_file_at_the_exact_destination() -> io::Result<()> {
    let case = pending(Some(Completion::File(9)))?;
    for files in [
        vec![],
        vec![(8, MOVIE, b"new".as_slice())],
        vec![(9, "Movie.mp4", b"new")],
        vec![(9, MOVIE, b"bad")],
        vec![(9, MOVIE, b"new"), (2, "moved", b"old")],
        vec![(9, MOVIE, b"new"), (2, MOVIE, b"new")],
        vec![(9, MOVIE, b"new"), (8, MOVIE, b"new")],
        vec![(9, MOVIE, b"new"), (8, "MOVIE.MP4", b"old")],
    ] {
        case.files(&files)?;
        assert_eq!(
            retry(&case, &upload_listing(&case, true)?)?,
            RemoteDecision::Inspect,
            "{files:?}"
        );
    }
    case.files(&[(9, MOVIE, b"new")])?;
    assert!(retry(&case, &upload_listing(&case, false)?).is_err());
    let owner = case.start()?;
    let config = fs::read_to_string(case.root.join("config.toml"))?;
    let preview = case.call(Command::Preview {
        account: 7,
        revision: 2,
        config: format!("{config}\nexclude = ['{MOVIE}']\n"),
    })?;
    let token = preview.folders.unwrap().preview.unwrap().token;
    case.call(Command::Apply { token })?;
    drop(owner);
    assert_eq!(
        retry(&case, &upload_listing(&case, true)?)?,
        RemoteDecision::Inspect
    );
    case.checkpoint(1, &[(2, MOVIE, MOVIE)])?;
    let _owner = case.start()?;
    assert_eq!(case.status(op(SECOND, Step::Inspect))?, Outcome::Ambiguous);
    Ok(())
}

#[test]
fn failed_operation_write_rolls_back_the_mapping_and_receipt_together() -> io::Result<()> {
    let case = pending(Some(Completion::File(9)))?;
    case.files(&[(9, MOVIE, b"new")])?;
    let db = Connection::open(case.root.join("runtime.sqlite")).unwrap();
    db.execute_batch(
        "CREATE TRIGGER interrupt BEFORE UPDATE ON operations WHEN OLD.ambiguous=1 AND NEW.ambiguous=0
         BEGIN SELECT RAISE(ABORT, 'fixture interruption'); END;",
    ).unwrap();
    let error = retry(&case, &upload_listing(&case, true)?).unwrap_err();
    assert!(
        error.to_string().contains("fixture interruption"),
        "{error}"
    );
    case.checkpoint(1, &[(2, MOVIE, MOVIE)])?;
    db.execute_batch("DROP TRIGGER interrupt").unwrap();
    assert_eq!(
        retry(&case, &upload_listing(&case, true)?)?,
        RemoteDecision::Recovered
    );
    case.checkpoint(2, &[(9, MOVIE, MOVIE)])?;
    let data: Vec<u8> = db
        .query_row("SELECT data FROM operations WHERE id=?1", [SECOND], |row| {
            row.get(0)
        })
        .unwrap();
    for pointer in [
        "/upload/phase/Confirmed/File",
        "/change/Rebind/from",
        "/change/Rebind/previous/content/version/size",
    ] {
        let mut record: serde_json::Value = serde_json::from_slice(&data)?;
        *record.pointer_mut(pointer).unwrap() = 8.into();
        db.execute(
            "UPDATE operations SET data=?1 WHERE id=?2",
            rusqlite::params![serde_json::to_vec(&record)?, SECOND],
        )
        .unwrap();
        assert!(Profile::open(&case.root).is_err(), "{pointer}");
    }
    Ok(())
}

#[test]
fn restart_replays_only_the_acknowledged_mapping_and_preserves_edits() -> io::Result<()> {
    for edit in ["unchanged", "in-place", "atomic", "deleted"] {
        let case = pending(Some(Completion::File(9)))?;
        let local = case.local.join(MOVIE);
        let inode = local.metadata()?.ino();
        match edit {
            "in-place" => fs::write(&local, b"later")?,
            "atomic" => {
                let temp = case.local.join("save");
                fs::write(&temp, b"later")?;
                fs::rename(temp, &local)?;
            }
            "deleted" => fs::remove_file(&local)?,
            _ => (),
        }
        case.files(&[(9, MOVIE, b"new")])?;
        for _ in 0..2 {
            let source = upload_listing(&case, true)?;
            assert_eq!(retry(&case, &source)?, RemoteDecision::Recovered);
            case.checkpoint(2, &[(9, MOVIE, MOVIE)])?;
            let mut profile = Profile::open(&case.root)?;
            let recovered = profile.operation(7, SECOND)?;
            assert_eq!(recovered.mapping.id, 9);
            assert_eq!(recovered.receipt().unwrap().identity, inode);
            assert!(
                profile
                    .remote_update(&source, 2, "films", 9, SECOND)
                    .is_err()
            );
        }
        let owner = case.start()?;
        let operation = case.call(op(SECOND, Step::Inspect))?.operation.unwrap();
        assert_eq!(operation.outcome, Outcome::Recovered);
        assert_eq!(operation.remote, 9);
        let plan = case.plan()?;
        if edit == "unchanged" {
            assert!(plan.is_empty(), "{plan:?}");
            assert_eq!(fs::read(&local)?, b"new");
        } else {
            let expected = match edit {
                "in-place" => Action::Upload,
                "atomic" => Action::Blocked,
                "deleted" => Action::ReviewMissingLocal,
                _ => unreachable!(),
            };
            assert_eq!(plan.len(), 1, "{plan:?}");
            assert_eq!(plan[0].remote, Some(9));
            assert_eq!(plan[0].action, expected);
            if edit == "deleted" {
                assert!(!local.try_exists()?);
            } else {
                assert_eq!(fs::read(&local)?, b"later");
            }
        }
        drop(owner);
        if edit == "in-place" {
            let source = upload_listing(&case, true)?;
            assert!(matches!(
                Profile::open(&case.root)?.remote_update(&source, 2, "films", 9, THIRD)?,
                RemoteDecision::SubmitOnce(_)
            ));
        }
    }
    Ok(())
}
