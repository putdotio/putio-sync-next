use rustix::fs::{Access, AtFlags, Dir, FileType, Mode, OFlags, accessat, openat, statat};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path};

#[cfg(target_os = "macos")]
mod macos;

pub(super) struct Budget {
    entries: usize,
    bytes: usize,
}

impl Default for Budget {
    fn default() -> Self {
        Self {
            entries: 32_768,
            bytes: 32 * 1024 * 1024,
        }
    }
}

impl Budget {
    pub(super) fn charge(&mut self, path: &Path) -> io::Result<()> {
        let left = |budget: usize, cost| {
            budget.checked_sub(cost).ok_or_else(|| {
                io::Error::other(
                    "Local folders exceed 32768 items or 32 MiB of names. Select fewer or smaller folders.",
                )
            })
        };
        self.entries = left(self.entries, 1)?;
        self.bytes = left(self.bytes, path.as_os_str().len())?;
        Ok(())
    }
}

pub(super) const MARKER: &str = ".putio-sync-root";
const STAGING: &str = ".putio-sync-stage-";
const SAFE: OFlags = OFlags::NOFOLLOW
    .union(OFlags::CLOEXEC)
    .union(OFlags::NONBLOCK);

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(super) struct Identity {
    #[cfg(target_os = "linux")]
    device: u64,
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
            (self.device != 0).then_some(self.device)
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
        device: meta.dev(),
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

    pub(super) fn present(&self, root: &File, owner: &File) -> io::Result<bool> {
        match statat(root, self.name(), AtFlags::SYMLINK_NOFOLLOW) {
            Err(rustix::io::Errno::NOENT) => Ok(false),
            Err(error) => Err(error.into()),
            Ok(_) => self.open(root, owner).map(|_| true),
        }
    }

    pub(super) fn create(root: &File, owner: &File, seed: &str) -> io::Result<Self> {
        Self::allocate(root, owner, seed, Mode::RWXU)
    }

    fn allocate(root: &File, owner: &File, seed: &str, mode: Mode) -> io::Result<Self> {
        let mut nonce = [0; 16];
        let digest = Sha256::new()
            .chain_update(STAGING)
            .chain_update(seed)
            .finalize();
        nonce.copy_from_slice(&digest[..16]);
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
        let marker = create_marker(&dir)?;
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

pub(super) fn candidate(
    dir: &File,
    name: &str,
    size: u64,
    budget: &mut u64,
) -> Option<crate::planner::Receipt> {
    let stat = statat(dir, name, AtFlags::SYMLINK_NOFOLLOW).ok()?;
    if stat.st_nlink != 1
        || u64::try_from(stat.st_size).ok()? != size
        || FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile
    {
        return None;
    }
    *budget = budget.checked_sub(size)?;
    read_receipt(dir, name, 0, &mut [], Some(size))
        .ok()
        .flatten()
}

pub(crate) fn receipt(dir: &File, name: &str) -> io::Result<Option<crate::planner::Receipt>> {
    capture(dir, name, 0, &mut [])
}

pub(crate) fn capture(
    dir: &File,
    name: &str,
    offset: u64,
    bytes: &mut [u8],
) -> io::Result<Option<crate::planner::Receipt>> {
    read_receipt(dir, name, offset, bytes, None)
}

#[derive(Default)]
struct Digests {
    sha256: Sha256,
    crc32: crc32fast::Hasher,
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

fn read_receipt(
    dir: &File,
    name: &str,
    offset: u64,
    bytes: &mut [u8],
    limit: Option<u64>,
) -> io::Result<Option<crate::planner::Receipt>> {
    use crate::planner::{Receipt, Verified, Version};
    if matches!(name, "" | "." | "..") || name.contains(['/', '\0']) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let mut file = match openat(dir, name, SAFE | OFlags::RDONLY, Mode::empty()) {
        Err(rustix::io::Errno::NOENT) => return Ok(None),
        result => File::from(result?),
    };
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
    let size = offset
        + bytes.len() as u64
        + io::copy(
            &mut Read::by_ref(&mut file).take(limit.unwrap_or(u64::MAX)),
            &mut hash,
        )?;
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
        content: Verified {
            version: Version {
                size,
                crc32: hash.crc32.finalize(),
            },
            sha256: hash.sha256.finalize().into(),
        },
    }))
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(super) struct Root {
    id: Identity,
    parents: Vec<Identity>,
    pub marker: Option<String>,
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

#[derive(Debug)]
struct RootOpen(io::Error);

impl std::fmt::Display for RootOpen {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Reconnect the original folder. Use a direct path without symlinks.")
    }
}

impl std::error::Error for RootOpen {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.0)
    }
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

