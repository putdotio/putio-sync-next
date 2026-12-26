use super::super::exercise_from;
use super::*;
use crate::service::auth::{Auth, State, Wakeups, upload};

pub(super) fn authenticated(transport: Https) -> Auth {
    let mut auth = Auth::new(transport.clone(), None);
    auth.client = client(transport);
    auth.state = State::Active(putio_sdk::Session {
        user_id: 7,
        token_id: 42,
    });
    auth
}

pub(in crate::service::auth) fn slot(profile: &Path) -> Location {
    Location::open(profile, 7, REQUEST, 9).unwrap()
}

pub(in crate::service::auth) fn interrupt(
    base: &Path,
    mock: Option<fn(&Path) -> Location>,
) -> io::Result<()> {
    let (root, _) = seed(base)?;
    let location = mock.unwrap_or(slot)(&root);
    assert!(matches!(location.load(), Err(Failure::Missing)));
    let stored = journey(
        &root,
        [
            ("POST", Reply::Headers(CREATED)),
            ("HEAD", Reply::Offset),
            (
                "PATCH",
                Reply::Headers("204 No Content\r\nUpload-Offset: 2"),
            ),
            ("HEAD", Reply::Offset),
            (
                "PATCH",
                Reply::LostAfterPrefix {
                    sent: 2..6,
                    accepted: 2,
                },
            ),
        ],
        move |root, server| {
            let runtime = owner_runtime()?;
            let mut profile = Profile::open(root)?;
            let transport = server.transport();
            transport.attach(profile.deadlines())?;
            transport.set_time(100);
            let mut owner = crate::service::auth::Owner::new(authenticated(transport));
            let command = owner.prepare_with(
                &mut profile,
                prepare_upload(),
                &runtime,
                |_, _, _, _| -> io::Result<Location> {
                    panic!("unverified listing opened storage")
                },
            )?;
            assert!(
                runtime
                    .block_on(owner.dispatch(&mut profile, root, command))
                    .is_err()
            );
            assert!(profile.operation(7, REQUEST).is_err());
            owner.install(&mut profile, Ok((*listing(2, b"old")?.catalog).clone()))?;
            let command = if mock.is_some() {
                owner.prepare_with(
                    &mut profile,
                    prepare_upload(),
                    &runtime,
                    |path, account, request, length| {
                        assert_eq!((path, account, request, length), (root, 7, REQUEST, 9));
                        Ok(&location)
                    },
                )?
            } else {
                owner.prepare_upload(&mut profile, prepare_upload(), &runtime)?
            };
            assert!(matches!(command, sync_client::Command::Snapshot));
            let snapshot = runtime.block_on(owner.dispatch(&mut profile, root, command))?;
            assert_eq!(snapshot.account, Some(7));
            assert_eq!(snapshot.cursor, profile.runtime()?.0);
            assert!(location.load().unwrap().location() == LOCATION);
            check_private(root)?;
            drop(owner);
            drop(profile);
            check_pending(root, Phase::Bound, (0, 0))?;
            let attempt = attempts_with_slot(root, server, location);
            assert_eq!(attempt(2, 100)?, Phase::Bound);
            failure(attempt(4, 100), ErrorKind::Transport);
            check_pending(root, Phase::Bound, (2, 6))
        },
    );
    assert_eq!(stored, DATA[..4]);
    check_private(&root)?;
    fs::write(base.join("server-prefix"), stored)
}

