mod integrity;
mod limits;
mod profile;

use super::*;
use putio_sdk::{AccessToken, Request, Transport};
use rcgen::{CertifiedKey, generate_simple_self_signed};
use rustls::{ServerConfig, ServerConnection, StreamOwned, pki_types::PrivatePkcs8KeyDer};
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::FileExt;
use std::sync::Arc;
use std::thread;

const SIGNED: &str = "/object/42?ticket=a%2Fb%3D&part=one+two&part=%26";
const FILE: FileId = FileId::new(42);

struct Api(VecDeque<Value>);

impl Transport for Api {
    async fn send(&mut self, request: Request) -> io::Result<Response> {
        assert!(request.headers == [("Authorization", "Token synthetic-api".into())]);
        let body = if request.url.ends_with("/account/info?download_token=1") {
            json!({"status":"OK","info":{"user_id":7,"download_token":"synthetic-media"}})
        } else {
            assert!(request.url.ends_with("/files/42"));
            json!({"status":"OK","file":self.0.pop_front().expect("unexpected metadata request")})
        };
        Ok(Response {
            status: 200,
            headers: vec![],
            body: serde_json::to_vec(&body)?,
        })
    }
}

fn api(files: impl Into<VecDeque<Value>>) -> putio_sdk::Client<Api> {
    let token = AccessToken::new("synthetic-api".into()).unwrap();
    putio_sdk::Client::new(Api(files.into()), Some(token))
}

fn metadata(bytes: &[u8]) -> Value {
    json!({
        "id": FILE.get(), "parent_id": 0, "file_type": "FILE", "name": "fixture.bin",
        "size": bytes.len(), "updated_at": "fixture-v1",
        "crc32": format!("{:08x}", crc32fast::hash(bytes)),
    })
}

async fn source<'a>(bytes: &'a [u8], api: &mut putio_sdk::Client<Api>) -> FixtureSource<'a> {
    FixtureSource {
        file: api.file(FILE).await.unwrap(),
        bytes,
    }
}

fn exchange(
    listener: &TcpListener,
    config: &Arc<ServerConfig>,
    host: &str,
    path: &str,
    offset: Option<u64>,
    response: &[u8],
) {
    let (tcp, _) = listener.accept().unwrap();
    tcp.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    tcp.set_write_timeout(Some(Duration::from_secs(5))).unwrap();
    let tls = ServerConnection::new(config.clone()).unwrap();
    let mut stream = BufReader::new(StreamOwned::new(tls, tcp));
    let mut line = String::new();
    stream.read_line(&mut line).unwrap();
    assert!(line == format!("GET {path} HTTP/1.1\r\n"));
    assert_eq!(stream.get_ref().conn.server_name(), Some(host));
    let mut expected = vec![
        ("host", host.to_string()),
        ("accept-encoding", "identity".into()),
    ];
    if host == ORIGIN {
        expected.push(("authorization", "Token synthetic-media".into()));
    }
    if let Some(offset) = offset {
        expected.push(("range", format!("bytes={offset}-")));
    }
    loop {
        line.clear();
        assert_ne!(stream.read_line(&mut line).unwrap(), 0);
        if line == "\r\n" {
            break;
        }
        let (name, value) = line.split_once(':').unwrap();
        if name.eq_ignore_ascii_case("accept") && value.trim() == "*/*" {
            continue;
        }
        let index = expected
            .iter()
            .position(|(key, val)| name.eq_ignore_ascii_case(key) && value.trim() == val)
            .expect("unexpected or duplicate request header");
        expected.swap_remove(index);
    }
    assert!(expected.is_empty(), "missing request header");
    let written = stream.get_mut().write_all(response);
    if response.is_empty() && host == MEDIA {
        stream.get_mut().conn.send_close_notify();
    }
    if let Err(error) = written.and_then(|()| stream.get_mut().flush()) {
        let left = [ErrorKind::BrokenPipe, ErrorKind::ConnectionReset];
        assert!(left.contains(&error.kind()), "{error}");
    }
}

