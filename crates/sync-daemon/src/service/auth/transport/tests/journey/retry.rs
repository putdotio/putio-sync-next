use super::*;
use std::sync::atomic::{AtomicBool, Ordering};
use sync_core::profile::upload::Schedule;

fn schedule(root: &Path) -> io::Result<Option<Schedule>> {
    Ok(Profile::open(root)?
        .operation(7, REQUEST)?
        .upload_schedule())
}

#[test]
fn failed_binding_after_private_save_keeps_the_original_claim() -> io::Result<()> {
    let scratch = tempfile::tempdir()?;
    let (root, local) = seed(scratch.path())?;
    let stored = journey(
        &root,
        [("POST", Reply::Headers(CREATED))],
        |root, server| {
            let source = listing(2, b"old")?;
            let slot = Location::mock(root, 7, REQUEST, server.length);
            let mut auth = authenticated(server.transport());
            let mut profile = Profile::open(root)?;
            let db = rusqlite::Connection::open(root.join("runtime.sqlite"))
                .map_err(io::Error::other)?;
            db.execute_batch(
                "CREATE TRIGGER interrupt BEFORE UPDATE ON operations
             WHEN json_extract(CAST(NEW.data AS TEXT), '$.upload') IS NOT NULL
             BEGIN SELECT RAISE(ABORT, 'binding interruption'); END;",
            )
            .map_err(io::Error::other)?;
            let error = begin(&mut profile, &source, &mut auth, &slot).unwrap_err();
            assert!(
                error.to_string().contains("binding interruption"),
                "{error}"
            );
            assert!(slot.load().unwrap().location() == LOCATION);
            db.execute_batch("DROP TRIGGER interrupt")
                .map_err(io::Error::other)?;
            drop(db);
            let cursor = profile.runtime()?;
            drop(profile);
            for _ in 0..2 {
                let mut profile = Profile::open(root)?;
                let mut auth = authenticated(server.transport());
                let (operation, warning) = profile.inspect_operation(7, REQUEST)?;
                assert!(matches!(operation.outcome, Outcome::Ambiguous(_)));
                assert!(serde_json::to_value(operation)?["upload"].is_null());
                assert!(warning.unwrap().contains("Do not resubmit"));
                assert!(profile.upload_wakeups(7)?.is_empty());
                assert_eq!(
                    begin(&mut profile, &source, &mut auth, &slot)?,
                    RemoteDecision::Inspect
                );
                let blocked = profile
                    .remote_update(&source, 3, "files", 2, OTHER)
                    .unwrap_err();
                assert!(blocked.to_string().contains(REQUEST));
                assert_eq!(profile.runtime()?, cursor);
                assert!(slot.load().unwrap().location() == LOCATION);
            }
            Ok(())
        },
    );
    assert!(stored.is_empty());
    assert_eq!(fs::read(local.join(NAME))?, DATA);
    check_private(&root)
}

#[test]
fn interrupted_intent_and_acknowledgment_require_new_probes() -> io::Result<()> {
    let scratch = tempfile::tempdir()?;
    let (root, _) = seed(scratch.path())?;
    let stored = journey(
        &root,
        [
            ("POST", Reply::Headers(CREATED)),
            ("HEAD", Reply::Offset),
            ("HEAD", Reply::Offset),
            (
                "PATCH",
                Reply::Headers("204 No Content\r\nUpload-Offset: 4"),
            ),
            ("HEAD", Reply::Offset),
            ("PATCH", Reply::Complete),
            ("HEAD", Reply::Offset),
        ],
        |root, server| {
            let attempt = timed_attempts(root, server);
            for (failures, now, field, value, bounds) in [
                (1, 100, "upper", 4, (0, 0)),
                (2, 110, "lower", 4, (0, 4)),
                (3, 120, "lower", 9, (4, 9)),
            ] {
                let db = rusqlite::Connection::open(root.join("runtime.sqlite"))
                    .map_err(io::Error::other)?;
                db.execute_batch(&format!(
                    "CREATE TRIGGER interrupt BEFORE UPDATE ON operations
                     WHEN json_extract(CAST(NEW.data AS TEXT), '$.upload.{field}') = {value}
                     BEGIN SELECT RAISE(ABORT, 'fixture interruption'); END;"
                ))
                .map_err(io::Error::other)?;
                let error = attempt(if failures == 3 { 5 } else { 4 }, now).unwrap_err();
                assert!(
                    error.to_string().contains("fixture interruption"),
                    "{error}"
                );
                db.execute_batch("DROP TRIGGER interrupt")
                    .map_err(io::Error::other)?;
                drop(db);
                check_pending(root, Phase::Bound, bounds)?;
                assert!(
                    matches!(schedule(root)?, Some(Schedule::Waiting { failures: n, .. }) if n == failures)
                );
                assert_eq!(
                    attempt(5, now).unwrap_err().kind(),
                    io::ErrorKind::WouldBlock
                );
            }
            assert_eq!(attempt(5, 130)?, Phase::ReceiptUnknown);
            check_pending(root, Phase::ReceiptUnknown, (9, 9))
        },
    );
    assert_eq!(stored, DATA);
    Ok(())
}

