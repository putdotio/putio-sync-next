#[test]
fn file_ids_preserve_root_and_large_values() {
    use putio_sdk::FileId;

    assert_eq!(FileId::new(0), FileId::ROOT);
    let id = FileId::new(4_294_967_297);
    assert_ne!(id, FileId::new(1));
    assert_eq!(id.get(), 4_294_967_297);
}

#[test]
fn device_link_and_download_authorization_are_separate() {
    use putio_sdk::FileId;
    let net = Network::default();
    let mut client = Client::new(net.clone(), None);
    assert_eq!(ready(client.account()).unwrap_err().kind, ErrorKind::Auth);
    assert!(AccessToken::new("injected\r\nheader".into()).is_err());
    net.ok(r#"{"status":"OK","code":"fixture-code","qr_code_url":"https://put.io/link"}"#);
    let code = ready(client.device_code(12, "Sync & CLI")).unwrap();
    redacted(&code);
    net.ok(r#"{"status":"OK","oauth_token":null}"#);
    assert!(ready(client.check_code(&code)).unwrap().is_none());
    net.ok(r#"{"status":"OK","oauth_token":"fixture-api"}"#);
    let token = ready(client.check_code(&code)).unwrap().unwrap();
    assert_eq!(token.expose(), API);
    redacted(&token);
    let requests = net.take();
    assert_eq!(
        requests[0].url,
        "https://api.put.io/v2/oauth2/oob/code?app_id=12&client_name=Sync%20%26%20CLI"
    );
    assert!(requests[1].url.ends_with("/oob/code/fixture%2Dcode"));
    assert!(
        requests
            .iter()
            .all(|r| header(r, "authorization").is_none())
    );
    let mut client = Client::new(net.clone(), Some(token));
    net.ok(r#"{"result":true,"token_id":5,"user_id":7,"token_scope":"default"}"#);
    let session = ready(client.validate()).unwrap();
    net.ok(r#"{"status":"OK","info":{"user_id":7,"download_token":"fixture-media"}}"#);
    let account = ready(client.account()).unwrap();
    assert_eq!(account.user_id, session.user_id);
    redacted(&account);
    let requests = net.take();
    assert_eq!(
        requests[1].url,
        "https://api.put.io/v2/account/info?download_token=1"
    );
    assert!(
        requests.iter().all(
            |r| header(r, "Authorization") == Some("Token fixture-api") && !r.url.contains(API)
        )
    );
    let download = account.download(FileId::new(2), 4).unwrap();
    assert_eq!(download.url, "https://api.put.io/v2/files/2/download");
    assert_eq!(
        header(&download, "Authorization"),
        Some(format!("Token {MEDIA}").as_str())
    );
    assert_eq!(header(&download, "Range"), Some("bytes=4-"));
    assert!(download.headers.iter().all(|(_, v)| !v.contains(API)));
    redacted(download);
    net.ok(r#"{"status":"OK","info":{"user_id":7,"download_token":"fixture-api"}}"#);
    assert_eq!(
        ready(client.account()).unwrap_err().kind,
        ErrorKind::Contract
    );
}

#[test]
fn failures_keep_causes_without_echoing_private_data() {
    let net = Network::default();
    let mut client = net.client();
    net.ok(r#"{"result":false,"token_id":null,"token_scope":null,"user_id":null}"#);
    assert_eq!(
        ready(client.validate()).unwrap_err().code,
        Some(ApiCode::InvalidToken)
    );
    net.reply(
        401,
        &[],
        r#"{"error_type":"invalid_token","error_message":"fixture-api"}"#,
    );
    let expired = ready(client.account()).unwrap_err();
    assert_eq!(
        (expired.kind, expired.status, expired.code),
        (ErrorKind::Auth, Some(401), Some(ApiCode::InvalidToken))
    );
    redacted(expired);
    net.reply(
        400,
        &[],
        r#"{"error_type":"FILE_LOST","error_message":"fixture-media"}"#,
    );
    let api = ready(client.account()).unwrap_err();
    assert_eq!(
        (api.kind, api.code),
        (ErrorKind::Api, Some(ApiCode::FileLost))
    );
    redacted(api);
    net.reply(502, &[], "<html>fixture-api");
    let gateway = ready(client.account()).unwrap_err();
    assert_eq!(gateway.status, Some(502));
    assert!(matches!(gateway.cause, Some(Cause::Json(_))));
    net.ok("fixture-api");
    let invalid = ready(client.account()).unwrap_err();
    assert_eq!(invalid.kind, ErrorKind::Contract);
    assert!(invalid.source().is_some());
    redacted(invalid);
    net.0.lock().unwrap().replies.push_back(Err(io::Error::new(
        io::ErrorKind::Interrupted,
        "fixture-api",
    )));
    let interrupted = ready(client.account()).unwrap_err();
    assert_eq!(interrupted.kind, ErrorKind::Transport);
    redacted(&interrupted);
    redacted(interrupted.source().unwrap());
    assert!(!interrupted.to_string().contains(API));
    assert!(
        matches!(interrupted.cause, Some(Cause::Transport(ref e)) if e.kind()==io::ErrorKind::Interrupted)
    );
    assert_eq!(net.take().len(), 6);
}

#[test]
fn retry_deadline_is_available_before_the_body_arrives() {
    let now = UNIX_EPOCH + Duration::from_secs(100);
    let mut response = Response {
        status: 503,
        headers: vec![("Retry-After".into(), "600".into())],
        body: Vec::new(),
    };
    assert_eq!(
        response.rate_limit(now).unwrap().retry_at,
        now + Duration::from_secs(600)
    );
    response.headers.clear();
    assert!(response.rate_limit(now).is_none());
}

#[test]
fn retry_deadlines_block_requests_until_the_later_header() {
    for (retry, reset, deadline) in [
        ("3", "110", 110),
        ("20", "110", 120),
        ("Thu, 01 Jan 1970 00:02:00 GMT", "105", 120),
        ("bad", "bad", 101),
    ] {
        let net = Network::default();
        let mut client = net.client();
        net.0.lock().unwrap().seconds = 100;
        net.reply(
            429,
            &[
                ("Retry-After", retry),
                ("X-RateLimit-Reset", reset),
                ("x-rateLIMIT-remaining", "0"),
                ("X-RateLimit-Limit", "4"),
            ],
            "{}",
        );
        let error = ready(client.account()).unwrap_err();
        assert_eq!(error.kind, ErrorKind::RateLimited);
        let rate = error.rate_limit.unwrap();
        assert_eq!(rate.retry_at, UNIX_EPOCH + Duration::from_secs(deadline));
        assert_eq!(rate.limit, Some(4));
        assert_eq!(rate.remaining, Some(0));
        net.0.lock().unwrap().seconds = deadline - 1;
        assert_eq!(
            ready(client.validate()).unwrap_err().kind,
            ErrorKind::RateLimited
        );
        assert_eq!(net.take().len(), 1);
        net.0.lock().unwrap().seconds = deadline;
        net.reply(
            200,
            &[("X-RateLimit-Remaining", "0"), ("X-RateLimit-Reset", "200")],
            r#"{"result":true,"token_id":1,"token_scope":"default","user_id":7}"#,
        );
        ready(client.validate()).unwrap();
        assert_eq!(
            client.rate_limit().unwrap().retry_at,
            UNIX_EPOCH + Duration::from_secs(200)
        );
        assert_eq!(
            ready(client.account()).unwrap_err().kind,
            ErrorKind::RateLimited
        );
        assert_eq!(net.take().len(), 1);
    }
}

#[test]
fn listings_require_complete_valid_pages() {
    use putio_sdk::FileId;
    let net = Network::default();
    let mut client = net.client();
    net.ok(&format!(
        r#"{{"status":"OK","files":[{FILE}],"parent":null,"cursor":"a&b= c"}}"#
    ));
    net.ok(r#"{"status":"OK","files":[],"cursor":null}"#);
    let files = ready(client.files(FileId::ROOT, 2)).unwrap();
    assert_eq!(files[0].crc32, Some(0xcbf43926));
    assert_eq!(files[0].size, 12);
    let sent = net.take();
    assert!(
        sent[0]
            .url
            .ends_with("/files/list?parent_id=0&per_page=1000")
    );
    assert!(sent[1].url.ends_with("/files/list/continue?per_page=1000"));
    assert_eq!(sent[1].method, "POST");
    assert_eq!(sent[1].body, b"cursor=a%26b%3D%20c");
    for body in [
        r#"{"status":"OK","files":[],"parent":null,"cursor":null,"total":4}"#,
        r#"{"status":"OK","files":[],"parent":{"id":0,"file_type":"FILE"},"cursor":null}"#,
        r#"{"status":"OK","files":[],"parent":null}"#,
        r#"{"status":"OK","files":[{"id":2}],"parent":null,"cursor":null}"#,
        r#"{"status":"OK","files":[],"parent":{"id":7},"cursor":null}"#,
        r#"{"status":"OK","files":[],"cursor":null}"#,
        r#"{"status":"ERROR","files":[],"parent":null,"cursor":null}"#,
    ] {
        net.ok(body);
        assert_eq!(
            ready(client.files(FileId::ROOT, 1)).unwrap_err().kind,
            ErrorKind::Contract
        );
    }
    net.take();
    for cursor in ["a", "b", "a"] {
        net.ok(&format!(
            r#"{{"status":"OK","files":[],"parent":null,"cursor":"{cursor}"}}"#
        ));
    }
    assert_eq!(
        ready(client.files(FileId::ROOT, 4)).unwrap_err().kind,
        ErrorKind::RepeatedCursor
    );
    assert_eq!(net.take().len(), 3);
    net.ok(r#"{"status":"OK","transfers":[],"cursor":"more"}"#);
    assert_eq!(
        ready(client.transfers(1)).unwrap_err().kind,
        ErrorKind::PageLimit
    );
    assert_eq!(
        ready(client.transfers(0)).unwrap_err().kind,
        ErrorKind::Validation
    );
    assert_eq!(net.take().len(), 1);
    net.ok(r#"{"status":"OK","transfers":[],"cursor":"next"}"#);
    net.ok(
        r#"{"status":"OK","transfers":[{"id":9,"file_id":2,"status":"COMPLETED"}],"cursor":null}"#,
    );
    let transfers = ready(client.transfers(2)).unwrap();
    assert_eq!(transfers[0].file, Some(FileId::new(2)));
    assert_eq!(transfers[0].status, TransferStatus::Completed);
    assert!(
        net.take()[1]
            .url
            .ends_with("/transfers/list/continue?per_page=1000")
    );
}

fn assert_duplicate_rejected(domain: &str, first: &str, second: &str) {
    use putio_sdk::FileId;
    let net = Network::default();
    let mut client = net.client();
    for duplicate in [false, true] {
        let prefix = if duplicate {
            format!("{first},")
        } else {
            String::new()
        };
        net.ok(&format!(
            r#"{{"status":"OK","{domain}":[{first}],"parent":null,"total":2,"cursor":"next"}}"#
        ));
        net.ok(&format!(
            r#"{{"status":"OK","{domain}":[{prefix}{second}],"total":2,"cursor":null}}"#
        ));
        let result = if domain == "files" {
            ready(client.files(FileId::ROOT, 2)).map(|_| ())
        } else {
            ready(client.transfers(2)).map(|_| ())
        };
        if duplicate {
            assert_eq!(result.unwrap_err().kind, ErrorKind::Contract);
        } else {
            result.unwrap();
        }
        assert_eq!(net.take().len(), 2);
    }
}

#[test]
fn reject_duplicate_transfer_across_pages() {
    assert_duplicate_rejected(
        "transfers",
        r#"{"id":9,"file_id":2,"status":"COMPLETED"}"#,
        r#"{"id":10,"file_id":null,"status":"WAITING"}"#,
    );
}

#[test]
fn reject_duplicate_file_across_pages() {
    assert_duplicate_rejected(
        "files",
        FILE,
        r#"{"id":3,"parent_id":0,"file_type":"FOLDER","name":"Home","size":0,"crc32":null,"updated_at":"2026-01-01T12:00:00"}"#,
    );
}

#[test]
fn reject_duplicate_virtual_root_across_pages() {
    assert_duplicate_rejected(
        "files",
        r#"{"id":-2,"parent_id":0,"file_type":"FOLDER","folder_type":"SHARED_ROOT"}"#,
        FILE,
    );
}

#[test]
fn virtual_folders_do_not_hide_owned_items_or_truncated_scans() {
    use putio_sdk::FileId;
    let net = Network::default();
    let mut client = net.client();
    net.ok(&format!(r#"{{"status":"OK","files":[{FILE},{{"id":-2,"parent_id":0,"file_type":"FOLDER","folder_type":"SHARED_ROOT"}}],"parent":{{"id":0,"file_type":"FOLDER"}},"total":2,"cursor":null}}"#));
    let owned = ready(client.files(FileId::ROOT, 1)).unwrap();
    assert_eq!(owned.len(), 1);
    assert_eq!(owned[0].id, FileId::new(2));
    net.ok(&format!(
        r#"{{"status":"OK","files":[{FILE}],"parent":null,"total":2,"cursor":"next"}}"#
    ));
    net.ok(r#"{"status":"OK","files":[],"cursor":null}"#);
    assert_eq!(
        ready(client.files(FileId::ROOT, 2)).unwrap_err().kind,
        ErrorKind::Contract
    );
    net.take();
    net.reply(
        200,
        &[("x-ratelimit-remaining", "0"), ("x-ratelimit-reset", "20")],
        r#"{"status":"OK","files":[],"parent":null,"cursor":"next"}"#,
    );
    assert_eq!(
        ready(client.files(FileId::ROOT, 2)).unwrap_err().kind,
        ErrorKind::RateLimited
    );
    assert_eq!(net.take().len(), 1);
}

#[test]
fn cancelled_append_can_be_reconciled_without_resending() {
    struct LostReply(Vec<&'static str>);
    impl Transport for LostReply {
        async fn send(&mut self, request: Request) -> io::Result<Response> {
            self.0.push(request.method);
            if request.method == "PATCH" {
                return std::future::pending().await;
            }
            assert_eq!(self.0, ["PATCH", "HEAD"]);
            Ok(Response {
                status: 200,
                headers: vec![
                    ("Tus-Resumable".into(), "1.0.0".into()),
                    ("Upload-Offset".into(), "2".into()),
                    ("Upload-Length".into(), "3".into()),
                ],
                body: vec![],
            })
        }
    }
    let mut client = Client::new(
        LostReply(vec![]),
        Some(AccessToken::new(API.into()).unwrap()),
    );
    let upload = Upload::restore(LOCATION, 3).unwrap();
    {
        let mut pending = std::pin::pin!(client.append(&upload, 0, vec![1, 2]));
        assert!(
            pending
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop()))
                .is_pending()
        );
    }
    assert_eq!(
        ready(client.upload_offset(&upload)).unwrap(),
        UploadState::ResumeAt(2)
    );
}

#[test]
fn lost_final_reply_cannot_authorize_another_write() {
    for status in [200, 404, 410] {
        let net = Network::default();
        let mut client = net.client();
        let upload = Upload::restore(LOCATION, 2).unwrap();
        net.0
            .lock()
            .unwrap()
            .replies
            .push_back(Err(io::ErrorKind::UnexpectedEof.into()));
        assert_eq!(
            ready(client.append(&upload, 0, vec![1, 2]))
                .unwrap_err()
                .kind,
            ErrorKind::Transport
        );
        net.reply(
            status,
            &[
                ("Tus-Resumable", "1.0.0"),
                ("Upload-Offset", "2"),
                ("Upload-Length", "2"),
            ],
            "",
        );
        let result = ready(client.upload_offset(&upload));
        if status == 200 {
            assert_eq!(result.unwrap(), UploadState::ReceiptUnknown);
        } else {
            assert_eq!(result.unwrap_err().code, Some(ApiCode::UploadMissing));
        }
        assert_eq!(
            ready(client.append(&upload, 2, vec![])).unwrap_err().kind,
            ErrorKind::Validation
        );
        let methods: Vec<_> = net.take().into_iter().map(|r| r.method).collect();
        assert_eq!(methods, ["PATCH", "HEAD"]);
    }
}

#[test]
fn mutations_reject_partial_success_and_validate_identity() {
    use putio_sdk::FileId;
    let net = Network::default();
    let mut client = net.client();
    let file = FileId::new(2);
    net.ok(&format!(r#"{{"status":"OK","file":{FILE}}}"#));
    assert_eq!(ready(client.file(file)).unwrap().id, file);
    net.ok(&format!(r#"{{"status":"OK","file":{FILE}}}"#));
    assert_eq!(
        ready(client.file(FileId::new(3))).unwrap_err().kind,
        ErrorKind::Contract
    );
    net.ok(r#"{"status":"OK","file":{"id":4,"file_type":"FOLDER","name":"Home","parent_id":0,"size":0,"updated_at":"2026-01-01","crc32":null}}"#);
    let folder = ready(client.create_folder(FileId::ROOT, "Home")).unwrap();
    net.ok(r#"{"status":"OK"}"#);
    ready(client.rename(file, "tea & coffee")).unwrap();
    net.ok(r#"{"status":"OK","errors":[{"file_id":2}]}"#);
    assert_eq!(
        ready(client.move_file(file, folder.id)).unwrap_err().kind,
        ErrorKind::Api
    );
    net.ok(r#"{"status":"OK","skipped":1,"cursor":null}"#);
    assert_eq!(
        ready(client.delete_file(file)).unwrap_err().kind,
        ErrorKind::Api
    );
    let sent = net.take();
    assert_eq!(sent[3].body, b"file_id=2&name=tea%20%26%20coffee");
    assert_eq!(sent[4].body, b"file_ids=2&parent_id=4");
    assert_eq!(sent[5].body, b"file_ids=2");
    net.ok(r#"{"status":"OK","transfer":{"id":9,"file_id":null,"status":"UNKNOWN"}}"#);
    assert_eq!(
        ready(client.transfer(9)).unwrap_err().kind,
        ErrorKind::Contract
    );
}

#[test]
fn tus_reconciles_offsets_and_returns_the_remote_receipt() {
    use putio_sdk::FileId;
    let net = Network::default();
    let mut client = net.client();
    let tus = ("tus-resumable", "1.0.0");
    net.reply(201, &[tus, ("Location", LOCATION)], "");
    let upload = ready(client.create_upload("test", FileId::ROOT, 3)).unwrap();
    redacted(&upload);
    assert_eq!(upload.location(), LOCATION);
    net.reply(204, &[tus, ("upload-offset", "1")], "");
    assert_eq!(
        ready(client.append(&upload, 0, vec![7])).unwrap(),
        Append::Continue(1)
    );
    net.reply(409, &[tus], "upload-offset mismatch");
    assert_eq!(
        ready(client.append(&upload, 0, vec![7])).unwrap_err().code,
        Some(ApiCode::OffsetMismatch)
    );
    net.reply(
        200,
        &[tus, ("Upload-Offset", "1"), ("Upload-Length", "3")],
        "",
    );
    assert_eq!(
        ready(client.upload_offset(&upload)).unwrap(),
        UploadState::ResumeAt(1)
    );
    net.reply(
        204,
        &[
            tus,
            ("upload-offset", "3"),
            ("putio-file-id", "2"),
            ("putio-file-crc32", "cbf43926"),
        ],
        "",
    );
    assert_eq!(
        ready(client.append(&upload, 1, vec![8, 9])).unwrap(),
        Append::File(FileId::new(2), Some(0xcbf43926))
    );
    let sent = net.take();
    assert_eq!(sent[0].url, "https://upload.put.io/files/");
    assert_eq!(header(&sent[0], "Upload-Length"), Some("3"));
    assert_eq!(
        header(&sent[0], "Upload-Metadata"),
        Some("name dGVzdA==,parent_id MA==,no-torrent dHJ1ZQ==,overwrite ZmFsc2U=")
    );
    assert_eq!(sent[3].method, "HEAD");
    assert_eq!(sent[4].method, "PATCH");
    assert_eq!(sent[4].body, [8, 9]);
    assert_eq!(header(&sent[4], "Upload-Offset"), Some("1"));
    assert!(
        sent.iter()
            .all(|r| header(r, "Tus-Resumable") == Some("1.0.0")
                && header(r, "Authorization") == Some("Token fixture-api"))
    );
}

#[test]
fn tus_rejects_unsafe_locations_and_ambiguous_successes() {
    use putio_sdk::FileId;
    let net = Network::default();
    let mut client = net.client();
    let tus = ("Tus-Resumable", "1.0.0");
    for location in [
        "https://upload.put.io.evil.invalid/files/123",
        "https://upload.put.io/files/../evil",
        "http://upload.put.io/files/1",
        "https://upload.put.io/files/1?secret",
    ] {
        net.reply(201, &[tus, ("Location", location)], "");
        assert_eq!(
            ready(client.create_upload("test", FileId::ROOT, 1))
                .unwrap_err()
                .kind,
            ErrorKind::Contract
        );
    }
    let upload = Upload::restore(LOCATION, 1).unwrap();
    net.reply(
        204,
        &[tus, ("Upload-Offset", "0"), ("Putio-File-Id", "2")],
        "",
    );
    assert_eq!(
        ready(client.append(&upload, 0, vec![0])).unwrap_err().kind,
        ErrorKind::Contract
    );
    net.reply(204, &[tus, ("Upload-Offset", "1")], "");
    assert_eq!(
        ready(client.append(&upload, 0, vec![0])).unwrap_err().kind,
        ErrorKind::Contract
    );
    net.reply(
        204,
        &[tus, ("Upload-Offset", "1"), ("Putio-Transfer-ID", "12")],
        "",
    );
    assert_eq!(
        ready(client.append(&upload, 0, vec![0])).unwrap(),
        Append::Transfer(12)
    );
    net.reply(404, &[tus], "upload expired");
    assert_eq!(
        ready(client.upload_offset(&upload)).unwrap_err().code,
        Some(ApiCode::UploadMissing)
    );
    net.reply(204, &[tus], "");
    ready(client.terminate(&upload)).unwrap();
    assert_eq!(net.take().last().unwrap().method, "DELETE");
}
use putio_sdk::{
    AccessToken, ApiCode, Append, Cause, Client, ErrorKind, Request, Response, TransferStatus,
    Transport, Upload, UploadState,
};
use std::collections::VecDeque;
use std::error::Error as _;
use std::io;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const API: &str = "fixture-api";
const MEDIA: &str = "fixture-media";
const LOCATION: &str = "https://upload.put.io/files/fixture-private";
const FILE: &str = r#"{"id":2,"parent_id":0,"file_type":"VIDEO","name":"Northbound (2019).mkv","size":12,"crc32":"cbf43926","updated_at":"2026-01-01T12:00:00"}"#;

#[derive(Default)]
struct Script {
    replies: VecDeque<io::Result<Response>>,
    requests: Vec<Request>,
    seconds: u64,
}

#[derive(Clone, Default)]
struct Network(Arc<Mutex<Script>>);

impl Network {
    fn client(&self) -> Client<Self> {
        Client::new(self.clone(), Some(AccessToken::new(API.into()).unwrap()))
    }

    fn reply(&self, status: u16, headers: &[(&str, &str)], body: &str) {
        self.0.lock().unwrap().replies.push_back(Ok(Response {
            status,
            headers: headers
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            body: body.as_bytes().to_vec(),
        }));
    }

    fn ok(&self, body: &str) {
        self.reply(200, &[], body);
    }

    fn take(&self) -> Vec<Request> {
        std::mem::take(&mut self.0.lock().unwrap().requests)
    }
}

impl Transport for Network {
    async fn send(&mut self, request: Request) -> io::Result<Response> {
        let mut script = self.0.lock().unwrap();
        script.requests.push(request);
        script.replies.pop_front().expect("unexpected request")
    }

    fn now(&self) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(self.0.lock().unwrap().seconds)
    }
}

fn ready<T>(operation: impl Future<Output = T> + Send) -> T {
    let mut operation = std::pin::pin!(operation);
    match operation
        .as_mut()
        .poll(&mut Context::from_waker(Waker::noop()))
    {
        Poll::Ready(value) => value,
        Poll::Pending => panic!("scripted responses must complete without sleeping"),
    }
}

fn header<'a>(request: &'a Request, name: &str) -> Option<&'a str> {
    request
        .headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

fn redacted(value: impl std::fmt::Debug) {
    assert!(!format!("{value:?}").contains("fixture-"));
}