pub(in crate::service::auth) fn resume(base: &Path, mock: Option<Location>) -> io::Result<()> {
    let root = base.join("profile");
    check_pending(&root, Phase::Bound, (2, 6))?;
    let prefix = fs::read(base.join("server-prefix"))?;
    assert_eq!(prefix, DATA[..4]);
    let profile = root.clone();
    let stored = exercise_from(
        DATA,
        prefix,
        [("HEAD", Reply::Offset), ("PATCH", Reply::Complete)],
        async move |server| {
            tokio::task::spawn_blocking(move || -> io::Result<()> {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()?;
                let mut owner = Profile::open(&profile)?;
                let transport = server.transport();
                transport.attach(owner.deadlines())?;
                transport.set_time(100);
                let mut auth = authenticated(transport.clone());
                let catalog = listing(2, b"old")?.catalog;
                let mut wakeups = Wakeups::default();
                let tick = |wakeups: &mut Wakeups, owner: &mut Profile, auth: &mut Auth| match &mock
                {
                    Some(slot) => wakeups.drive(owner, &catalog, auth, &runtime, |_, _| Ok(slot)),
                    None => wakeups.drive(owner, &catalog, auth, &runtime, upload::native),
                };
                assert!(
                    tick(&mut wakeups, &mut owner, &mut auth)?.unwrap() >= Duration::from_secs(1)
                );
                transport.set_time(102);
                assert_eq!(
                    tick(&mut wakeups, &mut owner, &mut auth)?,
                    Some(Duration::ZERO)
                );
                assert!(owner.operation(7, REQUEST)?.upload_cleanup_pending());
                check_private(&profile)?;
                drop(auth);
                drop(transport);
                drop(owner);
                check_pending(&profile, Phase::Confirmed(Completion::File(42)), (9, 9))?;
                let mut owner = Profile::open(&profile)?;
                let mut auth = authenticated(server.transport());
                let mut wakeups = Wakeups::default();
                let reconcile = |owner: &mut Profile| {
                    owner.begin_upload(&listing(42, DATA)?, 3, "files", 2, REQUEST, |_| {
                        panic!("duplicate POST")
                    })
                };
                assert_eq!(reconcile(&mut owner)?, RemoteDecision::Inspect);
                if let Some(slot) = &mock {
                    assert!(slot.load().is_ok());
                    let wrong = Location::mock(&profile, 7, REQUEST, 9);
                    wrong
                        .save(&Upload::restore("https://upload.put.io/files/other", 9).unwrap())
                        .unwrap();
                    Wakeups::default().drive(
                        &mut owner,
                        &catalog,
                        &mut auth,
                        &runtime,
                        |_, _| Ok(&wrong),
                    )?;
                    assert!(wrong.load().is_ok());
                    assert!(owner.operation(7, REQUEST)?.upload_cleanup_pending());
                    let db = rusqlite::Connection::open(profile.join("runtime.sqlite")).unwrap();
                    db.execute_batch(
                        "CREATE TRIGGER interrupt BEFORE UPDATE ON operations
                        BEGIN SELECT RAISE(ABORT, 'cleanup interrupted'); END;",
                    )
                    .unwrap();
                    tick(&mut wakeups, &mut owner, &mut auth)?;
                    assert!(matches!(slot.load(), Err(Failure::Missing)));
                    assert!(owner.operation(7, REQUEST)?.upload_cleanup_pending());
                    db.execute_batch("DROP TRIGGER interrupt").unwrap();
                    drop(db);
                    drop(owner);
                    owner = Profile::open(&profile)?;
                    wakeups = Wakeups::default();
                }
                assert_eq!(
                    tick(&mut wakeups, &mut owner, &mut auth)?,
                    Some(Duration::ZERO)
                );
                assert!(!owner.operation(7, REQUEST)?.upload_cleanup_pending());
                assert_eq!(tick(&mut wakeups, &mut owner, &mut auth)?, None);
                crate::service::auth::tests::readback(|transport| {
                    use sync_client::Command;
                    transport.set_time(200);
                    transport.attach(owner.deadlines())?;
                    let connect = |owner: &mut Profile| -> io::Result<_> {
                        let mut service =
                            crate::service::auth::Owner::new(authenticated(transport.clone()));
                        runtime.block_on(service.dispatch(
                            owner,
                            &profile,
                            Command::Plan {
                                account: 7,
                                name: "files".into(),
                            },
                        ))?;
                        Ok(service)
                    };
                    let before = owner.runtime()?;
                    let mut service = connect(&mut owner)?;
                    assert!(
                        service
                            .prepare_with(
                                &mut owner,
                                prepare_upload(),
                                &runtime,
                                |_, _, _, _| -> io::Result<Location> {
                                    panic!("duplicate creation")
                                },
                            )
                            .is_err()
                    );
                    assert_eq!(service.account(), None);
                    assert_eq!(owner.runtime()?, before);
                    let mut service = connect(&mut owner)?;
                    let mut replay = |owner: &mut Profile| -> io::Result<()> {
                        let command = service.prepare_with(
                            owner,
                            prepare_upload(),
                            &runtime,
                            |_, _, _, _| -> io::Result<Location> { panic!("duplicate creation") },
                        )?;
                        assert!(matches!(command, Command::Snapshot));
                        let snapshot =
                            runtime.block_on(service.dispatch(owner, &profile, command))?;
                        assert_eq!(snapshot.account, Some(7));
                        assert_eq!(snapshot.cursor, owner.runtime()?.0);
                        Ok(())
                    };
                    for now in [200, 799] {
                        transport.set_time(now);
                        assert_eq!(
                            replay(&mut owner).unwrap_err().kind(),
                            io::ErrorKind::WouldBlock
                        );
                        assert_eq!(
                            owner.deadlines().media(SystemTime::now())?,
                            Some(UNIX_EPOCH + Duration::from_secs(800))
                        );
                        assert_eq!(owner.deadlines().api(SystemTime::now())?, None);
                        assert_eq!(owner.runtime()?, before);
                    }
                    transport.set_time(800);
                    for _ in 0..2 {
                        assert_eq!(
                            replay(&mut owner).unwrap_err().kind(),
                            io::ErrorKind::InvalidData
                        );
                        assert_eq!(owner.runtime()?, before);
                    }
                    assert_eq!(owner.runtime()?, before);
                    replay(&mut owner)?;
                    assert_eq!(owner.runtime()?, before);
                    assert_eq!(owner.operation(7, REQUEST)?.mapping.id, 2);
                    replay(&mut owner)?;
                    assert_eq!(owner.operation(7, REQUEST)?.mapping.id, 42);
                    assert!(owner.plan(&listing(42, DATA)?.catalog, "files")?.is_empty());
                    let recovered = owner.runtime()?;
                    replay(&mut owner)?;
                    assert_eq!(owner.runtime()?, recovered);
                    Ok(())
                })?;
                Ok(())
            })
            .await
            .unwrap()
            .unwrap();
        },
    );
    assert_eq!(stored, DATA);
    assert_eq!(fs::read(base.join("files").join(NAME))?, DATA);
    let op = Profile::open(&root)?.operation(7, REQUEST)?;
    assert_eq!(op.mapping.id, 42);
    assert!(matches!(op.outcome, Outcome::Recovered(_)));
    check_private(&root)
}

