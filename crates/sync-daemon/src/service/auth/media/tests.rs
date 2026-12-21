use super::*;
use putio_sdk::{AccessToken, Request, Transport};
use rcgen::{CertifiedKey, generate_simple_self_signed};
use rustls::{ServerConfig, ServerConnection, StreamOwned, pki_types::PrivatePkcs8KeyDer};
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::thread;

const SIGNED: &str = "/object/42?ticket=a%2Fb%3D&part=one+two&part=%26";
const FILE: FileId = FileId::new(42);

struct Api;

impl Transport for Api {
    async fn send(&mut self, request: Request) -> io::Result<Response> {
        assert!(request.url.ends_with("/account/info?download_token=1"));
        assert!(request.headers == [("Authorization", "Token synthetic-api".into())]);
        Ok(Response {
            status: 200,
            headers: vec![],
            body: br#"{"status":"OK","info":{"user_id":7,"download_token":"synthetic-media"}}"#
                .to_vec(),
        })
    }
}

fn exchange(
    listener: &TcpListener,
    config: &Arc<ServerConfig>,
    host: &str,
    path: &str,
    offset: Option<u64>,
    response: &str,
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
    stream.get_mut().write_all(response.as_bytes()).unwrap();
    stream.get_mut().flush().unwrap();
}

struct Wake(SocketAddr);

impl Drop for Wake {
    fn drop(&mut self) {
        let _ = TcpStream::connect(self.0);
    }
}

struct Stage(File);

impl Write for Stage {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        assert!(bytes.len() <= BLOCK);
        self.0.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

impl Stage {
    fn verify(&mut self, expected: &[u8]) -> io::Result<u64> {
        let size = self.0.metadata()?.len();
        if size != expected.len() as u64 {
            return Err(invalid());
        }
        self.0.rewind()?;
        let mut buffer = [0; BLOCK];
        for chunk in expected.chunks(BLOCK) {
            let actual = &mut buffer[..chunk.len()];
            self.0.read_exact(actual)?;
            if actual != chunk {
                return Err(invalid());
            }
        }
        Ok(size)
    }
}

fn run(
    script: impl IntoIterator<Item = (Option<u64>, String)> + Send,
    exercise: impl AsyncFnOnce(&mut Media, &Account, &mut Stage),
) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let CertifiedKey { cert, signing_key } =
        generate_simple_self_signed(vec![ORIGIN.into(), MEDIA.into()]).unwrap();
    let mut media = Media::loopback(addr, cert.der()).unwrap();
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
    let root = tempfile::tempdir().unwrap();
    let mut stage = Stage(tempfile::tempfile_in(root.path()).unwrap());
    thread::scope(|scope| {
        let listener = &listener;
        scope.spawn(move || {
            let redirect = format!(
                "HTTP/1.1 302 Found\r\nLocation: https://{MEDIA}{SIGNED}\r\nSet-Cookie: session=synthetic; Domain=fixture.test; Path=/; Secure\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
            for (offset, response) in script {
                exchange(listener, &config, ORIGIN, "/v2/files/42/download", offset, &redirect);
                exchange(listener, &config, MEDIA, SIGNED, offset, &response);
            }
            let (end, _) = listener.accept().unwrap();
            end.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            assert_eq!(end.peek(&mut [0]).unwrap(), 0, "unexpected request");
        });
        let _wake = Wake(addr);
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let token = AccessToken::new("synthetic-api".into()).unwrap();
                let account = putio_sdk::Client::new(Api, Some(token))
                    .account()
                    .await
                    .unwrap();
                exercise(&mut media, &account, &mut stage).await;
            });
    });
    assert_eq!(root.path().read_dir().unwrap().count(), 0);
}

fn reply(status: u16, headers: &str, body: &str) -> String {
    format!("HTTP/1.1 {status} Fixture\r\nConnection: close\r\n{headers}\r\n\r\n{body}")
}

#[test]
fn streams_a_signed_redirect_without_forwarding_authorization() {
    let data = "0123456789abcdef".repeat(4097);
    let size = data.len() as u64;
    let headers = format!(
        "Content-Range: bytes 0-{}/{size}\r\nContent-Length: {size}",
        size - 1
    );
    run(
        [(Some(0), reply(206, &headers, &data))],
        async |media, account, stage| {
            media.download(account, FILE, 0, size, stage).await.unwrap();
            stage.verify(data.as_bytes()).unwrap();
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
            let error = media
                .download(account, FILE, 0, 8, stage)
                .await
                .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::ConnectionAborted);
            let offset = stage.verify(b"abc").unwrap();
            media
                .download(account, FILE, offset, 8, stage)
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
                let error = media
                    .download(account, FILE, 3, 8, stage)
                    .await
                    .unwrap_err();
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
        media.download(account, FILE, 0, 4, stage).await.unwrap();
        assert_eq!(
            stage.verify(b"abcd").unwrap_err().kind(),
            ErrorKind::InvalidData
        );
    });
}

#[test]
fn empty_files_require_an_unranged_200() {
    let rejected = reply(416, "Content-Range: bytes */0\r\nContent-Length: 0", "");
    let empty = reply(200, "Content-Length: 0", "");
    run(
        [(None, rejected), (None, empty)],
        async |media, account, stage| {
            let error = media
                .download(account, FILE, 0, 0, stage)
                .await
                .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::InvalidData);
            media.download(account, FILE, 0, 0, stage).await.unwrap();
            stage.verify(b"").unwrap();
        },
    );
}

#[test]
fn rate_limit_blocks_a_second_attempt_without_reading_the_body() {
    let limited = reply(429, "Retry-After: 600\r\nContent-Length: 100", "");
    run([(Some(0), limited)], async |media, account, stage| {
        for _ in 0..2 {
            let error = media
                .download(account, FILE, 0, 8, stage)
                .await
                .unwrap_err();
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
fn only_fixture_tls_destinations_are_allowed() {
    assert!(matches!(
        Media::loopback("192.0.2.1:443".parse().unwrap(), &[]),
        Err(error) if error.kind() == ErrorKind::InvalidInput
    ));
    for location in [
        "http://media.fixture.test/object",
        "https://media.fixture.test:444/object",
        "https://media.fixture.test.other.test/object",
        "https://user:secret@media.fixture.test/object",
        "https://media.fixture.test/object#fragment",
        "https://127.0.0.1/object",
        "https://download.fixture.test/object",
    ] {
        assert!(check_destination(&Url::parse(location).unwrap(), MEDIA).is_err());
    }
}