#[test]
fn stopped_head_keeps_the_reserved_attempt_and_cannot_restart_itself() -> io::Result<()> {
    let scratch = tempfile::tempdir()?;
    let (root, _) = seed(scratch.path())?;
    let stored = journey(
        &root,
        [("POST", Reply::Headers(CREATED)), ("HEAD", Reply::Offset)],
        |root, server| {
            let source = listing(2, b"old")?;
            let slot = Location::mock(root, 7, REQUEST, server.length);
            let mut auth = authenticated(server.transport());
            let mut profile = Profile::open(root)?;
            let runtime = owner_runtime()?;
            begin_on(&runtime, &mut profile, &source, &mut auth, &slot)?;
            let session = slot.load().unwrap();
            let result = profile
                .upload_worker(|| UNIX_EPOCH + Duration::from_secs(100))
                .step_with_control(
                    &source,
                    REQUEST,
                    &session,
                    4,
                    |mut control, upload| {
                        assert_eq!(
                            runtime.block_on(auth.client.upload_offset(upload)).unwrap(),
                            UploadState::ResumeAt(0)
                        );
                        control.stop()?;
                        Ok(0)
                    },
                    |_, _, _, _| panic!("PATCH after Stop"),
                );
            assert_eq!(result.unwrap_err().kind(), io::ErrorKind::Interrupted);
            drop(profile);
            let saved = schedule(root)?;
            let Some(Schedule::Waiting { failures: 1, after }) = saved else {
                panic!("missing HEAD reservation");
            };
            let mut profile = Profile::open(root)?;
            assert!(profile.runtime()?.1);
            assert!(profile.upload_wakeups(7)?.is_empty());
            let retry = profile.upload_worker(|| after).after_inspection().step(
                &source,
                REQUEST,
                &session,
                4,
                |_| panic!("HEAD while stopped"),
                |_, _, _| panic!("PATCH while stopped"),
            );
            assert!(retry.unwrap_err().to_string().contains("Sync stopped"));
            assert_eq!(profile.operation(7, REQUEST)?.upload_schedule(), saved);
            profile.stop(false)?;
            assert_eq!(profile.upload_wakeups(7)?, [(REQUEST.to_owned(), after)]);
            Ok(())
        },
    );
    assert!(stored.is_empty());
    Ok(())
}

#[test]
fn cancellation_during_head_prevents_patch_after_restart() -> io::Result<()> {
    let scratch = tempfile::tempdir()?;
    let (root, _) = seed(scratch.path())?;
    let stored = journey(
        &root,
        [("POST", Reply::Headers(CREATED)), ("HEAD", Reply::Offset)],
        |root, server| {
            let source = listing(2, b"old")?;
            let slot = Location::mock(root, 7, REQUEST, server.length);
            let mut auth = authenticated(server.transport());
            let mut profile = Profile::open(root)?;
            let runtime = owner_runtime()?;
            begin_on(&runtime, &mut profile, &source, &mut auth, &slot)?;
            let session = slot.load().unwrap();
            let cancel = AtomicBool::new(false);
            let result = profile
                .upload_worker(std::time::SystemTime::now)
                .cancellable(&cancel)
                .step(
                    &source,
                    REQUEST,
                    &session,
                    4,
                    |upload| {
                        let offset = runtime.block_on(auth.client.upload_offset(upload)).unwrap();
                        assert_eq!(offset, UploadState::ResumeAt(0));
                        cancel.store(true, Ordering::Release);
                        Ok(0)
                    },
                    |_, _, _| panic!("PATCH after cancellation"),
                );
            assert_eq!(result.unwrap_err().kind(), io::ErrorKind::Interrupted);
            drop(profile);
            assert!(matches!(schedule(root)?, Some(Schedule::Cancelled { .. })));
            let attempt = attempts_with_slot(root, server, slot);
            assert_eq!(
                attempt(9, u32::MAX.into()).unwrap_err().kind(),
                io::ErrorKind::Interrupted
            );
            Ok(())
        },
    );
    assert!(stored.is_empty());
    Ok(())
}

