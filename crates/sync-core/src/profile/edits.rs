//! Edits of `config.toml` by the user. Sync works with the last settings that it took.

use super::{CONFLICT, Profile, parse};
use crate::folders::{self, Accounts, Forbidden};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use std::{fs, io};

const EVERY: Duration = Duration::from_secs(1);

/// This is the only place that says how to continue with folder changes.
const FOLDERS: &str = "config.toml has folder changes. Sync does not use them and keeps the old settings. Undo them, then use \"putio-sync add\" or \"putio-sync remove\".";

/// The inode, size and times of a file.
type Stamp = Option<(u64, u64, [i64; 4])>;

pub(super) struct Edits {
    files: [PathBuf; 2],
    seen: [Stamp; 2],
    /// Whether an edit was read after two looks agreed.
    read: bool,
    next: Instant,
}

impl Edits {
    pub(super) fn new(root: &Path) -> Self {
        Self {
            files: ["config.toml", "config.pending"].map(|name| root.join(name)),
            seen: [None; 2],
            read: false,
            next: Instant::now(),
        }
    }

    /// Whether the files changed and then stayed the same between two looks.
    fn settled(&mut self) -> bool {
        let now = [stamp(&self.files[0]), stamp(&self.files[1])];
        if now != self.seen {
            (self.seen, self.read) = (now, false);
            return false;
        }
        !std::mem::replace(&mut self.read, true)
    }
}

fn stamp(path: &Path) -> Stamp {
    let file = fs::symlink_metadata(path).ok()?;
    let times = [
        file.mtime(),
        file.mtime_nsec(),
        file.ctime(),
        file.ctime_nsec(),
    ];
    Some((file.ino(), file.len(), times))
}

/// Everything about the folder pairs that only the user can change.
fn places(accounts: &Accounts) -> Vec<(u64, &str, &Path, u64, folders::Mode)> {
    let pairs = accounts.iter().flat_map(|(account, settings)| {
        let pairs = settings.pairs.iter();
        pairs.map(|(name, pair)| {
            let local = pair.local.as_path();
            (*account, name.as_str(), local, pair.remote, pair.mode)
        })
    });
    pairs.collect()
}

fn unusable(reason: &io::Error) -> io::Error {
    let text = format!("Sync cannot use config.toml and keeps the old settings. {reason}");
    io::Error::new(reason.kind(), text)
}

impl Profile {
    /// Take an edit that two looks in a row find, because an editor can save in several steps.
    /// Return how long to wait before the next look, or `None` after a change of the settings.
    pub fn watch(&mut self) -> Option<Duration> {
        let now = Instant::now();
        if now >= self.edits.next {
            self.edits.next = now + EVERY;
            let revision = self.revision;
            if self.edits.settled() {
                // Each status says what is wrong.
                let _ = self.refresh();
            }
            if self.revision != revision {
                return None;
            }
        }
        Some(self.edits.next.saturating_duration_since(now))
    }

    /// Take an edit now, unless it changes folder pairs or is unusable. The error says why the
    /// settings in use stay.
    pub fn refresh(&mut self) -> io::Result<()> {
        let Some((text, filters)) = self.edit()? else {
            return Ok(());
        };
        if filters {
            self.return_files()?;
        }
        self.commit(text, self.bindings.clone())
    }

    /// Why the file is not in use, without taking an edit.
    pub fn unused(&self) -> Option<String> {
        self.edit().err().map(|error| error.to_string())
    }

    /// The text that Sync can take, and whether it changes more than the global limit.
    fn edit(&self) -> io::Result<Option<(String, bool)>> {
        if self.root.join("config.pending").try_exists()? {
            return Err(io::Error::other(CONFLICT));
        }
        let text = self.config().map_err(|error| match error.kind() {
            io::ErrorKind::NotFound => {
                let path = self.root.join("config.toml");
                let path = path.display();
                let text = format!(
                    "config.toml is missing. Sync keeps the old settings. Put the file back at \"{path}\". Without a copy, write it again from the list of \"putio-sync folders\"."
                );
                io::Error::new(error.kind(), text)
            }
            _ => unusable(&error),
        })?;
        if text == self.active {
            return Ok(None);
        }
        let accounts = parse(&text).map_err(|error| unusable(&error))?.2;
        let previous = parse(&self.active)?.2;
        if places(&accounts) != places(&previous) {
            let error = io::Error::other(FOLDERS);
            return Err(folders::forbid(Forbidden::SettingsChanged, error));
        }
        Ok(Some((text, accounts != previous)))
    }
}
