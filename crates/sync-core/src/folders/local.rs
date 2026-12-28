use crate::planner::{Verified, Version};
use rustix::fs::{
    Access, AtFlags, Dir, FileType, Mode, OFlags, Stat, accessat, fstat, openat, statat,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::{self, Read, Seek, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;

pub(super) const MARKER: &str = ".putio-sync-root";
/// How many times to retry a reused folder identity.
const FOLDERS: usize = 16;
const STAGING: &str = ".putio-sync-stage-";
const SAFE: OFlags = OFlags::NOFOLLOW
    .union(OFlags::CLOEXEC)
    .union(OFlags::NONBLOCK);

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(super) struct Identity {
    #[cfg(target_os = "linux")]
    #[serde(alias = "device")]
    volume: u64,
    #[cfg(target_os = "macos")]
    volume_uuid: Option<[u8; 16]>,
    inode: u64,
}

#[cfg(target_os = "macos")]
pub(crate) type Volume = [u8; 16];
#[cfg(target_os = "linux")]
pub(crate) type Volume = u64;

impl Identity {
    fn volume(&self) -> Option<Volume> {
        #[cfg(target_os = "macos")]
        {
            self.volume_uuid.filter(|uuid| *uuid != [0; 16])
        }
        #[cfg(target_os = "linux")]
        {
            (self.volume != 0).then_some(self.volume)
        }
    }

    /// The ID that the drive itself has. On Linux, a device number can stand in for one, and those
    /// fit in 32 bits.
    fn drive(&self) -> Option<Volume> {
        #[cfg(target_os = "macos")]
        {
            self.volume()
        }
        #[cfg(target_os = "linux")]
        {
            self.volume().filter(|id| *id > u64::from(u32::MAX))
        }
    }
}

pub(crate) fn volume(file: &File) -> io::Result<Option<Volume>> {
    Ok(identity(file)?.volume())
}

fn identity(file: &File) -> io::Result<Identity> {
    let meta = file.metadata()?;
    Ok(Identity {
        #[cfg(target_os = "linux")]
        volume: linux::volume_id(file)?,
        #[cfg(target_os = "macos")]
        volume_uuid: Some(macos::volume_uuid(file)?),
        inode: meta.ino(),
    })
}

pub(crate) fn directory_key(file: &File) -> io::Result<Vec<u8>> {
    Ok(serde_json::to_vec(&identity(file)?)?)
}

pub(super) fn staging_name(name: &std::ffi::OsStr) -> bool {
    let bytes = name.as_bytes();
    bytes.len() == STAGING.len() + 32
        && bytes[..STAGING.len()].eq_ignore_ascii_case(STAGING.as_bytes())
        && bytes[STAGING.len()..].iter().all(u8::is_ascii_hexdigit)
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Staging {
    nonce: [u8; 16],
    id: Identity,
    marker: String,
}

impl Staging {
    fn leaf(nonce: [u8; 16]) -> String {
        format!("{STAGING}{:032x}", u128::from_be_bytes(nonce))
    }

    pub(crate) fn name(&self) -> String {
        Self::leaf(self.nonce)
    }

    pub(crate) fn volume(&self, root: &[u8]) -> Option<Volume> {
        let root: Identity = serde_json::from_slice(root).ok()?;
        self.id.volume().filter(|id| Some(*id) == root.volume())
    }

    pub(crate) fn present(&self, root: &File, owner: &File) -> io::Result<bool> {
        match statat(root, self.name(), AtFlags::SYMLINK_NOFOLLOW) {
            Err(rustix::io::Errno::NOENT) => Ok(false),
            Err(error) => Err(error.into()),
            Ok(_) => self.open(root, owner).map(|_| true),
        }
    }

    pub(super) fn create(root: &File, owner: &File, seed: &str) -> io::Result<Self> {
        Self::allocate(root, owner, seed, Mode::RWXU)
    }

    fn nonce(seed: &str) -> [u8; 16] {
        let mut nonce = [0; 16];
        let digest = Sha256::new()
            .chain_update(STAGING)
            .chain_update(seed)
            .finalize();
        nonce.copy_from_slice(&digest[..16]);
        nonce
    }

    /// The private folder that already has the name that a new pair of this folder needs.
    pub(crate) fn in_the_way(root: &File, marker: &str) -> io::Result<Option<String>> {
        let name = Self::leaf(Self::nonce(marker));
        match statat(root, &name, AtFlags::SYMLINK_NOFOLLOW) {
            Err(rustix::io::Errno::NOENT) => Ok(None),
            found => Ok(found.map(|_| Some(name))?),
        }
    }

    fn allocate(root: &File, owner: &File, seed: &str, mode: Mode) -> io::Result<Self> {
        let nonce = Self::nonce(seed);
        let name = Self::leaf(nonce);
        match rustix::fs::mkdirat(root, &name, mode) {
            Err(rustix::io::Errno::EXIST) => {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!(
                        "Cannot claim {name}. Keep its contents and move it outside the paired folder before retrying. Use a volume that supports private folders (0700)."
                    ),
                ));
            }
            result => result?,
        }
        let dir = Self::private(root, owner, &name)?;
        let marker = create_marker(&dir).inspect_err(|_| {
            let _ = rustix::fs::unlinkat(root, &name, AtFlags::REMOVEDIR);
        })?;
        root.sync_all()?;
        Ok(Self {
            nonce,
            id: identity(&dir)?,
            marker,
        })
    }

    fn private(root: &File, owner: &File, name: &str) -> io::Result<File> {
        let dir = child(root, name.as_ref())?;
        let meta = dir.metadata()?;
        if meta.dev() != root.metadata()?.dev()
            || meta.uid() != owner.metadata()?.uid()
            || meta.mode() & 0o777 != 0o700
        {
            return Err(io::Error::other(
                "Staging requires a folder owned by the profile user with mode 0700. Use a volume that supports private folders.",
            ));
        }
        Ok(dir)
    }

    pub(crate) fn open(&self, root: &File, owner: &File) -> io::Result<File> {
        let dir = Self::private(root, owner, &self.name())?;
        if identity(&dir)? != self.id || marker(&dir)?.as_ref() != Some(&self.marker) {
            return Err(io::Error::other("Restore the original staging directory."));
        }
        Ok(dir)
    }

    /// Delete this folder if only its marker is in it. Return whether it is gone.
    pub(super) fn discard(&self, root: &File, owner: &File) -> io::Result<bool> {
        let dir = match Self::private(root, owner, &self.name()) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(true),
            result => result?,
        };
        // A crash can end an earlier call after it deleted the marker.
        let marker = marker(&dir)?;
        let other = marker.as_ref().is_some_and(|marker| *marker != self.marker);
        if identity(&dir)? != self.id || other {
            return Err(io::Error::other("Restore the original staging directory."));
        }
        for entry in Dir::read_from(&dir)? {
            let entry = entry?;
            if ![&b"."[..], b"..", MARKER.as_bytes()].contains(&entry.file_name().to_bytes()) {
                return Ok(false);
            }
        }
        if marker.is_some() {
            rustix::fs::unlinkat(&dir, MARKER, AtFlags::empty())?;
            dir.sync_all()?;
        }
        rustix::fs::unlinkat(root, self.name(), AtFlags::REMOVEDIR)?;
        root.sync_all()?;
        Ok(true)
    }

    pub(super) fn next(&self, root: &File, owner: &File) -> io::Result<Self> {
        if self.present(root, owner)? {
            return Ok(self.clone());
        }
        Self::create(root, owner, &self.marker)
    }
}