#[test]
fn cancellation_during_patch_preserves_the_acknowledgment() -> io::Result<()> {
    for chunk in [4, 9] {
        let scratch = tempfile::tempdir()?;
        let (root, _) = seed(scratch.path())?;
        let reply = if chunk == 4 {
            Reply::Headers("204 No Content\r\nUpload-Offset: 4")
        } else {
            Reply::Complete
        };
        let stored = journey(
            &root,
            [
                ("POST", Reply::Headers(CREATED)),
                ("HEAD", Reply::Offset),
                ("PATCH", reply),
            ],
            move |root, server| {
                let source = listing(2, b"old")?;
                let slot = Location::mock(root, 7, REQUEST, server.length);
                let mut auth = authenticated(server.transport());
                let mut writer = client(server.transport());
                let mut profile = Profile::open(root)?;
                let runtime = owner_runtime()?;
                begin_on(&runtime, &mut profile, &source, &mut auth, &slot)?;
                let session = slot.load().unwrap();
                let cancel = AtomicBool::new(false);
                let result = profile
                    .upload_worker(std::time::SystemTime::now)
                    .cancellable(&cancel)
                    .step(
                        &source,
                        REQUEST,
                        &session,
                        chunk,
                        |upload| {
                            assert_eq!(
                                runtime.block_on(auth.client.upload_offset(upload)).unwrap(),
                                UploadState::ResumeAt(0)
                            );
                            Ok(0)
                        },
                        |upload, offset, bytes| {
                            let reply = runtime
                                .block_on(writer.append(upload, offset, bytes))
                                .unwrap();
                            cancel.store(true, Ordering::Release);
                            let receipt = match reply {
                                Append::Continue(4) => None,
                                Append::File(id, _) => Some(Completion::File(id.get())),
                                _ => panic!("unexpected reply"),
                            };
                            Ok(Acknowledgment {
                                offset: chunk,
                                receipt,
                            })
                        },
                    );
                drop(profile);
                if chunk == 4 {
                    assert_eq!(result.unwrap_err().kind(), io::ErrorKind::Interrupted);
                    assert_eq!(schedule(root)?, Some(Schedule::Cancelled { after: None }));
                    check_pending(root, Phase::Bound, (4, 4))
                } else {
                    assert_eq!(result?, Phase::Confirmed(Completion::File(42)));
                    check_pending(root, Phase::Confirmed(Completion::File(42)), (9, 9))
                }
            },
        );
        assert_eq!(stored, DATA[..usize::try_from(chunk).unwrap()]);
    }
    Ok(())
}

#[test]
fn rate_limited_head_keeps_the_attempted_range_until_both_deadlines_pass() -> io::Result<()> {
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
            (
                "HEAD",
                Reply::Headers("429 Busy\r\nRetry-After: 15\r\nContent-Length: 0"),
            ),
            ("HEAD", Reply::Offset),
            ("PATCH", Reply::Complete),
        ],
        |root, server| {
            let slot = Location::mock(root, 7, REQUEST, server.length);
            let attempt = worker_attempts(root, server, slot);
            failure(attempt(6, 90, false), ErrorKind::Transport);
            check_pending(root, Phase::Bound, (0, 6))?;
            failure(attempt(6, 100, false), ErrorKind::RateLimited);
            let after = UNIX_EPOCH + Duration::from_secs(115);
            let waiting = Some(Schedule::Waiting { failures: 2, after });
            assert_eq!(schedule(root)?, waiting);
            assert_eq!(
                Profile::open(root)?.deadlines().api(SystemTime::now())?,
                Some(after)
            );
            for now in [114, 115, 119] {
                if now == 115 {
                    Profile::open(root)?
                        .deadlines()
                        .record_api(UNIX_EPOCH + Duration::from_secs(120), SystemTime::now())?;
                }
                for explicit in [false, true] {
                    assert_eq!(
                        attempt(6, now, explicit).unwrap_err().kind(),
                        io::ErrorKind::WouldBlock
                    );
                    assert_eq!(schedule(root)?, waiting);
                    check_pending(root, Phase::Bound, (0, 6))?;
                }
            }
            let confirmed = Phase::Confirmed(Completion::File(42));
            assert_eq!(attempt(6, 120, false)?, confirmed);
            check_pending(root, confirmed, (9, 9))
        },
    );
    assert_eq!(stored, DATA);
    Ok(())
}

