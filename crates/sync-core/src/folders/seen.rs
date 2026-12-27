use super::local::{Outcome, Stamp, TICK, capture, read_through};
use crate::planner::{Receipt, Verified};
use rustix::fs::{AtFlags, fstat, statat};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fs::File;
use std::io;
use std::os::unix::fs::MetadataExt;

/// A volume and an inode.
type Key = (u64, u64);

/// The bytes of one open file, and what the file looked like while they were read.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Reading {
    key: Key,
    pub stamp: Stamp,
    pub content: Verified,
}

impl Reading {
    pub(crate) fn receipt(&self) -> Receipt {
        Receipt {
            identity: self.key.1,
            content: self.content,
        }
    }

    /// Whether this file still has the inode, size and times that it had when it was read.
    pub(crate) fn describes(&self, dir: &File, name: &str) -> io::Result<bool> {
        Ok(look(dir, name)? == Some((self.key, self.stamp)))
    }

    /// Read a file from its first byte. `None` means that it changed meanwhile.
    pub(crate) fn of(file: &mut File, cancelled: impl Fn() -> bool) -> io::Result<Option<Self>> {
        let Some(stamp) = Stamp::of(&fstat(&*file)?) else {
            return Ok(None);
        };
        let meta = file.metadata()?;
        match read_through(file, &stamp, cancelled)? {
            Outcome::Read(content) => Ok(Some(Self {
                key: (meta.dev(), meta.ino()),
                stamp,
                content,
            })),
            Outcome::Cancelled => Err(io::ErrorKind::Interrupted.into()),
            Outcome::Changed | Outcome::Unreadable => Ok(None),
        }
    }
}

/// Files whose bytes were read before. A file with another stamp is read again.
#[derive(Default)]
pub(crate) struct Seen(RefCell<Readings>);

#[derive(Default)]
struct Readings {
    next: u64,
    /// The oldest reading leaves first.
    readings: BTreeMap<Key, (u64, Reading)>,
}

fn look(dir: &File, name: &str) -> io::Result<Option<(Key, Stamp)>> {
    let stat = match statat(dir, name, AtFlags::SYMLINK_NOFOLLOW) {
        Err(rustix::io::Errno::NOENT) => return Ok(None),
        result => result?,
    };
    let device = dir.metadata()?.dev();
    #[allow(clippy::unnecessary_cast, clippy::cast_sign_loss)]
    let same = stat.st_dev as u64 == device;
    let stamp = Stamp::of(&stat).filter(|_| same);
    Ok(stamp.map(|stamp| ((device, stat.st_ino), stamp)))
}

impl Seen {
    pub(crate) const CAPACITY: usize = 1024;

    pub(crate) fn identity(dir: &File, name: &str) -> io::Result<Option<(u64, u64, Stamp)>> {
        Ok(look(dir, name)?.map(|((device, inode), stamp)| (device, inode, stamp)))
    }

    pub(crate) fn learn(&self, reading: Reading) {
        let mut seen = self.0.borrow_mut();
        let next = seen.next;
        seen.next += 1;
        seen.readings.insert(reading.key, (next, reading));
        if seen.readings.len() > Self::CAPACITY {
            let oldest = seen.readings.iter().min_by_key(|(_, (at, _))| *at);
            if let Some(key) = oldest.map(|(key, _)| *key) {
                seen.readings.remove(&key);
            }
        }
    }

    pub(crate) fn reading(&self, dir: &File, name: &str) -> io::Result<Option<Reading>> {
        let Some((key, stamp)) = look(dir, name)? else {
            return Ok(None);
        };
        let seen = self
            .0
            .borrow()
            .readings
            .get(&key)
            .map(|(_, reading)| *reading);
        Ok(seen.filter(|reading| reading.stamp == stamp))
    }

    /// Whether a receipt of this file needs all its bytes first.
    pub(crate) fn unread(&self, dir: &File, name: &str) -> io::Result<bool> {
        Ok(look(dir, name)?.is_some() && self.reading(dir, name)?.is_none())
    }

