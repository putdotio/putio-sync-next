use crate::service::UploadIo;
use putio_sdk::{AccessToken, Request, Response, Transport, Upload};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;
use std::{fs, io};
use sync_core::profile::{Outcome, Profile};
use sync_testkit::api::{APPEND, CREATE, Client, OFFSET};

const TUS: &str = "Tus-Resumable: 1.0.0\r\n";
const LOCATION: &str = "https://upload.put.io/files/fixture-1";

#[derive(Clone)]
struct Loopback {
    client: Arc<Client>,
    root: PathBuf,
}

impl Transport for Loopback {
    async fn send(&mut self, request: Request) -> io::Result<Response> {
        let transport = self.clone();
        tokio::task::spawn_blocking(move || transport.request(request)).await?
    }
}

impl Loopback {
    fn request(&self, request: Request) -> io::Result<Response> {
        let header = |key| {
            request
                .headers
                .iter()
                .find(|(name, _)| *name == key)
                .map(|(_, value)| value.as_str())
                .ok_or(io::ErrorKind::InvalidInput)
        };
        let reply = match (request.method, request.url.as_str()) {
            ("POST", "https://upload.put.io/files/") if request.body.is_empty() => {
                let length = header("Upload-Length")?;
                let metadata = header("Upload-Metadata")?;
                let mut headers =
                    format!("{TUS}Upload-Length: {length}\r\nUpload-Metadata: {metadata}\r\n");
                if self.root.join("drop-create-reply").try_exists()? {
                    headers.push_str("X-Fixture-Drop-Reply: 1\r\n");
                }
                let reply = self.client.request(CREATE, &headers, &[])?;
                if reply.status == 201
                    && !reply.headers.lines().any(|line| line == "Location: /tus/1")
                {
                    return Err(io::ErrorKind::InvalidData.into());
                }
                reply
            }
            ("HEAD", LOCATION) if request.body.is_empty() => {
                self.client.request(OFFSET, TUS, &[])?
            }
            ("PATCH", LOCATION) => {
                let offset = header("Upload-Offset")?
                    .parse::<u64>()
                    .map_err(|_| io::ErrorKind::InvalidInput)?;
                let mut headers = format!(
                    "{TUS}Upload-Offset: {offset}\r\nContent-Type: application/offset+octet-stream\r\nX-Fixture-Drop-Reply: 1\r\n"
                );
                if self.root.join("expire-completed-upload").try_exists()? {
                    headers.push_str("X-Fixture-Expire: 1\r\n");
                }
                let result = self.client.request(APPEND, &headers, &request.body);
                if result.is_err() {
                    sync_testkit::save_barrier(&self.root, "UploadReplyLost")?;
                }
                result?
            }
            _ => return Err(io::ErrorKind::InvalidInput.into()),
        };
        Ok(Response {
            status: reply.status,
            headers: reply
                .headers
                .lines()
                .skip(1)
                .filter_map(|line| line.split_once(':'))
                .map(|(name, value)| {
                    let value = match (name, value.trim()) {
                        ("Location", "/tus/1") => LOCATION,
                        (_, value) => value,
                    };
                    (name.into(), value.into())
                })
                .collect(),
            body: reply.body,
        })
    }
}

pub(in crate::service) fn enabled(root: &Path, remote: u64) -> io::Result<bool> {
    root.join(format!("drop-upload-reply-{remote}"))
        .try_exists()
}

fn client(root: &Path) -> io::Result<Client> {
    Client::new(
        &fs::read_to_string(root.join("endpoint"))?,
        fs::read_to_string(root.join("credential"))?,
    )
}

fn session(length: u64) -> io::Result<Upload> {
    Upload::restore(LOCATION, length).map_err(io::Error::other)
}

fn sdk(root: &Path) -> io::Result<putio_sdk::Client<Loopback>> {
    let transport = Loopback {
        client: Arc::new(client(root)?),
        root: root.to_owned(),
    };
    let token = AccessToken::new("fixture".into()).map_err(io::Error::other)?;
    Ok(putio_sdk::Client::new(transport, Some(token)))
}

pub(in crate::service) fn create(
    root: &Path,
    runtime: &tokio::runtime::Runtime,
    target: sync_core::profile::upload::Creation<'_>,
) -> io::Result<Upload> {
    let session = runtime
        .block_on(sdk(root)?.create_upload(target.name, target.parent, target.length))
        .map_err(io::Error::other)?;
    if session.location() != LOCATION {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(session)
}

pub(in crate::service) enum Trigger<'a> {
    Client(UploadIo<'a>),
    Deadline(UploadIo<'a>),
}

pub(in crate::service) fn resume(
    profile: &mut Profile,
    root: &Path,
    request: &str,
    length: u64,
    trigger: Trigger<'_>,
) -> io::Result<()> {
    let mut sdk = sdk(root)?;
    let frozen = root
        .join("clock-ms")
        .try_exists()?
        .then(|| sync_testkit::clock(root))
        .transpose()?;
    let worker = profile.upload_worker(|| frozen.unwrap_or_else(SystemTime::now));
    let (worker, io) = match trigger {
        Trigger::Client(io) => (worker.after_inspection(), io),
        Trigger::Deadline(io) => (worker, io),
    };
    io.step(
        worker,
        &super::source(root)?,
        request,
        &session(length)?,
        length.min(4),
        &mut sdk,
    )
}

pub(in crate::service) fn dispatch(
    profile: &mut Profile,
    root: &Path,
    op: sync_core::profile::Operation,
    io: UploadIo<'_>,
) -> io::Result<()> {
    let Outcome::Ambiguous(file) = op.outcome else {
        return Err(io::ErrorKind::InvalidData.into());
    };
    if !enabled(root, op.mapping.id)? || op.upload_cleanup_pending() {
        return Err(io::ErrorKind::Unsupported.into());
    }
    resume(
        profile,
        root,
        &op.id,
        file.content.size,
        Trigger::Deadline(io),
    )?;
    fs::File::create_new(root.join(format!("upload-advanced-{}", op.id)))?;
    Ok(())
}
