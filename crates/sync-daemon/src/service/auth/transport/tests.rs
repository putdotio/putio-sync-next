use super::{Https, destination};
use putio_sdk::{
    AccessToken, ApiCode, Append, Cause, Client, ErrorKind, FileId, Upload, UploadState,
};
use rcgen::{CertifiedKey, generate_simple_self_signed};
use rustls::{ServerConfig, ServerConnection, StreamOwned, pki_types::PrivatePkcs8KeyDer};
use std::collections::BTreeMap;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::ops::Range;
use std::sync::{Arc, mpsc};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use sync_core::profile::Profile;

mod journey;
pub(in crate::service::auth) use journey::restart;

const CREATE: &str = "https://upload.put.io/files/";
const LOCATION: &str = "https://s98.put.io/files/fixture-private";
const CREATED: &str =
    "201 Created\r\nLocation: https://s98.put.io/files/fixture-private\r\nContent-Length: 0";
const FINISHED: &str =
    "204 No Content\r\nUpload-Offset: 9\r\nPutio-File-ID: 42\r\nPutio-File-Crc32: cbf43926";
const DATA: &[u8] = b"123456789";
const TIMEOUT: Duration = Duration::from_secs(5);

#[test]
fn methods_are_scoped_to_the_original_target_before_url_normalization() {
    let api = "https://api.put.io/v2/files/list?parent_id=0";
    for (target, allowed) in [
        (api, &["GET", "POST"][..]),
        (CREATE, &["POST"]),
        (LOCATION, &["HEAD", "PATCH", "DELETE"]),
    ] {
        for method in ["GET", "POST", "HEAD", "PATCH", "DELETE", "PUT", "patch"] {
            assert_eq!(
                destination(method, target).is_ok(),
                allowed.contains(&method)
            );
        }
    }
    for target in [
        "https://api.put.io/v2/../files/",
        "https://api.put.io/v2/files#fragment",
        "https://api.put.io/files/id",
        "https://upload.put.io/v2/files/",
        "https://upload.put.io/files",
        "http://upload.put.io/files/id",
        "https://upload.put.io.evil.invalid/files/id",
        "https://s98.put.io.evil.invalid/files/id",
        "https://api.put.io/files/upload",
        "https://a.b.put.io/files/id",
        "https://s98.put.io/v2/files/id",
        "https://upload.put.io@evil.invalid/files/id",
        "https://upload.put.io:443/files/id",
        "https://upload.put.io/files/id/..",
        "https://upload.put.io/files/%2e%2e/files/id",
        "https://upload.put.io/files/id%2Fchild",
        "https://upload.put.io/files/id/child",
        "https://upload.put.io/files/id?query",
        "https://upload.put.io/files/id#fragment",
        "https://upload.put.io/files/\nid",
    ] {
        for method in ["GET", "POST", "HEAD", "PATCH", "DELETE"] {
            let error = destination(method, target).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
            assert!(!error.to_string().contains(target));
        }
    }
}

#[tokio::test]
async fn the_shipped_route_refuses_every_upload_request() {
    use putio_sdk::Transport as _;
    let mut transport = Https::new(reqwest::Client::builder()).unwrap();
    for (method, target) in [
        ("POST", CREATE),
        ("HEAD", LOCATION),
        ("PATCH", LOCATION),
        ("DELETE", LOCATION),
    ] {
        let request = putio_sdk::Request {
            url: target.into(),
            method,
            headers: vec![],
            body: vec![],
        };
        let error = transport.send(request).await.unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied, "{method}");
    }
    let mut sdk = client(transport);
    let refused = [
        sdk.create_upload("test", FileId::ROOT, 9).await.err(),
        sdk.create_overwrite("test", FileId::ROOT, 9).await.err(),
    ];
    for error in refused {
        assert!(
            matches!(error.unwrap().cause, Some(Cause::Transport(e)) if e.kind() == io::ErrorKind::PermissionDenied)
        );
    }
}

