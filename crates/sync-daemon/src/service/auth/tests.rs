mod dispatch;
mod sign_in;
mod terminal;

use super::*;
use putio_sdk::FileId;
use rcgen::{CertifiedKey, generate_simple_self_signed};
use rustls::{ServerConfig, ServerConnection, StreamOwned, pki_types::PrivatePkcs8KeyDer};
use serde_json::json;
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::rc::Rc;
use std::sync::{Arc, mpsc};
use std::thread;

const TOKEN: &str = "synthetic-credential";
const START: &str = "GET /v2/oauth2/oob/code?app_id=4865&client_name=put%2Eio%20Sync";
const CHECK: &str = "GET /v2/oauth2/oob/code/ABCDEF";
const VALIDATE: &str = "GET /v2/oauth2/validate";
const CODE: &str = r#"{"status":"OK","code":"ABCDEF","qr_code_url":"ignored"}"#;
const GRANT: &str = r#"{"status":"OK","oauth_token":"synthetic-credential"}"#;
const USER: &str = r#"{"result":true,"user_id":7,"token_id":42,"token_scope":"default"}"#;
const OTHER: &str = r#"{"result":true,"user_id":8,"token_id":52,"token_scope":"default"}"#;
const READBACK: &str = "GET /v2/files/42/download";
const ORIGINAL: &str = "GET /v2/files/2/download";
const REDIRECTED: &str = "GET /content/42";

pub(super) fn readback(run: impl FnOnce(Https) -> io::Result<()>) -> io::Result<()> {
    receipt_server(ReceiptCase::File, run)
}

pub(super) enum ReceiptCase {
    File,
    Original,
    Transfer,
    RecoveredTransfer,
    LimitedRecheck,
    StopDuringReadback {
        root: std::path::PathBuf,
        step: usize,
    },
}

pub(super) fn transfer_quota(mut run: impl FnMut(Https, u64) -> io::Result<()>) -> io::Result<()> {
    let route = "GET /v2/transfers/55";
    let pending = r#"{"status":"OK","transfer":{"id":55,"status":"DOWNLOADING","file_id":null}}"#;
    for (now, script) in [
        (200, Some(vec![ok(VALIDATE, USER), limited(route, 429)])),
        (799, Some(vec![])),
        (800, None),
        (1399, Some(vec![])),
        (1400, Some(vec![ok(VALIDATE, USER), ok(route, pending)])),
    ] {
        let Some(script) = script else {
            receipt_server(ReceiptCase::LimitedRecheck, |transport| {
                transport.set_time(now);
                run(transport, now)
            })?;
            continue;
        };
        let server = Server::scripted(script, None, "fixture-token");
        server.transport.set_time(now);
        let result = run(server.transport.clone(), now);
        server.done();
        result?;
    }
    Ok(())
}

