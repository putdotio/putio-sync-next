use super::*;
use rustix::fs::{AtFlags, FileType, renameat, statat, unlinkat};
use std::os::fd::{AsFd, BorrowedFd};

/// Keep every name in a pinned open relative to the directory verified with owner.lock.
/// Ordinary opens and later settings changes still resolve the named profile.
pub(super) struct ConfigFiles<'a> {
    root: &'a Path,
    directory: Option<&'a File>,
}

impl<'a> ConfigFiles<'a> {
    pub(super) fn new(root: &'a Path, directory: Option<&'a File>) -> Self {
        Self { root, directory }
    }

    fn base(&self) -> BorrowedFd<'_> {
        self.directory.map_or(CWD, AsFd::as_fd)
    }

    fn path(&self, name: &str) -> PathBuf {
        match self.directory {
            Some(_) => PathBuf::from(name),
            None => self.root.join(name),
        }
    }

    pub(super) fn read(&self, name: &str, limit: u64) -> io::Result<String> {
        let path = self.root.join(name);
        let Some(dir) = self.directory else {
            return read(&path, limit);
        };
        if let Ok(entry) = statat(dir, name, AtFlags::SYMLINK_NOFOLLOW)
            && FileType::from_raw_mode(entry.st_mode) != FileType::RegularFile
        {
            return Err(occupied(&path));
        }
        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
        let file = File::from(openat(dir, name, flags, Mode::empty())?);
        if !file.metadata()?.is_file() {
            return Err(occupied(&path));
        }
        read_text(file, limit)
    }

    pub(super) fn config(&self) -> io::Result<String> {
        self.read("config.toml", MAX_CONFIG)
            .map_err(|error| match error.kind() {
                io::ErrorKind::NotFound => missing(),
                _ => error,
            })
    }

    fn exists(&self, name: &str) -> io::Result<bool> {
        match statat(self.base(), self.path(name), AtFlags::SYMLINK_NOFOLLOW) {
            Ok(_) => Ok(true),
            Err(rustix::io::Errno::NOENT) => Ok(false),
            Err(error) => Err(error.into()),
        }
    }

    pub(super) fn pending(&self) -> io::Result<bool> {
        match self.directory {
            Some(_) => self.exists("config.pending"),
            None => self.root.join("config.pending").try_exists(),
        }
    }

    pub(super) fn pending_inode(&self) -> io::Result<u64> {
        Ok(statat(
            self.base(),
            self.path("config.pending"),
            AtFlags::SYMLINK_NOFOLLOW,
        )?
        .st_ino)
    }

    pub(super) fn remove(&self, name: &str) -> io::Result<()> {
        Ok(unlinkat(self.base(), self.path(name), AtFlags::empty())?)
    }

    fn stage(&self, name: &str, text: &str) -> io::Result<()> {
        let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC;
        let file = openat(self.base(), self.path(name), flags, Mode::RUSR | Mode::WUSR)?;
        write_synced(&File::from(file), text)
    }

    pub(super) fn sync(&self) -> io::Result<()> {
        match self.directory {
            Some(dir) => dir.sync_all(),
            None => File::open(self.root)?.sync_all(),
        }
    }

    pub(super) fn start_new(&self, lock: &File) -> io::Result<()> {
        if self.exists("config.new")? {
            self.remove("config.new")?;
        }
        if self.exists("config.toml")? {
            return Ok(());
        }
        if lock.metadata()?.len() != 0
            || self.exists("runtime.sqlite")?
            || self.exists("config.pending")?
        {
            return Err(missing());
        }
        self.stage("config.new", DEFAULT_CONFIG)?;
        renameat_with(
            self.base(),
            self.path("config.new"),
            self.base(),
            self.path("config.toml"),
            RenameFlags::NOREPLACE,
        )?;
        self.sync()
    }

    pub(super) fn checkpoint(&self, record: &str) -> io::Result<()> {
        let Some(dir) = self.directory else {
            return replace(self.root, "sync.db", record);
        };
        if self.exists("sync.db.new")? {
            self.remove("sync.db.new")?;
        }
        self.stage("sync.db.new", record)?;
        renameat(dir, "sync.db.new", dir, "sync.db")?;
        dir.sync_all()
    }
}