#[test]
fn retry_cannot_accumulate_or_adopt_directories_after_mode_failure() -> io::Result<()> {
    let local = tempfile::tempdir()?;
    let root = File::open(local.path())?;
    let marker = super::nonce()?;
    let error = Staging::allocate(&root, &root, &marker, Mode::RUSR | Mode::XUSR).unwrap_err();
    assert!(error.to_string().contains("0700"));
    let entry = std::fs::read_dir(local.path())?.next().unwrap()?.path();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&entry, std::fs::Permissions::from_mode(0o700))?;
    std::fs::write(entry.join("keep"), b"editor")?;
    for _ in 0..3 {
        let reopened = File::open(local.path())?;
        let error = Staging::create(&reopened, &root, &marker).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert!(error.to_string().contains("move it outside"));
    }
    assert_eq!(std::fs::read_dir(local.path())?.count(), 1);
    assert_eq!(std::fs::read(entry.join("keep"))?, b"editor");
    assert!(!entry.join(MARKER).try_exists()?);
    Ok(())
}

pub(crate) fn receipt(dir: &File, name: &str) -> io::Result<Option<crate::planner::Receipt>> {
    capture(dir, name, 0, &mut [])
}

/// A saved write changes the stamp. A program that maps the file into memory can change bytes
/// before that, so read again before replacing or deleting anything. Times are in nanoseconds.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) struct Stamp {
    pub size: u64,
    pub modified: i64,
    pub changed: i64,
}

/// File times on common drives are never coarser than this.
pub(super) const TICK: Duration = Duration::from_millis(50);

impl Stamp {
    /// Only an ordinary file with a single name can match.
    pub(crate) fn of(stat: &Stat) -> Option<Self> {
        let time = |seconds: i128, nanos: i128| i64::try_from(seconds * 1_000_000_000 + nanos).ok();
        if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile || stat.st_nlink != 1 {
            return None;
        }
        Some(Self {
            size: u64::try_from(stat.st_size).ok()?,
            modified: time(stat.st_mtime.into(), stat.st_mtime_nsec.into())?,
            changed: time(stat.st_ctime.into(), stat.st_ctime_nsec.into())?,
        })
    }

    /// How long until a further change must get another stamp. Some drives keep only
    /// every second second.
    pub(crate) fn unsettled(&self) -> Duration {
        let whole = |time: i64| time % 1_000_000_000 == 0;
        let step = if whole(self.modified) && whole(self.changed) {
            Duration::from_secs(2)
        } else {
            TICK
        };
        let latest = u64::try_from(self.changed.max(self.modified)).unwrap_or_default();
        let age = SystemTime::now().duration_since(UNIX_EPOCH + Duration::from_nanos(latest));
        age.map_or(Duration::ZERO, |age| step.saturating_sub(age))
    }
}

#[cfg(test)]
thread_local! {
    /// The birth time that every folder reports, or `None` inside for a drive without one.
    pub(crate) static BORN: std::cell::Cell<Option<Option<SystemTime>>> =
        const { std::cell::Cell::new(None) };
}

/// Whether this folder is younger than the last change of a file, a move included. Then the file
/// was never in it, and the folder only has the inode of a deleted one.
pub(super) fn born_after(dir: &File, file: &Stamp) -> bool {
    let born = dir.metadata().and_then(|meta| meta.created()).ok();
    #[cfg(test)]
    let born = BORN.get().unwrap_or(born);
    let born = born.and_then(|born| born.duration_since(UNIX_EPOCH).ok());
    let born = born.and_then(|born| i64::try_from(born.as_nanos()).ok());
    born.is_some_and(|born| born > file.changed)
}

pub(crate) enum Outcome {
    Read(Verified),
    Cancelled,
    /// Moved, edited or out of reach. The next plan decides again.
    Changed,
    Unreadable,
}

/// Read one existing file, as long as it is still the file that the plan saw.
pub(crate) fn read_existing(
    local: &Path,
    profile: &Path,
    root: &Root,
    file: &crate::profile::Unread,
    cancel: &AtomicBool,
) -> Outcome {
    let folder = || {
        let (_, dir) = Root::inspect(local, profile, Some(root)).ok()?;
        descendant(&dir, file.path.parent()?).ok()
    };
    let (Some(dir), Some(name)) = (folder(), file.path.file_name()) else {
        return Outcome::Changed;
    };
    let same = |stat: rustix::io::Result<Stat>| {
        stat.is_ok_and(|stat| stat.st_ino == file.inode && Stamp::of(&stat) == Some(file.stamp))
    };
    let named = || same(statat(&dir, name, AtFlags::SYMLINK_NOFOLLOW));
    if !named() {
        return Outcome::Changed;
    }
    let read = || -> io::Result<Outcome> {
        let mut source = File::from(openat(&dir, name, SAFE | OFlags::RDONLY, Mode::empty())?);
        if !same(fstat(&source)) {
            return Ok(Outcome::Changed);
        }
        let outcome = read_through(&mut source, &file.stamp, || cancel.load(Ordering::Relaxed))?;
        if matches!(outcome, Outcome::Read(_)) && !named() {
            return Ok(Outcome::Changed);
        }
        Ok(outcome)
    };
    match read() {
        Ok(outcome) => outcome,
        Err(_) if folder().is_some() && named() => Outcome::Unreadable,
        Err(_) => Outcome::Changed,
    }
}

#[cfg(test)]
thread_local! {
    /// How many files this thread has read from the first byte.
    pub(crate) static READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

static BEFORE_READ: std::sync::OnceLock<fn(&File)> = std::sync::OnceLock::new();

/// Let the lab hold a file read or a walk of an already opened directory.
pub fn before_read(call: fn(&File)) {
    let _ = BEFORE_READ.set(call);
}

/// Read an open file from its first byte, as long as it keeps this stamp.
pub(super) fn read_through(
    source: &mut File,
    stamp: &Stamp,
    cancelled: impl Fn() -> bool,
) -> io::Result<Outcome> {
    #[cfg(test)]
    READS.set(READS.get() + 1);
    if let Some(call) = BEFORE_READ.get() {
        call(source);
    }
    source.rewind()?;
    let mut hash = Digests::default();
    let mut buffer = vec![0; stamp.size.clamp(1, 1024 * 1024) as usize];
    let mut size = 0;
    loop {
        if cancelled() {
            return Ok(Outcome::Cancelled);
        }
        let wait = stamp.unsettled();
        if !wait.is_zero() {
            std::thread::sleep(wait.min(TICK));
            continue;
        }
        let count = match source.read(&mut buffer) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            result => result?,
        };
        size += count as u64;
        if count == 0 || size > stamp.size {
            break;
        }
        hash.write_all(&buffer[..count])?;
    }
    if size != stamp.size || Stamp::of(&fstat(&*source)?) != Some(*stamp) {
        return Ok(Outcome::Changed);
    }
    Ok(Outcome::Read(hash.finish(size)))
}

