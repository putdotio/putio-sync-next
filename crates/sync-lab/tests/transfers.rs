#![cfg(any(target_os = "macos", target_os = "linux"))]

use putio_sdk::{
    AccessToken, ApiCode, Append, Client, ErrorKind, FileId, Request, Response, Transport, Upload,
    UploadState,
};
use std::error::Error;
use std::io;
use std::time::{Duration, Instant};
use sync_lab::{Cloud, Fault, Library, Link, host};

type Result<T = ()> = std::result::Result<T, Box<dyn Error>>;

const SIZE: u64 = 300_000;
const CHUNK: usize = 100_000;

#[derive(Clone)]
struct Https(reqwest::Client);

impl Https {
    async fn start(&self, request: Request) -> io::Result<(Response, reqwest::Response)> {
        let method = request.method.parse().map_err(io::Error::other)?;
        let mut outgoing = self.0.request(method, request.url).body(request.body);
        for (name, value) in request.headers {
            outgoing = outgoing.header(name, value);
        }
        let reply = outgoing.send().await.map_err(io::Error::other)?;
        let headers = reply
            .headers()
            .iter()
            .map(|(name, value)| Ok((name.to_string(), value.to_str()?.to_owned())))
            .collect::<std::result::Result<_, reqwest::header::ToStrError>>()
            .map_err(io::Error::other)?;
        let head = Response {
            status: reply.status().as_u16(),
            headers,
            body: Vec::new(),
        };
        Ok((head, reply))
    }
}

impl Transport for Https {
    async fn send(&mut self, request: Request) -> io::Result<Response> {
        let (mut head, reply) = self.start(request).await?;
        head.body = reply.bytes().await.map_err(io::Error::other)?.to_vec();
        Ok(head)
    }
}

struct Peer {
    cloud: Cloud,
    https: Https,
    client: Client<Https>,
    folder: u64,
    file: u64,
}

impl Peer {
    fn new() -> Result<Self> {
        let mut library = Library::new(218);
        let folder = library.folder(0, "Films");
        let file = library.file(folder, "Film.mkv", SIZE);
        let cloud = Cloud::start(library)?;
        let https = Https(
            host::client(cloud.address(), cloud.certificate())?
                .redirect(reqwest::redirect::Policy::none())
                .build()?,
        );
        let token = AccessToken::new(cloud.token())?;
        Ok(Self {
            client: Client::new(https.clone(), Some(token)),
            cloud,
            https,
            folder,
            file,
        })
    }

    /// Append bytes to `stage` until the reply ends. Report whether it ended cleanly.
    async fn download(&mut self, file: u64, size: u64, stage: &mut Vec<u8>) -> Result<bool> {
        let offset = stage.len() as u64;
        let request = self
            .client
            .account()
            .await?
            .download(FileId::new(file), offset)?;
        let range = request.headers[1].clone();
        let (head, _) = self.https.start(request).await?;
        assert_eq!(head.status, 302);
        let media = Request {
            method: "GET",
            url: header(&head, "location").ok_or("no location")?.to_owned(),
            headers: vec![range],
            body: Vec::new(),
        };
        let (head, mut reply) = self.https.start(media).await?;
        let mut body = head.download_body(offset, size)?;
        loop {
            match reply.chunk().await {
                Ok(Some(chunk)) => stage.extend_from_slice(body.chunk(&chunk)?),
                Ok(None) => return Ok(body.finish().is_ok()),
                Err(_) => return Ok(false),
            }
        }
    }

    async fn create(&mut self, name: &str) -> Result<Upload> {
        let parent = FileId::new(self.folder);
        Ok(self.client.create_upload(name, parent, SIZE).await?)
    }

    async fn finish(&mut self, upload: &Upload, source: &[u8]) -> Result<(u64, u32)> {
        let mut offset = match self.client.upload_offset(upload).await? {
            UploadState::ResumeAt(offset) => offset as usize,
            UploadState::ReceiptUnknown => return Err("already complete".into()),
        };
        loop {
            let end = source.len().min(offset + CHUNK);
            let body = source[offset..end].to_vec();
            match self.client.append(upload, offset as u64, body).await? {
                Append::Continue(next) => offset = next as usize,
                Append::File(file, Some(crc32)) => return Ok((file.get(), crc32)),
                other => return Err(format!("{other:?}").into()),
            }
        }
    }

