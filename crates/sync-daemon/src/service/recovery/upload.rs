use putio_sdk::{AccessToken, Request, Response, Transport, Upload, UploadState};
use std::path::Path;
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant, SystemTime};
use std::{fs, io};
use sync_core::profile::{Outcome, Profile};
use sync_testkit::api::{APPEND, CREATE, Client, OFFSET};

const TUS: &str = "Tus-Resumable: 1.0.0\r\n";
const LOCATION: &str = "https://upload.put.io/files/fixture-1";

struct Loopback<'a> {
    client: &'a Client,
    root: &'a Path,
}

impl Transport for Loopback<'_> {
    async fn send(&mut self, request: Request) -> io::Result<Response> {
        if request.url != LOCATION {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let reply = match request.method {
            "HEAD" if request.body.is_empty() => self.client.request(OFFSET, TUS, &[])?,
            "PATCH" => {
                let offset = request
                    .headers
                    .iter()
                    .find(|(name, _)| *name == "Upload-Offset")
                    .and_then(|(_, value)| value.parse::<u64>().ok())
                    .ok_or(io::ErrorKind::InvalidInput)?;
                let mut headers = format!(
                    "{TUS}Upload-Offset: {offset}\r\nContent-Type: application/offset+octet-stream\r\nX-Fixture-Drop-Reply: 1\r\n"
                );
                if self.root.join("expire-completed-upload").try_exists()? {
                    headers.push_str("X-Fixture-Expire: 1\r\n");
                }
                let result = self.client.request(APPEND, &headers, &request.body);
                if result.is_err() {
                    sync_testkit::save_barrier(self.root, "UploadReplyLost")?;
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
                .map(|(name, value)| (name.into(), value.trim().into()))
                .collect(),
            body: reply.body,
        })
    }
}

fn ready<T>(future: impl Future<Output = Result<T, putio_sdk::Error>>) -> io::Result<T> {
    let mut future = std::pin::pin!(future);
    let Poll::Ready(reply) = future
        .as_mut()
        .poll(&mut Context::from_waker(Waker::noop()))
    else {
        return Err(io::Error::other(
            "Fixture request did not complete synchronously.",
        ));
    };
    reply.map_err(io::Error::other)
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

pub(super) enum Trigger {
    Manual,
    Deadline,
}

pub(super) fn resume(
    profile: &mut Profile,
    root: &Path,
    request: &str,
    length: u64,
    trigger: Trigger,
) -> io::Result<()> {
    let client = client(root)?;
    let sdk = || {
        let token = AccessToken::new("fixture".into()).map_err(io::Error::other)?;
        Ok::<_, io::Error>(putio_sdk::Client::new(
            Loopback {
                client: &client,
                root,
            },
            Some(token),
        ))
    };
    let frozen = root
        .join("clock-ms")
        .try_exists()?
        .then(|| sync_testkit::clock(root))
        .transpose()?;
    let worker = profile.upload_worker(|| frozen.unwrap_or_else(SystemTime::now));
    let worker = match trigger {
        Trigger::Manual => worker.after_inspection(),
        Trigger::Deadline => worker,
    };
    worker.step(
        &super::source(root)?,
        request,
        &session(length)?,
        length,
        |upload| match ready(sdk()?.upload_offset(upload))? {
            UploadState::ResumeAt(offset) => Ok(offset),
            UploadState::ReceiptUnknown => Ok(upload.length()),
        },
        |upload, offset, bytes| {
            ready(sdk()?.append(upload, offset, bytes))?;
            Err(io::Error::other("Expected a lost upload reply."))
        },
    )?;
    Ok(())
}

#[derive(Default)]
pub(in crate::service) struct Wakeups {
    blocked: std::collections::HashMap<String, (SystemTime, Instant)>,
}

impl Wakeups {
    pub(in crate::service) fn next(
        &mut self,
        profile: &mut Profile,
        root: &Path,
        account: u64,
    ) -> io::Result<Option<Duration>> {
        let waiting = profile.upload_wakeups(account)?;
        let now = Instant::now();
        self.blocked.retain(|_, (_, until)| *until > now);
        let mut delay = None;
        for (id, after) in waiting {
            let wait = if let Some((previous, until)) = self.blocked.get(&id)
                && *previous == after
            {
                until.saturating_duration_since(now)
            } else {
                after
                    .duration_since(sync_testkit::clock(root)?)
                    .unwrap_or_default()
            };
            if !wait.is_zero() {
                delay = Some(wait.min(delay.unwrap_or(wait)));
                continue;
            }
            let op = profile.operation(account, &id)?;
            let Outcome::Ambiguous(file) = op.outcome else {
                return Err(io::ErrorKind::InvalidData.into());
            };
            if enabled(root, op.mapping.id)? {
                match resume(profile, root, &id, file.content.size, Trigger::Deadline) {
                    Ok(()) => return Ok(Some(Duration::ZERO)),
                    Err(error) => eprintln!("Upload retry paused: {}", error.kind()),
                }
            }
            self.blocked
                .insert(id, (after, Instant::now() + Duration::from_secs(30)));
            return Ok(Some(Duration::ZERO));
        }
        Ok(delay)
    }
}