#[derive(Default)]
struct Digests {
    sha256: Sha256,
    crc32: crc32fast::Hasher,
}

impl Digests {
    fn finish(self, size: u64) -> Verified {
        Verified {
            version: Version {
                size,
                crc32: self.crc32.finalize(),
            },
            sha256: self.sha256.finalize().into(),
        }
    }
}

impl Write for Digests {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.sha256.update(bytes);
        self.crc32.update(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub(crate) fn capture(
    dir: &File,
    name: &str,
    offset: u64,
    bytes: &mut [u8],
) -> io::Result<Option<crate::planner::Receipt>> {
    use crate::planner::Receipt;
    if matches!(name, "" | "." | "..") || name.contains(['/', '\0']) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let mut file = match openat(dir, name, SAFE | OFlags::RDONLY, Mode::empty()) {
        Err(rustix::io::Errno::NOENT) => return Ok(None),
        result => File::from(result?),
    };
    #[cfg(test)]
    READS.set(READS.get() + 1);
    if let Some(call) = BEFORE_READ.get() {
        call(&file);
    }
    let before = file.metadata()?;
    let changed =
        || io::Error::other("File identity changed. Keep both copies and inspect the folder.");
    if !before.is_file() || before.nlink() != 1 || before.dev() != dir.metadata()?.dev() {
        return Err(changed());
    }
    let mut hash = Digests::default();
    if offset > before.len() || bytes.len() as u64 > before.len() - offset {
        return Err(changed());
    }
    if offset != 0 && io::copy(&mut Read::by_ref(&mut file).take(offset), &mut hash)? != offset {
        return Err(changed());
    }
    file.read_exact(bytes)?;
    hash.write_all(bytes)?;
    let size = offset + bytes.len() as u64 + io::copy(&mut file, &mut hash)?;
    let after = file.metadata()?;
    let entry = statat(dir, name, AtFlags::SYMLINK_NOFOLLOW)?;
    if size != before.len()
        || after.len() != size
        || before.modified()? != after.modified()?
        || after.nlink() != 1
        || entry.st_ino != after.ino()
        || FileType::from_raw_mode(entry.st_mode) != FileType::RegularFile
    {
        return Err(changed());
    }
    Ok(Some(Receipt {
        identity: after.ino(),
        content: hash.finish(size),
    }))
}

#[cfg(target_os = "linux")]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Serial {
    #[default]
    Unknown,
    Verified,
    Durable,
}

#[cfg(target_os = "linux")]
impl Serial {
    fn observed(serial: bool) -> Self {
        if serial {
            Self::Verified
        } else {
            Self::Unknown
        }
    }
}

#[derive(Clone, Debug, Eq, Serialize, Deserialize)]
pub(crate) struct Root {
    #[cfg(target_os = "linux")]
    #[serde(skip)]
    pub(super) serial: std::cell::Cell<Serial>,
    #[cfg(target_os = "linux")]
    #[serde(skip)]
    mounts: Vec<linux::Mount>,
    id: Identity,
    parents: Vec<Identity>,
    pub marker: Option<String>,
}

// Learning the source of the volume ID does not change a preview or a staging claim.
impl PartialEq for Root {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id && self.parents == other.parents && self.marker == other.marker
    }
}

// Keep Linux evidence beside `root` so it never changes journal keys.
#[cfg(target_os = "linux")]
pub(super) mod saved_root {
    use super::{Root, Serial, linux};
    use serde::{Deserialize, Serialize};

    #[derive(Serialize, Deserialize)]
    struct Saved<T> {
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        stable_serial: bool,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        mounts: Vec<linux::Mount>,
        root: T,
    }

    pub(crate) fn serialize<S: serde::Serializer>(root: &Root, s: S) -> Result<S::Ok, S::Error> {
        Saved {
            stable_serial: root.serial.get() != Serial::Unknown,
            mounts: root.mounts.clone(),
            root,
        }
        .serialize(s)
    }

    pub(crate) fn deserialize<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Root, D::Error> {
        let mut saved = Saved::<Root>::deserialize(d)?;
        saved.root.mounts = saved.mounts;
        saved.root.serial.set(Serial::observed(saved.stable_serial));
        Ok(saved.root)
    }
}

fn child(dir: &File, name: &std::ffi::OsStr) -> io::Result<File> {
    Ok(openat(
        dir,
        name,
        SAFE | OFlags::DIRECTORY | OFlags::RDONLY,
        Mode::empty(),
    )?
    .into())
}

pub(crate) fn descendant(root: &File, path: &Path) -> io::Result<File> {
    let mut dir = root.try_clone()?;
    for component in path.components() {
        let Component::Normal(name) = component else {
            return Err(io::ErrorKind::InvalidInput.into());
        };
        let next = child(&dir, name)?;
        if next.metadata()?.dev() != dir.metadata()?.dev() {
            return Err(io::Error::other("Select nested volumes separately."));
        }
        dir = next;
    }
    Ok(dir)
}

/// Whether Sync can open this folder and write to it.
pub fn access(path: &Path) -> io::Result<()> {
    writable(&open(path)?.0)
}

/// Why a paired folder that cannot be opened is unavailable.
pub const RECONNECT: &str = "Reconnect the original folder. Use a direct path without symlinks.";

#[derive(Debug)]
struct RootOpen(io::Error);

impl std::fmt::Display for RootOpen {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(RECONNECT)
    }
}

impl std::error::Error for RootOpen {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.0)
    }
}

fn root_error(error: io::Error) -> io::Error {
    if super::is_waiting(&error) {
        return error;
    }
    #[cfg(target_os = "linux")]
    if error
        .get_ref()
        .is_some_and(|e| e.is::<linux::Unidentified>())
    {
        return error;
    }
    io::Error::new(error.kind(), RootOpen(error))
}

pub fn root_was_missing(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::NotFound && error.get_ref().is_some_and(|e| e.is::<RootOpen>())
}

#[derive(Debug)]
struct MissingParent(io::Error);

impl std::fmt::Display for MissingParent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

impl std::error::Error for MissingParent {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.0)
    }
}

