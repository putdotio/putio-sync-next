use putio_sdk::{AccessToken, Request, Response, Transport, Upload, UploadState};
use std::path::Path;
use std::task::{Context, Poll, Waker};
use std::{fs, io};
use sync_core::profile::Profile;
use sync_testkit::api::{APPEND, CREATE, Client, OFFSET};

const TUS: &str = "Tus-Resumable: 1.0.0\r\n";
const LOCATION: &str = "https://upload.put.io/files/fixture-1";

struct Probe<'a>(&'a Client);

impl Transport for Probe<'_> {
    async fn send(&mut self, request: Request) -> io::Result<Response> {
        if request.method != "HEAD" || request.url != LOCATION || !request.body.is_empty() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let reply = self.0.request(OFFSET, TUS, &[])?;
        Ok(Response {
            status: reply.status,
            headers: reply
                .headers
                .lines()
                .skip(1)
                .filter_map(|line| line.split_once(':'))
                .map(|(name, value)| (name.into(), value.trim().into()))
                .collect(),
            body: reply.body,
        })
    }
}

fn probe(client: &Client, upload: &Upload) -> io::Result<u64> {
    let token = AccessToken::new("fixture".into()).map_err(io::Error::other)?;
    let mut sdk = putio_sdk::Client::new(Probe(client), Some(token));
    let mut head = std::pin::pin!(sdk.upload_offset(upload));
    let Poll::Ready(reply) = head.as_mut().poll(&mut Context::from_waker(Waker::noop())) else {
        return Err(io::Error::other(
            "Fixture probe did not complete synchronously.",
        ));
    };
    match reply.map_err(io::Error::other)? {
        UploadState::ResumeAt(offset) => Ok(offset),
        UploadState::ReceiptUnknown => Ok(upload.length()),
    }
}

pub(super) fn enabled(root: &Path, remote: u64) -> io::Result<bool> {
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

pub(super) fn create(root: &Path, length: u64) -> io::Result<Upload> {
    let headers = format!("{TUS}Upload-Length: {length}\r\n");
    let reply = client(root)?.request(CREATE, &headers, &[])?;
    if reply.status != 201 || !reply.headers.lines().any(|line| line == "Location: /tus/1") {
        return Err(io::ErrorKind::InvalidData.into());
    }
    session(length)
}

pub(super) fn resume(
    profile: &mut Profile,
    root: &Path,
    request: &str,
    length: u64,
) -> io::Result<()> {
    let client = client(root)?;
    let now = sync_testkit::clock(root)?;
    profile.upload_worker(|| now).after_inspection().step(
        &super::source(root)?,
        request,
        &session(length)?,
        length,
        |upload| probe(&client, upload),
        |_, offset, bytes| {
            let mut headers = format!(
                "{TUS}Upload-Offset: {offset}\r\nContent-Type: application/offset+octet-stream\r\nX-Fixture-Drop-Reply: 1\r\n"
            );
            if root.join("expire-completed-upload").try_exists()? {
                headers.push_str("X-Fixture-Expire: 1\r\n");
            }
            match client.request(APPEND, &headers, &bytes) {
                Err(error) => {
                    sync_testkit::save_barrier(root, "UploadReplyLost")?;
                    Err(error)
                }
                Ok(_) => Err(io::Error::other("Expected a lost upload reply.")),
            }
        },
    )?;
    Ok(())
}
