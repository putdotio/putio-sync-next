use super::{Directory, Operation, Poll, Profile, Unpublished, stale};
use crate::folders::{Forbidden, Staging, forbid, known};
use rustix::fs::{AtFlags, FileType, Stat, statat, unlinkat};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

#[cfg(test)]
pub(super) mod volume;

fn profile_device(owner: &File) -> io::Result<u64> {
    let device = owner.metadata()?.dev();
    #[cfg(test)]
    if volume::OTHER_DEVICE.get() {
        return Ok(!device);
    }
    Ok(device)
}

impl Profile {
    fn staging_root(&self, op: &Operation) -> io::Result<File> {
        let settings = Self::saved_settings(&self.active, op.directory.account)?;
        let dir = op.destination(&self.root, &self.bindings, &settings)?;
        let Some(folder) = &op.subfolder else {
            return Ok(dir);
        };
        let mut root = op.directory.clone();
        root.parent = folder.root;
        self.bindings
            .recovery_root(&self.root, &settings, &root, &folder.root_identity)
    }

    pub(super) fn prepare_scratch(&mut self, op: &mut Operation, dir: &File) -> io::Result<File> {
        let owner = self.journal.scratch(&self.root)?;
        if dir.metadata()?.dev() == profile_device(&owner)? {
            return Ok(owner);
        }
        let root = self.staging_root(op)?;
        let mut bindings = self.bindings.clone();
        let staging = bindings.staging(&op.directory, &root, &owner)?;
        let scratch = staging.open(&root, &owner)?;
        if bindings != self.bindings {
            self.persist(self.revision, &self.active, &bindings, None)?;
            self.bindings = bindings;
            self.discard_previews();
        }
        op.staging = Some(staging);
        Ok(scratch)
    }

    /// Bytes that this request already saved.
    pub(super) fn staged_bytes(&self, op: &Operation) -> io::Result<u64> {
        match statat(self.scratch(op)?, op.stage(), AtFlags::SYMLINK_NOFOLLOW) {
            Err(rustix::io::Errno::NOENT) => Ok(0),
            entry => u64::try_from(entry?.st_size).map_err(io::Error::other),
        }
    }

    /// Check that the missing bytes of this request fit next to those of the running downloads.
    /// Waiting requests reserve nothing, so they never block each other. Each of them checks its
    /// space again before it starts.
    pub(super) fn check_space(
        &self,
        op: &Operation,
        scratch: &File,
        prefix: u64,
    ) -> io::Result<()> {
        let staged = |other: &Operation| self.staged_bytes(other).unwrap_or(0);
        let running = self.running.requests();
        if self.journal.fits(op, scratch, prefix, running, staged)? {
            return Ok(());
        }
        let settings = Self::saved_settings(&self.active, op.directory.account)?;
        let pair = settings.pairs.get(&op.directory.pair).ok_or_else(stale)?;
        let folder = pair.local.display();
        Err(io::Error::new(
            io::ErrorKind::StorageFull,
            format!("Free up space on the drive with {folder}."),
        ))
    }

    pub(super) fn scratch(&self, op: &Operation) -> io::Result<File> {
        let owner = self.journal.scratch(&self.root)?;
        match &op.staging {
            Some(staging) => staging.open(&self.staging_root(op)?, &owner),
            None => Ok(owner),
        }
    }

    /// Check that downloads of a new pair can have a private folder on another drive. A copied
    /// folder brings the one of its original, and Sync never uses or deletes that.
    pub(in crate::profile) fn check_copy(&self, account: u64, local: &Path) -> io::Result<()> {
        let Some((marker, _, dir)) = known(local, &self.root)? else {
            return Ok(());
        };
        let apart = dir.metadata()?.dev() != profile_device(&self.journal.scratch(&self.root)?)?;
        let mut ours = false;
        for left in &self.left {
            ours |= left.fits(account, local, &self.root)?;
        }
        match Staging::in_the_way(&dir, &marker)? {
            Some(name)
                if apart
                    && !ours
                    && !self.bindings.owns(account, &dir, &File::open(&self.root)?) =>
            {
                let error = io::Error::other(format!("Move {name} outside the paired folder."));
                Err(forbid(Forbidden::Copied(name.into()), error))
            }
            _ => Ok(()),
        }
    }