pub(super) fn missing_parent(error: io::Error) -> io::Error {
    io::Error::new(error.kind(), MissingParent(error))
}

pub(crate) fn destination_parent(root: &File, path: &Path) -> io::Result<File> {
    descendant(root, path).map_err(|error| match error.kind() {
        io::ErrorKind::NotFound => missing_parent(error),
        _ => error,
    })
}

/// Open one folder below the paired folder, with the checks that a full scan makes on the way.
pub(super) fn open_folder(root: &File, path: &Path) -> io::Result<File> {
    let mut seen = std::path::PathBuf::new();
    for part in path.components() {
        seen.push(part);
        if nested(&destination_parent(root, &seen)?, &seen)? {
            return Err(nested_marker());
        }
    }
    destination_parent(root, path)
}

/// Whether this folder below the paired folder has a marker.
fn nested(dir: &File, path: &Path) -> io::Result<bool> {
    match marker(dir) {
        Err(error) if error.kind() == io::ErrorKind::Other => Err(io::Error::other(format!(
            "The folder {} here has a damaged .putio-sync-root file. Move that folder away, or delete the file if Sync does not use that folder.",
            path.display()
        ))),
        found => found.map(|found| found.is_some()),
    }
}

fn nested_marker() -> io::Error {
    io::Error::other("Move the nested Sync folder or restore private staging before scanning.")
}

/// The first part of a path that does not exist below the paired folder.
pub(crate) fn first_missing(root: &File, path: &Path) -> io::Result<Option<std::path::PathBuf>> {
    let mut seen = std::path::PathBuf::new();
    for part in path.components() {
        seen.push(part);
        match destination_parent(root, &seen) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Some(seen)),
            result => {
                if nested(&result?, &seen)? {
                    return Err(nested_marker());
                }
            }
        }
    }
    Ok(None)
}

#[cfg(test)]
thread_local! {
    static RETURNED: std::cell::RefCell<Option<std::path::PathBuf>> =
        const { std::cell::RefCell::new(None) };
    /// The next new folder is this one, as if the file system used its inode again.
    pub(crate) static REUSED: std::cell::RefCell<Option<std::path::PathBuf>> =
        const { std::cell::RefCell::new(None) };
}

/// Create the missing parts of a folder path. An existing folder stays as it is. A file system can
/// give a new folder the inode of a deleted one, so `taken` tells whether Sync knows another folder
/// by this identity. The new folder then gets another inode.
pub(crate) fn create_folders(
    root: &File,
    path: &Path,
    taken: impl FnMut(&Path, &File) -> io::Result<bool>,
) -> io::Result<()> {
    create_path(root, path, &[], taken)
}

fn changed() -> io::Error {
    io::Error::other("Folder changed. Preview again.")
}

fn create_path(
    root: &File,
    path: &Path,
    known: &[Root],
    mut taken: impl FnMut(&Path, &File) -> io::Result<bool>,
) -> io::Result<()> {
    let mut dir = root.try_clone()?;
    let mut made = std::path::PathBuf::new();
    for part in path.components() {
        let Component::Normal(name) = part else {
            return Err(io::ErrorKind::InvalidInput.into());
        };
        made.push(name);
        let create = || match rustix::fs::mkdirat(&dir, name, Mode::RWXU | Mode::RWXG | Mode::RWXO)
        {
            Ok(()) => dir.sync_all().map(|()| true),
            Err(rustix::io::Errno::EXIST) => Ok(false),
            Err(error) => Err(super::write_error(error)),
        };
        #[cfg(test)]
        let create = || match REUSED.take() {
            Some(old) => rustix::fs::renameat(rustix::fs::CWD, old, &dir, name)
                .map(|()| true)
                .map_err(Into::into),
            None => create(),
        };
        #[cfg(test)]
        if let Some(old) = RETURNED.take() {
            rustix::fs::renameat(rustix::fs::CWD, old, &dir, name)?;
        }
        let mut held = Vec::new();
        while create()? && held.len() < FOLDERS {
            let new = child(&dir, name)?;
            if !taken(&made, &new)? {
                break;
            }
            // An open folder keeps its inode, so the next one gets another.
            held.push(new);
            if let Err(error) = rustix::fs::unlinkat(&dir, name, AtFlags::REMOVEDIR) {
                if !known.is_empty() {
                    return Err(error.into());
                }
                break;
            }
            if !known.is_empty() && held.len() == FOLDERS {
                return Err(changed());
            }
        }
        dir = child(&dir, name)?;
        // Check the handle we descend through, including after EEXIST. Siblings can share a parent.
        if !known.is_empty() {
            let id = identity(&dir)?;
            if known.iter().any(|root| root.id == id) {
                return Err(changed());
            }
        }
    }
    Ok(())
}

#[test]
fn a_new_folder_never_keeps_the_identity_of_a_known_one() -> io::Result<()> {
    let temp = tempfile::tempdir()?;
    let root = File::open(temp.path())?;
    let mut known = Vec::new();
    create_folders(&root, Path::new("Show/Season"), |path, new| {
        let taken = path == Path::new("Show/Season") && known.len() < 3;
        if taken {
            known.push(new.metadata()?.ino());
        }
        Ok(taken)
    })?;
    let last = temp.path().join("Show/Season").metadata()?.ino();
    known.push(last);
    let all: std::collections::BTreeSet<_> = known.iter().collect();
    assert_eq!((known.len(), all.len()), (4, 4));
    create_folders(&root, Path::new("Show/Season"), |_, _| {
        panic!("an existing folder stays")
    })?;
    assert_eq!(temp.path().join("Show/Season").metadata()?.ino(), last);
    Ok(())
}

/// A folder below the paired folder that this user cannot open or list.
#[derive(Debug)]
struct Closed {
    path: std::path::PathBuf,
    cause: io::Error,
}

impl std::fmt::Display for Closed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let path = self.path.display();
        write!(
            f,
            "Sync cannot open the folder {path} here. Restore access to it."
        )
    }
}

impl std::error::Error for Closed {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.cause)
    }
}

fn closed(path: &Path, cause: io::Error) -> io::Error {
    if cause.kind() != io::ErrorKind::PermissionDenied || closed_folder(&cause).is_some() {
        return cause;
    }
    let path = path.to_owned();
    io::Error::new(cause.kind(), Closed { path, cause })
}

/// The folder that stopped a scan, below the paired folder.
pub fn closed_folder(error: &io::Error) -> Option<&Path> {
    let closed = error.get_ref()?.downcast_ref::<Closed>()?;
    Some(&closed.path)
}

pub fn destination_was_missing(error: &io::Error) -> bool {
    root_was_missing(error) || error.get_ref().is_some_and(|e| e.is::<MissingParent>())
}