#[test]
fn owner_refuses_creation_after_listing_failure_or_without_isolation() -> io::Result<()> {
    let scratch = tempfile::tempdir()?;
    let (root, _) = seed(scratch.path())?;
    let stored = journey(&root, [], |root, server| {
        let runtime = owner_runtime()?;
        let mut profile = Profile::open(root)?;
        let before = profile.runtime()?;
        for (isolated, paused) in [(false, false), (true, true)] {
            let mut transport = server.transport();
            transport.isolated = isolated;
            let mut owner = crate::service::auth::Owner::new(authenticated(transport));
            owner.install(&mut profile, Ok((*listing(2, b"old")?.catalog).clone()))?;
            if paused {
                assert!(
                    owner
                        .install(&mut profile, Err(io::Error::other("listing interrupted")))
                        .is_err()
                );
            }
            let command = owner.prepare_with(
                &mut profile,
                prepare_upload(),
                &runtime,
                |_, _, _, _| -> io::Result<Location> {
                    panic!("unexpected private storage access")
                },
            )?;
            assert!(matches!(command, sync_client::Command::PrepareLocal { .. }));
            assert!(
                runtime
                    .block_on(owner.dispatch(&mut profile, root, command))
                    .is_err()
            );
            assert_eq!(profile.runtime()?, before);
            assert!(profile.operation(7, REQUEST).is_err());
        }
        Ok(())
    });
    assert!(stored.is_empty());
    Ok(())
}

