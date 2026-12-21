use super::*;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use sync_core::profile::upload::Completion;

fn receive(server: &TcpListener, route: &str, body: &[u8]) -> io::Result<TcpStream> {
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
    for line in lines {
        let line = line?;
        if line.is_empty() {
            break;
        }
        if let Some(value) = line.strip_prefix("Content-Length: ") {
            length = Some(value.parse::<usize>().unwrap());
        }
    }
    assert_eq!(length, Some(body.len()));
    let mut bytes = vec![0; body.len()];
    reader.read_exact(&mut bytes)?;
    assert_eq!(bytes, body);
    Ok(reader.into_inner())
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
        assert!(case.call(op(THIRD, Step::Cancel)).is_err());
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
        assert!(!retry.is_finished());
        match held {
            Held::Head => answer(socket, 200, 3, "Upload-Offset: 0\r\n")?,
            Held::Partial => answer(socket, 204, 6, "Upload-Offset: 4\r\n")?,
            Held::Final => answer(socket, 204, 3, "Upload-Offset: 3\r\nPutio-File-Id: 42\r\n")?,
            Held::Lost => drop(socket),
        }
        let result = retry.join().unwrap();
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
fn automatic_patch_preserves_control_before_owner_death() -> io::Result<()> {
    for stop in [false, true] {
        let (case, owner, server) = begin(b"new")?;
        thread::scope(|scope| -> io::Result<()> {
            let retry = scope.spawn(|| case.call(op(SECOND, Step::Retry)));
            drop(receive(&server, OFFSET, &[])?);
            assert!(retry.join().unwrap().is_err());
            Ok(())
        })?;
        set_clock(&case, 102000)?;
        case.call(Command::Snapshot)?;
        answer(
            receive(&server, OFFSET, &[])?,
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