#[test]
fn reconnect_requires_a_missing_root() {
    let missing = io::Error::from(io::ErrorKind::NotFound);
    assert!(!root_was_missing(&missing));
    assert!(!destination_was_missing(&missing));
    let parent = missing_parent(missing);
    assert!(destination_was_missing(&parent));
    assert!(!root_was_missing(&parent));
    let denied = io::Error::from(io::ErrorKind::PermissionDenied);
    assert!(!root_was_missing(&io::Error::new(
        denied.kind(),
        RootOpen(denied)
    )));
}

#[derive(Default)]
struct Parents {
    ids: Vec<Identity>,
    #[cfg(target_os = "linux")]
    mounts: Vec<linux::Mount>,
}

impl Parents {
    fn push(&mut self, id: Identity, _dir: &File) {
        self.ids.push(id);
        #[cfg(target_os = "linux")]
        self.mounts.push(linux::mount(_dir));
    }
}

fn open(path: &Path) -> io::Result<(File, Parents)> {
    super::door::open(path, open_now)
}

fn open_now(path: &Path) -> io::Result<(File, Parents)> {
    let mut dir = File::open("/")?;
    let mut parents = Parents::default();
    for part in path.components() {
        match part {
            Component::RootDir => (),
            Component::Normal(name) => {
                parents.push(identity(&dir)?, &dir);
                dir = child(&dir, name)?;
            }
            _ => {
                return Err(io::Error::other(
                    "Choose an absolute folder without aliases.",
                ));
            }
        }
    }
    Ok((dir, parents))
}

/// The nearest folder above a missing one.
fn above(path: &Path) -> io::Result<Option<(&Path, File, Parents)>> {
    for folder in path.ancestors().skip(1) {
        match open(folder) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => (),
            result => return result.map(|(dir, parents)| Some((folder, dir, parents))),
        }
    }
    Ok(None)
}

fn in_profile() -> io::Error {
    super::forbid(
        super::Forbidden::Profile,
        io::Error::other("Choose a folder separate from the Sync profile."),
    )
}

fn writable(dir: &File) -> io::Result<()> {
    let access = Access::WRITE_OK | Access::EXEC_OK;
    accessat(dir, ".", access, AtFlags::empty()).map_err(super::write_error)?;
    if dir.metadata()?.permissions().readonly() {
        return Err(super::write_error(rustix::io::Errno::ACCESS));
    }
    Ok(())
}

fn marker(dir: &File) -> io::Result<Option<String>> {
    let fd = match openat(dir, MARKER, SAFE | OFlags::RDONLY, Mode::empty()) {
        Err(rustix::io::Errno::NOENT) => return Ok(None),
        other => other?,
    };
    let file = File::from(fd);
    let meta = file.metadata()?;
    let mut bytes = Vec::new();
    if meta.is_file() && meta.nlink() == 1 {
        file.take(33).read_to_end(&mut bytes)?;
    }
    String::from_utf8(bytes)
        .ok()
        .filter(|text| text.len() == 32 && text.bytes().all(|c| c.is_ascii_hexdigit()))
        .map(Some)
        .ok_or_else(|| io::Error::other("Check the folder marker."))
}

fn create_marker(dir: &File) -> io::Result<String> {
    let value = super::nonce()?;
    let mut file = File::from(openat(
        dir,
        MARKER,
        SAFE | OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL,
        Mode::RUSR | Mode::WUSR,
    )?);
    let written = file
        .write_all(value.as_bytes())
        .and_then(|()| file.sync_all())
        .and_then(|()| dir.sync_all());
    if written.is_err() {
        // A part of a marker would block this folder, also after the drive has space again.
        let _ = rustix::fs::unlinkat(dir, MARKER, AtFlags::empty());
    }
    written.map(|()| value)
}

#[derive(Debug)]
struct Replaced;

impl std::fmt::Display for Replaced {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Restore the original drive, folder and marker. To replace it, confirm removal of the pair first.")
    }
}

impl std::error::Error for Replaced {}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Location {
    Separate,
    Overlap,
    ReplacedParent,
}

impl Root {
    pub(crate) fn key(&self) -> io::Result<Vec<u8>> {
        Ok(serde_json::to_vec(&self.id)?)
    }

    pub fn inspect(
        path: &Path,
        profile: &Path,
        expected: Option<&Self>,
    ) -> io::Result<(Self, File)> {
        if path.iter().any(staging_name) {
            return Err(io::Error::other("Choose a folder outside private staging."));
        }
        let (dir, parents) = open(path).map_err(root_error)?;
        #[cfg(target_os = "linux")]
        let (id, serial) = linux::identity(&dir)?;
        #[cfg(target_os = "macos")]
        let id = identity(&dir)?;
        if let Some(original) = expected {
            original.check_identity(&id)?;
        }
        let (owner, ancestors) = open_now(&profile.canonicalize()?)?;
        let owner = identity(&owner)?;
        if owner == id || parents.ids.contains(&owner) || ancestors.ids.contains(&id) {
            return Err(in_profile());
        }
        writable(&dir)?;
        let root = Self {
            #[cfg(target_os = "linux")]
            serial: Serial::observed(serial).into(),
            id,
            parents: parents.ids,
            #[cfg(target_os = "linux")]
            mounts: parents.mounts,
            marker: marker(&dir).map_err(|e| {
                io::Error::new(
                    e.kind(),
                    "Restore the original .putio-sync-root marker without symlinks.",
                )
            })?,
        };
        if let Some(original) = expected {
            original.check(&root)?;
        }
        Ok((root, dir))
    }

    /// Like [`Self::inspect`] for a new pair. A missing folder gives the identity of a folder that
    /// is still to be created, and no handle.
    pub(super) fn expect(path: &Path, profile: &Path) -> io::Result<(Self, Option<File>)> {
        let missing = match Self::inspect(path, profile, None) {
            Err(error) if root_was_missing(&error) => error,
            result => return result.map(|(root, dir)| (root, Some(dir))),
        };
        let (_, dir, mut parents) = above(path)?.ok_or(missing)?;
        #[cfg(target_os = "linux")]
        let (parent, serial) = linux::identity(&dir)?;
        #[cfg(target_os = "macos")]
        let parent = identity(&dir)?;
        parents.push(parent.clone(), &dir);
        let owner = identity(&open_now(&profile.canonicalize()?)?.0)?;
        if parents.ids.contains(&owner) {
            return Err(in_profile());
        }
        writable(&dir)?;
        let id = Identity { inode: 0, ..parent };
        let root = Self {
            #[cfg(target_os = "linux")]
            serial: Serial::observed(serial).into(),
            id,
            parents: parents.ids,
            #[cfg(target_os = "linux")]
            mounts: parents.mounts,
            marker: None,
        };
        Ok((root, None))
    }

    /// Whether this is a folder that is still to be created.
    pub(super) fn is_new(&self) -> bool {
        self.id.inode == 0
    }

