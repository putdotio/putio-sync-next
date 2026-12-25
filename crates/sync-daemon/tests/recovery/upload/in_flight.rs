use super::*;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::net::UnixStream;
use sync_core::profile::upload::Completion;

fn send(case: &Case, command: Command) -> io::Result<UnixStream> {
    send_with_reply(case, command, true)
}

fn send_with_reply(case: &Case, command: Command, read_reply: bool) -> io::Result<UnixStream> {
    let mut stream = UnixStream::connect(case.root.join(sync_client::SOCKET))?;
    stream.set_read_timeout(Some(Duration::from_secs(3)))?;
    if !read_reply {
        stream.shutdown(std::net::Shutdown::Read)?;
    }
    writeln!(
        stream,
        "{}",
        serde_json::to_string(&(sync_client::wire::VERSION, command))?
    )?;
    Ok(stream)
}

fn pending(mut stream: &UnixStream) -> io::Result<()> {
    stream.set_nonblocking(true)?;
    assert_eq!(
        stream.read(&mut [0]).unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    stream.set_nonblocking(false)
}

fn reply(stream: UnixStream) -> io::Result<Snapshot> {
    let (version, result): (u16, sync_client::Reply) = serde_json::from_reader(stream)?;
    assert_eq!(version, sync_client::wire::VERSION);
    result.map_err(io::Error::other)
}

fn receive(server: &TcpListener, route: &str, body: &[u8]) -> io::Result<TcpStream> {
    receive_at(server, route, body, 0).map(|(socket, _)| socket)
}

fn receive_at(
    server: &TcpListener,
    route: &str,
    body: &[u8],
    offset: usize,
) -> io::Result<(TcpStream, Vec<u8>)> {
    let mut stream = None;
    wait(|| match server.accept() {
        Ok((socket, _)) => {
            stream = Some(socket);
            Ok(true)
        }
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => Ok(false),
        Err(error) => Err(error),
    })?;
    let socket = stream.unwrap();
    socket.set_nonblocking(false)?;
    socket.set_read_timeout(Some(Duration::from_secs(2)))?;
    let mut reader = BufReader::new(socket);
    let mut lines = reader.by_ref().lines();
    assert_eq!(lines.next().unwrap()?, format!("{route} HTTP/1.1"));
    let mut length = None;
    let mut upload_offset = None;
    for line in lines {
        let line = line?;
        if line.is_empty() {
            break;
        }
        if let Some(value) = line.strip_prefix("Content-Length: ") {
            length = Some(value.parse::<usize>().unwrap());
        }
        if let Some(value) = line.strip_prefix("Upload-Offset: ") {
            upload_offset = Some(value.parse::<usize>().unwrap());
        }
    }
    assert_eq!(length, Some(body.len()));
    assert_eq!(upload_offset, (route == APPEND).then_some(offset));
    let mut bytes = vec![0; body.len()];
    reader.read_exact(&mut bytes)?;
    assert_eq!(bytes, body);
    Ok((reader.into_inner(), bytes))
}

fn answer(mut socket: TcpStream, status: u16, length: usize, extra: &str) -> io::Result<()> {
    write!(
        socket,
        "HTTP/1.1 {status} Fixture\r\nTus-Resumable: 1.0.0\r\nUpload-Length: {length}\r\n{extra}Content-Length: 0\r\nConnection: close\r\n\r\n"
    )
}

fn interrupt_request(case: &Case, socket: &TcpStream, stop: bool) -> io::Result<()> {
    let command = if stop {
        Command::Stop
    } else {
        op(SECOND, Step::Cancel)
    };
    let reply = case.call(command)?;
    assert_eq!(reply.stopped, stop);
    assert_eq!(reply.operation.unwrap().outcome, Outcome::Ambiguous);
    socket.set_nonblocking(true)?;
    assert_eq!(
        socket.peek(&mut [0]).unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    socket.set_nonblocking(false)
}

#[derive(Clone, Copy)]
enum Held {
    Head,
    Partial,
    Final,
    Lost,
}

fn begin(data: &[u8]) -> io::Result<(Case, Owner, TcpListener)> {
    let case = Case::new()?;
    let owner = case.pair_with("two-way")?;
    case.commit(FIRST, 2)?;
    fs::write(case.local.join(MOVIE), data)?;
    fs::write(case.root.join("drop-upload-reply-2"), b"")?;
    set_clock(&case, 100000)?;
    assert_eq!(case.status(prepare(SECOND, 2))?, Outcome::Ambiguous);
    let server = TcpListener::bind(("127.0.0.1", 0))?;
    server.set_nonblocking(true)?;
    fs::write(case.root.join("endpoint"), server.local_addr()?.to_string())?;
    Ok((case, owner, server))
}

fn restart(case: Case, server: TcpListener, held: Held, stop: bool) -> io::Result<()> {
    assert_eq!(
        server.accept().unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    fs::write(case.root.join("endpoint"), &case._fixture.address)?;
    set_clock(&case, 900000)?;
    let owner = case.start()?;
    let inspected = case.call(op(SECOND, Step::Inspect))?;
    assert_eq!(inspected.stopped, stop);
    if !stop && !matches!(held, Held::Final) {
        assert!(inspected.warning.unwrap().contains("retries cancelled"));
    }
    let (phase, bounds) = match held {
        Held::Head => (Phase::Bound, (0, 0)),
        Held::Partial => (Phase::Bound, (4, 4)),
        Held::Final => (Phase::Confirmed(Completion::File(42)), (3, 3)),
        Held::Lost => (Phase::Bound, (0, 3)),
    };
    claim(&case, SECOND, phase, bounds)?;
    drop(owner);
    let profile = Profile::open(&case.root)?;
    assert!(profile.upload_wakeups(7)?.is_empty());
    profile.stop(false)?;
    let waiting = profile.upload_wakeups(7)?;
    if stop && phase == Phase::Bound {
        assert_eq!(waiting.len(), 1);
        assert_eq!(waiting[0].0, SECOND);
    } else {
        assert!(waiting.is_empty());
    }
    let record = case._fixture.finish()?;
    assert_eq!(record.requests, [VALIDATE, CREATE, VALIDATE]);
    Ok(())
}

fn interrupt(held: Held, stop: bool) -> io::Result<()> {
    let data: &[u8] = if matches!(held, Held::Partial) {
        b"longer"
    } else {
        b"new"
    };
    let (case, owner, server) = begin(data)?;
    thread::scope(|scope| -> io::Result<()> {
        let retry = scope.spawn(|| case.call(op(SECOND, Step::Retry)));
        let head = receive(&server, OFFSET, &[])?;
        let socket = match held {
            Held::Head => head,
            Held::Partial | Held::Final | Held::Lost => {
                answer(head, 200, data.len(), "Upload-Offset: 0\r\n")?;
                receive(&server, APPEND, &data[..data.len().min(4)])?
            }
        };
        let inactive = send(&case, op(THIRD, Step::Cancel))?;
        assert!(
            case.call(Command::Operation {
                account: 8,
                request: SECOND.into(),
                step: Step::Cancel,
            })
            .is_err()
        );
        assert!(
            case.call(op(SECOND, Step::Inspect))?
                .operation
                .unwrap()
                .retry
                .is_some()
        );
        interrupt_request(&case, &socket, stop)?;
        pending(&inactive)?;
        assert!(!retry.is_finished());
        match held {
            Held::Head => answer(socket, 200, 3, "Upload-Offset: 0\r\n")?,
            Held::Partial => answer(socket, 204, 6, "Upload-Offset: 4\r\n")?,
            Held::Final => answer(socket, 204, 3, "Upload-Offset: 3\r\nPutio-File-Id: 42\r\n")?,
            Held::Lost => drop(socket),
        }
        let result = retry.join().unwrap();
        assert!(
            reply(inactive)
                .unwrap_err()
                .to_string()
                .contains("Unknown operation")
        );
        match held {
            Held::Final => assert_eq!(result?.operation.unwrap().outcome, Outcome::Ambiguous),
            Held::Partial if stop => assert!(result?.stopped),
            Held::Head | Held::Partial | Held::Lost => assert!(result.is_err()),
        }
        Ok(())
    })?;
    drop(owner);
    restart(case, server, held, stop)
}

#[test]
fn cancel_during_an_exhausted_probe_preserves_the_retry_limit() -> io::Result<()> {
    let (case, owner, server) = begin(b"new")?;
    let first = send(&case, op(SECOND, Step::Retry))?;
    answer(receive(&server, OFFSET, &[])?, 503, 3, "")?;
    assert!(reply(first).is_err());
    for now in [110000, 120000, 130000] {
        set_clock(&case, now)?;
        let snapshot = send(&case, Command::Snapshot)?;
        answer(receive(&server, OFFSET, &[])?, 503, 3, "")?;
        reply(snapshot)?;
        case.call(Command::Folders)?;
    }
    let warning = case.call(op(SECOND, Step::Inspect))?.warning.unwrap();
    assert!(warning.contains("retry limit reached"), "{warning}");
    cancel_explicit_probe(case, owner, server)
}

#[test]
fn cancelling_a_manual_probe_after_inspection_keeps_automatic_retries_off() -> io::Result<()> {
    let (case, owner, server) = inspection_required()?;
    cancel_explicit_probe(case, owner, server)
}

fn inspection_required() -> io::Result<(Case, Owner, TcpListener)> {
    let (case, owner, server) = begin(b"new")?;
    let retry = send(&case, op(SECOND, Step::Retry))?;
    answer(receive(&server, OFFSET, &[])?, 400, 3, "")?;
    assert!(reply(retry).is_err());
    let warning = case.call(op(SECOND, Step::Inspect))?.warning.unwrap();
    assert!(warning.contains("Check the source"), "{warning}");
    Ok((case, owner, server))
}

#[test]
fn cancelling_a_manual_probe_after_cancellation_keeps_automatic_retries_off() -> io::Result<()> {
    let (case, owner, server) = retries_cancelled()?;
    cancel_explicit_probe(case, owner, server)
}

fn retries_cancelled() -> io::Result<(Case, Owner, TcpListener)> {
    let (case, owner, server) = begin(b"new")?;
    let retry = send(&case, op(SECOND, Step::Retry))?;
    let head = receive(&server, OFFSET, &[])?;
    interrupt_request(&case, &head, false)?;
    answer(head, 200, 3, "Upload-Offset: 0\r\n")?;
    assert!(reply(retry).is_err());
    let warning = case.call(op(SECOND, Step::Inspect))?.warning.unwrap();
    assert!(warning.contains("retries cancelled"), "{warning}");
    assert!(case.call(op(SECOND, Step::Retry)).is_err());
    assert_eq!(
        server.accept().unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    set_clock(&case, 110000)?;
    Ok((case, owner, server))
}

#[test]
fn crashing_during_a_manual_probe_keeps_automatic_retries_off() -> io::Result<()> {
    for prepare in [inspection_required, retries_cancelled] {
        let (case, owner, server) = prepare()?;
        let retry = send(&case, op(SECOND, Step::Retry))?;
        let head = receive(&server, OFFSET, &[])?;
        pending(&retry)?;
        drop(owner);
        assert!(reply(retry).is_err());
        drop(head);
        restart_exhausted(case, server)?;
    }
    Ok(())
}

fn cancel_explicit_probe(case: Case, owner: Owner, server: TcpListener) -> io::Result<()> {
    let check = || -> io::Result<()> {
        let warning = case.call(op(SECOND, Step::Inspect))?.warning.unwrap();
        assert!(warning.contains("retry limit reached"), "{warning}");
        Ok(())
    };
    let retry = send(&case, op(SECOND, Step::Retry))?;
    let head = receive(&server, OFFSET, &[])?;
    check()?;
    interrupt_request(&case, &head, false)?;
    check()?;
    answer(head, 200, 3, "Upload-Offset: 0\r\n")?;
    assert!(reply(retry).is_err());
    check()?;
    drop(owner);
    restart_exhausted(case, server)
}

fn restart_exhausted(case: Case, server: TcpListener) -> io::Result<()> {
    assert_eq!(
        server.accept().unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    fs::write(case.root.join("endpoint"), &case._fixture.address)?;
    set_clock(&case, 900000)?;
    let owner = case.start()?;
    let warning = case.call(op(SECOND, Step::Inspect))?.warning.unwrap();
    assert!(warning.contains("retry limit reached"), "{warning}");
    claim(&case, SECOND, Phase::Bound, (0, 0))?;
    drop(owner);
    assert!(Profile::open(&case.root)?.upload_wakeups(7)?.is_empty());
    let record = case._fixture.finish()?;
    assert_eq!(record.requests, [VALIDATE, CREATE, VALIDATE]);
    assert!(record.uploaded.is_empty());
    Ok(())
}

fn partial_download(case: &Case) -> io::Result<(Owner, String, u64)> {
    let owner = case.pair()?;
    let bytes = 42u64.to_be_bytes();
    case.files(&[(2, MOVIE, &bytes)])?;
    for marker in ["range-download", "resume-downloads", "interrupt-range"] {
        fs::write(case.root.join(marker), [])?;
    }
    let error = case
        .call(Command::RescanLocal {
            account: 7,
            revision: 2,
            name: "films".into(),
        })
        .unwrap_err();
    assert!(error.to_string().contains("interrupted range"));
    let id = case.call(Command::Snapshot)?.operation.unwrap().request;
    let stage = case.root.join(format!("{id}.stage"));
    let inode = stage.metadata()?.ino();
    fs::remove_file(case.root.join("interrupt-range"))?;
    Ok((owner, id, inode))
}

fn paused_download(case: &Case, phase: &str) -> io::Result<(Owner, String, u64)> {
    let (owner, id, inode) = partial_download(case)?;
    drop(owner);
    case.hold(phase)?;
    let owner = case.spawn()?;
    case.paused(phase)?;
    Ok((owner, id, inode))
}

#[test]
fn disconnected_client_does_not_repeat_a_pending_range() -> io::Result<()> {
    let case = Case::new()?;
    let (owner, id, inode) = partial_download(&case)?;
    assert!(case.call(Command::Stop)?.stopped);
    let server = TcpListener::bind(("127.0.0.1", 0))?;
    server.set_nonblocking(true)?;
    fs::write(case.root.join("endpoint"), server.local_addr()?.to_string())?;
    assert!(!case.call(Command::Start)?.stopped);
    let mut held = receive(&server, sync_testkit::api::RANGE, &[])?;
    fs::write(case.root.join("endpoint"), &case._fixture.address)?;
    let mut partial = UnixStream::connect(case.root.join(sync_client::SOCKET))?;
    partial.set_read_timeout(Some(Duration::from_secs(1)))?;
    partial.write_all(format!("[{},", sync_client::wire::VERSION).as_bytes())?;
    partial.shutdown(std::net::Shutdown::Write)?;
    assert_eq!(partial.read(&mut [0])?, 0);
    let bytes = 42u64.to_be_bytes();
    let mut response = b"HTTP/1.1 206 Fixture\r\nContent-Range: bytes 3-7/8\r\nContent-Length: 5\r\nConnection: close\r\n\r\n".to_vec();
    response.extend_from_slice(&bytes[3..]);
    held.write_all(&response)?;
    drop(held);
    let target = case.local.join(MOVIE);
    wait(|| target.try_exists())?;
    assert_eq!(case.status(op(&id, Step::Inspect))?, Outcome::Committed);
    assert_eq!(target.metadata()?.ino(), inode);
    assert_eq!(fs::read(target)?, bytes);
    drop(owner);
    let record = case._fixture.finish()?;
    assert_eq!(record.range_starts, [0]);
    assert!(record.uploaded.is_empty());
    Ok(())
}

#[test]
fn stalled_range_yields_to_stop_and_cancel_without_spending_a_retry() -> io::Result<()> {
    for (cancel, partial_body) in [(false, false), (true, false), (false, true), (true, true)] {
        let case = Case::new()?;
        set_clock(&case, 100000)?;
        let (owner, id, inode) = partial_download(&case)?;
        let stage = case.root.join(format!("{id}.stage"));
        let target = case.local.join(MOVIE);
        let bytes = 42u64.to_be_bytes();
        assert!(case.call(Command::Stop)?.stopped);
        let server = TcpListener::bind(("127.0.0.1", 0))?;
        server.set_nonblocking(true)?;
        fs::write(case.root.join("endpoint"), server.local_addr()?.to_string())?;
        assert!(!case.call(Command::Start)?.stopped);
        let mut held = receive(&server, sync_testkit::api::RANGE, &[])?;
        if partial_body {
            case.hold("RangeQuota")?;
            held.write_all(b"HTTP/1.1 206 Fixture\r\nContent-Range: bytes 3-7/8\r\nContent-Length: 5\r\nX-RateLimit-Remaining: 0\r\nX-RateLimit-Reset: 160\r\nConnection: close\r\n\r\n\x00")?;
            case.paused("RangeQuota")?;
            case.release()?;
            let mut partial = UnixStream::connect(case.root.join(sync_client::SOCKET))?;
            partial.set_read_timeout(Some(Duration::from_secs(1)))?;
            partial.write_all(format!("[{},", sync_client::wire::VERSION).as_bytes())?;
            partial.shutdown(std::net::Shutdown::Write)?;
            assert_eq!(partial.read(&mut [0])?, 0);
        }
        let inspect = send(&case, op(&id, Step::Inspect))?;
        let command = if cancel {
            op(&id, Step::Cancel)
        } else {
            Command::Stop
        };
        let control = send(&case, command)?;
        inspect.set_read_timeout(Some(Duration::from_secs(1)))?;
        let observed = reply(inspect)?.operation.unwrap();
        assert_eq!(observed.outcome, Outcome::Allocated);
        assert!(observed.retry.is_none());
        let result = reply(control)?;
        assert_eq!(held.read(&mut [0])?, 0);
        assert!(!target.try_exists()?);
        assert_eq!(
            server.accept().unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        drop(owner);
        if partial_body {
            let profile = Profile::open(&case.root)?;
            assert_eq!(
                profile.deadlines().api(SystemTime::now())?,
                Some(std::time::UNIX_EPOCH + Duration::from_secs(160))
            );
            set_clock(&case, 159999)?;
        }
        fs::write(case.root.join("endpoint"), &case._fixture.address)?;
        let owner = case.start()?;
        if cancel {
            assert_eq!(result.operation.unwrap().outcome, Outcome::Cancelled);
            assert_eq!(case.status(op(&id, Step::Inspect))?, Outcome::Cancelled);
            assert!(!target.try_exists()?);
        } else {
            assert!(result.stopped);
            assert!(case.call(Command::Snapshot)?.stopped);
            assert_eq!(fs::read(&stage)?, &bytes[..3]);
            assert_eq!(stage.metadata()?.ino(), inode);
            if partial_body {
                case.hold("UploadTimer")?;
            }
            case.call(Command::Start)?;
            if partial_body {
                case.paused("UploadTimer")?;
                assert!(!target.try_exists()?);
                assert_eq!(fs::read(&stage)?, &bytes[..3]);
                set_clock(&case, 160000)?;
                case.release()?;
            }
            wait(|| target.try_exists())?;
            assert_eq!(case.status(op(&id, Step::Inspect))?, Outcome::Committed);
            assert_eq!(target.metadata()?.ino(), inode);
            assert_eq!(fs::read(target)?, bytes);
        }
        drop(owner);
        let record = case._fixture.finish()?;
        assert_eq!(
            record.range_starts,
            if cancel { vec![0] } else { vec![0, 3] }
        );
        assert!(record.uploaded.is_empty());
    }
    Ok(())
}

#[test]
fn download_controls_arriving_during_recovery_prevent_publication() -> io::Result<()> {
    for phase in ["Staged", "Verified"] {
        for cancel in [false, true] {
            let case = Case::new()?;
            let (owner, id, inode) = paused_download(&case, phase)?;
            let target = case.local.join(MOVIE);
            let inspect = send(&case, op(&id, Step::Inspect))?;
            let control = send(
                &case,
                if cancel {
                    op(&id, Step::Cancel)
                } else {
                    Command::Stop
                },
            )?;
            case.release()?;
            let observed = reply(inspect)?.operation.unwrap().outcome;
            let expected = if phase == "Staged" {
                Outcome::Staged
            } else {
                Outcome::Verified
            };
            assert_eq!(observed, expected, "published before queued control");
            let result = reply(control)?;
            assert!(!target.try_exists()?);
            drop(owner);
            let owner = case.start()?;
            if cancel {
                assert_eq!(result.operation.unwrap().outcome, Outcome::Cancelled);
                assert_eq!(case.status(op(&id, Step::Inspect))?, Outcome::Cancelled);
                assert!(!target.try_exists()?);
            } else {
                assert!(result.stopped);
                assert!(case.call(Command::Snapshot)?.stopped);
                assert_eq!(case.status(op(&id, Step::Inspect))?, expected);
                assert!(!target.try_exists()?);
                case.call(Command::Start)?;
                wait(|| target.try_exists())?;
                assert_eq!(case.status(op(&id, Step::Inspect))?, Outcome::Committed);
                assert_eq!(target.metadata()?.ino(), inode);
                assert_eq!(fs::read(target)?, 42u64.to_be_bytes());
            }
            drop(owner);
            let record = case._fixture.finish()?;
            assert_eq!(record.range_starts, [0, 3]);
            assert!(record.uploaded.is_empty());
        }
    }
    Ok(())
}

#[test]
fn disconnected_client_during_verification_keeps_recovery_scheduled() -> io::Result<()> {
    for stop in [false, true] {
        let case = Case::new()?;
        let (owner, id, inode) = paused_download(&case, "Verified")?;
        let target = case.local.join(MOVIE);
        let mut partial = UnixStream::connect(case.root.join(sync_client::SOCKET))?;
        partial.write_all(format!("[{},", sync_client::wire::VERSION).as_bytes())?;
        drop(partial);
        let control = stop.then(|| send(&case, Command::Stop)).transpose()?;
        case.release()?;
        if let Some(control) = control {
            assert!(reply(control)?.stopped);
            assert_eq!(case.status(op(&id, Step::Inspect))?, Outcome::Verified);
            assert!(!target.try_exists()?);
            case.call(Command::Start)?;
        }
        wait(|| target.try_exists())?;
        assert_eq!(case.status(op(&id, Step::Inspect))?, Outcome::Committed);
        assert_eq!(target.metadata()?.ino(), inode);
        assert_eq!(fs::read(target)?, 42u64.to_be_bytes());
        drop(owner);
        let record = case._fixture.finish()?;
        assert_eq!(record.range_starts, [0, 3]);
        assert!(record.uploaded.is_empty());
    }
    Ok(())
}

#[test]
fn queued_download_cancel_runs_before_start_recovery() -> io::Result<()> {
    let case = Case::new()?;
    let music = case.local.with_file_name("music");
    fs::create_dir(&music)?;
    let bytes = 42u64.to_be_bytes();
    let film = (2, MOVIE, bytes.as_slice());
    let track = (4, "Music/track.flac", b"old".as_slice());
    case.files(&[film, track])?;
    let owner = case.start()?;
    let preview = case.call(Command::Preview {
        account: 7,
        revision: 1,
        config: format!(
            "{INITIAL}[folders.7.pairs.films]\nlocal = {:?}\nremote = 1\nmode = 'download'\n\
             [folders.7.pairs.music]\nlocal = {music:?}\nremote = 3\nmode = 'two-way'\n",
            case.local
        ),
    })?;
    let token = preview.folders.unwrap().preview.unwrap().token;
    case.call(Command::Apply { token })?;
    let prepare_track = |id: &str| Command::PrepareLocal {
        account: 7,
        revision: 2,
        name: "music".into(),
        remote: 4,
        request: id.into(),
    };
    case.call(prepare_track(FIRST))?;
    for step in [Step::Stage, Step::Verify, Step::Commit] {
        case.call(op(FIRST, step))?;
    }
    case.files(&[film])?;
    for marker in ["range-download", "resume-downloads", "interrupt-range"] {
        fs::write(case.root.join(marker), b"")?;
    }
    let scan = Command::RescanLocal {
        account: 7,
        revision: 2,
        name: "films".into(),
    };
    assert!(
        case.call(scan)
            .unwrap_err()
            .to_string()
            .contains("interrupted range")
    );
    let download = case.call(Command::Snapshot)?.operation.unwrap().request;
    fs::remove_file(case.root.join("interrupt-range"))?;
    case.files(&[film, track])?;
    fs::write(music.join("track.flac"), b"new")?;
    fs::write(case.root.join("drop-upload-reply-4"), b"")?;
    set_clock(&case, 100000)?;
    assert_eq!(case.status(prepare_track(SECOND))?, Outcome::Ambiguous);
    let server = TcpListener::bind(("127.0.0.1", 0))?;
    server.set_nonblocking(true)?;
    let endpoint = case.root.join("endpoint");
    fs::write(&endpoint, server.local_addr()?.to_string())?;
    let retry = send(&case, op(SECOND, Step::Retry))?;
    let head = receive(&server, OFFSET, &[])?;
    interrupt_request(&case, &head, true)?;
    case.files(&[film])?;
    fs::write(endpoint, &case._fixture.address)?;
    let start = send(&case, Command::Start)?;
    let cancel = send(&case, op(&download, Step::Cancel))?;
    case.call(op(SECOND, Step::Inspect))?;
    pending(&start)?;
    pending(&cancel)?;
    answer(head, 200, 3, "Upload-Offset: 0\r\n")?;
    assert!(reply(retry).is_err());
    assert!(!reply(start)?.stopped);
    assert_eq!(
        reply(cancel)?.operation.unwrap().outcome,
        Outcome::Cancelled
    );
    assert_eq!(
        case.status(op(&download, Step::Inspect))?,
        Outcome::Cancelled
    );
    assert!(!case.local.join(MOVIE).try_exists()?);
    drop(owner);
    let record = case._fixture.finish()?;
    assert_eq!(record.range_starts, [0]);
    assert!(record.uploaded.is_empty());
    Ok(())
}

#[test]
fn edit_beyond_the_chunk_while_head_is_pending_blocks_patch_across_restart() -> io::Result<()> {
    let (case, owner, server) = begin(b"abcdef")?;
    let local = case.local.join(MOVIE);
    let retry = send(&case, op(SECOND, Step::Retry))?;
    let head = receive(&server, OFFSET, &[])?;
    fs::write(&local, b"abcdXY")?;
    answer(head, 200, 6, "Upload-Offset: 0\r\n")?;
    let error = reply(retry).unwrap_err();
    assert!(error.to_string().contains("Operation changed"), "{error}");
    drop(owner);
    assert_eq!(
        server.accept().unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    fs::write(case.root.join("endpoint"), &case._fixture.address)?;
    set_clock(&case, 900000)?;
    let owner = case.start()?;
    let snapshot = case.call(op(SECOND, Step::Inspect))?;
    assert_eq!(snapshot.operation.unwrap().outcome, Outcome::Ambiguous);
    assert!(snapshot.warning.unwrap().contains("Check the source"));
    assert_eq!(
        case.call(prepare(THIRD, 2)).unwrap_err().to_string(),
        format!("File already reserved. Inspect request {SECOND} before retrying.")
    );
    let error = case.call(op(SECOND, Step::Retry)).unwrap_err();
    assert!(error.to_string().contains("Operation changed"), "{error}");
    drop(owner);
    claim(&case, SECOND, Phase::Bound, (0, 4))?;
    assert!(Profile::open(&case.root)?.upload_wakeups(7)?.is_empty());
    assert_eq!(fs::read(&local)?, b"abcdXY");
    fs::write(&local, b"abcdef")?;
    assert!(Profile::open(&case.root)?.upload_wakeups(7)?.is_empty());
    let owner = case.start()?;
    let endpoint = case.root.join("endpoint");
    fs::write(&endpoint, server.local_addr()?.to_string())?;
    let inspected = case.call(op(SECOND, Step::Inspect))?;
    assert!(inspected.warning.unwrap().contains("Check the source"));
    assert_eq!(
        server.accept().unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    let retry = send(&case, op(SECOND, Step::Retry))?;
    answer(
        receive(&server, OFFSET, &[])?,
        200,
        6,
        "Upload-Offset: 0\r\n",
    )?;
    answer(
        receive(&server, APPEND, b"abcd")?,
        204,
        6,
        "Upload-Offset: 4\r\n",
    )?;
    reply(retry)?;
    answer(
        receive(&server, OFFSET, &[])?,
        200,
        6,
        "Upload-Offset: 4\r\n",
    )?;
    let (patch, _) = receive_at(&server, APPEND, b"ef", 4)?;
    answer(patch, 204, 6, "Upload-Offset: 6\r\nPutio-File-Id: 42\r\n")?;
    wait_for_upload(&case, SECOND)?;
    drop(owner);
    assert_eq!(
        server.accept().unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    claim(
        &case,
        SECOND,
        Phase::Confirmed(Completion::File(42)),
        (6, 6),
    )?;
    fs::write(&endpoint, &case._fixture.address)?;
    let owner = case.start()?;
    case.files(&[(2, MOVIE, b"abcdef")])?;
    assert_eq!(case.status(prepare(SECOND, 2))?, Outcome::Ambiguous);
    case.files(&[(42, MOVIE, b"abcdef")])?;
    assert_eq!(case.status(prepare(SECOND, 2))?, Outcome::Recovered);
    assert!(case.call(op(SECOND, Step::Inspect))?.warning.is_none());
    assert!(case.plan()?.is_empty());
    assert_eq!(fs::read(local)?, b"abcdef");
    drop(owner);
    case.checkpoint(2, &[(42, MOVIE, MOVIE)])?;
    let record = case._fixture.finish()?;
    assert_eq!(
        record.requests,
        [VALIDATE, CREATE, VALIDATE, VALIDATE, VALIDATE]
    );
    assert!(record.uploaded.is_empty());
    Ok(())
}

#[test]
fn cancel_while_request_is_held() -> io::Result<()> {
    for held in [Held::Head, Held::Partial, Held::Final, Held::Lost] {
        interrupt(held, false)?;
    }
    Ok(())
}

#[test]
fn stop_while_request_is_held() -> io::Result<()> {
    for held in [Held::Head, Held::Partial, Held::Final, Held::Lost] {
        interrupt(held, true)?;
    }
    Ok(())
}

#[test]
fn deferred_commands_keep_order_across_head_and_patch() -> io::Result<()> {
    let (case, _owner, server) = begin(b"new")?;
    let logout = case.call(Command::Logout).unwrap_err().to_string();
    let retry = send(&case, op(SECOND, Step::Retry))?;
    let head = receive(&server, OFFSET, &[])?;
    let before = send(&case, Command::Snapshot)?;
    let edit = send(
        &case,
        Command::SetLimit {
            revision: 2,
            kib: 512,
        },
    )?;
    let sign_out = send(&case, Command::Logout)?;
    case.call(op(SECOND, Step::Inspect))?;
    for stream in [&before, &edit, &sign_out] {
        pending(stream)?;
    }
    answer(head, 200, 3, "Upload-Offset: 0\r\n")?;
    let patch = receive(&server, APPEND, b"new")?;
    let folders = send(&case, Command::Folders)?;
    let after = send(&case, Command::Snapshot)?;
    let competing = send(&case, op(SECOND, Step::Retry))?;
    let _lost = send_with_reply(&case, op(SECOND, Step::Cancel), false)?;
    assert!(
        case.call(op(SECOND, Step::Inspect))?
            .warning
            .unwrap()
            .contains("retries cancelled")
    );
    interrupt_request(&case, &patch, false)?;
    for stream in [&before, &edit, &sign_out, &folders, &after] {
        pending(stream)?;
    }
    answer(patch, 204, 3, "Upload-Offset: 3\r\nPutio-File-Id: 42\r\n")?;
    assert!(reply(retry)?.operation.unwrap().retry.is_none());
    let before = reply(before)?;
    assert_eq!((before.revision, before.download_limit_kib), (2, 100));
    assert!(before.operation.unwrap().retry.is_none());
    assert_eq!(reply(edit)?.revision, 3);
    assert_eq!(reply(sign_out).unwrap_err().to_string(), logout);
    let listing = reply(folders)?;
    assert_eq!(listing.download_limit_kib, 512);
    assert!(!listing.folders.unwrap().choices.is_empty());
    assert_eq!(reply(after)?, case.call(Command::Snapshot)?);
    assert!(reply(competing).unwrap_err().to_string().contains("Cancel"));
    claim(
        &case,
        SECOND,
        Phase::Confirmed(Completion::File(42)),
        (3, 3),
    )
}

#[test]
fn stop_supersedes_earlier_start_and_preserves_configuration_warnings() -> io::Result<()> {
    let (case, _owner, server) = begin(b"new")?;
    let retry = send(&case, op(SECOND, Step::Retry))?;
    let head = receive(&server, OFFSET, &[])?;
    fs::write(case.root.join("config.toml"), "download_limit_kib = 0\n")?;
    let start = send(&case, Command::Start)?;
    let status = send(&case, Command::Snapshot)?;
    let _lost = send_with_reply(&case, Command::Stop, false)?;
    assert!(case.call(op(SECOND, Step::Inspect))?.stopped);
    let stopped = case.call(Command::Stop)?;
    assert!(stopped.stopped);
    assert!(stopped.warning.unwrap().contains("download_limit_kib"));
    pending(&status)?;
    answer(head, 200, 3, "Upload-Offset: 0\r\n")?;
    assert!(reply(retry).is_err());
    assert!(reply(start).unwrap_err().to_string().contains("Stop"));
    let status = reply(status)?;
    assert!(status.stopped);
    assert_eq!(status, case.call(Command::Snapshot)?);
    assert!(status.warning.unwrap().contains("download_limit_kib"));
    assert!(!case.call(Command::Start)?.stopped);
    Ok(())
}

fn automatic_head(case: &Case, server: &TcpListener) -> io::Result<TcpStream> {
    case.hold("UploadTimer")?;
    let retry = send(case, op(SECOND, Step::Retry))?;
    drop(receive(server, OFFSET, &[])?);
    assert!(reply(retry).is_err());
    case.paused("UploadTimer")?;
    set_clock(case, 102000)?;
    case.release()?;
    case.call(Command::Snapshot)?;
    receive(server, OFFSET, &[])
}

#[test]
fn full_queue_still_accepts_controls_and_drains_after_automatic_retry() -> io::Result<()> {
    let (case, _owner, server) = begin(b"new")?;
    let head = automatic_head(&case, &server)?;
    let mut waiting = Vec::new();
    for _ in 0..16 {
        waiting.push(send(&case, Command::Snapshot)?);
    }
    let overflow = send(&case, Command::Folders)?;
    assert!(reply(overflow).unwrap_err().to_string().contains("queue"));
    interrupt_request(&case, &head, true)?;
    for stream in &waiting {
        pending(stream)?;
    }
    answer(head, 200, 3, "Upload-Offset: 0\r\n")?;
    for stream in waiting {
        assert!(reply(stream)?.stopped);
    }
    assert!(case.call(Command::Snapshot)?.stopped);
    Ok(())
}

#[test]
fn automatic_patch_preserves_control_before_owner_death() -> io::Result<()> {
    for stop in [false, true] {
        let (case, owner, server) = begin(b"new")?;
        answer(
            automatic_head(&case, &server)?,
            200,
            3,
            "Upload-Offset: 0\r\n",
        )?;
        let patch = receive(&server, APPEND, b"new")?;
        interrupt_request(&case, &patch, stop)?;
        drop(owner);
        drop(patch);
        restart(case, server, Held::Lost, stop)?;
    }
    Ok(())
}

fn delayed_patch(data: &[u8], stop: bool, crash: bool) -> io::Result<()> {
    let (case, owner, server) = begin(data)?;
    let endpoint = case.root.join("endpoint");
    let (owner, outstanding, delayed) = thread::scope(|scope| -> io::Result<_> {
        let retry = scope.spawn(|| case.call(op(SECOND, Step::Retry)));
        answer(
            receive(&server, OFFSET, &[])?,
            200,
            data.len(),
            "Upload-Offset: 0\r\n",
        )?;
        let (socket, delayed) = receive_at(&server, APPEND, &data[..4], 0)?;
        case.hold("UploadTimer")?;
        let result = if crash {
            drop(owner);
            fs::write(&endpoint, &case._fixture.address)?;
            (case.spawn()?, Some(socket), delayed)
        } else {
            drop(socket);
            (owner, None, delayed)
        };
        assert!(retry.join().unwrap().is_err());
        Ok(result)
    })?;
    case.paused("UploadTimer")?;
    claim(&case, SECOND, Phase::Bound, (0, 4))?;
    fs::write(&endpoint, server.local_addr()?.to_string())?;
    set_clock(&case, 102000)?;
    case.release()?;
    case.call(Command::Snapshot)?;
    let probe = receive(&server, OFFSET, &[])?;
    interrupt_request(&case, &probe, stop)?;
    case.hold("UploadTimer")?;
    answer(probe, 200, data.len(), "Upload-Offset: 0\r\n")?;
    case.paused("UploadTimer")?;
    claim(&case, SECOND, Phase::Bound, (0, 4))?;
    let mut stored = delayed;
    drop(outstanding);
    drop(owner);
    case.release()?;

    fs::write(&endpoint, &case._fixture.address)?;
    set_clock(&case, 900000)?;
    let owner = case.start()?;
    fs::write(&endpoint, server.local_addr()?.to_string())?;
    let inspected = case.call(op(SECOND, Step::Inspect))?;
    assert_eq!(inspected.stopped, stop);
    assert_eq!(
        server.accept().unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    let phase = thread::scope(|scope| -> io::Result<_> {
        let resume = scope.spawn(|| -> io::Result<()> {
            if stop {
                assert!(!case.call(Command::Start)?.stopped);
                wait_for_upload(&case, SECOND)
            } else {
                assert!(inspected.warning.unwrap().contains("retries cancelled"));
                case.call(op(SECOND, Step::Retry))?;
                Ok(())
            }
        });
        let head = receive(&server, OFFSET, &[])?;
        answer(
            head,
            200,
            data.len(),
            &format!("Upload-Offset: {}\r\n", stored.len()),
        )?;
        let phase = if stored.len() == data.len() {
            Phase::ReceiptUnknown
        } else {
            let (socket, suffix) =
                receive_at(&server, APPEND, &data[stored.len()..], stored.len())?;
            stored.extend(suffix);
            answer(
                socket,
                204,
                data.len(),
                &format!("Upload-Offset: {}\r\nPutio-File-Id: 42\r\n", stored.len()),
            )?;
            Phase::Confirmed(Completion::File(42))
        };
        resume.join().unwrap()?;
        Ok(phase)
    })?;
    assert_eq!(stored, data);
    let length = data.len() as u64;
    claim(&case, SECOND, phase, (length, length))?;
    drop(owner);
    assert_eq!(
        server.accept().unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    let record = case._fixture.finish()?;
    let mut expected = vec![VALIDATE, CREATE, VALIDATE];
    if crash {
        expected.push(VALIDATE);
    }
    assert_eq!(record.requests, expected);
    Ok(())
}

#[test]
fn delayed_patch_after_owner_death_and_stop() -> io::Result<()> {
    delayed_patch(b"longer", true, true)
}

#[test]
fn delayed_patch_after_lost_reply_and_cancel() -> io::Result<()> {
    delayed_patch(b"longer", false, false)
}

#[test]
fn delayed_patch_without_receipt_after_stop() -> io::Result<()> {
    delayed_patch(b"full", true, true)
}

#[test]
fn delayed_patch_without_receipt_after_cancel() -> io::Result<()> {
    delayed_patch(b"full", false, false)
}