pub(super) fn receipt_server(
    case: ReceiptCase,
    run: impl FnOnce(Https) -> io::Result<()>,
) -> io::Result<()> {
    let original = matches!(case, ReceiptCase::Original);
    let mut item = file(if original { 2 } else { 42 }, 0, "test", false);
    item["size"] = json!(9);
    let metadata = || {
        ok(
            if original {
                "GET /v2/files/2"
            } else {
                "GET /v2/files/42"
            },
            &json!({"status":"OK","file":item}).to_string(),
        )
    };
    let identity = |id| {
        ok(
            "GET /v2/account/info?download_token=1",
            &json!({"status":"OK","info":{"user_id":id,"download_token":"fixture-media"}})
                .to_string(),
        )
    };
    let redirect = || Reply {
        route: if original { ORIGINAL } else { READBACK }.into(),
        raw: format!(
            "HTTP/1.1 302 Found\r\nLocation: https://{}/content/42\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            media::MEDIA
        ),
    };
    let media = |bytes: &str| Reply {
        route: REDIRECTED.into(),
        raw: format!(
            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-8/9\r\nContent-Length: 9\r\nConnection: close\r\n\r\n{bytes}"
        ),
    };
    if original {
        let server = Server::scripted(
            ["123456780", "123456789", "123456789"]
                .into_iter()
                .flat_map(|bytes| {
                    [
                        metadata(),
                        identity(7),
                        redirect(),
                        media(bytes),
                        metadata(),
                        ok(VALIDATE, USER),
                    ]
                }),
            None,
            "fixture-token",
        );
        let result = run(server.transport.clone());
        server.done();
        return result;
    }
    let listing = || {
        ok(
            ROOT,
            &json!({"status":"OK","parent":null,"cursor":null,"files":[item]}).to_string(),
        )
    };
    let mut changed = item.clone();
    changed["name"] = json!("renamed");
    let mut bad_crc = item.clone();
    bad_crc["crc32"] = json!("00000000");
    if !matches!(case, ReceiptCase::File) {
        let status = |id: u64, state: &str, file: Option<u64>| {
            ok(
                "GET /v2/transfers/55",
                &json!({"status":"OK","transfer":{"id":id,"status":state,"file_id":file}})
                    .to_string(),
            )
        };
        let complete = || status(55, "COMPLETED", Some(42));
        if let ReceiptCase::StopDuringReadback { root, step } = case {
            let script = [
                ok(VALIDATE, USER),
                complete(),
                metadata(),
                identity(7),
                redirect(),
                media("123456789"),
                metadata(),
                complete(),
            ];
            assert!((1..=script.len()).contains(&step));
            let server = Server::scripted(
                script.into_iter().take(step),
                Some(Gate::StopBeforeLastReply(root)),
                "fixture-token",
            );
            server.transport.set_time(1400);
            let result = run(server.transport.clone());
            server.done();
            return result;
        }
        if matches!(case, ReceiptCase::LimitedRecheck) {
            let server = Server::scripted(
                [
                    ok(VALIDATE, USER),
                    complete(),
                    metadata(),
                    identity(7),
                    redirect(),
                    media("123456789"),
                    metadata(),
                    limited("GET /v2/transfers/55", 429),
                ],
                None,
                "fixture-token",
            );
            let result = run(server.transport.clone());
            server.done();
            return result;
        }
        let mut script = vec![ok(VALIDATE, USER), listing(), ok(VALIDATE, USER)];
        if matches!(case, ReceiptCase::RecoveredTransfer) {
            let server = Server::scripted(script, None, "fixture-token");
            let result = run(server.transport.clone());
            server.done();
            return result;
        }
        for reply in [
            status(56, "COMPLETED", Some(42)),
            status(55, "DOWNLOADING", Some(42)),
            status(55, "SEEDING", Some(42)),
            status(55, "ERROR", Some(42)),
        ] {
            script.extend([ok(VALIDATE, USER), reply]);
        }
        script.extend([ok(VALIDATE, USER), listing(), ok(VALIDATE, USER)]);
        for reply in [
            status(55, "ERROR", Some(42)),
            status(55, "COMPLETED", None),
            status(55, "COMPLETED", Some(99)),
        ] {
            script.extend([ok(VALIDATE, USER), reply]);
        }
        for (bytes, after) in [
            ("123456789", status(55, "COMPLETED", Some(99))),
            ("123456780", complete()),
            ("123456789", complete()),
        ] {
            script.extend([
                ok(VALIDATE, USER),
                complete(),
                metadata(),
                identity(7),
                redirect(),
                media(bytes),
                metadata(),
                after,
                ok(VALIDATE, USER),
            ]);
        }
        script.extend([
            metadata(),
            identity(7),
            redirect(),
            media("123456789"),
            metadata(),
            ok(VALIDATE, USER),
        ]);
        let server = Server::scripted(script, None, "fixture-token");
        let result = run(server.transport.clone());
        server.done();
        return result;
    }
    let server = Server::scripted(
        [
            ok(VALIDATE, USER),
            listing(),
            ok(VALIDATE, USER),
            metadata(),
            identity(8),
            ok(VALIDATE, USER),
            listing(),
            ok(VALIDATE, USER),
            metadata(),
            identity(7),
            redirect(),
            limited(REDIRECTED, 429),
            ok(
                "GET /v2/files/42",
                &json!({"status":"OK","file":bad_crc}).to_string(),
            ),
            identity(7),
            redirect(),
            media("123456789"),
            metadata(),
            identity(7),
            redirect(),
            media("123456789"),
            ok(
                "GET /v2/files/42",
                &json!({"status":"OK","file":changed}).to_string(),
            ),
            metadata(),
            identity(7),
            redirect(),
            media("123456780"),
            metadata(),
            ok(VALIDATE, USER),
            metadata(),
            identity(7),
            redirect(),
            media("123456789"),
            metadata(),
            ok(VALIDATE, USER),
        ],
        None,
        "fixture-token",
    );
    let result = run(server.transport.clone());
    server.done();
    result
}