    fn creation_parent<'a>(&self, path: &'a Path) -> io::Result<(&'a Path, File, Vec<Identity>)> {
        // A sibling can have created an intermediate folder. Verify the original share first.
        #[cfg(target_os = "linux")]
        if self.serial.get() != Serial::Unknown {
            let mut components = path.components();
            let anchor: std::path::PathBuf = components.by_ref().take(self.parents.len()).collect();
            let (dir, mut parents) = open(&anchor)?;
            let (id, serial) = linux::identity(&dir)?;
            if !serial {
                return Err(changed());
            }
            parents.ids.push(id);
            return Ok((components.as_path(), dir, parents.ids));
        }
        let (found, dir, mut parents) = above(path)?.ok_or_else(changed)?;
        parents.ids.push(identity(&dir)?);
        let missing = path.strip_prefix(found).map_err(io::Error::other)?;
        Ok((missing, dir, parents.ids))
    }

    /// Create the folder that [`Self::expect`] did not find. It never gets the identity of a folder
    /// in `known`, which can be deleted or on a drive that is away.
    pub(super) fn create(&self, path: &Path, profile: &Path, known: &[Self]) -> io::Result<Self> {
        let (missing, dir, parents) = self.creation_parent(path)?;
        if !parents.starts_with(&self.parents)
            || known.iter().any(|root| parents.contains(&root.id))
        {
            return Err(changed());
        }
        create_path(&dir, missing, known, |_, new| {
            let id = identity(new)?;
            let mut known = known.iter();
            Ok(known.any(|root| root.id == id || root.parents.contains(&id)))
        })?;
        let (root, _) = Self::inspect(path, profile, None)?;
        if root.marker.is_some() || known.iter().any(|other| root.overlaps(other)) {
            return Err(changed());
        }
        Ok(root)
    }

    /// Whether this known folder is surely not at its path after [`Self::inspect`] failed there:
    /// nothing has the path, or a folder on another drive, such as an empty mount point.
    pub(super) fn is_away(&self, path: &Path, error: &io::Error) -> bool {
        #[cfg(target_os = "linux")]
        if self.serial.get() == Serial::Verified {
            return false;
        }
        let other = || {
            if !error.get_ref().is_some_and(|cause| cause.is::<Replaced>()) {
                return None;
            }
            let dir = open(path).ok()?.0;
            #[cfg(target_os = "macos")]
            let now = identity(&dir).ok()?.drive();
            #[cfg(target_os = "linux")]
            let now = {
                let (id, smb) = linux::identity(&dir).ok()?;
                if smb { id.volume() } else { id.drive() }
            };
            #[cfg(target_os = "macos")]
            let saved = self.id.drive();
            #[cfg(target_os = "linux")]
            let saved = if self.serial.get() == Serial::Durable {
                self.id.volume()
            } else {
                self.id.drive()
            };
            Some(saved? != now?)
        };
        root_was_missing(error) || other() == Some(true)
    }

    #[cfg(test)]
    pub fn overlaps_location(&self, local: &Path, path: &Path) -> io::Result<bool> {
        Ok(self.location(local, path, None)? == Location::Overlap)
    }

    /// Compare the destination at `local` with the current and saved locations of another pair.
    pub(super) fn location(
        &self,
        local: &Path,
        path: &Path,
        saved: Option<(&super::Binding, &Path)>,
    ) -> io::Result<Location> {
        let find = || -> io::Result<Location> {
            let (found, dir, mut parents) = match open(path) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    above(path)?.ok_or(error)?
                }
                opened => opened.map(|(dir, parents)| (path, dir, parents))?,
            };
            let nearest = identity(&dir)?;
            let missing = super::folded(path.strip_prefix(found).map_err(io::Error::other)?);
            let inside = |suffix: &Path| {
                self.parents.iter().enumerate().any(|(at, id)| {
                    let mut rest = local.components();
                    rest.nth(at);
                    *id == nearest && super::nested(&super::folded(rest.as_path()), suffix)
                })
            };
            if inside(&missing) || nearest == self.id || parents.ids.contains(&self.id) {
                return Ok(Location::Overlap);
            }
            let Some((binding, profile)) = saved else {
                return Ok(Location::Separate);
            };
            let saved = &binding.root;
            // A sibling under an empty mount point would disappear when the drive returns.
            if found != path {
                parents.push(nearest.clone(), &dir);
            }
            for at in 1..saved.parents.len().min(parents.ids.len()) {
                let (old, now) = (&saved.parents[at], &parents.ids[at]);
                if old != now && self.parents.contains(now) {
                    #[cfg(target_os = "linux")]
                    if self.recreated_mount_folder(saved, &parents, at) {
                        continue;
                    }
                    if found == path && nearest == saved.id {
                        match binding.inspect(path, profile) {
                            Ok(_) => return Ok(Location::Separate),
                            Err(error) if super::is_waiting(&error) => return Err(error),
                            Err(_) => (),
                        }
                    }
                    return Ok(Location::ReplacedParent);
                }
            }
            if parents.ids.len() < saved.parents.len()
                && let Some(first) = missing.components().next()
                && inside(Path::new(first.as_os_str()))
            {
                return Ok(Location::ReplacedParent);
            }
            Ok(Location::Separate)
        };
        match find() {
            Err(error) if super::is_waiting(&error) => Err(error),
            found => Ok(found.unwrap_or(Location::Separate)),
        }
    }

    pub(super) fn overlaps_missing(&self, local: &Path, other: &Self, path: &Path) -> bool {
        if !self.is_new() || !other.is_new() {
            return false;
        }
        // Bind mounts can give the nearest existing directory two different paths.
        let missing = |root: &Self, path: &Path| {
            let rest: std::path::PathBuf = path.components().skip(root.parents.len()).collect();
            super::folded(&rest)
        };
        super::nested(&super::folded(local), &super::folded(path))
            || (self.parents.last() == other.parents.last()
                && super::nested(&missing(self, local), &missing(other, path)))
    }

    pub fn overlaps(&self, other: &Self) -> bool {
        // Folders that are still to be created have no identity. Their paths decide.
        (self.id == other.id && !self.is_new())
            || self.parents.contains(&other.id)
            || other.parents.contains(&self.id)
            || (self.marker.is_some() && self.marker == other.marker)
    }

    fn check_identity(&self, current: &Identity) -> io::Result<()> {
        #[cfg(target_os = "macos")]
        if self.id.volume_uuid.is_none() {
            return Err(io::Error::other(
                "No saved volume UUID. Confirm removal of this pair before adding it again.",
            ));
        }
        if self.id != *current {
            return Err(Self::replaced());
        }
        Ok(())
    }

    fn retains_serial(&self, _current: &Self) -> bool {
        #[cfg(target_os = "linux")]
        if self.serial.get() != Serial::Unknown {
            return _current.serial.get() != Serial::Unknown;
        }
        true
    }

    pub(super) fn matches(&self, current: &Self) -> bool {
        self == current && self.retains_serial(current)
    }

    pub fn check(&self, current: &Self) -> io::Result<()> {
        self.check_identity(&current.id)?;
        if !self.retains_serial(current) || self.marker.is_none() || self.marker != current.marker {
            return Err(Self::replaced());
        }
        Ok(())
    }

    fn replaced() -> io::Error {
        io::Error::other(Replaced)
    }

    pub fn mark(&mut self, dir: File) -> io::Result<()> {
        if self.marker.is_none() {
            self.marker = Some(create_marker(&dir)?);
        }
        Ok(())
    }
}

