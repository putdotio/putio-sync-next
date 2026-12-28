//! Edits of `config.toml` by the user. Sync works with the last settings that it took.

use super::{CONFLICT, Profile, SettingsRead, parse};
use crate::folders::{self, Accounts, Forbidden};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use std::{fs, io};

const EVERY: Duration = Duration::from_secs(1);
/// How long to wait after an edit could not be read or saved.
const AGAIN: Duration = Duration::from_secs(10);

/// This is the only place that says how to continue with folder changes.
const FOLDERS: &str = "config.toml has folder changes. Sync keeps the old settings until you run \"putio-sync apply\".";

/// The inode, size and times of a file.
type Stamp = Option<(u64, u64, [i64; 4])>;

pub(super) struct Edits {
    files: [PathBuf; 2],
    seen: [Stamp; 2],
    /// Whether an edit was read after two looks agreed.
    read: bool,
    next: Instant,
    /// Why the last edit could not be read or saved, and when to try again.
    failed: Option<(String, Instant)>,
    pending: Option<SettingsRead>,
}

impl Edits {
    pub(super) fn new(root: &Path) -> Self {
        Self {
            files: ["config.toml", "config.pending"].map(|name| root.join(name)),
            seen: [None; 2],
            read: false,
            next: Instant::now(),
            failed: None,
            pending: None,
        }
    }

    /// Whether the files changed and then stayed the same between two looks, or a failed read
    /// or save has waited long enough.
    fn settled(&mut self) -> bool {
        let now = [stamp(&self.files[0]), stamp(&self.files[1])];
        if now != self.seen {
            (self.seen, self.read) = (now, false);
            self.failed = None;
            return false;
        }
        let again = self.failed.as_ref();
        let again = again.is_some_and(|(_, at)| *at <= Instant::now());
        !std::mem::replace(&mut self.read, true) || again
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

/// The system could not read the settings now. The files can stay the same until it can.
#[derive(Debug)]
struct Unread;

impl std::fmt::Display for Unread {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Sync cannot read config.toml at the moment and keeps the old settings. It tries again by itself.")
    }
}

impl std::error::Error for Unread {}

fn unread(error: io::Error) -> io::Error {
    match error.raw_os_error() {
        Some(_) => io::Error::new(error.kind(), Unread),
        None => error,
    }
}

/// What helps when Sync cannot write below this folder.
fn help(root: &Path, error: &io::Error) -> String {
    let root = root.display();
    match error.kind() {
        io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded => {
            format!("Free up space on the drive with \"{root}\".")
        }
        io::ErrorKind::PermissionDenied | io::ErrorKind::ReadOnlyFilesystem => {
            format!("Restore write access to \"{root}\".")
        }
        _ if error.raw_os_error().is_none() => error.to_string(),
        _ => format!("Check the folder \"{root}\" and its drive."),
    }
}

/// The edit itself is fine, but the private folder of Sync is not.
fn unsaved(root: &Path, error: &io::Error) -> String {
    let help = help(root, error);
    format!("Sync cannot save your change of config.toml and keeps the old settings. {help}")
}

/// Say what helps after a system error. Every other error has its own text.
pub(crate) fn unwritten(what: &str, root: &Path, error: io::Error) -> io::Error {
    if error.raw_os_error().is_none() {
        return error;
    }
    let text = format!("Sync cannot {what}. {}", help(root, &error));
    io::Error::new(error.kind(), text)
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
            if self.revision != revision || self.edits.pending.is_some() {
                return None;
            }
        }
        Some(self.edits.next.saturating_duration_since(now))
    }

    /// Take an edit now, unless it changes folder pairs or is unusable. The error says why the
    /// settings in use stay.
    pub fn refresh(&mut self) -> io::Result<()> {
        self.edits.pending = None;
        let edit = self.edit();
        self.edits.failed = match &edit {
            Err(error) if error.get_ref().is_some_and(|error| error.is::<Unread>()) => {
                Some((error.to_string(), Instant::now() + AGAIN))
            }
            _ => None,
        };
        let Some((text, filters)) = edit? else {
            return Ok(());
        };
        let saved = match filters {
            true => self.return_changed(&text),
            false => Ok(()),
        };
        let saved = saved.and_then(|()| self.commit(text, self.bindings.clone()));
        saved.map_err(|error| {
            let text = unsaved(&self.root, &error);
            self.edits.failed = Some((text.clone(), Instant::now() + AGAIN));
            let kind = error.kind();
            self.edits.pending = error.downcast::<SettingsRead>().ok();
            io::Error::new(kind, text)
        })
    }

    pub fn pending_edit(&mut self) -> Option<SettingsRead> {
        self.edits.pending.take()
    }

    /// Why the file is not in use, without taking an edit.
    pub fn unused(&self) -> Option<String> {
        match self.edit() {
            Err(error) => Some(error.to_string()),
            Ok(None) => None,
            Ok(Some(_)) => self.edits.failed.as_ref().map(|(text, _)| text.clone()),
        }
    }

    /// The text that Sync can take, and whether it changes more than the global limit.
    fn edit(&self) -> io::Result<Option<(String, bool)>> {
        if self
            .root
            .join("config.pending")
            .try_exists()
            .map_err(unread)?
        {
            return Err(io::Error::other(CONFLICT));
        }
        let text = self.config().map_err(|error| match error.kind() {
            io::ErrorKind::NotFound => {
                let text = "config.toml is missing. Sync keeps the old settings. Run \"putio-sync apply\" to write it back.";
                io::Error::new(error.kind(), text)
            }
            _ if error.raw_os_error().is_some() => unread(error),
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_retry_ends_when_nothing_waits() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let config = dir.path().join("config.toml");
        for text in [Some("download_limit_kib = 1\n"), Some("broken"), None] {
            fs::write(&config, "download_limit_kib = 1\n")?;
            let mut profile = Profile::open(dir.path())?;
            match text {
                Some(text) => fs::write(&config, text)?,
                None => fs::remove_file(&config)?,
            }
            profile.edits.settled();
            profile.edits.settled();
            assert!(!profile.edits.settled());
            profile.edits.failed = Some((String::new(), Instant::now()));
            assert!(profile.edits.settled());
            let _ = profile.refresh();
            assert!(!profile.edits.settled(), "{text:?}");
        }
        Ok(())
    }
}