struct Wake(SocketAddr);

impl Drop for Wake {
    fn drop(&mut self) {
        let _ = TcpStream::connect(self.0);
    }
}

struct Stage {
    file: File,
    corrupt_prefix_on_write: bool,
}

impl Read for Stage {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        assert!(bytes.len() <= BLOCK);
        self.file.read(bytes)
    }
}

impl Seek for Stage {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.file.seek(pos)
    }
}

impl Write for Stage {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        assert!(bytes.len() <= BLOCK);
        if self.corrupt_prefix_on_write {
            self.file.write_all_at(b"x", 0)?;
        }
        self.file.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

impl Stage {
    fn verify(&mut self, expected: &[u8]) -> io::Result<u64> {
        let size = self.file.metadata()?.len();
        if size != expected.len() as u64 {
            return Err(invalid());
        }
        self.file.rewind()?;
        let mut buffer = [0; BLOCK];
        for chunk in expected.chunks(BLOCK) {
            let actual = &mut buffer[..chunk.len()];
            self.file.read_exact(actual)?;
            if actual != chunk {
                return Err(invalid());
            }
        }
        Ok(size)
    }
}

fn profile_root() -> io::Result<tempfile::TempDir> {
    let root = tempfile::tempdir()?;
    std::fs::write(
        root.path().join("config.toml"),
        "download_limit_kib = 100\n",
    )?;
    Ok(root)
}

fn run(
    script: impl IntoIterator<Item = (Option<u64>, Vec<u8>)> + Send,
    exercise: impl AsyncFnOnce(&mut Media, &Account, &mut Stage),
) {
    let root = tempfile::tempdir().unwrap();
    let mut stage = Stage {
        file: tempfile::tempfile_in(root.path()).unwrap(),
        corrupt_prefix_on_write: false,
    };
    let journal = profile_root().unwrap();
    let profile = sync_core::profile::Profile::open(journal.path()).unwrap();
    serve(profile.deadlines(), script, |runtime, media, account| {
        runtime.block_on(exercise(media, account, &mut stage));
    });
    assert_eq!(root.path().read_dir().unwrap().count(), 0);
}

fn serve<T>(
    deadlines: Deadlines,
    script: impl IntoIterator<Item = (Option<u64>, Vec<u8>)> + Send,
    exercise: impl FnOnce(&tokio::runtime::Runtime, &mut Media, &Account) -> T,
) -> T {
    serve_at(deadlines, MEDIA, script, exercise)
}

fn serve_at<T>(
    deadlines: Deadlines,
    host: &str,
    script: impl IntoIterator<Item = (Option<u64>, Vec<u8>)> + Send,
    exercise: impl FnOnce(&tokio::runtime::Runtime, &mut Media, &Account) -> T,
) -> T {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let CertifiedKey { cert, signing_key } =
        generate_simple_self_signed(vec![ORIGIN.into(), MEDIA.into(), OTHER_MEDIA.into()]).unwrap();
    let mut media = Media::loopback(addr, cert.der(), deadlines).unwrap();
    #[expect(deprecated, reason = "Match reqwest's ring provider on loopback only")]
    let provider = rustls::crypto::ring::default_provider();
    let config = Arc::new(
        ServerConfig::builder_with_provider(provider.into())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![cert.der().clone()],
                PrivatePkcs8KeyDer::from(signing_key.serialize_der()).into(),
            )
            .unwrap(),
    );
    thread::scope(|scope| {
        let listener = &listener;
        scope.spawn(move || {
            let redirect = format!(
                "HTTP/1.1 302 Found\r\nLocation: https://{MEDIA}{SIGNED}\r\nSet-Cookie: session=synthetic; Domain=put.io; Path=/; Secure\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
            let mut moved = 0;
            for (offset, response) in script {
                if host == ORIGIN {
                    exchange(listener, &config, ORIGIN, "/v2/files/42/download", offset, &response);
                    continue;
                }
                if moved == 0 {
                    exchange(listener, &config, ORIGIN, "/v2/files/42/download", offset, redirect.as_bytes());
                    exchange(listener, &config, MEDIA, SIGNED, offset, &response);
                } else {
                    let path = format!("/moved/{moved}");
                    exchange(listener, &config, OTHER_MEDIA, &path, offset, &response);
                }
                moved = if response.starts_with(b"HTTP/1.1 302") { moved + 1 } else { 0 };
            }
            let (end, _) = listener.accept().unwrap();
            end.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            assert_eq!(end.peek(&mut [0]).unwrap(), 0, "unexpected request");
        });
        let _wake = Wake(addr);
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let account = runtime.block_on(api([]).account()).unwrap();
        exercise(&runtime, &mut media, &account)
    })
}

fn reply(status: u16, headers: &str, body: impl AsRef<[u8]>) -> Vec<u8> {
    let mut response =
        format!("HTTP/1.1 {status} Fixture\r\nConnection: close\r\n{headers}\r\n\r\n").into_bytes();
    response.extend_from_slice(body.as_ref());
    response
}

#[test]
fn streams_a_signed_redirect_without_forwarding_authorization() {
    let data = b"\x00\xff\r\n0123456789abcdef".repeat(4097);
    let size = data.len() as u64;
    let headers = format!(
        "Content-Range: bytes 0-{}/{size}\r\nContent-Length: {size}",
        size - 1
    );
    run(
        [(Some(0), reply(206, &headers, &data))],
        async |media, account, stage| {
            let mut api = api([metadata(&data), metadata(&data)]);
            let source = source(&data, &mut api).await;
            media
                .download(account, &mut api, &source, 0, stage)
                .await
                .unwrap();
            stage.verify(&data).unwrap();
        },
    );
}

/// A drive that is slower than the network. The user stops Sync during the first write.
struct Slow {
    written: usize,
    cancel: watch::Sender<bool>,
}

impl Write for Slow {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.cancel.send_replace(true);
        thread::sleep(Duration::from_millis(1));
        self.written += bytes.len();
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn a_cancel_ends_a_download_that_never_waits_for_the_network() {
    let data = vec![7; 4_000_000];
    let size = data.len() as u64;
    let headers = format!(
        "Content-Range: bytes 0-{}/{size}\r\nContent-Length: {size}",
        size - 1
    );
    run(
        [(Some(0), reply(206, &headers, &data))],
        async |media, account, _| {
            let (cancel, cancelled) = watch::channel(false);
            let mut slow = Slow { written: 0, cancel };
            let work = media.stream(account, FILE, 0, size, &mut slow);
            let error = unless(cancelled, work).await.unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Interrupted);
            assert!(slow.written < data.len() / 4, "{}", slow.written);
        },
    );
}

#[test]
fn resumes_only_the_missing_suffix_after_disconnect() {
    let interrupted = reply(
        206,
        "Content-Range: bytes 0-7/8\r\nContent-Length: 8",
        "abc",
    );
    let suffix = reply(
        206,
        "Content-Range: bytes 3-7/8\r\nContent-Length: 5",
        "defgh",
    );
    run(
        [(Some(0), interrupted), (Some(3), suffix)],
        async |media, account, stage| {
            let file = metadata(b"abcdefgh");
            let mut api = api([file.clone(), file.clone(), file]);
            let source = source(b"abcdefgh", &mut api).await;
            let error = media
                .download(account, &mut api, &source, 0, stage)
                .await
                .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::ConnectionAborted);
            let offset = stage.verify(b"abc").unwrap();
            stage.rewind().unwrap();
            media
                .download(account, &mut api, &source, offset, stage)
                .await
                .unwrap();
            stage.verify(b"abcdefgh").unwrap();
        },
    );
}