/// A folder this many levels down fails the whole scan.
pub(super) const LEVELS: usize = 64;

pub(super) fn walk(
    dir: &File,
    prefix: &Path,
    filters: &super::Filters,
    staging: Option<&Staging>,
    deep: bool,
    visit: &mut impl FnMut(&Path, FileType, &Stat) -> io::Result<()>,
) -> io::Result<()> {
    if prefix.components().count() >= LEVELS {
        return Err(io::Error::other("Folder preview exceeds 64 levels."));
    }
    let possible_stage = match staging {
        Some(stage) if stage.id.inode == dir.metadata()?.ino() => stage.id == identity(dir)?,
        _ => false,
    };
    let entries = Dir::read_from(dir)?;
    if let Some(call) = BEFORE_READ.get() {
        call(dir);
    }
    for entry in entries {
        let entry = entry?;
        let name = std::ffi::OsStr::from_bytes(entry.file_name().to_bytes());
        if name == "."
            || name == ".."
            || (prefix.as_os_str().is_empty() && name == MARKER)
            || staging_name(name)
        {
            continue;
        }
        let path = prefix.join(name);
        if name.to_str().is_none() {
            return Err(io::Error::other(format!(
                "Rename {path:?} using UTF-8 before previewing."
            )));
        }
        let stat = statat(dir, name, AtFlags::SYMLINK_NOFOLLOW)?;
        let kind = FileType::from_raw_mode(stat.st_mode);
        if possible_stage
            && let Some((id, "stage" | "previous")) = name.to_str().and_then(|s| s.split_once('.'))
            && id.len() == 32
            && id.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Err(io::Error::other(
                "Restore the private staging directory before scanning.",
            ));
        }
        visit(&path, kind, &stat)?;
        if deep && kind == FileType::Directory && !filters.excluded_directory(&path) {
            let mut enter = || {
                let sub = child(dir, name)?;
                let opened = sub.metadata()?;
                if opened.dev() != dir.metadata()?.dev() {
                    return Err(io::Error::other("Select nested volumes separately."));
                }
                if opened.ino() != stat.st_ino {
                    return Err(io::Error::other("Folder changed. Preview again."));
                }
                if nested(&sub, &path)? {
                    let nested = super::Forbidden::Nested(path.clone());
                    return Err(super::forbid(nested, nested_marker()));
                }
                walk(&sub, &path, filters, staging, deep, visit)
            };
            enter().map_err(|error| closed(&path, error))?;
        }
    }
    Ok(())
}

#[test]
fn a_new_folder_is_never_created_below_a_replaced_parent() -> io::Result<()> {
    use std::fs;
    let scratch = tempfile::tempdir()?;
    let base = scratch.path().canonicalize()?;
    let (profile, media) = (base.join("profile"), base.join("Media"));
    fs::create_dir(&profile)?;
    fs::create_dir(&media)?;
    let local = media.join("New/Films");
    let (planned, dir) = Root::expect(&local, &profile)?;
    assert!(planned.is_new() && dir.is_none());
    fs::rename(&media, base.join("away"))?;
    fs::create_dir(&media)?;
    let error = planned.create(&local, &profile, &[]).unwrap_err();
    assert_eq!(error.to_string(), "Folder changed. Preview again.");
    assert_eq!(fs::read_dir(&media)?.count(), 0);
    fs::remove_dir(&media)?;
    fs::rename(base.join("away"), &media)?;
    assert!(!planned.create(&local, &profile, &[])?.is_new());
    Ok(())
}

#[test]
fn a_missing_folder_overlaps_by_the_place_that_it_would_get() -> io::Result<()> {
    use std::fs;
    let scratch = tempfile::tempdir()?;
    let base = scratch.path().canonicalize()?;
    let profile = base.join("profile");
    fs::create_dir(&profile)?;
    // Capture the same directory at two depths, as through a bind mount.
    fs::create_dir_all(base.join("long/alias/other"))?;
    let alias = base.join("long/alias/Gig/Films");
    let (planned, _) = Root::expect(&alias, &profile)?;
    fs::rename(base.join("long/alias"), base.join("media"))?;
    let missing = base.join("media/Gig/Films");
    let mac = cfg!(target_os = "macos");
    for (local, expected) in [
        ("media/Gig/Films", true),
        ("media/Gig/Films/New", true),
        ("media/Gig", true),
        ("media", true),
        ("media/gig/films/New", mac),
        ("media/Gig/Music", false),
        ("media/Gi", false),
        ("media/other", false),
        ("docs", false),
    ] {
        let local = base.join(local);
        let (root, _) = Root::expect(&local, &profile)?;
        if root.is_new() {
            assert_eq!(root.overlaps_missing(&local, &planned, &alias), expected);
            assert_eq!(planned.overlaps_missing(&alias, &root, &local), expected);
        }
        assert_eq!(
            root.overlaps_location(&local, &missing)?,
            expected,
            "{local:?}"
        );
    }
    Ok(())
}

