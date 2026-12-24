use super::*;
use std::time::UNIX_EPOCH;
use sync_core::profile::Profile;

fn now() -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(100)
}

fn due() -> SystemTime {
    now() + Duration::from_secs(60)
}

fn success() -> Vec<u8> {
    reply(
        206,
        "Content-Range: bytes 0-2/3\r\nContent-Length: 3",
        "abc",
    )
}

#[test]
fn restart_blocks_both_hops_until_the_exact_deadline() -> io::Result<()> {
    for host in [ORIGIN, MEDIA] {
        let root = profile_root()?;
        let open = || Profile::open(root.path());
        let limited = reply(429, "Retry-After: 60\r\nContent-Length: 90", "");
        let mut stage = Vec::new();
        serve_at(
            open()?.deadlines(),
            host,
            [(Some(0), limited)],
            |runtime, media, account| {
                media.clock = now;
                let error = runtime
                    .block_on(media.stream(account, FILE, 0, 3, &mut stage))
                    .unwrap_err();
                assert_eq!(error.kind(), ErrorKind::WouldBlock);
            },
        );
        let deadlines = open()?.deadlines();
        assert_eq!(
            deadlines.api(SystemTime::now())?,
            (host == ORIGIN).then(due)
        );
        assert_eq!(
            deadlines.media(SystemTime::now())?,
            (host == MEDIA).then(due)
        );
        {
            let transport = super::super::super::Https::new(reqwest::Client::builder())?;
            transport.attach(deadlines.clone())?;
            transport.set_time(159);
            assert_eq!(transport.ready().is_ok(), host == MEDIA);
            transport.set_time(160);
            transport.ready()?;
        }
        serve(deadlines, [], |runtime, media, account| {
            media.clock = || due() - Duration::from_nanos(1);
            let error = runtime
                .block_on(media.stream(account, FILE, 0, 3, &mut stage))
                .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::WouldBlock);
        });
        assert!(stage.is_empty());
        serve(
            open()?.deadlines(),
            [(Some(0), success())],
            |runtime, media, account| {
                media.clock = due;
                runtime.block_on(media.stream(account, FILE, 0, 3, &mut stage))
            },
        )?;
        assert_eq!(stage, b"abc");
    }
    Ok(())
}

#[test]
fn exhausted_redirect_cannot_start_the_next_request() -> io::Result<()> {
    for host in [ORIGIN, MEDIA] {
        let root = profile_root()?;
        let profile = Profile::open(root.path())?;
        let response = reply(
            302,
            &format!(
                "Location: https://{OTHER_MEDIA}/moved/1\r\nContent-Length: 0\r\nX-RateLimit-Remaining: 0\r\nRetry-After: 60"
            ),
            "",
        );
        serve_at(
            profile.deadlines(),
            host,
            [(Some(0), response)],
            |runtime, media, account| {
                media.clock = now;
                let mut stage = Vec::new();
                let error = runtime
                    .block_on(media.stream(account, FILE, 0, 3, &mut stage))
                    .unwrap_err();
                assert_eq!(error.kind(), ErrorKind::WouldBlock);
                assert!(stage.is_empty());
            },
        );
        assert_eq!(
            profile.deadlines().api(SystemTime::now())?,
            (host == ORIGIN).then(due)
        );
        assert_eq!(
            profile.deadlines().media(SystemTime::now())?,
            (host == MEDIA).then(due)
        );
    }
    Ok(())
}

#[test]
fn successful_origin_at_zero_remaining_defers_metadata_until_restart() -> io::Result<()> {
    let root = profile_root()?;
    let open = || Profile::open(root.path());
    let response = reply(
        206,
        "Content-Range: bytes 0-2/3\r\nContent-Length: 3\r\nX-RateLimit-Remaining: 0\r\nX-RateLimit-Reset: 160",
        "abc",
    );
    let mut stage = io::Cursor::new(Vec::new());
    serve_at(
        open()?.deadlines(),
        ORIGIN,
        [(Some(0), response)],
        |runtime, media, account| {
            media.clock = now;
            let mut api = api([metadata(b"abc")]);
            let source = runtime.block_on(source(b"abc", &mut api));
            let error = runtime
                .block_on(media.download(account, &mut api, &source, 0, &mut stage))
                .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::WouldBlock);
        },
    );
    assert_eq!(stage.get_ref(), b"abc");
    assert_eq!(open()?.deadlines().api(SystemTime::now())?, Some(due()));
    serve(open()?.deadlines(), [], |runtime, media, account| {
        media.clock = due;
        let mut api = api([metadata(b"abc"), metadata(b"abc"), metadata(b"abc")]);
        let source = runtime.block_on(source(b"abc", &mut api));
        runtime.block_on(media.download(account, &mut api, &source, 3, &mut stage))
    })
}