fn open(path: &Path) -> io::Result<(File, Vec<Identity>)> {
    let mut dir = File::open("/")?;
    let mut parents = Vec::new();
    for part in path.components() {
        match part {
            Component::RootDir => (),
            Component::Normal(name) => {
                parents.push(identity(&dir)?);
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
    file.write_all(value.as_bytes())?;
    file.sync_all()?;
    dir.sync_all()?;
    Ok(value)
}

impl Root {
    pub(super) fn key(&self) -> io::Result<Vec<u8>> {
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
        let (dir, parents) = open(path).map_err(|e| io::Error::new(e.kind(), RootOpen(e)))?;
        let id = identity(&dir)?;
        if let Some(original) = expected {
            original.check_identity(&id)?;
        }
        let (owner, ancestors) = open(&profile.canonicalize()?)?;
        let owner = identity(&owner)?;
        if owner == id || parents.contains(&owner) || ancestors.contains(&id) {
            return Err(io::Error::other(
                "Choose a folder separate from the Sync profile.",
            ));
        }
        accessat(
            &dir,
            ".",
            Access::WRITE_OK | Access::EXEC_OK,
            AtFlags::empty(),
        )
        .map_err(super::write_error)?;
        if dir.metadata()?.permissions().readonly() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                super::RESTORE_ACCESS,
            ));
        }
        let root = Self {
            id,
            parents,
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

    pub fn overlaps_location(&self, path: &Path) -> bool {
        open(path).is_ok_and(|(dir, parents)| {
            parents.contains(&self.id)
                || identity(&dir).is_ok_and(|id| self.id == id || self.parents.contains(&id))
        })
    }

    pub fn overlaps(&self, other: &Self) -> bool {
        self.id == other.id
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

    pub fn check(&self, current: &Self) -> io::Result<()> {
        self.check_identity(&current.id)?;
        if self.marker.is_none() || self.marker != current.marker {
            return Err(Self::replaced());
        }
        Ok(())
    }

    fn replaced() -> io::Error {
        io::Error::other(
            "Restore the original drive, folder and marker. To replace it, confirm removal of the pair first.",
        )
    }

    pub fn mark(&mut self, dir: File) -> io::Result<()> {
        if self.marker.is_none() {
            self.marker = Some(create_marker(&dir)?);
        }
        Ok(())
    }
}

pub(super) fn walk(
    dir: &File,
    prefix: &Path,
    filters: &super::Filters,
    staging: Option<&Staging>,
    visit: &mut impl FnMut(&Path, FileType, u64) -> io::Result<()>,
) -> io::Result<()> {
    if prefix.components().count() >= 64 {
        return Err(io::Error::other("Folder preview exceeds 64 levels."));
    }
    let possible_stage = match staging {
        Some(stage) if stage.id.inode == dir.metadata()?.ino() => stage.id == identity(dir)?,
        _ => false,
    };
    for entry in Dir::read_from(dir)? {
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
        visit(&path, kind, stat.st_ino)?;
        if kind == FileType::Directory && !filters.excluded_directory(&path) {
            let sub = child(dir, name)?;
            let opened = sub.metadata()?;
            if opened.dev() != dir.metadata()?.dev() {
                return Err(io::Error::other("Select nested volumes separately."));
            }
            if opened.ino() != stat.st_ino {
                return Err(io::Error::other("Folder changed. Preview again."));
            }
            if marker(&sub)?.is_some() {
                return Err(io::Error::other(
                    "Move the nested Sync folder or restore private staging before scanning.",
                ));
            }
            walk(&sub, &path, filters, staging, visit)?;
        }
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