    /// The paired folder of a request after its pair got another name or was removed.
    pub(super) fn known_root(
        &self,
        directory: &Directory,
        identity: &[u8],
    ) -> io::Result<Option<(File, PathBuf)>> {
        let (account, marker) = (directory.account, directory.root_marker.as_str());
        let accounts = crate::profile::parse(&self.active)?.2;
        let key = (account, marker, identity);
        if let Some(root) = self.bindings.same_root(&self.root, &accounts, key)? {
            return Ok(Some(root));
        }
        for left in &self.left {
            if left.is(account, marker, identity)? {
                return Ok(Some((left.open(&self.root)?, left.local.clone())));
            }
        }
        Ok(None)
    }

    /// The private folder of a request, even if the pair is paused or the folder of its
    /// file is gone. `None` means that
    /// the private folder was removed from a connected drive.
    pub(super) fn private_folder(&self, op: &Operation) -> io::Result<Option<File>> {
        let owner = self.journal.scratch(&self.root)?;
        let Some(staging) = &op.staging else {
            return Ok(Some(owner));
        };
        let (directory, identity) = op.root();
        let settings = Self::saved_settings(&self.active, directory.account)?;
        let recorded = self
            .bindings
            .recorded_root(&self.root, &settings, &directory, identity);
        let root = match recorded {
            Err(error) => self.known_root(&directory, identity)?.ok_or(error)?.0,
            root => root?,
        };
        if !staging.present(&root, &owner)? {
            return Ok(None);
        }
        staging.open(&root, &owner).map(Some)
    }

    /// Look at a staged file without reading it. An error means that its drive or private folder
    /// is out of reach. A drive can disappear at any moment, so a missing file is checked twice.
    pub(super) fn find_stage(&self, op: &Operation) -> io::Result<Option<(File, Option<Stat>)>> {
        let look = || {
            let Some(folder) = self.private_folder(op)? else {
                return Ok(None);
            };
            let entry = match statat(&folder, op.stage(), AtFlags::SYMLINK_NOFOLLOW) {
                Err(rustix::io::Errno::NOENT) => None,
                entry => Some(entry?),
            };
            Ok(Some((folder, entry)))
        };
        match look()? {
            Some((folder, Some(entry))) => Ok(Some((folder, Some(entry)))),
            _ => look(),
        }
    }

    /// Delete the staged file of a dropped request, unless another file has its name.
    pub(super) fn delete_unpublished(&self, op: &Operation) -> io::Result<()> {
        let (Some(kind), Some((folder, Some(entry)))) = (op.unpublished, self.find_stage(op)?)
        else {
            return Ok(());
        };
        let ours = match kind {
            Unpublished::Inode(inode) => entry.st_ino == inode,
            Unpublished::Empty => entry.st_size == 0,
        };
        if ours && FileType::from_raw_mode(entry.st_mode) == FileType::RegularFile {
            unlinkat(&folder, op.stage(), AtFlags::empty())?;
            folder.sync_all()?;
        }
        Ok(())
    }

    pub(super) fn cancellation_scratch(&self, op: &Operation) -> io::Result<Option<File>> {
        let Some(staging) = &op.staging else {
            return self.scratch(op).map(Some);
        };
        if self.bindings.paused(&op.directory) {
            return Ok(None);
        }
        let root = match self.staging_root(op) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            result => result?,
        };
        match staging.open(&root, &self.journal.scratch(&self.root)?) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            result => result.map(Some),
        }
    }

    pub(super) fn check_scratch(&self, op: &Operation) -> io::Result<()> {
        if op.staging.is_some() {
            self.scratch(op)?;
        }
        Ok(())
    }

    pub(super) fn check_install(
        &self,
        op: &Operation,
        scratch: &File,
        poll: &Poll,
    ) -> io::Result<()> {
        if op.staging.is_some() {
            self.check_scratch(op)?;
        } else {
            self.staging_root(op)?;
        }
        if let super::Change::Replace(old) = op.change
            && self.seen.receipt(scratch, &op.backup())? != Some(old)
        {
            return Err(stale());
        }
        op.staged(&self.seen, scratch, poll).map(|_| ())
    }
}

pub(super) type Stream<'a> = dyn FnMut(&Operation, u64, &mut Stage<'_>) -> io::Result<()> + 'a;

struct WriteAndSync {
    write: io::Error,
    sync: io::Error,
}

impl std::fmt::Debug for WriteAndSync {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(self, f)
    }
}

impl std::fmt::Display for WriteAndSync {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Download failed ({}). Could not sync the partial file ({}). Recheck it before resuming.",
            self.write.kind(),
            self.sync.kind()
        )
    }
}