    /// What is known about a file, without reading it. A file that was not read yet is an error.
    pub(crate) fn known(&self, dir: &File, name: &str) -> io::Result<Option<Receipt>> {
        if let Some(reading) = self.reading(dir, name)? {
            return Ok(Some(reading.receipt()));
        }
        match statat(dir, name, AtFlags::SYMLINK_NOFOLLOW) {
            Err(rustix::io::Errno::NOENT) => Ok(None),
            Err(error) => Err(error.into()),
            Ok(_) => Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "A local file changed. Wait until Sync has read it.",
            )),
        }
    }

    /// Use a saved digest, as long as the file keeps the stamp that belongs to it.
    pub(crate) fn recall(
        &self,
        dir: &File,
        name: &str,
        saved: impl FnOnce(u64) -> io::Result<Option<(Stamp, Verified)>>,
    ) -> io::Result<()> {
        if self.reading(dir, name)?.is_none()
            && let Some((key, stamp)) = look(dir, name)?
            && let Some((at, content)) = saved(key.1)?
            && at == stamp
        {
            self.learn(Reading {
                key,
                stamp,
                content,
            });
        }
        Ok(())
    }

    pub(crate) fn receipt(&self, dir: &File, name: &str) -> io::Result<Option<Receipt>> {
        if let Some(reading) = self.reading(dir, name)? {
            return Ok(Some(reading.receipt()));
        }
        let mut before = look(dir, name)?;
        if let Some((_, stamp)) = before {
            let wait = stamp.unsettled();
            if wait <= TICK {
                std::thread::sleep(wait);
                before = look(dir, name)?;
            }
        }
        let before = before.filter(|(_, stamp)| stamp.unsettled().is_zero());
        let receipt = capture(dir, name, 0, &mut [])?;
        if let (Some((key, stamp)), Some(found)) = (before, receipt)
            && key.1 == found.identity
            && look(dir, name)? == before
        {
            self.learn(Reading {
                key,
                stamp,
                content: found.content,
            });
        }
        Ok(receipt)
    }

    /// Moving a file changes its stamp but not its bytes.
    pub(crate) fn moved(&self, dir: &File, name: &str) -> io::Result<()> {
        if let Some((key, stamp)) = look(dir, name)?
            && let Some((_, reading)) = self.0.borrow_mut().readings.get_mut(&key)
            && (reading.stamp.size, reading.stamp.modified) == (stamp.size, stamp.modified)
        {
            reading.stamp = stamp;
        }
        Ok(())
    }
}

#[test]
fn an_edit_that_restores_the_modified_time_is_read_again() -> io::Result<()> {
    let temp = tempfile::tempdir()?;
    let (path, dir) = (temp.path().join("film"), File::open(temp.path())?);
    std::fs::write(&path, b"old")?;
    let seen = Seen::default();
    let content = |name| -> io::Result<_> { Ok(seen.receipt(&dir, name)?.map(|r| r.content)) };
    assert_eq!(content("film")?, Some(Verified::of(b"old")));
    let modified = path.metadata()?.modified()?;
    std::fs::write(&path, b"new")?;
    File::options()
        .write(true)
        .open(&path)?
        .set_modified(modified)?;
    assert_eq!(path.metadata()?.modified()?, modified);
    assert_eq!(content("film")?, Some(Verified::of(b"new")));
    Ok(())
}

#[test]
fn an_edit_during_a_move_is_read_again() -> io::Result<()> {
    let temp = tempfile::tempdir()?;
    let (path, dir) = (temp.path().join("film"), File::open(temp.path())?);
    for (edit, known) in [(None, true), (Some(b"new"), false)] {
        std::fs::write(&path, b"old")?;
        let seen = Seen::default();
        while seen.reading(&dir, "film")?.is_none() {
            seen.receipt(&dir, "film")?;
        }
        if let Some(bytes) = edit {
            std::fs::write(&path, bytes)?;
        }
        std::fs::rename(&path, temp.path().join("moved"))?;
        seen.moved(&dir, "moved")?;
        assert_eq!(seen.reading(&dir, "moved")?.is_some(), known);
    }
    Ok(())
}

#[test]
fn a_full_cache_keeps_the_latest_readings() -> io::Result<()> {
    let temp = tempfile::tempdir()?;
    let dir = File::open(temp.path())?;
    let seen = Seen::default();
    let mut readings = Vec::new();
    for name in ["first", "second"] {
        let path = temp.path().join(name);
        std::fs::write(&path, name)?;
        readings.push(Reading::of(&mut File::open(path)?, || false)?.expect("a reading"));
    }
    for inode in 0..Seen::CAPACITY as u64 - 1 {
        seen.learn(Reading {
            key: (0, inode),
            ..readings[0]
        });
    }
    for reading in readings {
        seen.learn(reading);
    }
    assert!(seen.reading(&dir, "first")?.is_some());
    assert!(seen.reading(&dir, "second")?.is_some());
    assert_eq!(seen.0.borrow().readings.len(), Seen::CAPACITY);
    Ok(())
}