#[test]
fn live_transport_cannot_dispatch_a_persisted_upload() -> io::Result<()> {
    let scratch = tempfile::tempdir()?;
    interrupt(
        scratch.path(),
        Some(|profile| Location::mock(profile, 7, REQUEST, 9)),
    )?;
    let mut profile = Profile::open(&scratch.path().join("profile"))?;
    let transport = Https::new(reqwest::Client::builder())?;
    transport.set_time(102);
    let mut auth = authenticated(transport);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    assert_eq!(profile.upload_wakeups(7)?.len(), 1);
    let delay = Wakeups::default().drive(
        &mut profile,
        &listing(2, b"old")?.catalog,
        &mut auth,
        &runtime,
        |_, _| -> io::Result<Location> { panic!("live vault access") },
    )?;
    assert_eq!(delay, None);
    Ok(())
}

#[test]
fn uncertain_and_transfer_receipts_keep_the_private_location() -> io::Result<()> {
    for (reply, expected, read_original) in [
        (Reply::Lost, Phase::ReceiptUnknown, false),
        (Reply::Lost, Phase::ReceiptUnknown, true),
        (
            Reply::Headers("204 No Content\r\nUpload-Offset: 9\r\nPutio-Transfer-Id: 55"),
            Phase::Confirmed(Completion::Transfer(55)),
            false,
        ),
    ] {
        let scratch = tempfile::tempdir()?;
        let base = scratch.path();
        interrupt(base, Some(|profile| Location::mock(profile, 7, REQUEST, 9)))?;
        let root = base.join("profile");
        let profile = root.clone();
        let lost = expected == Phase::ReceiptUnknown;
        let run = async move |server: Endpoint| {
            tokio::task::spawn_blocking(move || -> io::Result<()> {
                let mut owner = Profile::open(&profile)?;
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()?;
                let transport = server.transport();
                transport.set_time(102);
                let mut auth = authenticated(transport.clone());
                let catalog = listing(2, b"old")?.catalog;
                let location = Location::mock(&profile, 7, REQUEST, 9);
                location
                    .save(&Upload::restore(LOCATION, 9).unwrap())
                    .unwrap();
                let mut wakeups = Wakeups::default();
                let mut tick = || {
                    wakeups.drive(&mut owner, &catalog, &mut auth, &runtime, |_, _| {
                        Ok(&location)
                    })
                };
                assert_eq!(tick()?, Some(Duration::ZERO));
                if lost {
                    transport.set_time(110);
                    assert_eq!(tick()?, Some(Duration::ZERO));
                }
                assert_eq!(tick()?, None);
                assert!(location.load().is_ok());
                assert!(
                    owner
                        .retire_upload_location(7, REQUEST, |_| panic!("unexpected cleanup"))
                        .is_err()
                );
                if lost && !read_original {
                    let fresh = listing(2, DATA)?;
                    let recover = |owner: &mut Profile| {
                        owner.begin_upload(&fresh, 3, "files", 2, REQUEST, |_| {
                            panic!("duplicate POST")
                        })
                    };
                    assert_eq!(recover(&mut owner)?, RemoteDecision::Recovered);
                    let saved = owner.runtime()?;
                    drop(owner);
                    let mut reopened = Profile::open(&profile)?;
                    let op = reopened.operation(7, REQUEST)?;
                    let binding = serde_json::to_value(&op)?["upload"].take();
                    assert!(!binding.is_null(), "lost the private session binding");
                    let progress: Progress = serde_json::from_value(binding)?;
                    assert_eq!(op.outcome, Outcome::Recovered(progress.source()));
                    assert_eq!(progress.phase(), Phase::ReceiptUnknown);
                    assert!(progress.matches_session(&location.load().unwrap()));
                    assert!(reopened.upload_wakeups(7)?.is_empty());
                    assert_eq!(recover(&mut reopened)?, RemoteDecision::Recovered);
                    assert_eq!(reopened.runtime()?, saved);
                }
                Ok(())
            })
            .await
            .unwrap()
            .unwrap()
        };
        let prefix = fs::read(base.join("server-prefix"))?;
        let stored = if lost {
            exercise_from(
                DATA,
                prefix,
                [
                    ("HEAD", Reply::Offset),
                    ("PATCH", reply),
                    ("HEAD", Reply::Offset),
                ],
                run,
            )
        } else {
            exercise_from(
                DATA,
                prefix,
                [("HEAD", Reply::Offset), ("PATCH", reply)],
                run,
            )
        };
        assert_eq!(stored, DATA);
        if read_original {
            check_pending(&root, expected, (9, 9))?;
            resolve_original(&root)?;
        } else if !lost {
            check_pending(&root, expected, (9, 9))?;
            transfer_limit(&root)?;
            check_pending(&root, expected, (9, 9))?;
            for step in 1..=8 {
                stop_during_readback(&root, step)?;
                check_pending(&root, expected, (9, 9))?;
            }
            resolve_transfer(&root)?;
        }
    }
    Ok(())
}