#[test]
fn a_wait_on_the_way_to_a_missing_folder_is_no_answer() -> io::Result<()> {
    use std::fs;
    super::before_open(|folder| {
        while folder.with_extension("held").exists() {
            std::thread::sleep(Duration::from_millis(5));
        }
    });
    let scratch = tempfile::tempdir()?;
    let base = scratch.path().canonicalize()?;
    let (profile, media) = (base.join("profile"), base.join("media"));
    fs::create_dir(&profile)?;
    fs::create_dir(&media)?;
    let (local, missing) = (base.join("docs"), media.join("Films"));
    let (root, _) = Root::expect(&local, &profile)?;
    assert!(!root.overlaps_location(&local, &missing)?);
    for waits in [&missing, &media] {
        let held = waits.with_extension("held");
        fs::write(&held, "")?;
        let error = root.overlaps_location(&local, &missing).unwrap_err();
        fs::remove_file(held)?;
        assert!(super::is_waiting(&error), "{waits:?}: {error}");
        assert!(!root_was_missing(&error));
    }
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn a_drive_without_an_id_of_its_own_never_counts_as_away() -> io::Result<()> {
    let scratch = tempfile::tempdir()?;
    let base = scratch.path().canonicalize()?;
    let now = identity(&File::open(&base)?)?;
    assert!(now.volume > u64::from(u32::MAX), "the drive has no ID");
    let error = Root::replaced();
    for (volume, expected) in [
        (now.volume ^ (1 << 40), true),
        (now.volume, false),
        (u64::from(u32::MAX), false),
        (0x801, false),
        (0, false),
    ] {
        let id = Identity { volume, inode: 1 };
        let parents = Vec::new();
        let marker = None;
        let root = Root {
            serial: Default::default(),
            mounts: Vec::new(),
            id,
            parents,
            marker,
        };
        assert_eq!(root.is_away(&base, &error), expected, "{volume:x}");
        root.serial.set(Serial::Durable);
        assert!(!root.is_away(&base, &io::Error::other("inaccessible")));
    }
    Ok(())
}

#[test]
fn a_new_folder_never_gets_the_identity_of_a_missing_pair() -> io::Result<()> {
    use std::fs;
    let scratch = tempfile::tempdir()?;
    let base = scratch.path().canonicalize()?;
    let profile = base.join("profile");
    fs::create_dir(&profile)?;
    for inner in ["", "Films"] {
        let gone = base.join("gone");
        fs::create_dir_all(gone.join(inner))?;
        let (known, _) = Root::inspect(&gone.join(inner), &profile, None)?;
        let local = base.join(format!("new{inner}"));
        let (planned, _) = Root::expect(&local, &profile)?;
        if !inner.is_empty() {
            fs::remove_dir(gone.join(inner))?;
        }
        REUSED.set(Some(gone));
        let created = planned.create(&local, &profile, std::slice::from_ref(&known))?;
        assert!(!created.overlaps(&known), "{inner:?}");
    }
    Ok(())
}

#[test]
fn reused_staging_inode_allows_ordinary_files_but_never_private_payloads() -> io::Result<()> {
    use std::fs;
    let scratch = tempfile::tempdir()?;
    let root = File::open(scratch.path())?;
    let folder = scratch.path().join("Extras");
    fs::create_dir(&folder)?;
    fs::write(folder.join("notes"), b"ordinary")?;
    let staging = Staging {
        nonce: [0; 16],
        id: identity(&File::open(&folder)?)?,
        marker: super::nonce()?,
    };
    let filters = super::Filters::new(&[], &[])?;
    let scan = || {
        walk(
            &root,
            Path::new(""),
            &filters,
            Some(&staging),
            true,
            &mut |_, _, _| Ok(()),
        )
    };
    scan()?;
    for suffix in ["stage", "previous"] {
        let file = folder.join(format!("{}.{suffix}", super::nonce()?));
        fs::write(&file, b"private")?;
        assert!(scan().is_err());
        fs::remove_file(file)?;
    }
    create_marker(&File::open(&folder)?)?;
    assert!(scan().unwrap_err().to_string().contains("nested Sync"));
    Ok(())
}

#[test]
fn refuse_a_directory_swapped_between_stat_and_open() -> io::Result<()> {
    use std::fs;
    let scratch = tempfile::tempdir()?;
    let base = scratch.path();
    let library = base.join("library");
    let child = library.join("child");
    fs::create_dir_all(&child)?;
    fs::create_dir(base.join("other"))?;
    fs::write(base.join("other/unrelated"), "preserve")?;
    let result = walk(
        &File::open(&library)?,
        Path::new(""),
        &super::Filters::new(&[], &[])?,
        None,
        true,
        &mut |path, _, _| {
            assert_eq!(path, Path::new("child"));
            fs::rename(&child, base.join("saved"))?;
            fs::rename(base.join("other"), &child)
        },
    );
    assert_eq!(
        result.unwrap_err().to_string(),
        "Folder changed. Preview again."
    );
    assert_eq!(fs::read(child.join("unrelated"))?, b"preserve");
    Ok(())
}

#[test]
fn a_pair_returns_before_the_parent_search() -> io::Result<()> {
    returned_pair(true)
}

#[test]
fn a_pair_returns_when_mkdir_finds_an_existing_folder() -> io::Result<()> {
    returned_pair(false)
}

#[cfg(test)]
fn returned_pair(early: bool) -> io::Result<()> {
    use std::fs;
    let scratch = tempfile::tempdir()?;
    let base = scratch.path().canonicalize()?;
    let profile = base.join("profile");
    let gone = base.join("gone");
    fs::create_dir(&profile)?;
    fs::create_dir_all(gone.join("existing"))?;
    let (mut known, dir) = Root::inspect(&gone, &profile, None)?;
    known.mark(dir)?;
    let parent = base.join("returned");
    let local = parent.join("existing/new");
    let (planned, _) = Root::expect(&local, &profile)?;
    if early {
        fs::rename(gone, &parent)?;
    } else {
        RETURNED.set(Some(gone));
    }
    let result = planned.create(&local, &profile, &[known]);
    assert!(!local.exists(), "created a folder inside the returned pair");
    assert!(result.is_err());
    Ok(())
}

#[test]
fn a_rejected_parent_never_gets_a_child() -> io::Result<()> {
    use std::fs;
    let scratch = tempfile::tempdir()?;
    let base = scratch.path().canonicalize()?;
    let profile = base.join("profile");
    let gone = base.join("gone");
    fs::create_dir(&profile)?;
    fs::create_dir(&gone)?;
    let (known, _) = Root::inspect(&gone, &profile, None)?;
    let known = &[known];
    let dir = File::open(&base)?;
    let path = Path::new("new/child");
    let mut attempts = 0;
    let result = create_path(&dir, path, known, |_, _| {
        attempts += 1;
        Ok(true)
    });
    assert!(result.is_err() && !base.join(path).exists());
    assert_eq!(attempts, FOLDERS);
    let occupied = base.join("occupied");
    fs::create_dir(&occupied)?;
    fs::write(occupied.join("mine"), "mine")?;
    REUSED.set(Some(occupied));
    let result = create_path(&dir, path, known, |at, _| Ok(at == Path::new("new")));
    assert!(result.is_err() && !base.join(path).exists());
    assert_eq!(fs::read(base.join("new/mine"))?, b"mine");
    Ok(())
}

#[test]
fn a_returned_common_parent_can_have_a_new_pair_beside_the_old_one() -> io::Result<()> {
    use std::fs;
    let scratch = tempfile::tempdir()?;
    let base = scratch.path().canonicalize()?;
    let profile = base.join("profile");
    let parent = base.join("parent");
    let old = parent.join("old");
    fs::create_dir(&profile)?;
    fs::create_dir_all(&old)?;
    let (known, _) = Root::inspect(&old, &profile, None)?;
    let away = base.join("away");
    fs::rename(&parent, &away)?;
    let local = parent.join("new");
    let (planned, _) = Root::expect(&local, &profile)?;
    RETURNED.set(Some(away));
    planned.create(&local, &profile, &[known])?;
    assert!(old.is_dir() && local.is_dir());
    Ok(())
}
