use rustix::fs::{CWD, RenameFlags, renameat_with};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::ops::Range;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use toml_edit::Document;

const LIMIT: &str = "download_limit_kib";
const INVALID: &str = "Set download_limit_kib to an integer from 1 to 1048576.";
const STALE: &str = "Config changed. Read status and retry.";
const CONFLICT: &str =
    "Concurrent save. Compare config.pending and config.toml before removing config.pending.";
const MAX_CONFIG: u64 = 64 * 1024;

fn read(path: &Path, limit: u64) -> io::Result<String> {
    let mut text = String::new();
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits().cast_signed())
        .open(path)?
        .take(limit + 1);
    file.read_to_string(&mut text)?;
    if file.limit() == 0 {
        return Err(io::Error::other("Profile file exceeds the size limit."));
    }
    Ok(text)
}

fn write_new(path: &Path, text: &str) -> io::Result<()> {
    let mut file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(text.as_bytes())?;
    file.sync_all()
}

fn parse(text: &str) -> io::Result<(u32, Range<usize>)> {
    let doc =
        Document::parse(text).map_err(|_| io::Error::other("Fix TOML syntax in config.toml."))?;
    if doc.len() != 1 {
        return Err(io::Error::other(
            "Keep only download_limit_kib in config.toml.",
        ));
    }
    let invalid = || io::Error::other(INVALID);
    let field = doc.get(LIMIT).ok_or_else(invalid)?;
    let kib = field
        .as_integer()
        .filter(|n| (1..=1_048_576).contains(n))
        .ok_or_else(invalid)?;
    Ok((
        u32::try_from(kib).map_err(|_| invalid())?,
        field.span().ok_or_else(invalid)?,
    ))
}

pub struct Profile {
    root: PathBuf,
    _lock: File,
    active: String,
    revision: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SavePhase {
    Staged,
    Checked,
    Exchanged,
}

impl Profile {
    pub fn open(root: &Path) -> io::Result<Self> {
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits().cast_signed())
            .mode(0o600)
            .open(root.join("owner.lock"))?;
        lock.try_lock().map_err(|error| match error {
            std::fs::TryLockError::WouldBlock => {
                io::Error::other("Profile already owned. Use status.")
            }
            std::fs::TryLockError::Error(error) => error,
        })?;
        let (revision, active) = match read(&root.join("sync.db"), MAX_CONFIG + 32) {
            Ok(record) => {
                let (revision, active) = record
                    .split_once('\n')
                    .ok_or_else(|| io::Error::other("Invalid checkpoint."))?;
                parse(active)?;
                (
                    revision.parse().map_err(io::Error::other)?,
                    active.to_owned(),
                )
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => (0, String::new()),
            Err(error) => return Err(error),
        };
        let mut profile = Self {
            root: root.to_owned(),
            _lock: lock,
            active,
            revision,
        };
        let pending = root.join("config.pending");
        if pending.try_exists()? {
            if profile.config()? != profile.active && read(&pending, MAX_CONFIG)? != profile.active
            {
                return Err(io::Error::other(CONFLICT));
            }
            fs::remove_file(pending)?;
        }
        if profile.revision == 0 {
            profile.refresh()?;
        }
        Ok(profile)
    }

    fn config(&self) -> io::Result<String> {
        read(&self.root.join("config.toml"), MAX_CONFIG)
    }

    pub fn current(&self) -> io::Result<(u64, u32)> {
        Ok((self.revision, parse(&self.active)?.0))
    }

    pub fn refresh(&mut self) -> io::Result<()> {
        if self.root.join("config.pending").try_exists()? {
            return Err(io::Error::other(CONFLICT));
        }
        let text = self.config()?;
        if self.revision != 0 && text == self.active {
            return Ok(());
        }
        parse(&text)?;
        let revision = self
            .revision
            .checked_add(1)
            .ok_or_else(|| io::Error::other("Revision exhausted."))?;
        let temp = self.root.join("sync.db.new");
        if temp.try_exists()? {
            fs::remove_file(&temp)?;
        }
        write_new(&temp, &format!("{revision}\n{text}"))?;
        fs::rename(&temp, self.root.join("sync.db"))?;
        File::open(&self.root)?.sync_all()?;
        self.active = text;
        self.revision = revision;
        Ok(())
    }