#[test]
fn repeated_head_and_patch_failures_share_one_persistent_budget() -> io::Result<()> {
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
            ("HEAD", Reply::Headers("503 Unavailable")),
            ("HEAD", Reply::Offset),
            (
                "PATCH",
                Reply::Headers("503 Unavailable\r\nContent-Length: 0"),
            ),
            ("HEAD", Reply::Headers("503 Unavailable")),
            ("HEAD", Reply::Headers("503 Unavailable")),
            ("HEAD", Reply::Offset),
            (
                "PATCH",
                Reply::Headers("204 No Content\r\nUpload-Offset: 5"),
            ),
            ("HEAD", Reply::Offset),
            ("PATCH", Reply::Complete),
        ],
        |root, server| {
            let slot = Location::mock(root, 7, REQUEST, server.length);
            let run = worker_attempts(root, server, slot);
            let attempt = |chunk, now| run(chunk, now, false);
            let mut now = 100;
            for (failures, seconds, kind) in [
                (1, 1, ErrorKind::Transport),
                (2, 2, ErrorKind::Api),
                (3, 4, ErrorKind::Api),
            ] {
                failure(attempt(6, now), kind);
                let saved = schedule(root)?;
                let Some(Schedule::Waiting {
                    failures: count,
                    after,
                }) = saved
                else {
                    panic!("missing deadline")
                };
                assert_eq!(count, failures);
                let deadline = after.duration_since(UNIX_EPOCH).unwrap();
                let delay = deadline - Duration::from_secs(now);
                assert!((seconds * 1000..seconds * 1500).contains(&delay.as_millis()));
                now = deadline.as_secs() + u64::from(deadline.subsec_nanos() != 0);
                assert_eq!(
                    attempt(6, now - 1).unwrap_err().kind(),
                    io::ErrorKind::WouldBlock
                );
                assert_eq!(schedule(root)?, saved);
            }
            failure(attempt(6, now), ErrorKind::Api);
            assert_eq!(schedule(root)?, Some(Schedule::Exhausted));
            Profile::open(root)?.cancel(7, REQUEST, || panic!("unexpected read"), |_| Ok(()))?;
            assert_eq!(schedule(root)?, Some(Schedule::Exhausted));
            assert!(
                Profile::open(root)?
                    .inspect_operation(7, REQUEST)?
                    .1
                    .unwrap()
                    .contains("retry limit reached")
            );
            assert_eq!(
                attempt(6, now + 3600).unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
            check_pending(root, Phase::Bound, (3, 9))?;
            failure(run(6, now + 3601, true), ErrorKind::Api);
            assert_eq!(schedule(root)?, Some(Schedule::Exhausted));
            assert_eq!(run(2, now + 3602, true)?, Phase::Bound);
            assert_eq!(schedule(root)?, Some(Schedule::Ready));
            assert_eq!(
                attempt(4, now + 3603)?,
                Phase::Confirmed(Completion::File(42))
            );
            check_pending(root, Phase::Confirmed(Completion::File(42)), (9, 9))
        },
    );
    assert_eq!(stored, DATA);
    Ok(())
}

#[test]
fn cancelled_wait_keeps_claim_and_never_replays() -> io::Result<()> {
    let scratch = tempfile::tempdir()?;
    let (root, _) = seed(scratch.path())?;
    let stored = journey(
        &root,
        [
            ("POST", Reply::Headers(CREATED)),
            ("HEAD", Reply::Offset),
            ("PATCH", Reply::Lost),
        ],
        |root, server| {
            let attempt = timed_attempts(root, server);
            failure(attempt(4, 100), ErrorKind::Transport);
            for _ in 0..2 {
                Profile::open(root)?.cancel(
                    7,
                    REQUEST,
                    || panic!("unexpected read"),
                    |_| Ok(()),
                )?;
                assert!(matches!(
                    schedule(root)?,
                    Some(Schedule::Cancelled { after: Some(_) })
                ));
                assert_eq!(
                    attempt(9, 1000).unwrap_err().kind(),
                    io::ErrorKind::Interrupted
                );
            }
            check_pending(root, Phase::Bound, (0, 4))?;
            let error = Profile::open(root)?
                .remote_update(&listing(2, b"old")?, 3, "files", 2, OTHER)
                .unwrap_err();
            assert!(error.to_string().contains(REQUEST));
            Ok(())
        },
    );
    assert_eq!(stored, DATA[..4]);
    Ok(())
}

#[test]
fn invalid_head_stops_automatic_retry_without_losing_bounds() -> io::Result<()> {
    let scratch = tempfile::tempdir()?;
    let (root, _) = seed(scratch.path())?;
    let stored = journey(
        &root,
        [
            ("POST", Reply::Headers(CREATED)),
            ("HEAD", Reply::Offset),
            ("PATCH", Reply::Lost),
            (
                "HEAD",
                Reply::Headers("200 OK\r\nUpload-Length: 8\r\nUpload-Offset: 4"),
            ),
        ],
        |root, server| {
            let attempt = attempts(root, server);
            failure(attempt(4), ErrorKind::Transport);
            failure(attempt(9), ErrorKind::Contract);
            assert_eq!(schedule(root)?, Some(Schedule::Inspect));
            assert_eq!(attempt(9).unwrap_err().kind(), io::ErrorKind::InvalidData);
            check_pending(root, Phase::Bound, (0, 4))
        },
    );
    assert_eq!(stored, DATA[..4]);
    Ok(())
}