#[test]
fn rejects_ignored_or_wrong_ranges_before_appending_and_short_clean_eof() {
    let ignored = reply(200, "Content-Length: 8", "abcdefgh");
    let wrong = reply(
        206,
        "Content-Range: bytes 2-6/8\r\nContent-Length: 5",
        "cdefg",
    );
    let short = reply(
        206,
        "Content-Range: bytes 3-7/8\r\nTransfer-Encoding: chunked",
        "2\r\nde\r\n0\r\n\r\n",
    );
    run(
        [(Some(3), ignored), (Some(3), wrong), (Some(3), short)],
        async |media, account, stage| {
            stage.write_all(b"abc").unwrap();
            for expected in [b"abc".as_slice(), b"abc", b"abcde"] {
                let error = media.stream(account, FILE, 3, 8, stage).await.unwrap_err();
                assert_eq!(error.kind(), ErrorKind::InvalidData);
                stage.verify(expected).unwrap();
            }
        },
    );
}

#[test]
fn matching_range_and_length_do_not_verify_corrupt_bytes() {
    let corrupt = reply(
        206,
        "Content-Range: bytes 0-3/4\r\nContent-Length: 4",
        "abxd",
    );
    run([(Some(0), corrupt)], async |media, account, stage| {
        let file = metadata(b"abxd");
        let mut api = api([file.clone(), file]);
        let source = source(b"abcd", &mut api).await;
        let error = media
            .download(account, &mut api, &source, 0, stage)
            .await
            .unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidData);
        stage.verify(b"abxd").unwrap();
    });
}