fn resolve_original(root: &Path) -> io::Result<()> {
    use crate::service::auth::tests::{ReceiptCase, receipt_server};
    receipt_server(ReceiptCase::Original, |transport| {
        let runtime = owner_runtime()?;
        let mut auth = authenticated(transport);
        let catalog = Catalog::new(
            7,
            [Entry {
                id: FileId::new(2),
                parent: FileId::ROOT,
                name: NAME.into(),
                directory: false,
                version: None,
            }],
        )?
        .with_complete_trees(&[FileId::ROOT])?;
        let replay = |auth: &mut Auth, profile: &mut Profile| {
            auth.begin_upload(
                profile,
                &catalog,
                &prepare_upload(),
                &runtime,
                |_, _, _, _| -> io::Result<Location> { panic!("duplicate creation") },
            )
        };
        let mut profile = Profile::open(root)?;
        let before = profile.runtime()?;
        assert_eq!(replay(&mut auth, &mut profile)?, RemoteDecision::Inspect);
        assert_eq!(profile.runtime()?, before);
        assert!(profile.upload_wakeups(7)?.is_empty());
        assert_eq!(replay(&mut auth, &mut profile)?, RemoteDecision::Inspect);
        assert!(
            profile.operation(7, REQUEST)?.upload_cleanup_pending(),
            "original readback did not save a file receipt"
        );
        drop(profile);
        let mut profile = Profile::open(root)?;
        assert_eq!(
            profile.upload_wakeups(7)?,
            [(REQUEST.to_owned(), UNIX_EPOCH)]
        );
        let location = Location::mock(root, 7, REQUEST, 9);
        location
            .save(&Upload::restore(LOCATION, 9).unwrap())
            .unwrap();
        profile.stop(true)?;
        assert!(
            profile
                .retire_upload_location(7, REQUEST, |_| panic!("cleanup while stopped"))
                .is_err()
        );
        profile.stop(false)?;
        assert_eq!(replay(&mut auth, &mut profile)?, RemoteDecision::Inspect);
        profile.retire_upload_location(7, REQUEST, |progress| {
            assert_eq!(progress.phase(), Phase::Confirmed(Completion::File(2)));
            location
                .remove_if(|session| progress.matches_session(session))
                .map_err(storage)
        })?;
        assert!(matches!(location.load(), Err(Failure::Missing)));
        drop(profile);
        let mut profile = Profile::open(root)?;
        assert_eq!(replay(&mut auth, &mut profile)?, RemoteDecision::Recovered);
        let saved = profile.runtime()?;
        assert_eq!(replay(&mut auth, &mut profile)?, RemoteDecision::Recovered);
        assert_eq!(profile.runtime()?, saved);
        assert!(
            profile
                .plan(&listing(2, DATA)?.catalog, "files")?
                .is_empty()
        );
        assert!(profile.upload_wakeups(7)?.is_empty());
        Ok(())
    })
}

fn stop_during_readback(root: &Path, step: usize) -> io::Result<()> {
    use crate::service::auth::tests::{ReceiptCase, receipt_server};
    let before = Profile::open(root)?.runtime()?;
    receipt_server(
        ReceiptCase::StopDuringReadback {
            root: root.to_owned(),
            step,
        },
        |transport| {
            let mut profile = Profile::open(root)?;
            transport.attach(profile.deadlines())?;
            let error = authenticated(transport)
                .begin_upload(
                    &mut profile,
                    &listing(42, DATA)?.catalog,
                    &prepare_upload(),
                    &owner_runtime()?,
                    |_, _, _, _| -> io::Result<Location> { panic!("duplicate creation") },
                )
                .unwrap_err();
            assert!(
                error.to_string().contains("Sync stopped"),
                "step {step}: {error}"
            );
            Ok(())
        },
    )?;
    let profile = Profile::open(root)?;
    assert_eq!(profile.runtime()?, (before.0 + 1, true));
    assert!(!profile.operation(7, REQUEST)?.upload_cleanup_pending());
    profile.stop(false)
}

