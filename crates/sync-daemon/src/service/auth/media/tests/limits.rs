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
        assert_eq!(deadlines.api()?, (host == ORIGIN).then(due));
        assert_eq!(deadlines.media()?, (host == MEDIA).then(due));
        {
            let transport = super::super::super::Https::new(reqwest::Client::builder())?;
            transport.attach(deadlines.clone())?;
            transport.set_time(159);
            assert_eq!(transport.ready(None).is_ok(), host == MEDIA);
            transport.set_time(160);
            transport.ready(None)?;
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
    let root = profile_root()?;
    let profile = Profile::open(root.path())?;
    let response = reply(
        302,
        &format!(
            "Location: https://{MEDIA}{SIGNED}\r\nContent-Length: 0\r\nX-RateLimit-Remaining: 0\r\nRetry-After: 60"
        ),
        "",
    );
    serve_at(
        profile.deadlines(),
        ORIGIN,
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
    assert_eq!(profile.deadlines().api()?, Some(due()));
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
    assert_eq!(open()?.deadlines().api()?, Some(due()));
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
    assert_eq!(profile.deadlines().media()?, None);
    Ok(())
}

#[test]
fn refusals_without_a_wait_time_pause_only_downloads_for_longer_each_time() -> io::Result<()> {
    for host in [ORIGIN, MEDIA] {
        let root = profile_root()?;
        let profile = Profile::open(root.path())?;
        let deadlines = profile.deadlines();
        let clock = std::rc::Rc::new(std::cell::Cell::new(0_u64));
        let refused = || (Some(0), reply(429, "Content-Length: 0", ""));
        let pauses = [1, 2, 4, 8, 16, 32, 60, 60];
        let script = pauses
            .iter()
            .map(|_| refused())
            .chain([(Some(0), success()), refused()]);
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
                for pause in pauses {
                    ask(busy);
                    let due = clock.get() + pause;
                    assert_eq!(deadlines.media().unwrap(), Some(at(due)));
                    assert_eq!(deadlines.api().unwrap(), None);
                    let late = deadlines.refused_media(at(clock.get())).unwrap();
                    assert_eq!(late, at(due), "a late refusal extended the pause");
                    clock.set(due - 1);
                    ask(busy);
                    clock.set(due);
                }
                ask(None);
                ask(busy);
                assert_eq!(deadlines.media().unwrap(), Some(at(clock.get() + 1)));
            },
        );
    }
    Ok(())
}