impl std::error::Error for WriteAndSync {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.write)
    }
}

pub(super) fn failed_write(write: io::Error, sync: io::Result<()>) -> io::Error {
    match sync {
        Ok(()) => write,
        Err(sync) => io::Error::new(write.kind(), WriteAndSync { write, sync }),
    }
}

pub struct Stage<'a> {
    file: &'a mut File,
    remaining: u64,
}

impl<'a> Stage<'a> {
    pub(super) fn new(file: &'a mut File, remaining: u64) -> Self {
        Self { file, remaining }
    }
}

impl Read for Stage<'_> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        self.file.read(bytes)
    }
}

impl Seek for Stage<'_> {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        self.file.seek(position)
    }
}

impl Write for Stage<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() as u64 > self.remaining {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let count = self.file.write(&bytes[..bytes.len().min(8192)])?;
        self.remaining -= count as u64;
        Ok(count)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

#[test]
fn stream_failure_survives_a_failed_sync_and_profile_reopen() -> io::Result<()> {
    use super::{Outcome, Source};
    use crate::folders::{Catalog, Entry};
    use putio_sdk::FileId;
    use std::fs;
    use std::os::fd::OwnedFd;
    use std::time::SystemTime;

    let dir = tempfile::tempdir()?;
    let base = dir.path().canonicalize()?;
    let root = base.join("profile");
    let local = base.join("films");
    fs::create_dir(&root)?;
    fs::create_dir(&local)?;
    fs::write(root.join("config.toml"), "download_limit_kib = 100\n")?;
    let mut catalog = Catalog::new(
        7,
        [Entry {
            id: FileId::new(42),
            parent: FileId::ROOT,
            name: "fixture.bin".into(),
            directory: false,
            version: None,
        }],
    )?
    .with_complete_trees(&[FileId::ROOT])?;
    catalog.verify_bytes(42, b"abc")?;
    let mut profile = Profile::open(&root)?;
    let config = format!(
        "download_limit_kib = 100\n[folders.7.pairs.films]\nlocal = {local:?}\nremote = 0\nmode = 'download'\n"
    );
    let token = profile.preview(&catalog, 1, config)?.token.clone();
    profile.apply(&catalog, &token, |_| Ok(()))?;
    let read = || Source::new(catalog.clone(), Default::default());
    let request = profile
        .request_download(&read()?, "films", 42, |_| Ok(()))?
        .expect("a request");
    let error = profile
        .stage_with(
            7,
            &request,
            SystemTime::now(),
            read,
            |_, offset, stage| {
                assert_eq!(offset, 0);
                stage.write_all(b"a")?;
                let (_reader, writer) = io::pipe()?;
                *stage.file = File::from(OwnedFd::from(writer));
                Err(io::ErrorKind::StorageFull.into())
            },
            |_| Ok(()),
        )
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::StorageFull);
    assert!(error.to_string().contains("Could not sync"));
    drop(profile);
    let mut profile = Profile::open(&root)?;
    assert!(matches!(
        profile.operation(7, &request)?.outcome,
        Outcome::Allocated(_)
    ));
    let resumed = profile.stage_with(
        7,
        &request,
        SystemTime::now(),
        read,
        |_, offset, stage| {
            assert_eq!(offset, 1);
            let mut saved = Vec::new();
            stage.read_to_end(&mut saved)?;
            assert_eq!(saved, b"a");
            stage.write_all(b"bc")
        },
        |_| Ok(()),
    )?;
    assert!(matches!(resumed.outcome, Outcome::Staged(_)));
    assert!(!local.join("fixture.bin").try_exists()?);
    Ok(())
}

#[test]
fn failed_sync_keeps_the_stream_error_and_reports_uncertain_durability() {
    let full = || io::Error::from(rustix::io::Errno::NOSPC);
    assert_eq!(
        failed_write(full(), Ok(())).raw_os_error(),
        full().raw_os_error()
    );
    let sync = io::Error::new(io::ErrorKind::PermissionDenied, "private path");
    let error = failed_write(full(), Err(sync));
    assert_eq!(error.kind(), io::ErrorKind::StorageFull);
    let cause = std::error::Error::source(&error)
        .unwrap()
        .downcast_ref::<io::Error>()
        .unwrap();
    assert_eq!(cause.raw_os_error(), full().raw_os_error());
    assert!(error.to_string().contains("Could not sync"));
    assert!(!error.to_string().contains("private path"));
    assert!(!format!("{error:?}").contains("private path"));
}