fn transfer_limit(root: &Path) -> io::Result<()> {
    let runtime = owner_runtime()?;
    let before = Profile::open(root)?.runtime()?;
    let catalog = listing(42, DATA)?.catalog;
    crate::service::auth::tests::transfer_quota(|transport, now| {
        let reset = UNIX_EPOCH + Duration::from_secs(if now < 800 { 800 } else { 1400 });
        let mut profile = Profile::open(root)?;
        transport.attach(profile.deadlines())?;
        let mut auth = authenticated(transport);
        let result = auth.begin_upload(
            &mut profile,
            &catalog,
            &prepare_upload(),
            &runtime,
            |_, _, _, _| -> io::Result<Location> { panic!("duplicate upload") },
        );
        assert_eq!(
            profile.deadlines().api(SystemTime::now())?,
            Some(reset),
            "missing transfer deadline"
        );
        assert_eq!(profile.deadlines().media(SystemTime::now())?, None);
        match now {
            200 | 800 => assert!(
                result
                    .unwrap_err()
                    .to_string()
                    .contains("asked for a pause")
            ),
            799 | 1399 => assert_eq!(result.unwrap_err().kind(), io::ErrorKind::WouldBlock),
            1400 => assert_eq!(result?, RemoteDecision::Inspect),
            _ => unreachable!(),
        }
        assert_eq!(profile.runtime()?, before);
        assert!(!profile.operation(7, REQUEST)?.upload_cleanup_pending());
        assert!(profile.upload_wakeups(7)?.is_empty());
        Ok(())
    })
}