#[test]
fn empty_files_require_an_unranged_200() {
    let rejected = reply(416, "Content-Range: bytes */0\r\nContent-Length: 0", "");
    let empty = reply(200, "Content-Length: 0", "");
    run(
        [(None, rejected), (None, empty)],
        async |media, account, stage| {
            let mut api = api([metadata(b""), metadata(b"")]);
            let source = source(b"", &mut api).await;
            let error = media
                .download(account, &mut api, &source, 0, stage)
                .await
                .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::InvalidData);
            media
                .download(account, &mut api, &source, 0, stage)
                .await
                .unwrap();
            stage.verify(b"").unwrap();
        },
    );
}

#[test]
fn a_refusal_names_the_file_as_the_problem_and_a_failing_server_does_not() {
    use sync_core::profile::Refusal;
    for (status, refusal) in [
        (401, Some(Refusal::Status(401))),
        (403, Some(Refusal::Forbidden)),
        (404, Some(Refusal::Missing)),
        (410, Some(Refusal::Missing)),
        (416, Some(Refusal::Status(416))),
        (301, Some(Refusal::Redirect)),
        (302, Some(Refusal::Redirect)),
        (200, Some(Refusal::Reply)),
        (500, None),
        (503, None),
    ] {
        let refused = reply(status, "Content-Length: 0", "");
        run([(Some(0), refused)], async |media, account, stage| {
            let error = media.stream(account, FILE, 0, 8, stage).await.unwrap_err();
            let found = error.get_ref().and_then(|inner| inner.downcast_ref());
            assert_eq!(found.copied(), refusal, "{status}");
            assert!(!error.to_string().contains("invalid data"), "{error}");
        });
    }
    let error = check_status(401, true).unwrap_err();
    assert!(error.get_ref().is_some_and(|inner| !inner.is::<Refusal>()));
}

#[test]
fn rate_limit_blocks_a_second_attempt_without_reading_the_body() {
    let limited = reply(429, "Retry-After: 600\r\nContent-Length: 100", "");
    run([(Some(0), limited)], async |media, account, stage| {
        for _ in 0..2 {
            let error = media.stream(account, FILE, 0, 8, stage).await.unwrap_err();
            assert_eq!(error.kind(), ErrorKind::WouldBlock);
        }
        assert_eq!(
            media.limit.unwrap().retry_after,
            Some(Duration::from_secs(600))
        );
        stage.verify(b"").unwrap();
    });
}