    pub fn set_limit(
        &mut self,
        revision: u64,
        kib: u32,
        mut observe: impl FnMut(SavePhase) -> io::Result<()>,
    ) -> io::Result<()> {
        self.refresh()?;
        if revision != self.revision {
            return Err(io::Error::other(STALE));
        }
        let mut next = self.active.clone();
        next.replace_range(parse(&self.active)?.1, &kib.to_string());
        if next == self.active {
            return Ok(());
        }
        parse(&next)?;
        if next.len() > MAX_CONFIG as usize {
            return Err(io::Error::other("Reduce config.toml to 64 KiB."));
        }
        let pending = self.root.join("config.pending");
        let path = self.root.join("config.toml");
        write_new(&pending, &next)?;
        observe(SavePhase::Staged)?;
        if self.config()? != self.active {
            fs::remove_file(pending)?;
            return Err(io::Error::other(STALE));
        }
        observe(SavePhase::Checked)?;
        renameat_with(CWD, &pending, CWD, &path, RenameFlags::EXCHANGE)?;
        File::open(&self.root)?.sync_all()?;
        observe(SavePhase::Exchanged)?;
        if read(&pending, MAX_CONFIG)? != self.active {
            return Err(io::Error::other(CONFLICT));
        }
        fs::remove_file(pending)?;
        self.refresh()?;
        if self.active != next {
            return Err(io::Error::other(STALE));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::SavePhase::{Checked, Exchanged, Staged};
    use super::*;

    #[test]
    fn editor_and_process_exit_at_each_save_boundary() -> io::Result<()> {
        let points = [Some(Staged), Some(Checked), Some(Exchanged), None];
        for edit in points {
            for crash in points {
                let dir = tempfile::tempdir()?;
                let path = dir.path().join("config.toml");
                let pending = dir.path().join("config.pending");
                let original = "download_limit_kib = 1\n";
                let manual = "download_limit_kib = 2\n";
                let proposed = "download_limit_kib = 3\n";
                fs::write(&path, original)?;
                let mut profile = Profile::open(dir.path())?;
                let mut edited = false;
                let mut exchanged = false;
                let result = profile.set_limit(1, 3, |phase| {
                    exchanged |= phase == Exchanged;
                    if edit == Some(phase) {
                        let replacement = dir.path().join("editor");
                        fs::write(&replacement, manual)?;
                        fs::rename(replacement, &path)?;
                        edited = true;
                    }
                    if crash == Some(phase) {
                        return Err(io::Error::other("process exit"));
                    }
                    Ok(())
                });
                drop(profile);
                assert_eq!(
                    result.is_ok(),
                    edit.is_none() && crash.is_none(),
                    "{edit:?} {crash:?}"
                );
                let recovered = Profile::open(dir.path());
                let current = fs::read_to_string(&path)?;
                if edited && edit == Some(Checked) && exchanged {
                    assert!(recovered.is_err());
                    assert_eq!(current, proposed);
                    assert_eq!(fs::read_to_string(&pending)?, manual);
                } else if edited {
                    assert_eq!(current, manual);
                    if let Ok(mut profile) = recovered {
                        profile.refresh()?;
                        assert_eq!(profile.current()?, (2, 2));
                    } else {
                        assert_eq!(fs::read_to_string(&pending)?, proposed);
                    }
                } else {
                    let mut profile = recovered?;
                    profile.refresh()?;
                    assert_eq!(current, if exchanged { proposed } else { original });
                    assert_eq!(profile.current()?, if exchanged { (2, 3) } else { (1, 1) });
                    assert!(!pending.try_exists()?);
                }
            }
        }
        Ok(())
    }
}