#[derive(Clone, Default)]
struct Memory {
    locked: Rc<Cell<bool>>,
    /// Another build saved the entry, so this one can only replace or remove it.
    unreadable: Rc<Cell<bool>>,
    /// Only a password dialog opens it.
    asks: Rc<Cell<bool>>,
    /// Reads that can open a password dialog.
    dialogs: Rc<Cell<usize>>,
    saved: Rc<RefCell<Option<String>>>,
}

impl Auth {
    pub(super) fn isolated(transport: Https) -> Self {
        Self::new(transport, VaultAccess::LogoutOnly(Box::<Memory>::default()))
    }
}

impl Memory {
    fn check(&self) -> Result<(), Failure> {
        if self.locked.get() {
            Err(Failure::Locked)
        } else {
            Ok(())
        }
    }
}

impl Vault for Memory {
    fn load(&self) -> Result<(Session, AccessToken), Failure> {
        self.dialogs.set(self.dialogs.get() + 1);
        self.asks.set(false);
        self.load_quietly()
    }
    fn load_quietly(&self) -> Result<(Session, AccessToken), Failure> {
        self.check()?;
        if self.asks.get() {
            return Err(Failure::Unavailable);
        }
        if self.unreadable.get() {
            return Err(Failure::Unreadable);
        }
        vault::decode(self.saved.borrow().clone().ok_or(Failure::Missing)?)
    }
    fn save(&self, session: &Session, token: &AccessToken) -> Result<(), Failure> {
        self.check()?;
        self.saved.replace(Some(vault::encode(session, token)));
        self.unreadable.set(false);
        Ok(())
    }
    fn remove(&self) -> Result<(), Failure> {
        self.check()?;
        self.saved.replace(None);
        Ok(())
    }
    fn remove_quietly(&self) -> Result<(), Failure> {
        if self.asks.get() {
            return Err(Failure::Unavailable);
        }
        self.remove()
    }
}

struct Reply {
    route: String,
    raw: String,
}