fn resolve_transfer(root: &Path) -> io::Result<()> {
    use crate::service::auth::tests::{ReceiptCase, receipt_server};
    use sync_client::Command;
    let runtime = owner_runtime()?;
    let plan = |transport, profile: &mut Profile| {
        let mut service = crate::service::auth::Owner::new(authenticated(transport));
        runtime.block_on(service.dispatch(
            profile,
            root,
            Command::Plan {
                account: 7,
                name: "files".into(),
            },
        ))?;
        let runtime = &runtime;
        Ok::<_, io::Error>(move |profile: &mut Profile| -> io::Result<()> {
            let command = service.prepare_with(
                profile,
                prepare_upload(),
                runtime,
                |_, _, _, _| -> io::Result<Location> { panic!("duplicate creation") },
            )?;
            assert!(matches!(command, Command::Snapshot));
            Ok(())
        })
    };
    receipt_server(ReceiptCase::Transfer, |transport| {
        let mut profile = Profile::open(root)?;
        let mut replay = plan(transport.clone(), &mut profile)?;
        let before = profile.runtime()?;
        assert!(replay(&mut profile).is_err(), "wrong transfer ID accepted");
        for step in 0..3 {
            replay(&mut profile)?;
            let failed = step >= 2;
            assert_eq!(profile.runtime()?, (before.0 + u64::from(failed), before.1));
            let (_, warning) = profile.inspect_operation(7, REQUEST)?;
            assert_eq!(
                warning.unwrap().contains("reported a failed transfer"),
                failed
            );
            assert!(profile.upload_wakeups(7)?.is_empty());
            assert_eq!(profile.operation(7, REQUEST)?.mapping.id, 2);
        }
        let failed = profile.inspect_operation(7, REQUEST)?;
        let saved = profile.runtime()?;
        drop(replay);
        drop(profile);
        let mut profile = Profile::open(root)?;
        assert_eq!(profile.inspect_operation(7, REQUEST)?, failed);
        assert!(profile.upload_wakeups(7)?.is_empty());
        let mut replay = plan(transport, &mut profile)?;
        for _ in 0..5 {
            replay(&mut profile)?;
            assert_eq!(profile.runtime()?, saved);
            assert_eq!(profile.inspect_operation(7, REQUEST)?, failed);
            assert!(profile.upload_wakeups(7)?.is_empty());
        }
        replay(&mut profile)?;
        drop(profile);
        let mut profile = Profile::open(root)?;
        let op = profile.operation(7, REQUEST)?;
        assert!(
            op.upload_cleanup_pending(),
            "missing verified transfer receipt"
        );
        assert_eq!(op.mapping.id, 2);
        let location = Location::mock(root, 7, REQUEST, 9);
        location
            .save(&Upload::restore(LOCATION, 9).unwrap())
            .unwrap();
        profile.retire_upload_location(7, REQUEST, |progress| {
            assert_eq!(progress.phase(), Phase::Confirmed(Completion::File(42)));
            location
                .remove_if(|session| progress.matches_session(session))
                .map_err(storage)
        })?;
        assert!(matches!(location.load(), Err(Failure::Missing)));
        profile.stop(true)?;
        let stopped = profile.runtime()?;
        drop(profile);
        let mut profile = Profile::open(root)?;
        let error = replay(&mut profile).unwrap_err();
        assert!(error.to_string().contains("Sync stopped"), "{error}");
        assert_eq!(profile.runtime()?, stopped);
        assert_eq!(profile.operation(7, REQUEST)?.mapping.id, 2);
        profile.stop(false)?;
        replay(&mut profile)?;
        assert_eq!(profile.operation(7, REQUEST)?.mapping.id, 42);
        assert!(
            profile
                .plan(&listing(42, DATA)?.catalog, "files")?
                .is_empty()
        );
        let saved = profile.runtime()?;
        replay(&mut profile)?;
        assert_eq!(profile.runtime()?, saved);
        Ok(())
    })?;
    receipt_server(ReceiptCase::RecoveredTransfer, |transport| {
        let mut profile = Profile::open(root)?;
        let saved = profile.runtime()?;
        let recovered = profile.operation(7, REQUEST)?;
        assert_eq!(recovered.mapping.id, 42);
        assert!(matches!(recovered.outcome, Outcome::Recovered(_)));
        let mut replay = plan(transport, &mut profile)?;
        replay(&mut profile)?;
        assert_eq!(profile.runtime()?, saved);
        assert_eq!(profile.operation(7, REQUEST)?, recovered);
        assert!(profile.upload_wakeups(7)?.is_empty());
        Ok(())
    })
}

#[test]
fn authenticated_patch_keeps_the_account_until_deferred_logout() -> io::Result<()> {
    deferred_logout(None, Phase::Bound)?;
    deferred_logout(Some(FINISHED), Phase::Confirmed(Completion::File(42)))
}