#[cfg(test)]
pub(super) const REQUEST: &str = "0123456789abcdef0123456789abcdef";

/// A download-only folder for one file listed with these bytes.
#[cfg(test)]
pub(super) fn paired(
    listed: &[u8],
) -> io::Result<(
    tempfile::TempDir,
    std::path::PathBuf,
    Profile,
    crate::folders::Catalog,
)> {
    use crate::folders::{Catalog, Entry};
    use putio_sdk::FileId;
    use std::fs;

    let dir = tempfile::tempdir()?;
    let base = dir.path().canonicalize()?;
    let (root, local) = (base.join("profile"), base.join("films"));
    fs::create_dir(&root)?;
    fs::create_dir(&local)?;
    fs::write(root.join("config.toml"), "download_limit_kib = 100\n")?;
    let file = Entry {
        id: FileId::new(42),
        parent: FileId::ROOT,
        name: "fixture.bin".into(),
        directory: false,
        version: Some(crate::planner::Version::of(listed)),
    };
    let catalog = Catalog::new(7, [file])?.with_complete_trees(&[FileId::ROOT])?;
    let mut profile = Profile::open(&root)?;
    let config = format!(
        "download_limit_kib = 100\n[folders.7.pairs.films]\nlocal = {local:?}\nremote = 0\nmode = 'download'\n"
    );
    let token = profile.preview(&catalog, 1, config)?.token.clone();
    profile.apply(&catalog, &token, |_| Ok(()))?;
    Ok((dir, base, profile, catalog))
}

/// The same folder with one prepared request.
#[cfg(test)]
pub(super) fn prepared(
    listed: &[u8],
) -> io::Result<(
    tempfile::TempDir,
    std::path::PathBuf,
    Profile,
    crate::folders::Catalog,
    String,
)> {
    let (dir, base, mut profile, catalog) = paired(listed)?;
    let source = super::Source::new(catalog.clone(), Default::default())?;
    let request = profile
        .request_download(&source, "films", 42, |_| Ok(()))?
        .expect("a request");
    Ok((dir, base, profile, catalog, request))
}

#[test]
fn a_stage_replaced_before_it_is_recorded_is_refused() -> io::Result<()> {
    use super::{Boundary, Outcome, Source};
    use std::fs;

    let (_dir, base, mut profile, catalog, request) = prepared(b"abc")?;
    let stage = base.join(format!("profile/{request}.stage"));
    let original = base.join("original");
    let result = profile.stage_with(
        7,
        &request,
        std::time::SystemTime::now(),
        || Source::new(catalog.clone(), Default::default()),
        |_, _, stage| stage.write_all(b"abc"),
        |boundary| {
            if boundary == Boundary::StageWritten {
                fs::rename(&stage, &original)?;
                fs::write(&stage, b"abc")?;
            }
            Ok(())
        },
    );
    assert!(result.is_err());
    assert_eq!(
        profile.operation(7, &request)?.outcome,
        Outcome::Allocated(original.metadata()?.ino())
    );
    assert_eq!(fs::read(&stage)?, b"abc");
    assert!(!base.join("films/fixture.bin").try_exists()?);
    Ok(())
}

#[test]
fn cancel_keeps_unrecorded_bytes_that_only_share_the_listed_version() -> io::Result<()> {
    use super::{Boundary, Outcome, Source};
    use crate::planner::Version;
    use std::fs;

    let (listed, other) = (b"plumless", b"buckeroo");
    assert_eq!(Version::of(listed), Version::of(other));
    let (_dir, base, mut profile, catalog, request) = prepared(listed)?;
    let read = || Source::new(catalog.clone(), Default::default());
    let interrupted = profile.stage_with(
        7,
        &request,
        std::time::SystemTime::now(),
        read,
        |_, _, stage| stage.write_all(listed),
        |boundary| match boundary {
            Boundary::StageWritten => Err(io::ErrorKind::Interrupted.into()),
            _ => Ok(()),
        },
    );
    assert_eq!(interrupted.unwrap_err().kind(), io::ErrorKind::Interrupted);
    let stage = base.join(format!("profile/{request}.stage"));
    fs::write(&stage, other)?;
    let cancelled = profile.cancel(7, &request, read, |_| Ok(()))?;
    assert_eq!(cancelled.outcome, Outcome::Cancelled);
    assert_eq!(fs::read(&stage)?, other);
    Ok(())
}