#[test]
fn journal_failure_stops_before_body_and_keeps_the_client_blocked() -> io::Result<()> {
    let root = profile_root()?;
    let profile = Profile::open(root.path())?;
    let db = rusqlite::Connection::open(root.path().join("runtime.sqlite")).unwrap();
    db.execute_batch("CREATE TRIGGER refuse BEFORE INSERT ON deadlines BEGIN SELECT RAISE(ABORT, 'interrupted'); END;").unwrap();
    let response = reply(
        206,
        "Content-Range: bytes 0-2/3\r\nContent-Length: 3\r\nX-RateLimit-Remaining: 0\r\nRetry-After: 60",
        "abc",
    );
    serve(
        profile.deadlines(),
        [(Some(0), response)],
        |runtime, media, account| {
            media.clock = now;
            let mut stage = Vec::new();
            let mut attempt = || {
                runtime
                    .block_on(media.stream(account, FILE, 0, 3, &mut stage))
                    .unwrap_err()
            };
            let error = attempt();
            assert!(
                error
                    .get_ref()
                    .is_some_and(|cause| cause.is::<rusqlite::Error>())
            );
            assert_eq!(attempt().kind(), ErrorKind::WouldBlock);
            assert!(stage.is_empty());
        },
    );
    assert_eq!(profile.deadlines().media(SystemTime::now())?, None);
    Ok(())
}

#[test]
fn refusals_without_a_wait_time_pause_only_downloads_for_longer_each_time() -> io::Result<()> {
    for host in [ORIGIN, MEDIA] {
        let root = profile_root()?;
        let profile = Profile::open(root.path())?;
        let deadlines = profile.deadlines();
        let clock = std::rc::Rc::new(std::cell::Cell::new(0_u64));
        let refused = |header: &str| {
            let headers = format!("{header}Content-Length: 0");
            (Some(0), reply(429, &headers, ""))
        };
        let pauses = [
            (1, ""),
            (2, "Retry-After: 0\r\n"),
            (4, "X-RateLimit-Reset: 50\r\n"),
            (8, "X-RateLimit-Remaining: 0\r\n"),
            (16, "Retry-After: 18446744073709551615\r\n"),
            (32, ""),
            (60, ""),
            (60, ""),
        ];
        let script = pauses
            .iter()
            .map(|(_, header)| refused(header))
            .chain([(Some(0), success()), refused("")]);
        serve_at(
            deadlines.clone(),
            host,
            script,
            |runtime, media, account| {
                let at = |second: u64| UNIX_EPOCH + Duration::from_secs(100 + second);
                let mut media = Media::new(media.client.clone(), deadlines.clone(), {
                    let clock = clock.clone();
                    move || at(clock.get())
                });
                let mut ask = |kind: Option<ErrorKind>| {
                    let mut stage = Vec::new();
                    let result = runtime.block_on(media.stream(account, FILE, 0, 3, &mut stage));
                    assert_eq!(result.err().map(|error| error.kind()), kind);
                };
                let busy = Some(ErrorKind::WouldBlock);
                for (pause, _) in pauses {
                    ask(busy);
                    let due = clock.get() + pause;
                    assert_eq!(deadlines.media(SystemTime::now()).unwrap(), Some(at(due)));
                    assert_eq!(deadlines.api(SystemTime::now()).unwrap(), None);
                    clock.set(due - 1);
                    ask(busy);
                    clock.set(due);
                }
                ask(None);
                ask(busy);
                assert_eq!(
                    deadlines.media(SystemTime::now()).unwrap(),
                    Some(at(clock.get() + 1))
                );
            },
        );
    }
    Ok(())
}

#[test]
fn replies_to_requests_sent_before_a_pause_neither_double_nor_reset_it() -> io::Result<()> {
    let root = profile_root()?;
    let deadlines = Profile::open(root.path())?.deadlines();
    let at = |millis: u64| now() + Duration::from_millis(millis);
    let early = deadlines.media_ticket();
    assert_eq!(deadlines.refuse_media(early, at(0))?, at(1_000));
    assert_eq!(deadlines.refuse_media(early, at(500))?, at(1_000));
    assert_eq!(deadlines.refuse_media(early, at(1_500))?, at(2_500));
    deadlines.accept_media(early);
    let next = deadlines.media_ticket();
    assert_eq!(deadlines.refuse_media(next, at(3_000))?, at(5_000));
    deadlines.accept_media(deadlines.media_ticket());
    let last = deadlines.media_ticket();
    assert_eq!(deadlines.refuse_media(last, at(6_000))?, at(7_000));
    Ok(())
}

