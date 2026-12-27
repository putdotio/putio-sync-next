//! The requests of the check itself. Each change is sent at most once.

use super::fault;
use crate::Https;
use putio_sdk::{
    AccessToken, Append, Client, Error, ErrorKind, File, FileId, Result as Reply, Upload,
};
use reqwest::ClientBuilder;
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime};
use tokio::runtime::Runtime;

/// Pages of 1,000 items.
const PAGES: usize = 100;
pub(super) const LOOKS: u32 = 5;
/// put.io can take a while to list the checksum of a new file.
pub(super) const LONG_LOOKS: u32 = 40;
const TICK: Duration = Duration::from_millis(100);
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
    /// Give up when this turns true. `None` finishes what was started.
    pub stop: Option<Arc<AtomicBool>>,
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
    pub fn new(
        client: ClientBuilder,
        token: &str,
        until: Instant,
        stop: Arc<AtomicBool>,
    ) -> io::Result<Self> {
        let token = AccessToken::new(token.into()).map_err(|_| fault("The token is not valid."))?;
        Ok(Self {
            runtime: tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?,
            client: Client::new(Https::new(client)?, Some(token)),
            until,
            stop: Some(stop),
        })
    }

    /// Refuse to go on after an interruption or without time.
    pub fn check(&self) -> io::Result<()> {
        let stop = self.stop.as_ref();
        if stop.is_some_and(|stop| stop.load(Ordering::Relaxed)) {
            return Err(fault("Interrupted."));
        }
        if Instant::now() >= self.until {
            return Err(fault("Out of time."));
        }
        Ok(())
    }

    pub fn sleep(&self, time: Duration) -> io::Result<()> {
        let end = Instant::now() + time;
        if end >= self.until {
            return Err(fault("Out of time while waiting for put.io."));
        }
        while Instant::now() < end {
            self.check()?;
            thread::sleep(TICK.min(end.saturating_duration_since(Instant::now())));
        }
        Ok(())
    }

    /// Wait until put.io allows another request.
    pub fn wait(&self) -> io::Result<()> {
        if let Some(limit) = self.client.rate_limit() {
            let wait = limit.retry_at.duration_since(SystemTime::now());
            self.sleep(wait.unwrap_or_default())?;
        }
        self.check()
    }

    /// Send one request when put.io allows it. An error means that it was not sent. `None` means
    /// that the run had to give up during the request.
    fn once<T>(
        &mut self,
        call: impl AsyncFnOnce(&mut Client<Https>) -> Reply<T>,
    ) -> io::Result<Option<Reply<T>>> {
        self.wait()?;
        let left = self.until.saturating_duration_since(Instant::now());
        let (client, stop) = (&mut self.client, self.stop.clone());
        let stopped = async {
            while stop
                .as_ref()
                .is_none_or(|stop| !stop.load(Ordering::Relaxed))
            {
                tokio::time::sleep(TICK).await;
            }
        };
        Ok(self.runtime.block_on(async {
            tokio::select! {
                reply = tokio::time::timeout(left, call(client)) => reply.ok(),
                () = stopped => None,
            }
        }))
    }

    /// Send one change, and never again.
    fn change<T>(
        &mut self,
        call: impl AsyncFnOnce(&mut Client<Https>) -> Reply<T>,
    ) -> Result<T, Trouble> {
        match self.once(call) {
            Ok(Some(reply)) => reply.map_err(Trouble::from),
            Ok(None) => Err(Trouble::Unclear("The run gave up waiting.".into())),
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
                None => return Err(self.given_up()),
            }
        }
        self.once(call)?.ok_or_else(|| self.given_up())
    }

    fn given_up(&self) -> io::Error {
        self.check().err().unwrap_or_else(|| fault("Out of time."))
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

    /// What put.io answers about the ID of a file that left this folder, without anything that
    /// names an item.
    pub fn answer(&mut self, id: FileId, folder: FileId) -> io::Result<String> {
        Ok(match self.read(async |client| client.file(id).await)? {
            Ok(file) if file.id != id => "another item".into(),
            Ok(file) if file.parent == Some(folder) => "the file, still in its folder".into(),
            Ok(file) if file.parent.is_none() => "the file, without a folder".into(),
            Ok(_) => "the file, in another folder".into(),
            Err(error) => {
                let code = error.code.map_or("none".into(), |code| format!("{code:?}"));
                format!("an error. {error} Code: {code}")
            }
        })
    }

    pub fn create_folder(&mut self, parent: FileId, name: &str) -> Result<File, Trouble> {
        self.change(async |client| client.create_folder(parent, name).await)
    }

    pub fn upload(&mut self, folder: FileId, name: &str, bytes: Vec<u8>) -> Result<(), Trouble> {
        let size = bytes.len() as u64;
        let upload = self.change(async |client| client.create_upload(name, folder, size).await)?;
        self.send(&upload, bytes)
    }

    /// Upload over a file. `check` runs after everything else and right before the only request
    /// that can delete something.
    pub fn overwrite(
        &mut self,
        folder: FileId,
        name: &str,
        bytes: Vec<u8>,
        check: impl FnOnce(&mut Self) -> io::Result<()>,
    ) -> Result<(), Trouble> {
        let size = bytes.len() as u64;
        let upload =
            self.change(async |client| client.create_overwrite(name, folder, size).await)?;
        check(self).map_err(|error| Trouble::Refused(error.to_string()))?;
        self.send(&upload, bytes)
    }

    fn send(&mut self, upload: &Upload, bytes: Vec<u8>) -> Result<(), Trouble> {
        match self.change(async |client| client.append(upload, 0, bytes).await)? {
            Append::File(..) => Ok(()),
            _ => Err(Trouble::Unclear("put.io reported no new file.".into())),
        }
    }

    /// Rename one item. `check` runs right before the only request.
    pub fn rename(
        &mut self,
        id: FileId,
        name: &str,
        check: impl FnOnce(&mut Self) -> io::Result<()>,
    ) -> Result<(), Trouble> {
        check(self).map_err(|error| Trouble::Refused(error.to_string()))?;
        self.change(async |client| client.rename(id, name).await)
    }

    /// Move one item. `check` runs right before the only request.
    pub fn move_file(
        &mut self,
        id: FileId,
        folder: FileId,
        check: impl FnOnce(&mut Self) -> io::Result<()>,
    ) -> Result<(), Trouble> {
        check(self).map_err(|error| Trouble::Refused(error.to_string()))?;
        self.change(async |client| client.move_file(id, folder).await)
    }

    pub fn delete(&mut self, id: u64) -> Result<(), Trouble> {
        self.change(async |client| client.delete_file(FileId::new(id)).await)
    }
}