enum Reply {
    Headers(&'static str),
    Offset,
    Complete,
    Lost,
    LostAfterPrefix { sent: Range<usize>, accepted: usize },
    DisconnectAfterRead { declared: Range<usize>, read: usize },
    Stall(mpsc::Sender<()>),
    Delay(mpsc::Sender<()>, mpsc::Receiver<()>, Option<&'static str>),
}

struct Endpoint {
    addr: SocketAddr,
    certificate: Vec<u8>,
    length: u64,
    crc: u32,
}

impl Endpoint {
    fn transport(&self) -> Https {
        Https::loopback(self.addr, &self.certificate)
    }
}

fn client(transport: Https) -> Client<Https> {
    Client::new(
        transport,
        Some(AccessToken::new("fixture-token".into()).unwrap()),
    )
}

fn receive(
    stream: &mut impl BufRead,
    method: &str,
    reply: &Reply,
    stored: &mut Vec<u8>,
    data: &[u8],
) {
    let path = if method == "POST" {
        "/files/"
    } else {
        "/files/fixture-private"
    };
    let mut line = String::new();
    stream.read_line(&mut line).unwrap();
    assert!(line == format!("{method} {path} HTTP/1.1\r\n"));
    let mut headers = BTreeMap::new();
    loop {
        line.clear();
        assert_ne!(stream.read_line(&mut line).unwrap(), 0);
        if line == "\r\n" {
            break;
        }
        let (key, value) = line.split_once(':').unwrap();
        assert!(
            headers
                .insert(key.to_ascii_lowercase(), value.trim().to_owned())
                .is_none()
        );
    }
    let server = if method == "POST" {
        "upload.put.io"
    } else {
        "s98.put.io"
    };
    assert!(headers["host"] == server);
    assert!(headers["authorization"] == "Token fixture-token");
    assert_eq!(headers["tus-resumable"], "1.0.0");
    assert!(!headers.contains_key("transfer-encoding"));
    let length = headers
        .get("content-length")
        .map_or(0, |v| v.parse::<usize>().unwrap());
    if method == "POST" {
        assert_eq!(headers["upload-length"], data.len().to_string());
        assert_eq!(
            headers["upload-metadata"],
            "name dGVzdA==,parent_id MA==,no-torrent dHJ1ZQ==,overwrite ZmFsc2U="
        );
    } else {
        assert!(!headers.contains_key("upload-metadata"));
    }
    if method == "PATCH" {
        assert_eq!(headers["content-type"], "application/offset+octet-stream");
        assert_eq!(headers["upload-offset"], stored.len().to_string());
        let start = stored.len();
        assert!((1..=data.len() - start).contains(&length));
        let read = match reply {
            Reply::DisconnectAfterRead { declared, read } => {
                assert_eq!(start..start + length, *declared);
                assert!((1..length).contains(read));
                *read
            }
            _ => length,
        };
        let mut body = vec![0; read];
        stream.read_exact(&mut body).unwrap();
        assert!(body == data[start..start + read]);
        let accepted = match reply {
            Reply::Headers(raw) if !raw.starts_with("204 ") => 0,
            Reply::Headers(_)
            | Reply::Lost
            | Reply::Stall(_)
            | Reply::Delay(..)
            | Reply::Complete => length,
            Reply::DisconnectAfterRead { .. } => read,
            Reply::LostAfterPrefix { sent, accepted } => {
                assert_eq!(start..start + length, *sent);
                assert!(*accepted < length);
                *accepted
            }
            Reply::Offset => panic!("expected HEAD"),
        };
        stored.extend_from_slice(&body[..accepted]);
    } else {
        assert_eq!(length, 0);
        assert!(!headers.contains_key("upload-offset"));
    }
}

struct Stop(SocketAddr);

impl Drop for Stop {
    fn drop(&mut self) {
        let _ = TcpStream::connect(self.0);
    }
}

fn exercise<const N: usize>(
    script: [(&'static str, Reply); N],
    run: impl AsyncFnOnce(Endpoint),
) -> Vec<u8> {
    exercise_bytes(DATA, script, run)
}

fn exercise_bytes<const N: usize>(
    data: &[u8],
    script: [(&'static str, Reply); N],
    run: impl AsyncFnOnce(Endpoint),
) -> Vec<u8> {
    exercise_from(data, Vec::new(), script, run)
}

fn exercise_from<const N: usize>(
    data: &[u8],
    mut stored: Vec<u8>,
    script: [(&'static str, Reply); N],
    run: impl AsyncFnOnce(Endpoint),
) -> Vec<u8> {
    assert!(data.starts_with(&stored));
    let socket = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = socket.local_addr().unwrap();
    let CertifiedKey { cert, signing_key } =
        generate_simple_self_signed(vec!["upload.put.io".into(), "s98.put.io".into()]).unwrap();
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
    let mut steps = script.into_iter();
    std::thread::scope(|scope| {
        let worker = scope.spawn(move || {
            for incoming in socket.incoming() {
                let tcp = incoming.unwrap();
                tcp.set_read_timeout(Some(TIMEOUT)).unwrap();
                tcp.set_write_timeout(Some(TIMEOUT)).unwrap();
                if tcp.peek(&mut [0]).unwrap() == 0 {
                    break;
                }
                let (method, reply) = steps.next().expect("unexpected request");
                let tls = ServerConnection::new(config.clone()).unwrap();
                let mut stream = BufReader::new(StreamOwned::new(tls, tcp));
                receive(&mut stream, method, &reply, &mut stored, data);
                let headers = match reply {
                    Reply::Headers(raw) => raw.to_owned(),
                    Reply::Offset => format!(
                        "200 OK\r\nUpload-Length: {}\r\nUpload-Offset: {}",
                        data.len(),
                        stored.len()
                    ),
                    Reply::Complete => {
                        assert!(stored == data);
                        format!("204 No Content\r\nUpload-Offset: {}\r\nPutio-File-ID: 42\r\nPutio-File-Crc32: {:08x}", stored.len(), crc32fast::hash(&stored))
                    }
                    Reply::Lost
                    | Reply::LostAfterPrefix { .. }
                    | Reply::DisconnectAfterRead { .. } => continue,
                    Reply::Delay(notify, release, headers) => {
                        notify.send(()).unwrap();
                        release.recv_timeout(TIMEOUT).unwrap();
                        headers.map(str::to_owned).unwrap_or_else(|| format!("204 No Content\r\nUpload-Offset: {}", stored.len()))
                    }
                    Reply::Stall(notify) => {
                        notify.send(()).unwrap();
                        let closed = stream.read(&mut [0]).map_err(|e| e.kind());
                        assert!(matches!(
                            closed,
                            Ok(0)
                                | Err(io::ErrorKind::UnexpectedEof | io::ErrorKind::ConnectionReset)
                        ));
                        continue;
                    }
                };
                write!(
                    stream.get_mut(),
                    "HTTP/1.1 {headers}\r\nTus-Resumable: 1.0.0\r\nConnection: close\r\n\r\n"
                )
                .unwrap();
            }
            assert!(steps.next().is_none(), "missing request");
            stored
        });
        let stop = Stop(addr);
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(run(Endpoint {
                addr,
                certificate: cert.der().to_vec(),
                length: u64::try_from(data.len()).unwrap(),
                crc: crc32fast::hash(data),
            }));
        drop(stop);
        worker.join().unwrap()
    })
}

#[test]
fn lost_patch_probes_the_accepted_bytes_and_finishes_once() {
    let stored = exercise(
        [
            ("POST", Reply::Headers(CREATED)),
            ("PATCH", Reply::Lost),
            ("HEAD", Reply::Offset),
            ("PATCH", Reply::Headers(FINISHED)),
        ],
        async |server| {
            let mut sdk = client(server.transport());
            let upload = sdk.create_upload("test", FileId::ROOT, 9).await.unwrap();
            let error = sdk
                .append(&upload, 0, DATA[..4].to_vec())
                .await
                .unwrap_err();
            assert_eq!(error.kind, ErrorKind::Transport);
            assert!(!format!("{error:?}").contains("fixture-"));
            let Some(Cause::Transport(cause)) = error.cause else {
                panic!("missing transport cause");
            };
            assert!(!format!("{cause:?}").contains("fixture-"));
            let upload = Upload::restore(upload.location(), 9).unwrap();
            let mut sdk = client(server.transport());
            let UploadState::ResumeAt(offset) = sdk.upload_offset(&upload).await.unwrap() else {
                panic!("expected a partial upload");
            };
            assert_eq!(offset, 4);
            let suffix = DATA[usize::try_from(offset).unwrap()..].to_vec();
            assert_eq!(
                sdk.append(&upload, offset, suffix).await.unwrap(),
                Append::File(FileId::new(42), Some(0xcbf43926))
            );
        },
    );
    assert_eq!(stored, DATA);
}

#[test]
fn lost_final_patch_does_not_replay_when_the_session_disappears() {
    let stored = exercise(
        [
            ("PATCH", Reply::Lost),
            ("HEAD", Reply::Headers("404 Missing")),
        ],
        async |server| {
            let mut sdk = client(server.transport());
            let upload = Upload::restore(LOCATION, 9).unwrap();
            let lost = sdk.append(&upload, 0, DATA.to_vec()).await.unwrap_err();
            assert_eq!(lost.kind, ErrorKind::Transport);
            let missing = sdk.upload_offset(&upload).await.unwrap_err();
            assert_eq!(missing.code, Some(ApiCode::UploadMissing));
        },
    );
    assert_eq!(stored, DATA);
}

#[test]
fn cancellation_closes_the_request_without_replaying_or_terminating() {
    let (notify, received) = mpsc::channel();
    let stored = exercise(
        [
            ("PATCH", Reply::Stall(notify)),
            ("HEAD", Reply::Offset),
            ("DELETE", Reply::Headers("204 No Content")),
        ],
        async move |server| {
            let transport = server.transport();
            let mut sdk = client(transport.clone());
            let task = tokio::spawn(async move {
                let upload = Upload::restore(LOCATION, 9).unwrap();
                sdk.append(&upload, 0, DATA[..3].to_vec()).await
            });
            tokio::task::spawn_blocking(move || received.recv_timeout(TIMEOUT))
                .await
                .unwrap()
                .unwrap();
            task.abort();
            assert!(task.await.unwrap_err().is_cancelled());
            let mut sdk = client(transport);
            let upload = Upload::restore(LOCATION, 9).unwrap();
            assert_eq!(
                sdk.upload_offset(&upload).await.unwrap(),
                UploadState::ResumeAt(3)
            );
            sdk.terminate(&upload).await.unwrap();
        },
    );
    assert_eq!(stored, DATA[..3]);
}

#[test]
fn upload_redirects_invalid_headers_and_oversized_responses_fail_closed() {
    exercise(
        [
            (
                "POST",
                Reply::Headers(
                    "307 Temporary Redirect\r\nLocation: https://upload.put.io/files/\r\nContent-Length: 0",
                ),
            ),
            (
                "POST",
                Reply::Headers(
                    "201 Created\r\nLocation: https://upload.put.io/files/one\r\nLocation: https://upload.put.io/files/two\r\nContent-Length: 0",
                ),
            ),
            (
                "POST",
                Reply::Headers(
                    "201 Created\r\nLocation: https://upload.put.io/files/id\r\nX-Test: ü\r\nContent-Length: 0",
                ),
            ),
            (
                "POST",
                Reply::Headers(
                    "201 Created\r\nLocation: https://upload.put.io/files/id\r\nContent-Length: 8388609",
                ),
            ),
        ],
        async |server| {
            let mut sdk = client(server.transport());
            let redirect = sdk
                .create_upload("test", FileId::ROOT, 9)
                .await
                .unwrap_err();
            assert_eq!(redirect.status, Some(307));
            let duplicate = sdk
                .create_upload("test", FileId::ROOT, 9)
                .await
                .unwrap_err();
            assert_eq!(duplicate.kind, ErrorKind::Contract);
            let invalid = sdk
                .create_upload("test", FileId::ROOT, 9)
                .await
                .unwrap_err();
            assert!(
                matches!(invalid.cause, Some(Cause::Transport(e)) if e.kind() == io::ErrorKind::InvalidInput)
            );
            let oversized = sdk
                .create_upload("test", FileId::ROOT, 9)
                .await
                .unwrap_err();
            assert!(
                matches!(oversized.cause, Some(Cause::Transport(e)) if e.kind() == io::ErrorKind::InvalidData)
            );
        },
    );
}

#[test]
fn truncated_rate_limit_blocks_a_reopened_profile_until_the_deadline() {
    exercise(
        [
            (
                "PATCH",
                Reply::Headers("429 Busy\r\nRetry-After: 15\r\nContent-Length: 64"),
            ),
            ("HEAD", Reply::Offset),
        ],
        async |server| {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("config.toml"), "download_limit_kib = 100\n").unwrap();
            let upload = Upload::restore(LOCATION, 9).unwrap();
            {
                let transport = server.transport();
                transport.set_time(100);
                transport
                    .attach(Profile::open(dir.path()).unwrap().deadlines())
                    .unwrap();
                let mut sdk = client(transport);
                assert_eq!(
                    sdk.append(&upload, 0, DATA[..2].to_vec())
                        .await
                        .unwrap_err()
                        .kind,
                    ErrorKind::Transport
                );
            }
            let deadlines = Profile::open(dir.path()).unwrap().deadlines();
            assert_eq!(
                deadlines.api(SystemTime::now()).unwrap(),
                Some(UNIX_EPOCH + Duration::from_secs(115))
            );
            let transport = server.transport();
            transport.attach(deadlines).unwrap();
            transport.set_time(114);
            let mut sdk = client(transport.clone());
            assert_eq!(
                sdk.upload_offset(&upload).await.unwrap_err().kind,
                ErrorKind::Transport
            );
            transport.advance(Duration::from_secs(1));
            assert_eq!(
                sdk.upload_offset(&upload).await.unwrap(),
                UploadState::ResumeAt(0)
            );
        },
    );
}

#[test]
fn listings_and_follow_up_pages_wait_for_separate_quotas() {
    let window = Duration::from_millis(500);
    let transport = Https::new(super::Network {
        client: reqwest::Client::builder(),
        window,
        downloads: None,
        clock: std::time::SystemTime::now,
        limits: sync_core::folders::Limits::SHIPPED,
    })
    .unwrap();
    let urls = ["list?parent_id=1", "list/continue?per_page=1000", "1"]
        .map(|path| format!("https://api.put.io/v2/files/{path}"));
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let start = tokio::time::Instant::now();
        for (url, limit) in urls.iter().zip([900, 270, 2_000]) {
            for _ in 0..limit {
                transport.pace(url).await;
            }
        }
        assert!(start.elapsed() < window);
        for url in &urls[..2] {
            assert!(
                tokio::time::timeout(Duration::from_millis(50), transport.pace(url))
                    .await
                    .is_err()
            );
        }
        transport.pace(&urls[1]).await;
        assert!(start.elapsed() >= window);
    });
}