#[test]
fn parallel_refusals_pause_once() -> io::Result<()> {
    let root = profile_root()?;
    let deadlines = Profile::open(root.path())?.deadlines();
    let barrier = std::sync::Barrier::new(8);
    thread::scope(|scope| {
        for _ in 0..8 {
            scope.spawn(|| {
                let ticket = deadlines.media_ticket();
                barrier.wait();
                assert_eq!(deadlines.refuse_media(ticket, now()).unwrap(), {
                    now() + Duration::from_secs(1)
                });
            });
        }
    });
    Ok(())
}

#[test]
fn a_pause_that_starts_while_a_request_leaves_is_not_doubled_by_its_reply() -> io::Result<()> {
    let root = profile_root()?;
    let deadlines = Profile::open(root.path())?.deadlines();
    let at = |millis: u64| now() + Duration::from_millis(millis);
    deadlines.record_api(at(0), SystemTime::now())?;
    deadlines.record_media(at(0), SystemTime::now())?;
    let other = deadlines.media_ticket();
    let refused = || (Some(0), reply(429, "Content-Length: 0", ""));
    serve_at(
        deadlines.clone(),
        ORIGIN,
        [refused(), refused()],
        |runtime, media, account| {
            let calls = std::cell::Cell::new(0);
            let mut media = Media::new(media.client.clone(), deadlines.clone(), || {
                calls.set(calls.get() + 1);
                match calls.get() {
                    1 | 2 => at(0),
                    3 => {
                        assert_eq!(deadlines.refuse_media(other, at(0)).unwrap(), at(1_000));
                        at(0)
                    }
                    4 => at(1_500),
                    _ => at(3_000),
                }
            });
            for pause in [2_500, 5_000] {
                let error = runtime
                    .block_on(media.stream(account, FILE, 0, 3, &mut Vec::new()))
                    .unwrap_err();
                assert_eq!(error.kind(), ErrorKind::WouldBlock);
                assert_eq!(deadlines.media(SystemTime::now()).unwrap(), Some(at(pause)));
            }
        },
    );
    Ok(())
}

#[test]
fn a_refusal_during_a_server_wait_leaves_the_next_pause_short() -> io::Result<()> {
    let root = profile_root()?;
    let deadlines = Profile::open(root.path())?.deadlines();
    let at = |seconds: u64| now() + Duration::from_secs(seconds);
    let ticket = deadlines.media_ticket();
    deadlines.record_media(at(600), SystemTime::now())?;
    assert_eq!(deadlines.refuse_media(ticket, at(1))?, at(600));
    assert_eq!(deadlines.refuse_media(ticket, at(601))?, at(602));
    Ok(())
}

#[test]
fn a_huge_wait_from_either_host_ends_after_one_hour() -> io::Result<()> {
    let at = |second: u64| UNIX_EPOCH + Duration::from_secs(second);
    for header in [
        "Retry-After: 31536000",
        "Retry-After: 9000000000000000000",
        "X-RateLimit-Reset: 9000000000000000000",
    ] {
        for host in [ORIGIN, MEDIA] {
            let root = profile_root()?;
            let deadlines = Profile::open(root.path())?.deadlines();
            let refused = || {
                let headers = format!("{header}\r\nContent-Length: 0");
                (Some(0), reply(429, &headers, ""))
            };
            serve_at(
                deadlines.clone(),
                host,
                [refused(), refused(), (Some(0), success())],
                |runtime, media, account| {
                    let clock = std::cell::Cell::new(100);
                    let mut media =
                        Media::new(media.client.clone(), deadlines.clone(), || at(clock.get()));
                    let mut ask = |second| {
                        clock.set(second);
                        let mut stage = Vec::new();
                        runtime.block_on(media.stream(account, FILE, 0, 3, &mut stage))
                    };
                    for start in [100, 3_700] {
                        assert_eq!(ask(start).unwrap_err().kind(), ErrorKind::WouldBlock);
                        let now = at(start);
                        let saved = deadlines
                            .api(now)
                            .unwrap()
                            .max(deadlines.media(now).unwrap());
                        assert_eq!(saved, Some(at(start + 3_600)));
                        let early = ask(start + 3_599).unwrap_err();
                        assert_eq!(early.kind(), ErrorKind::WouldBlock);
                    }
                    ask(7_300).unwrap();
                },
            );
        }
    }
    Ok(())
}