fn deferred_logout(headers: Option<&'static str>, expected: Phase) -> io::Result<()> {
    use super::super::TIMEOUT;
    use crate::service::{Inbox, auth::Owner};
    use std::io::Write;
    use std::os::unix::{fs::PermissionsExt, net::UnixStream};
    use std::sync::mpsc;
    use sync_client::{Command, SOCKET, call};

    let scratch = tempfile::tempdir()?;
    let mock = |root: &Path| Location::mock(root, 7, REQUEST, 9);
    interrupt(scratch.path(), Some(mock))?;
    let root = scratch.path().join("profile");
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700))?;
    let prefix = fs::read(scratch.path().join("server-prefix"))?;
    let (notify, held) = mpsc::channel();
    let (release, wait) = mpsc::channel();
    let stored = exercise_from(
        DATA,
        prefix,
        [
            ("HEAD", Reply::Offset),
            ("PATCH", Reply::Delay(notify, wait, headers)),
        ],
        async move |server| {
            tokio::task::spawn_blocking(move || -> io::Result<()> {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()?;
                let inbox = {
                    let _guard = runtime.enter();
                    Inbox::new(tokio::net::UnixListener::bind(root.join(SOCKET))?)
                };
                let mut profile = Profile::open(&root)?;
                let deadlines = profile.deadlines();
                let transport = server.transport();
                transport.attach(profile.deadlines())?;
                transport.set_time(102);
                let mut auth = authenticated(transport);
                let location = mock(&root);
                location
                    .save(&Upload::restore(LOCATION, 9).unwrap())
                    .unwrap();
                std::thread::scope(|scope| -> io::Result<()> {
                    let path = &root;
                    let client = scope.spawn(move || -> io::Result<()> {
                        held.recv_timeout(TIMEOUT).unwrap();
                        deadlines
                            .record_api(UNIX_EPOCH + Duration::from_secs(120), SystemTime::now())?;
                        let send = |command| -> io::Result<_> {
                            let mut stream = UnixStream::connect(path.join(SOCKET))?;
                            stream.set_read_timeout(Some(TIMEOUT))?;
                            writeln!(
                                stream,
                                "{}",
                                serde_json::to_string(&(sync_client::wire::VERSION, command))?
                            )?;
                            Ok(stream)
                        };
                        let status = send(Command::Snapshot)?;
                        let logout = send(Command::Logout)?;
                        let stop = call(path, Command::Stop)?;
                        assert!(stop.stopped);
                        assert_eq!(stop.account, Some(7));
                        release.send(()).unwrap();
                        assert!(
                            stop.warning
                                .as_deref()
                                .unwrap()
                                .contains("asked for a pause")
                        );
                        for (stream, account) in [(status, Some(7)), (logout, None)] {
                            let (_, reply): (u16, sync_client::Reply) =
                                serde_json::from_reader(stream)?;
                            let snapshot = reply.unwrap();
                            assert!(snapshot.stopped);
                            assert_eq!(snapshot.account, account);
                            let warning = snapshot.warning.unwrap();
                            assert!(warning.starts_with(stop.warning.as_deref().unwrap()));
                            assert_eq!(warning.contains("Not signed in."), account.is_none());
                        }
                        Ok(())
                    });
                    Wakeups::new(&inbox).drive(
                        &mut profile,
                        &listing(2, b"old")?.catalog,
                        &mut auth,
                        &runtime,
                        |_, _| Ok(&location),
                    )?;
                    let mut owner = Owner::new(auth);
                    while let Some((command, response)) = inbox.pop() {
                        let result = runtime.block_on(owner.dispatch(&mut profile, &root, command));
                        response.reply(result.map_err(|error| error.to_string()))?;
                    }
                    client.join().unwrap()?;
                    assert_eq!(owner.account(), None);
                    assert!(location.load().unwrap().location() == LOCATION);
                    Ok(())
                })
            })
            .await
            .unwrap()
            .unwrap();
        },
    );
    assert_eq!(stored, DATA);
    let root = scratch.path().join("profile");
    let confirmed = matches!(expected, Phase::Confirmed(Completion::File(_)));
    check_pending(&root, expected, if confirmed { (9, 9) } else { (4, 9) })?;
    let profile = Profile::open(&root)?;
    assert!(profile.runtime()?.1);
    assert_eq!(
        profile.deadlines().api(SystemTime::now())?,
        Some(UNIX_EPOCH + Duration::from_secs(120))
    );
    assert!(profile.upload_wakeups(7)?.is_empty());
    assert_eq!(
        profile.operation(7, REQUEST)?.upload_schedule(),
        (!confirmed).then_some(sync_core::profile::upload::Schedule::Inspect)
    );
    assert_eq!(
        profile.operation(7, REQUEST)?.upload_cleanup_pending(),
        confirmed
    );
    profile.stop(false)?;
    assert!(profile.upload_wakeups(8)?.is_empty());
    let wakeups = profile.upload_wakeups(7)?;
    if confirmed {
        assert_eq!(wakeups, [(REQUEST.to_owned(), UNIX_EPOCH)]);
    } else {
        assert!(wakeups.is_empty());
    }
    Ok(())
}

#[test]
fn fresh_server_requires_head_at_an_interior_offset() -> io::Result<()> {
    let scratch = tempfile::tempdir()?;
    let base = scratch.path();
    let mock = |profile: &Path| Location::mock(profile, 7, REQUEST, 9);
    interrupt(base, Some(mock))?;
    let location = mock(&base.join("profile"));
    location
        .save(&Upload::restore(LOCATION, 9).unwrap())
        .unwrap();
    resume(base, Some(location))
}