#[test]
fn media_comes_only_from_https_hosts_under_put_io() {
    let root = profile_root().unwrap();
    let profile = sync_core::profile::Profile::open(root.path()).unwrap();
    assert!(matches!(
        Media::loopback("192.0.2.1:443".parse().unwrap(), &[], profile.deadlines()),
        Err(error) if error.kind() == ErrorKind::InvalidInput
    ));
    let allowed = |location: &str, authorized| {
        check_destination(&Url::parse(location).unwrap(), authorized).is_ok()
    };
    for media in [
        "https://s1.put.io/object",
        "https://S100-eu.PUT.io:443/object",
    ] {
        assert!(allowed(media, false));
        assert!(!allowed(media, true));
    }
    assert!(allowed("https://api.put.io/v2/files/42/download", true));
    for location in [
        "http://s1.put.io/object",
        "https://s1.put.io:444/object",
        "https://s1.put.io.other.test/object",
        "https://s1-put.io/object",
        "https://notput.io/object",
        "https://put.io/object",
        "https://a.b.put.io/object",
        "https://.put.io/object",
        "https://s1.put.io./object",
        "https://user:secret@s1.put.io/object",
        "https://s1.put.io/object#fragment",
        "https://127.0.0.1/object",
        "https://api.put.io/object",
    ] {
        assert!(!allowed(location, false), "{location}");
    }
}

/// Run one download that must fail as invalid, without another request or a staged byte.
fn refuse_redirect(host: &str, location: &str) {
    let root = profile_root().unwrap();
    let profile = sync_core::profile::Profile::open(root.path()).unwrap();
    let headers = format!("Location: {location}\r\nContent-Length: 0");
    let script = [(Some(0), reply(302, &headers, ""))];
    serve_at(
        profile.deadlines(),
        host,
        script,
        |runtime, media, account| {
            let mut stage = Vec::new();
            let error = runtime
                .block_on(media.stream(account, FILE, 0, 3, &mut stage))
                .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::InvalidData, "{location}");
            assert!(stage.is_empty());
        },
    );
}

#[test]
fn a_redirect_to_another_host_is_never_requested() {
    for location in [
        "https://media.other.test/object",
        "http://s1.put.io/object",
        "https://api.put.io/v2/files/42/download",
        "/object",
    ] {
        refuse_redirect(ORIGIN, location);
    }
}

fn moved(hop: u8) -> (Option<u64>, Vec<u8>) {
    let headers = format!("Location: https://{OTHER_MEDIA}/moved/{hop}\r\nContent-Length: 0");
    (Some(3), reply(302, &headers, ""))
}

#[test]
fn a_media_host_can_redirect_to_another_one() {
    let headers = "Content-Range: bytes 3-7/8\r\nContent-Length: 5";
    let suffix = (Some(3), reply(206, headers, "defgh"));
    run(
        [moved(1), moved(2), suffix],
        async |media, account, stage| {
            stage.write_all(b"abc").unwrap();
            media.stream(account, FILE, 3, 8, stage).await.unwrap();
            stage.verify(b"abcdefgh").unwrap();
        },
    );
}

#[test]
fn redirects_end_after_three() {
    run(
        [moved(1), moved(2), moved(3)],
        async |media, account, stage| {
            let error = media.stream(account, FILE, 3, 8, stage).await.unwrap_err();
            assert_eq!(error.kind(), ErrorKind::InvalidData);
            stage.verify(b"").unwrap();
        },
    );
}

#[test]
fn a_media_host_cannot_redirect_to_another_host() {
    for location in [
        "https://media.other.test/object",
        "https://api.put.io/object",
    ] {
        refuse_redirect(MEDIA, location);
    }
}
