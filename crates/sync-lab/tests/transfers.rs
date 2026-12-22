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
        let location = head.headers.iter().find(|(name, _)| name == "location");
        let media = Request {
            method: "GET",
            url: location.ok_or("no location")?.1.clone(),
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

    async fn names(&mut self, folder: u64) -> Result<Vec<String>> {
        let files = self.client.files(FileId::new(folder), 1).await?;
        Ok(files.into_iter().map(|file| file.name).collect())
    }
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
    assert_eq!(peer.cloud.unexpected(), [""; 0]);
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

    let mut past_the_end = vec![0; SIZE as usize];
    let error = peer.download(peer.file, SIZE + 1, &mut past_the_end).await;
    assert!(error.is_err());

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
    assert_eq!(peer.cloud.unexpected(), [""; 0]);
    Ok(())
}

#[tokio::test]
async fn a_lost_receipt_still_leaves_one_file() -> Result {
    let (mut peer, source) = (Peer::new()?, source());
    let upload = peer.create("New.mkv").await?;
    peer.cloud.fail(0, Fault::LostReply);
    let lost = peer.client.append(&upload, 0, source.clone()).await;
    assert_eq!(lost.unwrap_err().kind, ErrorKind::Transport);
    assert_eq!(
        peer.client.upload_offset(&upload).await?,
        UploadState::ReceiptUnknown
    );
    assert_eq!(peer.names(peer.folder).await?, ["Film.mkv", "New.mkv"]);
    Ok(())
}

#[tokio::test]
async fn uploads_never_replace_a_file_and_fall_back_to_the_root() -> Result {
    let (mut peer, source) = (Peer::new()?, source());
    let original = peer.cloud.library(|library| library.bytes(peer.file))?;
    let upload = peer.create("Film.mkv").await?;
    let (file, _) = peer.finish(&upload, &source).await?;
    let names = peer.names(peer.folder).await?;
    assert_eq!(names, [format!("Film {file}.mkv"), "Film.mkv".into()]);
    let kept = peer.cloud.library(|library| library.bytes(peer.file))?;
    assert_eq!(kept, original);

    let upload = peer.create("Late.mkv").await?;
    peer.cloud.library(|library| library.remove(peer.folder))?;
    peer.finish(&upload, &source).await?;
    assert_eq!(peer.names(0).await?, ["Late.mkv"]);
    Ok(())
}

#[tokio::test]
async fn a_cancelled_upload_is_gone_and_limits_do_no_work() -> Result {
    let (mut peer, source) = (Peer::new()?, source());
    let upload = peer.create("New.mkv").await?;
    peer.cloud.fail(0, Fault::Limited(1));
    let limited = peer.client.append(&upload, 0, source).await;
    assert_eq!(limited.unwrap_err().kind, ErrorKind::RateLimited);
    tokio::time::sleep(Duration::from_millis(1_100)).await;
    assert_eq!(
        peer.client.upload_offset(&upload).await?,
        UploadState::ResumeAt(0)
    );
    peer.client.terminate(&upload).await?;
    let gone = peer.client.upload_offset(&upload).await.unwrap_err();
    assert_eq!(gone.code, Some(ApiCode::UploadMissing));
    assert_eq!(peer.names(peer.folder).await?, ["Film.mkv"]);
    Ok(())
}