    /// Send one request outside the SDK and return its status.
    async fn raw(
        &mut self,
        method: &'static str,
        url: &str,
        headers: &[(&'static str, &str)],
        body: &[u8],
    ) -> Result<Response> {
        let headers = headers
            .iter()
            .map(|(name, value)| (*name, (*value).to_owned()));
        let request = Request {
            method,
            url: url.into(),
            headers: headers.collect(),
            body: body.to_vec(),
        };
        Ok(self.https.send(request).await?)
    }

    /// Hold file bytes, run `first`, and run `second` once the server stored a block of it.
    /// Let the bytes go when `second` ends.
    async fn overtake<A, B>(
        &self,
        first: impl Future<Output = A>,
        second: impl Future<Output = B>,
    ) -> (A, B) {
        let before = self.cloud.stored_blocks();
        self.cloud.hold();
        tokio::join!(first, async {
            self.stored(before + 1).await;
            let done = second.await;
            self.cloud.release();
            done
        })
    }

    async fn stored(&self, blocks: usize) {
        let deadline = Instant::now() + Duration::from_secs(30);
        while self.cloud.stored_blocks() < blocks {
            assert!(Instant::now() < deadline, "no upload bytes arrived");
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }

    async fn names(&mut self, folder: u64) -> Result<Vec<String>> {
        let files = self.client.files(FileId::new(folder), 1).await?;
        Ok(files.into_iter().map(|file| file.name).collect())
    }
}

fn header<'a>(reply: &'a Response, name: &str) -> Option<&'a str> {
    let (_, value) = reply.headers.iter().find(|(key, _)| key == name)?;
    Some(value)
}

fn source() -> Vec<u8> {
    (0..SIZE as u32).map(|n| (n % 251) as u8).collect()
}

#[tokio::test]
async fn a_cut_download_resumes_with_the_missing_bytes() -> Result {
    let mut peer = Peer::new()?;
    let expected = peer.cloud.library(|library| library.bytes(peer.file))?;
    let mut stage = Vec::new();
    peer.cloud.fail(2, Fault::CutReply);
    assert!(!peer.download(peer.file, SIZE, &mut stage).await?);
    assert!(!stage.is_empty() && stage.len() <= expected.len() / 2);
    let resumed = stage.len();
    peer.cloud.take_requests();
    assert!(peer.download(peer.file, SIZE, &mut stage).await?);
    assert_eq!(stage, expected);
    let requests = peer.cloud.take_requests();
    let media = format!(
        "GET https://s1.put.io/download/{} bytes={resumed}-",
        peer.file
    );
    assert_eq!(requests[2], media);
    let listed = peer.client.file(FileId::new(peer.file)).await?.crc32;
    assert_eq!(listed, Some(crc32fast::hash(&stage)));
    Ok(())
}

#[tokio::test]
async fn a_corrupt_download_keeps_its_length_but_not_its_checksum() -> Result {
    let mut peer = Peer::new()?;
    let expected = peer.cloud.library(|library| library.bytes(peer.file))?;
    let mut stage = Vec::new();
    peer.cloud.fail(2, Fault::Corrupt);
    assert!(peer.download(peer.file, SIZE, &mut stage).await?);
    let wrong = stage.iter().zip(&expected).filter(|(a, b)| a != b).count();
    assert_eq!((stage.len(), wrong), (expected.len(), 1));
    let listed = peer.client.file(FileId::new(peer.file)).await?.crc32;
    assert_ne!(listed, Some(crc32fast::hash(&stage)));
    Ok(())
}

#[tokio::test]
async fn downloads_report_empty_files_bad_ranges_and_slow_links() -> Result {
    let mut peer = Peer::new()?;
    let empty = peer
        .cloud
        .library(|library| library.file(peer.folder, "Empty", 0));
    assert!(peer.download(empty, 0, &mut Vec::new()).await?);

    let url = format!("https://api.put.io/v2/files/{}/download", peer.file);
    let token = format!("Token {}", peer.cloud.token());
    let anonymous = peer.raw("GET", &url, &[], &[]).await?;
    assert_eq!(anonymous.status, 401);
    let found = peer
        .raw("GET", &url, &[("Authorization", &token)], &[])
        .await?;
    let media = header(&found, "location").ok_or("no location")?;
    for range in [SIZE, SIZE + 1] {
        let range = format!("bytes={range}-");
        let past = peer.raw("GET", media, &[("Range", &range)], &[]).await?;
        assert_eq!(past.status, 416);
        let total = format!("bytes */{SIZE}");
        assert_eq!(header(&past, "content-range"), Some(total.as_str()));
    }
    let stripped = media.split("&oauth_token").next().ok_or("no query")?;
    assert_eq!(peer.raw("GET", stripped, &[], &[]).await?.status, 403);

    peer.cloud.set_link(Link {
        delay: Duration::ZERO,
        pace: Duration::from_millis(10),
    });
    let start = Instant::now();
    assert!(peer.download(peer.file, SIZE, &mut Vec::new()).await?);
    assert!(start.elapsed() > Duration::from_millis(150));
    Ok(())
}

#[tokio::test]
async fn a_cut_upload_resumes_from_the_accepted_bytes() -> Result {
    let (mut peer, source) = (Peer::new()?, source());
    let upload = peer.create("New.mkv").await?;
    peer.cloud.fail(0, Fault::CutUpload);
    let cut = peer
        .client
        .append(&upload, 0, source[..CHUNK].to_vec())
        .await;
    assert_eq!(cut.unwrap_err().kind, ErrorKind::Transport);
    let accepted = CHUNK as u64 / 2;
    assert_eq!(
        peer.client.upload_offset(&upload).await?,
        UploadState::ResumeAt(accepted)
    );
    let stale = peer
        .client
        .append(&upload, 0, source[..CHUNK].to_vec())
        .await;
    assert_eq!(stale.unwrap_err().code, Some(ApiCode::OffsetMismatch));
    let (file, crc32) = peer.finish(&upload, &source).await?;
    assert_eq!(crc32, crc32fast::hash(&source));
    let stored = peer.cloud.library(|library| library.bytes(file))?;
    assert_eq!(stored, source);
    assert_eq!(peer.names(peer.folder).await?, ["Film.mkv", "New.mkv"]);
    let mut stage = Vec::new();
    assert!(peer.download(file, SIZE, &mut stage).await?);
    assert_eq!(stage, source);
    Ok(())
}

#[tokio::test]
async fn a_lost_receipt_leaves_one_file_and_no_session() -> Result {
    for fault in [Fault::LostReply, Fault::CutReply] {
        let (mut peer, source) = (Peer::new()?, source());
        let upload = peer.create("New.mkv").await?;
        peer.cloud.fail(0, fault);
        let lost = peer.client.append(&upload, 0, source.clone()).await;
        assert_eq!(lost.unwrap_err().kind, ErrorKind::Transport);
        for _ in 0..2 {
            let gone = peer.client.upload_offset(&upload).await.unwrap_err();
            assert_eq!(gone.code, Some(ApiCode::UploadMissing));
            let again = peer.client.append(&upload, 0, source.clone()).await;
            assert_eq!(again.unwrap_err().code, Some(ApiCode::UploadMissing));
        }
        assert_eq!(peer.names(peer.folder).await?, ["Film.mkv", "New.mkv"]);
    }
    Ok(())
}

#[tokio::test]
async fn uploads_never_replace_a_file() -> Result {
    let (mut peer, source) = (Peer::new()?, source());
    let original = peer.cloud.library(|library| library.bytes(peer.file))?;
    for (name, saved) in [
        ("Film.mkv", "Film {}.mkv"),
        ("FILM.mkv", "FILM {}.mkv"),
        ("film.MKV", "film {}"),
        ("50%25 a%20b", "50% a b"),
        (".bashrc", ".bashrc"),
        (".bashrc", " {}"),
    ] {
        let upload = peer.create(name).await?;
        let (file, _) = peer.finish(&upload, &source).await?;
        let listed = peer.client.file(FileId::new(file)).await?.name;
        assert_eq!(listed, saved.replace("{}", &file.to_string()));
    }
    let kept = peer.cloud.library(|library| library.bytes(peer.file))?;
    assert_eq!(kept, original);
    Ok(())
}

#[tokio::test]
async fn a_refused_save_ends_the_upload_without_a_file() -> Result {
    let (mut peer, source) = (Peer::new()?, source());
    let long = "x".repeat(256);
    for name in ["a/b", " ", &long, "Late.mkv"] {
        let upload = peer.create(name).await?;
        if name == "Late.mkv" {
            peer.cloud.library(|library| library.remove(peer.folder))?;
        }
        let refused = peer.client.append(&upload, 0, source.clone()).await;
        assert_eq!(refused.unwrap_err().status, Some(500), "{name}");
        let gone = peer.client.upload_offset(&upload).await.unwrap_err();
        assert_eq!(gone.code, Some(ApiCode::UploadMissing));
    }
    assert_eq!(peer.names(0).await?, [""; 0]);
    Ok(())
}

#[tokio::test]
async fn cancelling_drops_the_bytes_but_not_the_session() -> Result {
    let (mut peer, source) = (Peer::new()?, source());
    let upload = peer.create("New.mkv").await?;
    let empty = peer.client.terminate(&upload).await.unwrap_err();
    assert_eq!(empty.status, Some(500));
    let chunk = source[..CHUNK].to_vec();
    peer.client.append(&upload, 0, chunk).await?;
    peer.client.terminate(&upload).await?;
    let offset = peer.client.upload_offset(&upload).await?;
    assert_eq!(offset, UploadState::ResumeAt(0));
    assert_eq!(peer.names(peer.folder).await?, ["Film.mkv"]);
    let (file, _) = peer.finish(&upload, &source).await?;
    assert_eq!(peer.cloud.library(|library| library.bytes(file))?, source);
    Ok(())
}

#[tokio::test]
async fn a_cut_upload_needs_a_fresh_offset() -> Result {
    let (mut peer, source) = (Peer::new()?, source());
    let upload = peer.create("New.mkv").await?;
    peer.client
        .append(&upload, 0, source[..CHUNK].to_vec())
        .await?;
    peer.cloud.fail(0, Fault::CutUpload);
    let next = source[CHUNK..2 * CHUNK].to_vec();
    assert!(
        peer.client
            .append(&upload, CHUNK as u64, next)
            .await
            .is_err()
    );
    let accepted = CHUNK + CHUNK / 2;
    let rest = source[accepted..].to_vec();
    let early = peer
        .client
        .append(&upload, accepted as u64, rest.clone())
        .await;
    assert_eq!(early.unwrap_err().code, Some(ApiCode::OffsetMismatch));
    let offset = peer.client.upload_offset(&upload).await?;
    assert_eq!(offset, UploadState::ResumeAt(accepted as u64));
    let done = peer.client.append(&upload, accepted as u64, rest).await?;
    let Append::File(file, _) = done else {
        return Err("not finished".into());
    };
    assert_eq!(
        peer.cloud.library(|library| library.bytes(file.get()))?,
        source
    );
    Ok(())
}

#[tokio::test]
async fn a_refused_offset_is_refreshed_for_the_next_chunk() -> Result {
    let (mut peer, source) = (Peer::new()?, source());
    let upload = peer.create("New.mkv").await?;
    peer.client
        .append(&upload, 0, source[..CHUNK].to_vec())
        .await?;
    peer.cloud.fail(0, Fault::CutUpload);
    for _ in 0..2 {
        let next = source[CHUNK..2 * CHUNK].to_vec();
        assert!(
            peer.client
                .append(&upload, CHUNK as u64, next)
                .await
                .is_err()
        );
    }
    let accepted = CHUNK + CHUNK / 2;
    let rest = source[accepted..].to_vec();
    let done = peer.client.append(&upload, accepted as u64, rest).await?;
    assert!(matches!(done, Append::File(..)));
    Ok(())
}

#[tokio::test]
async fn a_newer_chunk_takes_over_from_an_older_one() -> Result {
    for from in [0, CHUNK] {
        let (mut peer, source) = (Peer::new()?, source());
        let upload = peer.create("New.mkv").await?;
        if from > 0 {
            let first = source[..from].to_vec();
            peer.client.append(&upload, 0, first).await?;
        }
        let (mut one, mut two) = (peer.client.fork(), peer.client.fork());
        let (at, stale) = (from as u64, vec![9; source.len() - from]);
        let blocks = peer.cloud.stored_blocks();
        let older = one.append(&upload, at, stale);
        let newer = two.append(&upload, at, source[from..].to_vec());
        peer.cloud.take_peak();
        peer.cloud.hold();
        let (older, newer, ()) = tokio::join!(
            older,
            async {
                peer.stored(blocks + 1).await;
                newer.await
            },
            async {
                peer.stored(blocks + 2).await;
                assert_eq!(peer.cloud.take_peak(), 2);
                peer.cloud.release();
            }
        );
        let refused = older.unwrap_err().code;
        assert!(matches!(
            refused,
            Some(ApiCode::OffsetMismatch | ApiCode::UploadMissing)
        ));
        let Append::File(file, _) = newer? else {
            return Err("not finished".into());
        };
        let stored = peer.cloud.library(|library| library.bytes(file.get()))?;
        assert_eq!(stored, source);
        assert_eq!(peer.names(peer.folder).await?, ["Film.mkv", "New.mkv"]);
    }
    Ok(())
}

#[tokio::test]
async fn a_cancel_after_the_last_byte_saves_nothing() -> Result {
    let mut peer = Peer::new()?;
    let parent = FileId::new(peer.folder);
    let upload = peer.client.create_upload("New.mkv", parent, 10).await?;
    let (mut one, mut two) = (peer.client.fork(), peer.client.fork());
    let (sent, cancelled) = peer
        .overtake(one.append(&upload, 0, vec![7; 10]), two.terminate(&upload))
        .await;
    cancelled?;
    assert_eq!(sent.unwrap_err().code, Some(ApiCode::OffsetMismatch));
    let offset = peer.client.upload_offset(&upload).await?;
    assert_eq!(offset, UploadState::ResumeAt(0));
    assert_eq!(peer.names(peer.folder).await?, ["Film.mkv"]);
    Ok(())
}

#[tokio::test]
async fn a_restart_after_the_last_byte_saves_nothing_early() -> Result {
    let mut peer = Peer::new()?;
    let parent = FileId::new(peer.folder);
    let upload = peer.client.create_upload("New.mkv", parent, 10).await?;
    let (mut one, mut two) = (peer.client.fork(), peer.client.fork());
    let blocks = peer.cloud.stored_blocks();
    peer.cloud.hold();
    let (older, newer, ()) = tokio::join!(
        one.append(&upload, 0, vec![7; 10]),
        async {
            peer.stored(blocks + 1).await;
            two.append(&upload, 0, vec![8; 5]).await
        },
        async {
            peer.stored(blocks + 2).await;
            peer.cloud.release();
        }
    );
    assert_eq!(older.unwrap_err().code, Some(ApiCode::OffsetMismatch));
    assert_eq!(newer?, Append::Continue(5));
    assert_eq!(peer.names(peer.folder).await?, ["Film.mkv"]);
    Ok(())
}

#[tokio::test]
async fn a_slow_link_slows_uploads() -> Result {
    let (mut peer, source) = (Peer::new()?, source());
    let upload = peer.create("New.mkv").await?;
    peer.cloud.set_link(Link {
        delay: Duration::ZERO,
        pace: Duration::from_millis(10),
    });
    let start = Instant::now();
    peer.finish(&upload, &source).await?;
    assert!(start.elapsed() > Duration::from_millis(180));
    Ok(())
}

#[tokio::test]
async fn a_streaming_download_counts_towards_the_peak() -> Result {
    let mut peer = Peer::new()?;
    peer.cloud.hold();
    let url = format!("https://api.put.io/v2/files/{}/download", peer.file);
    let token = format!("Token {}", peer.cloud.token());
    let found = peer
        .raw("GET", &url, &[("Authorization", &token)], &[])
        .await?;
    let media = header(&found, "location").ok_or("no location")?.to_owned();
    peer.cloud.take_peak();
    let mut open = Vec::new();
    for _ in 0..4 {
        let request = Request {
            method: "GET",
            url: media.clone(),
            headers: vec![],
            body: vec![],
        };
        open.push(peer.https.start(request).await?);
    }
    assert_eq!(peer.cloud.take_peak(), 4);
    Ok(())
}

#[tokio::test]
async fn a_refused_chunk_stores_nothing_and_hears_why() -> Result {
    let (mut peer, source) = (Peer::new()?, source());
    let upload = peer.create("New.mkv").await?;
    let token = format!("Token {}", peer.cloud.token());
    let tus = ("Tus-Resumable", "1.0.0");
    let kind = ("Content-Type", "application/offset+octet-stream");
    let zero = ("Upload-Offset", "0");
    let sign = ("Authorization", token.as_str());
    for (headers, status) in [
        (vec![tus, kind, zero], 401),
        (vec![tus, zero, sign], 415),
        (vec![tus, kind, sign], 400),
        (vec![tus, kind, ("Upload-Offset", "1"), sign], 409),
    ] {
        for _ in 0..20 {
            let url = upload.location();
            let refused = peer.raw("PATCH", url, &headers, &source).await?;
            assert_eq!(refused.status, status);
        }
    }
    let metadata = ("Upload-Metadata", "name YQ==");
    let create = [tus, ("Upload-Length", "1"), metadata];
    let url = "https://upload.put.io/files/";
    assert_eq!(peer.raw("POST", url, &create, &[]).await?.status, 401);

    peer.cloud.fail(0, Fault::Limited(1));
    let limited = peer.client.append(&upload, 0, source.clone()).await;
    assert_eq!(limited.unwrap_err().kind, ErrorKind::RateLimited);
    tokio::time::sleep(Duration::from_millis(1_100)).await;
    let offset = peer.client.upload_offset(&upload).await?;
    assert_eq!(offset, UploadState::ResumeAt(0));
    peer.finish(&upload, &source).await?;
    Ok(())
}

#[tokio::test]
async fn an_offset_check_during_a_chunk_reports_the_last_saved_offset() -> Result {
    let (mut peer, source) = (Peer::new()?, source());
    let upload = peer.create("New.mkv").await?;
    peer.client
        .append(&upload, 0, source[..CHUNK].to_vec())
        .await?;
    let (mut one, mut two) = (peer.client.fork(), peer.client.fork());
    let rest = source[CHUNK..].to_vec();
    let (sent, offset) = peer
        .overtake(
            one.append(&upload, CHUNK as u64, rest),
            two.upload_offset(&upload),
        )
        .await;
    assert_eq!(offset?, UploadState::ResumeAt(CHUNK as u64));
    let Append::File(file, _) = sent? else {
        return Err("not finished".into());
    };
    let stored = peer.cloud.library(|library| library.bytes(file.get()))?;
    assert_eq!(stored, source);
    Ok(())
}

#[tokio::test]
async fn requests_and_faults_outside_the_plan_are_reported() -> Result {
    let mut peer = Peer::new()?;
    let token = format!("Token {}", peer.cloud.token());
    let url = "https://upload.put.io/files/";
    for metadata in [
        "name YQ==,parent_id MA==",
        "name YQ==,parent_id MA==,no-torrent dHJ1ZQ==,overwrite dHJ1ZQ==",
    ] {
        let headers = [
            ("Tus-Resumable", "1.0.0"),
            ("Authorization", token.as_str()),
            ("Upload-Length", "1"),
            ("Upload-Metadata", metadata),
        ];
        assert_eq!(peer.raw("POST", url, &headers, &[]).await?.status, 404);
        assert_eq!(peer.cloud.take_unexpected().len(), 1);
    }
    let parent = FileId::new(peer.folder);
    let upload = peer.client.create_upload("New.mkv", parent, 1).await?;
    let headers = [
        ("Tus-Resumable", "1.0.0"),
        ("Authorization", token.as_str()),
        ("Content-Type", "application/offset+octet-stream"),
        ("Upload-Offset", "0"),
    ];
    let long = peer
        .raw("PATCH", upload.location(), &headers, b"ab")
        .await?;
    assert_eq!(long.status, 404);
    assert_eq!(peer.cloud.take_unexpected().len(), 1);

    for fault in [Fault::CutUpload, Fault::ShortListing] {
        peer.cloud.fail(0, fault);
        peer.names(0).await?;
        let found = peer.cloud.take_unexpected();
        assert_eq!(found, [format!("{fault:?} had nothing to change")]);
    }
    peer.cloud.fail(0, Fault::Corrupt);
    peer.client.append(&upload, 0, vec![1]).await?;
    assert_eq!(
        peer.cloud.take_unexpected(),
        ["Corrupt had nothing to change"]
    );
    peer.cloud.fail(
        0,
        Fault::Spent {
            seconds: 60,
            early: 0,
        },
    );
    peer.cloud.fail(1, Fault::Unavailable);
    for _ in 0..2 {
        let list = "https://api.put.io/v2/files/list?parent_id=0&per_page=1000";
        let sign = [("Authorization", token.as_str())];
        assert_eq!(peer.raw("GET", list, &sign, &[]).await?.status, 429);
    }
    assert_eq!(
        peer.cloud.take_unexpected(),
        ["Unavailable had nothing to change"]
    );
    Ok(())
}

#[tokio::test]
#[should_panic(expected = "CutUpload never happened")]
async fn a_fault_that_never_happens_fails_the_run() {
    let peer = Peer::new().unwrap();
    peer.cloud.fail(0, Fault::CutUpload);
}