fn reply(route: &str, status: u16, body: &str) -> Reply {
    Reply {
        route: route.into(),
        raw: format!(
            "HTTP/1.1 {status} Fixture\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        ),
    }
}

fn ok(route: &str, body: &str) -> Reply {
    reply(route, 200, body)
}

fn limited(route: &str, status: u16) -> Reply {
    Reply {
        route: route.into(),
        raw: format!(
            "HTTP/1.1 {status} Busy\r\nRetry-After: 600\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        ),
    }
}

enum Gate {
    Pause(&'static str),
    StopBeforeLastReply(std::path::PathBuf),
}

/// A busy CI machine can stand still for several seconds. Only a real hang takes this long.
const HANG: Duration = Duration::from_secs(30);

struct Server {
    transport: Https,
    certificate: Vec<u8>,
    stalled: mpsc::Receiver<()>,
    release: mpsc::Sender<()>,
    worker: thread::JoinHandle<()>,
    addr: std::net::SocketAddr,
}

impl Server {
    fn new(script: impl IntoIterator<Item = Reply>) -> Self {
        Self::gated(script, None)
    }

    fn gated(script: impl IntoIterator<Item = Reply>, pause: Option<&'static str>) -> Self {
        Self::scripted(script, pause.map(Gate::Pause), TOKEN)
    }

    fn scripted(
        script: impl IntoIterator<Item = Reply>,
        pause: Option<Gate>,
        token: &'static str,
    ) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let CertifiedKey { cert, signing_key } =
            generate_simple_self_signed(vec!["api.put.io".into(), media::MEDIA.into()]).unwrap();
        let transport = Https::loopback(addr, cert.der());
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
        let mut queue = script.into_iter().collect::<VecDeque<_>>();
        let (notify, stalled) = mpsc::channel();
        let (release, resume) = mpsc::channel();
        let mut pause = pause;
        let worker = thread::spawn(move || {
            for incoming in listener.incoming() {
                let tcp = incoming.unwrap();
                tcp.set_read_timeout(Some(HANG)).unwrap();
                tcp.set_write_timeout(Some(HANG)).unwrap();
                if tcp.peek(&mut [0]).unwrap() == 0 {
                    break;
                }
                let tls = ServerConnection::new(config.clone()).unwrap();
                let mut stream = BufReader::new(StreamOwned::new(tls, tcp));
                let expected = queue.pop_front().expect("unexpected request");
                let mut line = String::new();
                stream.read_line(&mut line).unwrap();
                assert!(line == format!("{} HTTP/1.1\r\n", expected.route));
                let mut auth = 0;
                let mut ranges = 0;
                let mut length = 0;
                loop {
                    line.clear();
                    assert_ne!(stream.read_line(&mut line).unwrap(), 0);
                    if line == "\r\n" {
                        break;
                    }
                    let (key, value) = line.split_once(':').unwrap();
                    if key.eq_ignore_ascii_case("authorization") {
                        let token = if matches!(expected.route.as_str(), READBACK | ORIGINAL) {
                            "fixture-media"
                        } else {
                            token
                        };
                        assert!(value.trim() == format!("Token {token}"));
                        auth += 1;
                    }
                    if key.eq_ignore_ascii_case("range") {
                        assert_eq!(value.trim(), "bytes=0-");
                        ranges += 1;
                    }
                    if key.eq_ignore_ascii_case("content-length") {
                        length = value.trim().parse().unwrap();
                    }
                }
                assert_eq!(
                    auth,
                    usize::from(!matches!(
                        expected.route.as_str(),
                        START | CHECK | REDIRECTED
                    ))
                );
                assert_eq!(
                    ranges,
                    usize::from(matches!(
                        expected.route.as_str(),
                        READBACK | ORIGINAL | REDIRECTED
                    ))
                );
                let mut body = vec![0; length];
                stream.read_exact(&mut body).unwrap();
                if expected.route.starts_with("POST ") {
                    assert!(body == b"cursor=more");
                }
                if expected.raw.is_empty() {
                    notify.send(()).unwrap();
                    stream
                        .get_ref()
                        .sock
                        .set_read_timeout(Some(Duration::from_secs(15)))
                        .unwrap();
                    let _ = stream.read(&mut [0]);
                    continue;
                }
                if matches!(&pause, Some(Gate::Pause(route)) if *route == expected.route) {
                    pause = None;
                    notify.send(()).unwrap();
                    resume.recv_timeout(HANG).expect("release scan");
                }
                if queue.is_empty()
                    && let Some(Gate::StopBeforeLastReply(root)) = &pause
                {
                    let db = rusqlite::Connection::open(root.join("runtime.sqlite")).unwrap();
                    assert_eq!(
                        db.execute(
                            "UPDATE runtime SET stopped=1,cursor=cursor+1 WHERE stopped=0",
                            []
                        )
                        .unwrap(),
                        1,
                        "Stop during {}",
                        expected.route
                    );
                }
                let _ = stream.get_mut().write_all(expected.raw.as_bytes());
            }
            assert!(queue.is_empty(), "missing requests");
        });
        Self {
            transport,
            certificate: cert.der().to_vec(),
            stalled,
            release,
            worker,
            addr,
        }
    }

    fn auth(&self, vault: &Memory) -> Auth {
        Auth::with_vault(self.transport.clone(), vault.clone())
    }

    fn done(self) {
        drop(TcpStream::connect(self.addr).unwrap());
        self.worker.join().unwrap();
    }
}

pub(super) fn validation<T>(
    expected: Option<(&'static str, &Session)>,
    exercise: impl FnOnce(Https) -> T,
) -> T {
    let script = expected.map(|(_, session)| {
        let body = json!({
            "result": true, "token_scope": "default",
            "user_id": session.user_id, "token_id": session.token_id,
        });
        ok(VALIDATE, &body.to_string())
    });
    let server = Server::scripted(script, None, expected.map_or(TOKEN, |(token, _)| token));
    let result = exercise(server.transport.clone());
    server.done();
    result
}

fn run(future: impl Future<Output = ()>) {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(future);
}

#[test]
fn link_once_restore_then_sign_out() {
    run(async {
        let api = Server::new([
            ok(START, CODE),
            ok(CHECK, r#"{"status":"OK","oauth_token":null}"#),
            ok(CHECK, GRANT),
            ok(VALIDATE, USER),
            ok(VALIDATE, USER),
        ]);
        let vault = Memory::default();
        let mut auth = api.auth(&vault);
        let now = Instant::now();
        let link = auth.begin(now).await.unwrap();
        assert_eq!(link.code, "ABCDEF");
        assert!(auth.poll("wrong", now + POLL).await.is_err());
        auth.poll(&link.ticket, now).await.unwrap();
        auth.poll(&link.ticket, now + POLL).await.unwrap();
        assert_eq!(auth.account(), None);
        auth.poll(&link.ticket, now + POLL * 2).await.unwrap();
        assert_eq!(auth.account(), Some(7));
        assert!(auth.poll(&link.ticket, now + POLL * 3).await.is_err());
        drop(auth);
        let mut restored = api.auth(&vault);
        restored.restore(now).await.unwrap();
        assert_eq!(restored.account(), Some(7));
        restored.logout().unwrap();
        assert!(restored.verify().await.is_err());
        assert_eq!(restored.account(), None);
        assert!(vault.saved.borrow().is_none());
        api.done();
    });
}

#[test]
fn expired_consumed_and_denied_links_end_the_attempt() {
    run(async {
        for status in [None, Some(404), Some(403)] {
            let api = Server::new(
                [ok(START, CODE)]
                    .into_iter()
                    .chain(status.map(|s| reply(CHECK, s, TOKEN)))
                    .chain([ok(START, CODE)]),
            );
            let mut auth = api.auth(&Memory::default());
            let now = Instant::now();
            let link = auth.begin(now).await.unwrap();
            let at = now + if status.is_none() { LIFETIME } else { POLL };
            for _ in 0..10 {
                let error = auth.poll(&link.ticket, at).await.unwrap_err();
                assert!(!format!("{error:?}").contains(TOKEN));
                assert!(!format!("{error:?}").contains("ABCDEF"));
            }
            let next = auth.begin(at + POLL).await.unwrap();
            assert_ne!(link.ticket, next.ticket);
            assert!(auth.poll(&link.ticket, at + POLL * 2).await.is_err());
            assert_eq!(auth.account(), None);
            api.done();
        }
    });
}

#[test]
fn locked_vault_fails_closed_on_restore_save_and_logout() {
    run(async {
        let api = Server::new([ok(START, CODE), ok(CHECK, GRANT), ok(VALIDATE, USER)]);
        let vault = Memory::default();
        vault.locked.set(true);
        let mut auth = api.auth(&vault);
        let now = Instant::now();
        assert!(auth.restore(now).await.is_err());
        let link = auth.begin(now + POLL).await.unwrap();
        assert!(auth.poll(&link.ticket, now + POLL * 2).await.is_err());
        assert_eq!(auth.account(), None);
        assert!(vault.saved.borrow().is_none());
        assert!(auth.logout().is_err());
        assert!(auth.verify().await.is_err());
        api.done();
    });
}

#[test]
fn headless_credentials_never_reach_storage_or_survive_revocation() {
    run(async {
        for input in ["", "a\nb", " a", &"a".repeat(4097)] {
            assert!(read_token(input.as_bytes()).is_err());
        }
        for response in [
            reply(VALIDATE, 401, TOKEN),
            ok(VALIDATE, r#"{"result":false}"#),
            ok(VALIDATE, OTHER),
        ] {
            let api = Server::new([ok(VALIDATE, USER), response]);
            let mut auth = Auth::isolated(api.transport.clone());
            let token = read_token(format!("{TOKEN}\r\n").as_bytes()).unwrap();
            auth.authenticate(token, None).await.unwrap();
            assert_eq!(auth.account(), Some(7));
            for _ in 0..10 {
                assert!(auth.verify().await.is_err());
                assert_eq!(auth.account(), None);
            }
            assert!(auth.begin(Instant::now()).await.is_err());
            auth.logout().unwrap();
            api.done();
        }
    });
}

#[test]
fn redirects_truncation_and_rate_limits_never_replay_a_request() {
    run(async {
        for headers in [
            "302 Found\r\nLocation: https://api.put.io/v2/oauth2/validate\r\nContent-Length: 0",
            "200 OK\r\nContent-Length: 99",
            "429 Busy\r\nRetry-After: 600\r\nContent-Length: 0",
            "429 Busy\r\nRetry-After: 600\r\nContent-Length: 99",
            "503 Busy\r\nRetry-After: 600\r\nContent-Length: 99999999",
        ] {
            let api = Server::new([Reply {
                route: START.into(),
                raw: format!("HTTP/1.1 {headers}\r\nConnection: close\r\n\r\n"),
            }]);
            let mut auth = api.auth(&Memory::default());
            let now = Instant::now();
            assert!(auth.begin(now).await.is_err());
            assert!(auth.begin(now).await.is_err());
            if headers.contains("Retry-After") {
                assert!(
                    matches!(auth.begin(now + POLL).await, Err(error) if error.to_string().contains("asked for a pause"))
                );
            }
            api.done();
        }
    });
}

const FILMS: &str = "GET /v2/files/1";
const ROOT: &str = "GET /v2/files/list?parent_id=0&per_page=1000";
const LIST: &str = "GET /v2/files/list?parent_id=1&per_page=1000";
const MORE: &str = "POST /v2/files/list/continue?per_page=1000";

fn file(id: u64, parent: u64, name: &str, folder: bool) -> serde_json::Value {
    json!({"id": id, "parent_id": parent, "name": name,
        "file_type": if folder { "FOLDER" } else { "FILE" },
        "updated_at": "2026-12-12T10:00:00Z", "size": 4, "crc32": null})
}

fn films(parent: u64) -> Reply {
    ok(
        FILMS,
        &json!({"status":"OK", "file":file(1,parent,"Films",true)}).to_string(),
    )
}

fn root() -> Reply {
    ok(
        ROOT,
        &json!({"status":"OK","parent":null,"cursor":null,
        "files":[file(1,0,"Films",true)]})
        .to_string(),
    )
}

fn first_page() -> Reply {
    ok(
        LIST,
        &json!({"status":"OK","parent":{"id":1,"file_type":"FOLDER"},
        "cursor":"more","total":2,"files":[file(2,1,"Northbound.mkv",false)]})
        .to_string(),
    )
}

fn last_page() -> Reply {
    ok(
        MORE,
        &json!({"status":"OK","cursor":null,"total":2,
        "files":[file(3,1,"Static Bloom.mkv",false)]})
        .to_string(),
    )
}

#[test]
fn each_sign_in_hears_only_its_own_changes() {
    let api = Server::new([ok(VALIDATE, USER), ok(VALIDATE, OTHER)]);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let mut owner = Owner::new(runtime.block_on(headless(&api)));
    let listen = Some(Events::SHIPPED);
    owner.listen(listen, &runtime);
    let old = owner.hints().unwrap().clone();
    assert!(!old.disconnected());
    let named = |id| events::Found {
        items: [(id, None)].into(),
        ..Default::default()
    };
    old.post(named(1));
    let auth = owner.auth.as_mut().unwrap();
    auth.detach();
    let token = read_token(TOKEN.as_bytes()).unwrap();
    runtime.block_on(auth.authenticate(token, None)).unwrap();
    assert_eq!(owner.account(), Some(8));
    owner.listen(listen, &runtime);
    assert!(!owner.hints().unwrap().disconnected());
    owner.hints().unwrap().post(named(2));
    old.post(named(3));
    owner.listen(listen, &runtime);
    assert_eq!(owner.hints().unwrap().take(), named(2));
    owner.hints().unwrap().post(named(4));
    owner.listen(None, &runtime);
    assert!(owner.hints().is_none());
    owner.listen(listen, &runtime);
    assert_eq!(owner.hints().unwrap().take(), events::Found::default());
    api.done();
}

async fn headless(api: &Server) -> Auth {
    let mut auth = Auth::isolated(api.transport.clone());
    auth.authenticate(read_token(TOKEN.as_bytes()).unwrap(), None)
        .await
        .unwrap();
    auth
}

#[test]
fn complete_pages_and_ancestry_are_bound_to_one_session() {
    run(async {
        let api = Server::new([
            ok(VALIDATE, USER),
            ok(VALIDATE, USER),
            films(0),
            root(),
            ok(VALIDATE, USER),
            ok(VALIDATE, USER),
            films(0),
            root(),
            first_page(),
            last_page(),
            ok(VALIDATE, USER),
            ok(VALIDATE, USER),
            films(0),
            root(),
            first_page(),
            last_page(),
            ok(VALIDATE, OTHER),
        ]);
        let mut auth = headless(&api).await;
        let roots = [FileId::new(1)];
        let review = || Scope::Review {
            existing: vec![],
            synced: vec![],
        };
        assert!(auth.catalog(8, &roots, review()).await.is_err());
        assert_eq!(
            auth.catalog(7, &roots, Scope::Status).await.unwrap().len(),
            1
        );
        let entries = auth.catalog(7, &roots, review()).await.unwrap();
        assert_eq!(
            entries.iter().map(|f| f.id.get()).collect::<Vec<_>>(),
            [1, 2, 3]
        );
        assert!(auth.catalog(7, &[], Scope::Browse(roots[0])).await.is_err());
        assert_eq!(auth.account(), None);
        assert!(auth.catalog(7, &roots, review()).await.is_err());
        api.done();
    });
}

#[test]
fn reject_missing_ancestors_partial_lists_and_revocation_between_pages() {
    run(async {
        for (tail, active) in [
            (vec![films(9), reply("GET /v2/files/9", 404, "")], true),
            (
                vec![
                    films(0),
                    ok(
                        ROOT,
                        r#"{"status":"OK","parent":null,"cursor":null,"files":[]}"#,
                    ),
                ],
                true,
            ),
            (
                vec![
                    films(0),
                    root(),
                    first_page(),
                    ok(MORE, r#"{"status":"OK","cursor":null,"files":[]}"#),
                ],
                true,
            ),
            (
                vec![films(0), root(), first_page(), reply(MORE, 401, TOKEN)],
                false,
            ),
        ] {
            let api = Server::new(
                [ok(VALIDATE, USER), ok(VALIDATE, USER)]
                    .into_iter()
                    .chain(tail),
            );
            let mut auth = headless(&api).await;
            assert!(
                auth.catalog(
                    7,
                    &[FileId::new(1)],
                    Scope::Review {
                        existing: vec![],
                        synced: vec![]
                    }
                )
                .await
                .is_err()
            );
            assert_eq!(auth.account(), active.then_some(7));
            if !active {
                assert!(auth.catalog(7, &[], Scope::Status).await.is_err());
            }
            api.done();
        }
    });
}

#[test]
fn ambiguous_poll_failures_end_the_ticket_and_respect_retry_after() {
    run(async {
        for failure in [
            limited(CHECK, 429),
            limited(CHECK, 503),
            Reply {
                route: CHECK.into(),
                raw: "HTTP/1.1 200 OK\r\nContent-Length: 99\r\nConnection: close\r\n\r\n".into(),
            },
        ] {
            let delayed = failure.raw.contains("Retry-After");
            let api = Server::new([ok(START, CODE), failure, ok(START, CODE)]);
            let vault = Memory::default();
            let mut auth = api.auth(&vault);
            let now = Instant::now();
            let ticket = auth.begin(now).await.unwrap().ticket;
            for n in 1..=4 {
                assert!(auth.poll(&ticket, now + POLL * n).await.is_err());
            }
            assert!(auth.account().is_none() && vault.saved.borrow().is_none());
            if delayed {
                api.transport.advance(Duration::from_secs(599));
                assert!(auth.begin(now + POLL * 5).await.is_err());
                api.transport.advance(Duration::from_secs(1));
            }
            assert_ne!(auth.begin(now + POLL * 6).await.unwrap().ticket, ticket);
            api.done();
        }
    });
}

#[test]
fn optional_status_never_accepts_a_broken_ancestor_or_required_file() {
    run(async {
        let regular = |id, route| {
            ok(
                route,
                &json!({"status":"OK","file":file(id,0,"regular",false)}).to_string(),
            )
        };
        for (scope, responses) in [
            (
                Scope::Status,
                vec![
                    films(0),
                    reply(ROOT, 403, r#"{"error_type":"AccessDenied"}"#),
                ],
            ),
            (
                Scope::Status,
                vec![
                    films(0),
                    ok(
                        ROOT,
                        r#"{"status":"OK","parent":null,"cursor":null,"files":[]}"#,
                    ),
                ],
            ),
            (Scope::Status, vec![films(9), regular(9, "GET /v2/files/9")]),
            (
                Scope::Status,
                vec![films(9), reply("GET /v2/files/9", 404, "")],
            ),
            (
                Scope::Review {
                    existing: vec![],
                    synced: vec![],
                },
                vec![regular(1, FILMS)],
            ),
            (Scope::Browse(FileId::new(1)), vec![regular(1, FILMS)]),
            (
                Scope::Browse(FileId::ROOT),
                vec![reply(FILMS, 404, r#"{"error_type":"NotFound"}"#), root()],
            ),
        ] {
            let api = Server::new(
                [ok(VALIDATE, USER), ok(VALIDATE, USER)]
                    .into_iter()
                    .chain(responses),
            );
            let mut auth = headless(&api).await;
            assert!(auth.catalog(7, &[FileId::new(1)], scope).await.is_err());
            api.done();
        }
    });
}

#[test]
fn serialized_logout_poll_and_read_interleavings() {
    run(async {
        for order in ["LPR", "LRP", "PLR", "PRL", "RLP", "RPL"] {
            let mut script = vec![ok(START, CODE)];
            if order.find('P') < order.find('L') {
                script.extend([ok(CHECK, GRANT), ok(VALIDATE, USER)]);
            }
            if order == "PRL" {
                script.extend([ok(VALIDATE, USER), ok(VALIDATE, USER)]);
            }
            let api = Server::new(script);
            let vault = Memory::default();
            let mut auth = api.auth(&vault);
            let now = Instant::now();
            let link = auth.begin(now).await.unwrap();
            let mut logged_out = false;
            for event in order.chars() {
                match event {
                    'L' => {
                        auth.logout().unwrap();
                        logged_out = true;
                    }
                    'P' => assert_eq!(
                        auth.poll(&link.ticket, now + POLL).await.is_err(),
                        logged_out
                    ),
                    'R' => assert_eq!(
                        auth.catalog(7, &[], Scope::Status).await.is_ok(),
                        order == "PRL"
                    ),
                    _ => unreachable!(),
                }
                if logged_out {
                    assert_eq!(auth.account(), None, "{order}");
                    assert!(vault.saved.borrow().is_none(), "{order}");
                }
            }
            api.done();
        }
    });
}

#[test]
fn restore_pins_both_account_and_token_identity() {
    run(async {
        for user in [OTHER, &USER.replace("42", "43")] {
            let api = Server::new([ok(VALIDATE, user)]);
            let vault = Memory::default();
            vault.saved.replace(Some(format!("7:42:{TOKEN}")));
            let mut auth = api.auth(&vault);
            assert!(auth.restore(Instant::now()).await.is_err());
            assert_eq!(auth.account(), None);
            assert!(auth.catalog(7, &[], Scope::Status).await.is_err());
            api.done();
        }
    });
}

#[test]
fn logout_stops_an_active_session_even_when_vault_deletion_fails() {
    run(async {
        let api = Server::new([ok(VALIDATE, USER)]);
        let vault = Memory::default();
        vault.saved.replace(Some(format!("7:42:{TOKEN}")));
        let mut auth = api.auth(&vault);
        auth.restore(Instant::now()).await.unwrap();
        vault.locked.set(true);
        let err = auth.logout().unwrap_err();
        assert!(err.to_string().contains("Run \"putio-sync logout\" again."));
        assert!(auth.verify().await.is_err());
        assert_eq!(auth.account(), None);
        vault.locked.set(false);
        auth.logout().unwrap();
        assert!(vault.saved.borrow().is_none());
        api.done();
    });
}

#[test]
fn adapter_limits_origin_and_response_size() {
    use putio_sdk::{Request, Transport};
    run(async {
        let api = Server::new([Reply {
            route: START.into(),
            raw: format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n",
                transport::MAX_BODY + 1
            ),
        }]);
        let mut transport = api.transport.clone();
        for url in [
            "http://api.put.io/v2/",
            "https://api.put.io:8443/v2/",
            "https://api.put.io.example/v2/",
            "https://api.put.io/v2/../private",
        ] {
            let request = Request {
                method: "GET",
                url: url.into(),
                headers: vec![],
                body: vec![],
            };
            assert_eq!(
                transport.send(request).await.unwrap_err().kind(),
                io::ErrorKind::InvalidInput
            );
        }
        let mut client = Client::new(api.transport.clone(), None);
        let err = client
            .device_code(SYNC_DESKTOP, "put.io Sync")
            .await
            .unwrap_err();
        assert!(
            matches!(err.cause,Some(putio_sdk::Cause::Transport(e)) if e.kind()==io::ErrorKind::InvalidData)
        );
        api.done();
    });
}

#[test]
fn a_huge_wait_ends_after_one_hour_without_a_restart() {
    run(async {
        for (status, header) in [
            (
                200,
                "X-RateLimit-Remaining: 0\r\nX-RateLimit-Reset: 9000000000000000000",
            ),
            (200, "X-RateLimit-Remaining: 0\r\nRetry-After: 31536000"),
            (429, "Retry-After: 9000000000000000000"),
        ] {
            for back in [false, true] {
                let far = || Reply {
                    route: VALIDATE.into(),
                    raw: format!(
                        "HTTP/1.1 {status} Fixture\r\n{header}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{USER}",
                        USER.len()
                    ),
                };
                let api = Server::new([ok(VALIDATE, USER), far(), far(), ok(VALIDATE, USER)]);
                api.transport.set_time(1_900_000_000);
                let mut auth = api.auth(&Memory::default());
                auth.authenticate(read_token(TOKEN.as_bytes()).unwrap(), None)
                    .await
                    .unwrap();
                for _ in 0..2 {
                    assert_eq!(auth.verify().await.is_ok(), status == 200);
                    if back {
                        api.transport.set_time(1_800_000_000);
                    }
                    assert!(auth.ready().is_err());
                    api.transport.advance(Duration::from_secs(3_599));
                    assert!(auth.verify().await.is_err());
                    api.transport.advance(Duration::from_secs(1));
                }
                auth.verify().await.unwrap();
                api.done();
            }
        }
    });
}
