//! The requests of the check itself. Each change is sent at most once.

use super::fault;
use crate::Https;
use putio_sdk::{AccessToken, Append, Client, Error, ErrorKind, File, FileId, Result as Reply};
use reqwest::ClientBuilder;
use std::io;
use std::thread;
use std::time::{Duration, Instant, SystemTime};
use tokio::runtime::Runtime;

/// Pages of 1,000 items.
const PAGES: usize = 100;
pub(super) const LOOKS: u32 = 5;
/// put.io can take a while to list the checksum of a new file.
pub(super) const LONG_LOOKS: u32 = 40;
const PAUSE: Duration = Duration::from_secs(3);

/// Why a change may not have happened.
pub(super) enum Trouble {
    /// put.io did not do it.
    Refused(String),
    /// The change can have happened, or can still happen.
    Unclear(String),
}

pub(super) struct Remote {
    runtime: Runtime,
    client: Client<Https>,
    pub until: Instant,
}

/// Whether the failed request can have changed something.
fn unclear(error: &Error) -> bool {
    match error.kind {
        ErrorKind::Validation | ErrorKind::Auth | ErrorKind::RateLimited => false,
        ErrorKind::Api => !matches!(error.status, Some(400..=407 | 409..=499)),
        _ => true,
    }
}

impl From<Error> for Trouble {
    fn from(error: Error) -> Self {
        if unclear(&error) {
            Self::Unclear(error.to_string())
        } else {
            Self::Refused(error.to_string())
        }
    }
}

impl Remote {
    pub fn new(client: ClientBuilder, token: &str, until: Instant) -> io::Result<Self> {
        let token = AccessToken::new(token.into()).map_err(|_| fault("The token is not valid."))?;
        Ok(Self {
            runtime: tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?,
            client: Client::new(Https::new(client)?, Some(token)),
            until,
        })
    }

    fn sleep(&self, time: Duration) -> io::Result<()> {
        if Instant::now() + time >= self.until {
            return Err(fault("Out of time while waiting for put.io."));
        }
        thread::sleep(time);
        Ok(())
    }

    /// Send one request when put.io allows it. `None` when time ran out during the request.
    fn once<T>(
        &mut self,
        call: impl AsyncFnOnce(&mut Client<Https>) -> Reply<T>,
    ) -> io::Result<Option<Reply<T>>> {
        if let Some(limit) = self.client.rate_limit() {
            let wait = limit.retry_at.duration_since(SystemTime::now());
            self.sleep(wait.unwrap_or_default())?;
        }
        let left = self.until.saturating_duration_since(Instant::now());
        let client = &mut self.client;
        let reply = self
            .runtime
            .block_on(async { tokio::time::timeout(left, call(client)).await });
        Ok(reply.ok())
    }

    /// Send one change, and never again.
    fn change<T>(
        &mut self,
        call: impl AsyncFnOnce(&mut Client<Https>) -> Reply<T>,
    ) -> Result<T, Trouble> {
        match self.once(call) {
            Ok(Some(reply)) => reply.map_err(Trouble::from),
            Ok(None) => Err(Trouble::Unclear("Out of time.".into())),
            Err(error) => Err(Trouble::Refused(error.to_string())),
        }
    }

    /// Read something, with a few attempts after a lost reply.
    fn read<T>(
        &mut self,
        call: impl AsyncFn(&mut Client<Https>) -> Reply<T>,
    ) -> io::Result<Reply<T>> {
        for _ in 1..LOOKS {
            match self.once(&call)? {
                Some(Err(error)) if error.kind == ErrorKind::RateLimited => (),
                Some(Err(error)) if error.kind == ErrorKind::Transport => self.sleep(PAUSE)?,
                Some(Err(error)) if matches!(error.status, Some(500..=599)) => self.sleep(PAUSE)?,
                Some(reply) => return Ok(reply),
                None => return Err(fault("Out of time.")),
            }
        }
        self.once(call)?.ok_or_else(|| fault("Out of time."))
    }

    /// Look up to `looks` times for something that can appear late.
    pub fn look<T>(
        &mut self,
        looks: u32,
        mut find: impl FnMut(&mut Self) -> io::Result<Option<T>>,
    ) -> io::Result<Option<T>> {
        for _ in 1..looks {
            if let Some(found) = find(self)? {
                return Ok(Some(found));
            }
            self.sleep(PAUSE)?;
        }
        find(self)
    }

    /// Identify the account of the token.
    pub fn account(&mut self) -> io::Result<u64> {
        let session = self.read(async |client| client.validate().await)?;
        Ok(session.map_err(io::Error::other)?.user_id)
    }

    pub fn list(&mut self, folder: FileId) -> io::Result<Vec<File>> {
        self.read(async |client| client.files(folder, PAGES).await)?
            .map_err(io::Error::other)
    }

    /// The items whose names start with the unique name.
    pub fn named(&mut self, folder: FileId, name: &str) -> io::Result<Vec<File>> {
        let mut files = self.list(folder)?;
        files.retain(|file| file.name.starts_with(name));
        Ok(files)
    }

    pub fn find(&mut self, id: u64) -> io::Result<Option<File>> {
        match self.read(async |client| client.file(FileId::new(id)).await)? {
            Err(error) if error.status == Some(404) => Ok(None),
            found => found.map(Some).map_err(io::Error::other),
        }
    }

    pub fn create_folder(&mut self, name: &str) -> Result<File, Trouble> {
        self.change(async |client| client.create_folder(FileId::ROOT, name).await)
    }

    pub fn upload(&mut self, folder: FileId, name: &str, bytes: Vec<u8>) -> Result<(), Trouble> {
        let size = bytes.len() as u64;
        let upload = self.change(async |client| client.create_upload(name, folder, size).await)?;
        match self.change(async |client| client.append(&upload, 0, bytes).await)? {
            Append::File(..) => Ok(()),
            _ => Err(Trouble::Unclear("put.io reported no new file.".into())),
        }
    }

    pub fn delete(&mut self, id: u64) -> Result<(), Trouble> {
        self.change(async |client| client.delete_file(FileId::new(id)).await)
    }
}
