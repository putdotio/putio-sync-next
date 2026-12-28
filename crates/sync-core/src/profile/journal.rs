use super::operation::{Operation, Outcome};
use super::reads::Digest;
use crate::filenames::{Directory, Mapping};
use crate::folders::{Age, Installed, Stamp};
use crate::planner::{Baseline, Receipt, Verified, Version};
use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};
use rustix::fs::{Mode, OFlags, openat};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

mod successors;
pub(super) use successors::{Gone, RECORDS};
#[cfg(test)]
pub(super) mod tests;

const EARLIER: &str = "An earlier test build saved this profile, and this version cannot read it. Nothing was changed. Keep this profile directory and any hidden .putio-sync-stage folders, because they can hold your files. Start Sync with a new, empty profile directory. Files that you deleted on this computer can download again.";
const DURABLE: &str = "PRAGMA trusted_schema=OFF; PRAGMA synchronous=EXTRA; PRAGMA fullfsync=ON;";
pub(super) const NEWER: &str =
    "A newer version of Sync saved this profile. Nothing was changed. Update Sync.";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Boundary {
    Migrating,
    SchemaCommitted,
    Migrated,
    Intent,
    Created,
    Allocated,
    StageWritten,
    Staged,
    Verified,
    Deferred,
    Ambiguous,
    BeforeBackup,
    Backup,
    Publishing,
    BeforeInstall,
    Installed,
    Recording,
    Committed,
    /// Before a file moves to its place on put.io.
    Moving,
    /// Before a new place is recorded.
    Moved,
    ConfirmingRemoval,
    Removed,
    RollingBack,
    BeforeRetract,
    RetractChecked,
    Retracted,
    BeforeRestore,
    Restored,
    RolledBack,
    CleanupPending,
    Cleaned,
    Cancelled,
}

struct Database {
    connection: Mutex<Connection>,
    refusals: Mutex<Refusals>,
    ownership: Ownership,
}

/// Download refusals without a wait time.
#[derive(Default)]
struct Refusals {
    /// Pauses since the profile opened.
    pauses: u32,
    /// Pauses since a download was last accepted.
    in_a_row: u32,
}

/// Tells which pause a download request was sent after.
#[derive(Clone, Copy, Debug)]
pub struct MediaTicket(u32);

struct Ownership {
    owner: File,
    directory: File,
    /// macOS takes a second, POSIX record lock on its own file. The lock is
    /// process-wide and any close of a descriptor for this file releases it,
    /// so this must stay its only descriptor and never be cloned or reopened.
    #[cfg(target_os = "macos")]
    _claim: File,
}

impl Drop for Ownership {
    fn drop(&mut self) {
        let _ = self.directory.unlock();
        let _ = self.owner.unlock();
    }
}

/// Files with their IDs, and folders.
type Arrived = (BTreeMap<PathBuf, (u64, Receipt)>, BTreeSet<PathBuf>);

#[derive(Default)]
#[cfg_attr(test, derive(Debug, PartialEq))]
pub(super) struct Downloads {
    settled: BTreeSet<u64>,
    /// Replay visits operations in journal order, even when put.io reused a path under several IDs.
    cancellation_order: u64,
    cancelled: BTreeMap<u64, (u64, Operation)>,
    files: BTreeMap<u64, Operation>,
    pending: BTreeMap<u64, BTreeSet<String>>,
    /// Pending requests that somebody made by hand. Each one holds back the whole folder pair.
    manual: BTreeSet<String>,
    /// Dropped requests that still have to delete their staged file.
    reclaimable: BTreeSet<String>,
    /// Finished updates that can still hold the version that they replaced.
    previous: BTreeSet<String>,
    /// Interrupted updates whose private files can still receive writes.
    retained: BTreeSet<String>,
    /// Deleted files that the user wants back, and the age of the listing that showed them.
    restoring: BTreeMap<u64, Age>,
}

impl Downloads {
    fn record(&mut self, op: &Operation) {
        let id = match op.follows() {
            Some((from, _)) => {
                self.settled.remove(&from);
                self.files.remove(&from);
                if let Some(since) = self.restoring.remove(&from) {
                    self.restoring.entry(op.mapping.id).or_insert(since);
                }
                op.mapping.id
            }
            None => op.original_id(),
        };
        if ends_restore(op) {
            self.restoring.remove(&id);
        }
        match op.outcome {
            Outcome::Committed(_) | Outcome::Recovered(_) | Outcome::Removed(_) => {
                if op.replaced_version().is_some() {
                    self.previous.insert(op.id.clone());
                }
                self.settled.insert(id);
                self.settled.insert(op.mapping.id);
                if op.download_only() {
                    self.files.insert(id, op.clone());
                } else {
                    self.files.remove(&id);
                    if op.mapping.id != id {
                        self.files.remove(&op.mapping.id);
                    }
                }
            }
            Outcome::Cancelled | Outcome::RolledBack => {
                self.cancellation_order += 1;
                self.cancelled
                    .insert(id, (self.cancellation_order, op.clone()));
            }
            Outcome::Dropped if op.reclaimable() => {
                self.reclaimable.insert(op.id.clone());
            }
            Outcome::Dropped => {
                self.reclaimable.remove(&op.id);
                if op.retained() {
                    self.retained.insert(op.id.clone());
                }
            }
            _ => {
                self.pending.entry(id).or_default().insert(op.id.clone());
                if !op.automatic() {
                    self.manual.insert(op.id.clone());
                }
                return;
            }
        }
        self.manual.remove(&op.id);
        if let Some(requests) = self.pending.get_mut(&id) {
            requests.remove(&op.id);
            if requests.is_empty() {
                self.pending.remove(&id);
            }
        }
    }
}

fn ends_restore(op: &Operation) -> bool {
    let ended = matches!(
        op.outcome,
        Outcome::Committed(_) | Outcome::Recovered(_) | Outcome::Cancelled | Outcome::RolledBack
    );
    ended && op.follows().is_none()
}

enum Reservation {
    Stage,
    Claim,
    Update,
}

enum Mutation<'a> {
    Insert,
    Update,
    Readback(&'a Operation),
}

pub(super) struct Journal {
    db: Arc<Database>,
    downloads: BTreeMap<Vec<u8>, Downloads>,
}

/// How long Sync honours one wait from put.io before it asks again.
const LONGEST_WAIT: Duration = Duration::from_secs(3600);

/// End a wait that put.io asked for after at most one hour.
pub fn limit_wait(until: SystemTime, now: SystemTime) -> SystemTime {
    now.checked_add(LONGEST_WAIT)
        .map_or(until, |latest| until.min(latest))
}

#[derive(Clone)]
pub struct Deadlines(Arc<Database>);

#[test]
fn inherited_descriptors_do_not_extend_database_ownership() -> io::Result<()> {
    let root = tempfile::tempdir()?;
    std::fs::write(
        root.path().join("config.toml"),
        "download_limit_kib = 100\n",
    )?;
    let profile = super::Profile::open(root.path())?;
    let deadlines = profile.deadlines();
    let owner = deadlines.0.ownership.owner.try_clone()?;
    let directory = deadlines.0.ownership.directory.try_clone()?;
    drop(profile);
    assert!(super::Profile::open(root.path()).is_err());
    drop(deadlines);
    let next = super::Profile::open(root.path())?;
    drop((owner, directory));
    assert!(super::Profile::open(root.path()).is_err());
    drop(next);
    Ok(())
}

impl Database {
    fn runtime(&self) -> io::Result<(u64, bool)> {
        self.lock()?
            .query_row("SELECT cursor,stopped FROM runtime", [], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .map_err(sql)
    }

    fn lock(&self) -> io::Result<MutexGuard<'_, Connection>> {
        self.connection
            .lock()
            .map_err(|_| io::Error::other("Restart the profile owner."))
    }
}

fn invalid() -> io::Error {
    super::damaged("Check the profile journal and owner identity before restarting.")
}

/// What a failure of the database means. See [`super::refusal`].
pub(super) fn kind(error: &rusqlite::Error) -> io::ErrorKind {
    use rusqlite::ErrorCode;
    match error.sqlite_error_code() {
        Some(ErrorCode::CannotOpen | ErrorCode::PermissionDenied | ErrorCode::ReadOnly) => {
            io::ErrorKind::PermissionDenied
        }
        // A missing table or a wrong value.
        None | Some(ErrorCode::NotADatabase | ErrorCode::DatabaseCorrupt | ErrorCode::Unknown) => {
            io::ErrorKind::InvalidData
        }
        Some(_) => io::ErrorKind::Other,
    }
}

/// Whether a later version saved this profile. Its other files can look damaged to this one.
pub(super) fn is_newer(root: &Path) -> bool {
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW;
    let path = root.canonicalize().map(|root| root.join("runtime.sqlite"));
    let db = path.map(|path| Connection::open_with_flags(path, flags));
    let version = db.map(|db| db?.query_row("PRAGMA user_version", [], |row| row.get(0)));
    matches!(version, Ok(Ok(9_i64..)))
}

/// Contents that this version cannot read. The database and the system keep their own errors.
fn unreadable(error: io::Error) -> io::Error {
    let sqlite = error
        .get_ref()
        .is_some_and(|source| source.is::<rusqlite::Error>());
    if sqlite || super::is_lasting(&error) || error.raw_os_error().is_some() {
        error
    } else {
        invalid()
    }
}

/// A copy, or a disk that is connected in another way. The second one can pass.
fn moved(root: &Path) -> io::Error {
    let path = root.display();
    io::Error::other(format!(
        "Sync does not recognize the folder \"{path}\", so it changed nothing. If only its disk is connected in another way, connect it as before. If the folder is a copy or comes from a backup, rename it, and add your folders again after the start. Your files stay, but files that you deleted on this computer can download again. Sync tells you if you must sign in again."
    ))
}

fn check_file(path: &Path, meta: &std::fs::Metadata) -> io::Result<()> {
    if !meta.is_file() {
        return Err(super::occupied(path));
    }
    let path = path.display();
    if meta.nlink() != 1 {
        return Err(super::lasting(format!(
            "\"{path}\" has a second name (hard link). Put a plain copy of the file there."
        )));
    }
    if meta.mode() & 0o077 != 0 {
        return Err(super::lasting(format!(
            "Other users can open \"{path}\". Run: chmod 600 \"{path}\""
        )));
    }
    Ok(())
}

/// Why this profile does not belong to its folder. Linux builds once saved a device number.
fn misplaced(db: &Connection, root: &Path) -> io::Error {
    let saved = db.query_row("SELECT location FROM runtime", [], |row| {
        row.get::<_, Vec<u8>>(0)
    });
    match saved {
        Ok(saved) if saved.starts_with(br#"{"device":"#) => super::lasting(EARLIER),
        Ok(_) => moved(root),
        Err(rusqlite::Error::QueryReturnedNoRows) => invalid(),
        Err(error) => sql(error),
    }
}

fn sql(error: rusqlite::Error) -> io::Error {
    io::Error::other(error)
}

pub(super) fn scope(directory: &Directory, identity: &[u8]) -> io::Result<Vec<u8>> {
    Ok(serde_json::to_vec(&(directory, identity))?)
}

fn decode(id: &str, data: &[u8], key: &[u8], ambiguous: bool) -> io::Result<Operation> {
    let op: Operation = serde_json::from_slice(data)?;
    op.validate(id)?;
    if scope(&op.directory, &op.identity)? != key || ambiguous != op.claimed() {
        return Err(invalid());
    }
    Ok(op)
}

/// The parts of a record that show its shape before put.io checksums were saved.
#[derive(Deserialize)]
struct Earlier {
    id: String,
    directory: Directory,
    identity: Vec<u8>,
    content: BTreeMap<String, serde_json::Value>,
}

impl Earlier {
    fn matches(id: &str, data: &[u8], key: &[u8]) -> bool {
        serde_json::from_slice::<Self>(data).is_ok_and(|saved| {
            saved.id == id
                && saved.content.keys().eq(["sha256", "size"])
                && scope(&saved.directory, &saved.identity).is_ok_and(|scope| scope == key)
        })
    }

    /// Whether an earlier build wrote every record. One other record means damage.
    fn wrote_all(db: &Connection) -> io::Result<bool> {
        let mut operations = db
            .prepare("SELECT id,data,scope FROM operations")
            .map_err(sql)?;
        let mut rows = operations.query([]).map_err(sql)?;
        while let Some(row) = rows.next().map_err(sql)? {
            if !Self::matches(
                &row.get::<_, String>(0).map_err(sql)?,
                &row.get::<_, Vec<u8>>(1).map_err(sql)?,
                &row.get::<_, Vec<u8>>(2).map_err(sql)?,
            ) {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

fn check_replacement(
    op: &Operation,
    names: &BTreeMap<u64, Mapping>,
    files: &BTreeMap<u64, Receipt>,
) -> io::Result<Option<u64>> {
    let Some((original, previous)) = op.replacement() else {
        return Ok(None);
    };
    if names.get(&original.id) != Some(&original)
        || files.get(&original.id) != Some(&previous)
        || names.contains_key(&op.mapping.id)
        || files.contains_key(&op.mapping.id)
    {
        return Err(invalid());
    }
    Ok(Some(original.id))
}

fn verify_checkpoints(db: &Connection) -> io::Result<BTreeMap<Vec<u8>, Downloads>> {
    let mut expected = BTreeMap::new();
    let mut downloads = BTreeMap::<_, Downloads>::new();
    let mut claims = BTreeSet::new();
    let mut operations = db
        .prepare("SELECT id,data,scope,ambiguous FROM operations ORDER BY updated")
        .map_err(sql)?;
    let mut rows = operations.query([]).map_err(sql)?;
    while let Some(row) = rows.next().map_err(sql)? {
        let key: Vec<u8> = row.get(2).map_err(sql)?;
        let op = decode(
            &row.get::<_, String>(0).map_err(sql)?,
            &row.get::<_, Vec<u8>>(1).map_err(sql)?,
            &key,
            row.get(3).map_err(sql)?,
        );
        let op = match op {
            Ok(op) => op,
            Err(_) if Earlier::wrote_all(db)? => return Err(super::lasting(EARLIER)),
            Err(error) => return Err(error),
        };
        if op.claimed()
            && op
                .resources()
                .into_iter()
                .any(|resource| !claims.insert((key.clone(), resource)))
        {
            return Err(invalid());
        }
        let pair = downloads.entry(op.pair_key()?).or_default();
        if let Outcome::Committed(file) | Outcome::Recovered(file) | Outcome::Removed(file) =
            op.outcome
        {
            let (revision, _, names, files) = expected
                .entry(key.clone())
                .or_insert_with(|| (0, op.directory.clone(), BTreeMap::new(), BTreeMap::new()));
            if op.baseline != *revision {
                return Err(invalid());
            }
            *revision += 1;
            if op.follows().is_some() {
                let left = pair.check_successor(&op, &key)?;
                if !matches!(op.outcome, Outcome::Removed(_)) {
                    let old = left.moved.as_ref().unwrap_or(&key);
                    let (revision, _, names, files) = expected.get_mut(old).ok_or_else(invalid)?;
                    *revision += u64::from(left.moved.is_some());
                    if files.remove(&left.id) != Some(file) || names.remove(&left.id).is_none() {
                        return Err(invalid());
                    }
                    let (_, _, names, files) = expected.get_mut(&key).ok_or_else(invalid)?;
                    files.insert(op.mapping.id, file);
                    names.insert(op.mapping.id, op.mapping.clone());
                }
            } else if matches!(op.outcome, Outcome::Removed(_)) {
                if !pair.files.contains_key(&op.mapping.id)
                    || files.remove(&op.mapping.id) != Some(file)
                    || names.remove(&op.mapping.id).as_ref() != Some(&op.mapping)
                {
                    return Err(invalid());
                }
            } else {
                if let Some(original) = check_replacement(&op, names, files)? {
                    names.remove(&original);
                    files.remove(&original);
                }
                files.insert(op.mapping.id, file);
                names.insert(op.mapping.id, op.mapping.clone());
            }
        }
        pair.record(&op);
    }
    let mut directories = db
        .prepare("SELECT scope,revision,names,files FROM directories")
        .map_err(sql)?;
    let mut rows = directories.query([]).map_err(sql)?;
    while let Some(row) = rows.next().map_err(sql)? {
        let key: Vec<u8> = row.get(0).map_err(sql)?;
        let (revision, directory, names, files) = expected.remove(&key).ok_or_else(invalid)?;
        let saved = Baseline::reopen(
            directory,
            row.get(1).map_err(sql)?,
            &row.get::<_, Vec<u8>>(2).map_err(sql)?,
            serde_json::from_slice(&row.get::<_, Vec<u8>>(3).map_err(sql)?)?,
        )?;
        if saved.revision != revision || saved.names.entries() != &names || saved.files != files {
            return Err(invalid());
        }
    }
    if !expected.is_empty() {
        return Err(invalid());
    }
    Ok(downloads)
}

fn load_restores(db: &Connection, downloads: &mut BTreeMap<Vec<u8>, Downloads>) -> io::Result<()> {
    let opened = Age::now();
    let mut select = db.prepare("SELECT scope,id FROM restores").map_err(sql)?;
    let mut rows = select.query([]).map_err(sql)?;
    while let Some(row) = rows.next().map_err(sql)? {
        let pair = downloads.entry(row.get(0).map_err(sql)?).or_default();
        pair.restoring.insert(row.get(1).map_err(sql)?, opened);
    }
    Ok(())
}

fn pinned_changed() -> io::Error {
    io::Error::other(
        "The profile moved or changed while Sync was finishing. The other profile was left alone. Run \"putio-sync status\", then try again.",
    )
}

pub(super) fn check_pinned(root: &Path, pin: super::ProfilePin) -> io::Result<()> {
    let directory = std::fs::symlink_metadata(root).map_err(|_| pinned_changed())?;
    if !directory.is_dir()
        || (directory.dev(), directory.ino()) != (pin.profile_dev, pin.profile_ino)
    {
        return Err(pinned_changed());
    }
    let lock = std::fs::symlink_metadata(root.join("owner.lock")).map_err(|_| pinned_changed())?;
    if !lock.is_file() || (lock.dev(), lock.ino()) != (pin.lock_dev, pin.lock_ino) {
        return Err(pinned_changed());
    }
    Ok(())
}

fn own_pinned(root: &Path, pin: super::ProfilePin) -> io::Result<File> {
    let directory = File::open(root).map_err(|error| {
        if matches!(
            error.kind(),
            io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
        ) {
            pinned_changed()
        } else {
            error
        }
    })?;
    let directory_meta = directory.metadata()?;
    if !directory_meta.is_dir()
        || (directory_meta.dev(), directory_meta.ino()) != (pin.profile_dev, pin.profile_ino)
    {
        return Err(pinned_changed());
    }
    if !exists(&root.join("runtime.sqlite"))? {
        return Err(pinned_changed());
    }
    let path = root.join("owner.lock");
    let file = openat(
        &directory,
        "owner.lock",
        OFlags::RDWR | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::RUSR | Mode::WUSR,
    )
    .map_err(|error| {
        let error: io::Error = error.into();
        if matches!(
            error.kind(),
            io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
        ) {
            pinned_changed()
        } else {
            super::name_closed(&path, error)
        }
    })?;
    let file = File::from(file);
    let meta = file.metadata()?;
    check_file(&path, &meta)?;
    if (meta.dev(), meta.ino()) != (pin.lock_dev, pin.lock_ino) {
        return Err(pinned_changed());
    }
    super::lock(&file)?;
    check_pinned(root, pin)?;
    Ok(file)
}

pub(super) fn saved_stop_pinned(
    root: &Path,
    pin: super::ProfilePin,
    change: Option<bool>,
) -> io::Result<bool> {
    let owner = own_pinned(root, pin)?;
    saved_stop_checked(root, &owner, change, Some(pin))
}

/// Read the saved stop, after `change`. The caller owns the profile.
pub(super) fn saved_stop(root: &Path, owner: &File, change: Option<bool>) -> io::Result<bool> {
    saved_stop_checked(root, owner, change, None)
}

fn saved_stop_checked(
    root: &Path,
    owner: &File,
    change: Option<bool>,
    pin: Option<super::ProfilePin>,
) -> io::Result<bool> {
    let path = root.canonicalize()?.join("runtime.sqlite");
    super::check_place(&path)?;
    let db = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(sql)?;
    db.execute_batch(DURABLE).map_err(sql)?;
    if let Some(pin) = pin {
        check_pinned(root, pin)?;
    }
    let named = "SELECT count(*) FROM sqlite_schema WHERE name='runtime'";
    let tables: i64 = db.query_row(named, [], |row| row.get(0)).map_err(sql)?;
    if tables == 0 {
        // The first start was interrupted before it saved anything.
        return Err(io::ErrorKind::NotFound.into());
    }
    let pending = pending_stop(owner)?;
    if pending || pin.is_some() {
        check_identity(&db, root, owner)?;
    }
    match change {
        Some(true) => stop_on_exit(&db, root, owner).map(|()| true),
        Some(false) => {
            set_stopped(&db, false)?;
            if pending {
                clear_pending(owner)?;
            }
            Ok(false)
        }
        None if pending => Ok(true),
        None => stopped(&db),
    }
}

fn changed() -> io::Error {
    io::Error::other(
        "The profile moved or changed while Sync was ending the service. Nothing was signaled. Try again.",
    )
}

fn replaced() -> io::Error {
    io::Error::other(
        "The service changed before Sync could save Stop. No Stop was saved, and the newer service was left running. Run \"putio-sync stop\" again.",
    )
}

fn unverified() -> io::Error {
    io::Error::other(
        "Sync could not verify that the running service owns the profile lock, so it was not signaled. Run \"putio-sync status\", then try again.",
    )
}

const STOP_WAIT: Duration = Duration::from_secs(30);
const STOP_POLL: Duration = Duration::from_millis(10);

struct StopLock {
    _directory: File,
    file: File,
    meta: std::fs::Metadata,
    directory: (u64, u64),
}

impl StopLock {
    fn open(root: &Path, expected: super::MarkStop) -> io::Result<Self> {
        let directory = File::open(root).map_err(|error| {
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) {
                changed()
            } else {
                error
            }
        })?;
        let directory_meta = directory.metadata()?;
        if !directory_meta.is_dir()
            || (directory_meta.dev(), directory_meta.ino())
                != (expected.profile_dev, expected.profile_ino)
        {
            return Err(changed());
        }
        if !exists(&root.join("runtime.sqlite"))? {
            return Err(changed());
        }
        let path = root.join("owner.lock");
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(
                (rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK)
                    .bits()
                    .cast_signed(),
            )
            .open(&path)
            .map_err(|error| {
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) {
                    changed()
                } else {
                    super::name_closed(&path, error)
                }
            })?;
        let meta = file.metadata()?;
        check_file(&path, &meta)?;
        if (meta.dev(), meta.ino()) != (expected.lock_dev, expected.lock_ino) {
            return Err(changed());
        }
        let named = std::fs::symlink_metadata(&path)?;
        let profile_named = std::fs::symlink_metadata(root)?;
        if (named.dev(), named.ino()) != (meta.dev(), meta.ino())
            || (profile_named.dev(), profile_named.ino())
                != (directory_meta.dev(), directory_meta.ino())
        {
            return Err(changed());
        }
        Ok(Self {
            _directory: directory,
            file,
            meta,
            directory: (directory_meta.dev(), directory_meta.ino()),
        })
    }

    fn require_named(&self, root: &Path) -> io::Result<()> {
        let path = root.join("owner.lock");
        let named = std::fs::symlink_metadata(&path).map_err(|_| changed())?;
        let profile_named = std::fs::symlink_metadata(root).map_err(|_| changed())?;
        if (named.dev(), named.ino()) != (self.meta.dev(), self.meta.ino())
            || (profile_named.dev(), profile_named.ino()) != self.directory
        {
            return Err(changed());
        }
        Ok(())
    }

    fn read_identity(&self, root: &Path) -> io::Result<([u8; 32], bool)> {
        let meta = self.file.metadata()?;
        let len = meta.len();
        if !(32..=33).contains(&len) {
            return Err(invalid());
        }
        let mut identity = [0; 32];
        self.file.read_exact_at(&mut identity, 0)?;
        if len == 33 && !pending_stop(&self.file)? {
            return Err(invalid());
        }
        if len == 32 {
            let expected = std::str::from_utf8(&identity).map_err(|_| invalid())?;
            check_database_identity(root, expected.as_bytes())?;
            Ok((identity, true))
        } else {
            Ok((identity, false))
        }
    }
}

/// Verify the live service owns the profile lock and its database identity,
/// without changing the lock. Only the private lock tied to this peer may pass.
pub(super) fn verify_stop(root: &Path, expected: super::MarkStop) -> io::Result<()> {
    let lock = StopLock::open(root, expected)?;
    verify_owner(root, &lock.file, &lock.meta, expected)?;
    let meta = lock.file.metadata()?;
    if meta.dev() != lock.meta.dev() || meta.ino() != lock.meta.ino() {
        return Err(changed());
    }
    let _ = lock.read_identity(root)?;
    lock.require_named(root)?;
    Ok(())
}

/// Mark the profile lock for a later owner while holding exclusive ownership of
/// the profile. Never write into a lock another service owns.
pub(super) fn mark_stop(root: &Path, expected: super::MarkStop) -> io::Result<()> {
    mark_stop_until(root, expected, || Ok(()), || Ok(()))
}

fn mark_stop_until(
    root: &Path,
    expected: super::MarkStop,
    pause: impl FnOnce() -> io::Result<()>,
    blocked: impl FnOnce() -> io::Result<()>,
) -> io::Result<()> {
    let lock = StopLock::open(root, expected)?;
    let deadline = Instant::now() + STOP_WAIT;
    let mut blocked = Some(blocked);
    loop {
        match lock.file.try_lock() {
            Ok(()) => break,
            Err(std::fs::TryLockError::WouldBlock) => {
                if let Some(blocked) = blocked.take() {
                    blocked()?;
                }
                if !peer_alive(expected) {
                    // The old owner could have exited after try_lock returned
                    // WouldBlock. Only a held lock after that can be a replacement.
                    match lock.file.try_lock() {
                        Ok(()) => break,
                        Err(std::fs::TryLockError::WouldBlock) => return Err(replaced()),
                        Err(std::fs::TryLockError::Error(error)) => return Err(error),
                    }
                }
                if Instant::now() >= deadline {
                    return Err(io::Error::other(
                        "Sync could not own the profile to save Stop. Run \"putio-sync stop\" again.",
                    ));
                }
                thread::sleep(STOP_POLL);
            }
            Err(std::fs::TryLockError::Error(error)) => return Err(error),
        }
    }
    lock.require_named(root)?;
    let meta = lock.file.metadata()?;
    check_file(&root.join("owner.lock"), &meta)?;
    if (meta.dev(), meta.ino()) != (expected.lock_dev, expected.lock_ino) {
        return Err(changed());
    }
    let (identity, needs_mark) = lock.read_identity(root)?;
    if needs_mark {
        let identity = std::str::from_utf8(&identity).map_err(|_| invalid())?;
        check_database_identity(root, identity.as_bytes())?;
        pause()?;
        lock.require_named(root)?;
        lock.file.set_len(33)?;
        lock.file.sync_all()?;
    }
    lock.require_named(root)?;
    if !pending_stop(&lock.file)? {
        return Err(changed());
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn peer_alive(expected: super::MarkStop) -> bool {
    expected.peer > 1
        && expected.peer_start.is_some()
        && process_start(expected.peer) == expected.peer_start
}

#[cfg(target_os = "macos")]
fn peer_alive(expected: super::MarkStop) -> bool {
    let token = AuditToken {
        val: expected.token,
    };
    // SAFETY: the audit token came from the kernel for the connected peer.
    let pid = unsafe { audit_token_to_pid(token) };
    pid > 1 && pid == expected.peer && token_alive(token)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn peer_alive(_: super::MarkStop) -> bool {
    false
}

fn verify_owner(
    root: &Path,
    file: &File,
    meta: &std::fs::Metadata,
    expected: super::MarkStop,
) -> io::Result<()> {
    let _ = (root, meta);
    match file.try_lock() {
        Err(std::fs::TryLockError::WouldBlock) => (),
        Ok(()) => {
            let _ = file.unlock();
            return Err(unverified());
        }
        Err(std::fs::TryLockError::Error(error)) => return Err(error),
    }
    #[cfg(target_os = "linux")]
    {
        check_peer(expected.peer, expected.peer_start, meta)?;
    }
    #[cfg(target_os = "macos")]
    {
        check_claim(root, expected)?;
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = (root, expected.peer, expected.peer_start);
    }
    Ok(())
}

fn exists(path: &Path) -> io::Result<bool> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

#[cfg(target_os = "linux")]
fn process_start(pid: i32) -> Option<u64> {
    if pid <= 1 {
        return None;
    }
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let (_, fields) = stat.rsplit_once(')')?;
    fields.split_whitespace().nth(19)?.parse().ok()
}

#[cfg(target_os = "linux")]
fn check_peer(pid: i32, start: Option<u64>, meta: &std::fs::Metadata) -> io::Result<()> {
    if pid <= 1 || start.is_none() || process_start(pid) != start {
        return Err(unverified());
    }
    let entries = std::fs::read_dir(format!("/proc/{pid}/fd")).map_err(|error| {
        if error.kind() == io::ErrorKind::NotFound {
            unverified()
        } else {
            error
        }
    })?;
    for entry in entries {
        let entry = entry?;
        let opened = match std::fs::metadata(entry.path()) {
            Ok(opened) => opened,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        if (opened.dev(), opened.ino()) != (meta.dev(), meta.ino()) {
            continue;
        }
        let name = entry.file_name();
        let info = match std::fs::read_to_string(
            std::path::Path::new("/proc")
                .join(pid.to_string())
                .join("fdinfo")
                .join(&name),
        ) {
            Ok(info) => info,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        if fdinfo_owns(&info, pid) {
            return Ok(());
        }
    }
    Err(unverified())
}

#[cfg(target_os = "linux")]
fn fdinfo_owns(info: &str, pid: i32) -> bool {
    info.lines().any(|line| {
        let Some(line) = line.strip_prefix("lock:") else {
            return false;
        };
        let fields: Vec<_> = line.split_whitespace().collect();
        fields.len() >= 5
            && fields[1] == "FLOCK"
            && fields[2] == "ADVISORY"
            && fields[3] == "WRITE"
            && fields[4].parse::<i32>().ok() == Some(pid)
    })
}

#[cfg(target_os = "macos")]
#[repr(C)]
#[derive(Clone, Copy)]
struct AuditToken {
    val: [u32; 8],
}

#[cfg(target_os = "macos")]
#[link(name = "bsm")]
unsafe extern "C" {
    fn audit_token_to_pid(token: AuditToken) -> libc::pid_t;
}

#[cfg(target_os = "macos")]
unsafe extern "C" {
    fn proc_pidpath_audittoken(
        token: *mut AuditToken,
        buffer: *mut libc::c_void,
        size: u32,
    ) -> libc::c_int;
}

#[cfg(target_os = "macos")]
fn unverified_at(root: &Path) -> io::Error {
    io::Error::other(format!(
        "Sync could not verify that the running service in \"{}\" owns the profile, so it left the service running and did not signal or save Stop. Transfers may continue. Find Sync in Activity Monitor and quit it, then run \"putio-sync stop\" again.",
        root.display()
    ))
}

#[cfg(target_os = "macos")]
fn token_alive(token: AuditToken) -> bool {
    let mut copy = token;
    let mut path = [0_u8; libc::PATH_MAX as usize];
    // SAFETY: the audit token came from the socket peer, and the buffer is
    // writable for the length passed to the kernel.
    unsafe { proc_pidpath_audittoken(&mut copy, path.as_mut_ptr().cast(), path.len() as u32) > 0 }
}

#[cfg(target_os = "macos")]
fn check_claim(root: &Path, expected: super::MarkStop) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    let token = AuditToken {
        val: expected.token,
    };
    // SAFETY: the audit token is the kernel value from the connected peer.
    let pid = unsafe { audit_token_to_pid(token) };
    if pid <= 1 || pid != expected.peer || !token_alive(token) {
        return Err(unverified_at(root));
    }
    let unverified_by =
        |error: io::Error| io::Error::other(format!("{} {error}", unverified_at(root)));
    let path = root.join("owner.claim");
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(&path)
        .map_err(|error| match error.kind() {
            io::ErrorKind::NotFound | io::ErrorKind::NotADirectory => unverified_at(root),
            _ => unverified_by(error),
        })?;
    let meta = file.metadata().map_err(unverified_by)?;
    if !meta.is_file() || meta.nlink() != 1 || meta.mode() & 0o077 != 0 {
        return Err(unverified_at(root));
    }
    let named = std::fs::symlink_metadata(&path).map_err(unverified_by)?;
    if (named.dev(), named.ino()) != (meta.dev(), meta.ino()) || !token_alive(token) {
        return Err(unverified_at(root));
    }
    let mut lock = libc::flock {
        l_start: 0,
        l_len: 0,
        l_pid: 0,
        l_type: libc::F_WRLCK as libc::c_short,
        l_whence: libc::SEEK_SET as libc::c_short,
    };
    // SAFETY: the descriptor is open and lock is a writable flock value.
    if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETLK, &mut lock) } < 0 {
        return Err(unverified_by(io::Error::last_os_error()));
    }
    if lock.l_type != libc::F_WRLCK as libc::c_short || lock.l_pid != pid {
        return Err(unverified_at(root));
    }
    let named = std::fs::symlink_metadata(&path).map_err(unverified_by)?;
    if (named.dev(), named.ino()) != (meta.dev(), meta.ino()) || !token_alive(token) {
        return Err(unverified_at(root));
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn lock_claim(root: &Path) -> io::Result<File> {
    use std::os::fd::AsRawFd;
    let path = root.join("owner.claim");
    super::check_place(&path)?;
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(&path)
        .map_err(|error| super::name_closed(&path, error))?;
    let meta = file.metadata()?;
    check_file(&path, &meta)?;
    let named = std::fs::symlink_metadata(&path)?;
    if (named.dev(), named.ino()) != (meta.dev(), meta.ino()) {
        return Err(super::lasting(format!(
            "The file \"{}\" changed while Sync was opening the profile. Try again.",
            path.display()
        )));
    }
    let lock = libc::flock {
        l_start: 0,
        l_len: 0,
        l_pid: 0,
        l_type: libc::F_WRLCK as libc::c_short,
        l_whence: libc::SEEK_SET as libc::c_short,
    };
    // SAFETY: the descriptor is open and lock is a valid flock value.
    if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETLK, &lock) } < 0 {
        let error = io::Error::last_os_error();
        if matches!(error.raw_os_error(), Some(libc::EACCES | libc::EAGAIN)) {
            return Err(super::owned());
        }
        return Err(error);
    }
    Ok(file)
}

fn check_database_identity(root: &Path, expected: &[u8]) -> io::Result<()> {
    let path = root.canonicalize()?.join("runtime.sqlite");
    super::check_place(&path)?;
    let db = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(sql)?;
    db.busy_timeout(Duration::ZERO).map_err(sql)?;
    let id = db.query_row("SELECT id FROM runtime", [], |row| row.get::<_, String>(0));
    match id {
        Ok(id) if id.as_bytes() == expected => Ok(()),
        Ok(_) => Err(invalid()),
        Err(rusqlite::Error::SqliteFailure(error, _))
            if matches!(
                error.code,
                rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
            ) =>
        {
            // The live private lock is enough while SQLite is busy or locked.
            Ok(())
        }
        Err(error) => Err(sql(error)),
    }
}

// SQLite may need new blocks for its rollback journal. Extending the locked
// 32-byte identity by a single zero needs no new data block or directory entry.
// Older owners reject the extra byte, so they cannot silently resume either.
fn pending_stop(owner: &File) -> io::Result<bool> {
    if owner.metadata()?.len() != 33 {
        return Ok(false);
    }
    let mut byte = [0];
    owner.read_exact_at(&mut byte, 32)?;
    if byte != [0] {
        return Err(invalid());
    }
    Ok(true)
}

// Only the original private lock may carry a pending Stop. Never change the
// length of an unrelated file substituted for it while the service was running.
fn check_identity(db: &Connection, root: &Path, owner: &File) -> io::Result<()> {
    let path = root.join("owner.lock");
    let meta = owner.metadata()?;
    check_file(&path, &meta)?;
    let named = std::fs::symlink_metadata(path)?;
    if (named.dev(), named.ino()) != (meta.dev(), meta.ino()) {
        return Err(invalid());
    }
    let mut identity = [0; 32];
    owner.read_exact_at(&mut identity, 0)?;
    let id: String = db
        .query_row("SELECT id FROM runtime", [], |row| row.get(0))
        .map_err(sql)?;
    if identity != id.as_bytes() {
        return Err(invalid());
    }
    Ok(())
}

fn clear_pending(owner: &File) -> io::Result<()> {
    owner.set_len(32)?;
    owner.sync_all()
}

fn stop_on_exit(db: &Connection, root: &Path, owner: &File) -> io::Result<()> {
    if let Err(error) = set_stopped(db, true) {
        let sql = error
            .get_ref()
            .and_then(|e| e.downcast_ref::<rusqlite::Error>());
        if sql.and_then(rusqlite::Error::sqlite_error_code) != Some(rusqlite::ErrorCode::DiskFull) {
            return Err(error);
        }
        check_identity(db, root, owner)?;
        if owner.metadata()?.len() != 32 && !pending_stop(owner)? {
            return Err(invalid());
        }
        owner.set_len(33)?;
        owner.sync_all()?;
        check_identity(db, root, owner)?;
        if !pending_stop(owner)? {
            return Err(invalid());
        }
    }
    Ok(())
}

fn stopped(db: &Connection) -> io::Result<bool> {
    db.query_row("SELECT stopped FROM runtime", [], |row| row.get(0))
        .map_err(sql)
}

fn set_stopped(db: &Connection, requested: bool) -> io::Result<()> {
    db.execute(
        "UPDATE runtime SET stopped=?1,cursor=cursor+1 WHERE stopped<>?1",
        [requested],
    )
    .map_err(sql)?;
    if stopped(db)? != requested {
        return Err(io::Error::other("Sync could not save the requested state."));
    }
    Ok(())
}

impl Journal {
    pub(super) fn open(
        root: &Path,
        mut owner: File,
        mut observe: impl FnMut(Boundary) -> io::Result<()>,
        pin: Option<super::ProfilePin>,
    ) -> io::Result<Self> {
        if let Some(pin) = pin {
            check_pinned(root, pin)?;
        }
        let mut expected = String::new();
        check_file(&root.join("owner.lock"), &owner.metadata()?)?;
        let pending = pending_stop(&owner)?;
        if !pending && owner.metadata()?.len() > 32 {
            return Err(invalid());
        }
        (&mut owner)
            .take(32)
            .read_to_string(&mut expected)
            .map_err(unreadable)?;
        let directory = File::open(root)?;
        super::lock(&directory)?;
        if let Some(pin) = pin {
            check_pinned(root, pin)?;
        }
        #[cfg(target_os = "macos")]
        let claim = lock_claim(root)?;
        if let Some(pin) = pin {
            check_pinned(root, pin)?;
        }
        let location = crate::folders::directory_key(&directory)?;
        let path = root.canonicalize()?.join("runtime.sqlite");
        super::check_place(&path)?;
        let meta = OpenOptions::new()
            .read(true)
            .write(true)
            .create(expected.is_empty())
            .truncate(false)
            .mode(0o600)
            .custom_flags(
                (rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK)
                    .bits()
                    .cast_signed(),
            )
            .open(&path)
            .map_err(|error| match error.kind() {
                io::ErrorKind::NotFound => invalid(),
                _ => super::name_closed(&path, error),
            })?
            .metadata()?;
        check_file(&path, &meta)?;
        let mut db = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .map_err(sql)?;
        db.busy_timeout(Duration::ZERO).map_err(sql)?;
        db.execute_batch(DURABLE).map_err(sql)?;
        let tx = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql)?;
        let version: i64 = tx
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .map_err(sql)?;
        match version {
            0 if expected.is_empty() => {
                tx.execute_batch(
                    "CREATE TABLE runtime (id TEXT PRIMARY KEY, location BLOB NOT NULL, cursor INTEGER NOT NULL, stopped INTEGER NOT NULL) STRICT;
                     CREATE TABLE operations (id TEXT PRIMARY KEY, scope BLOB NOT NULL, data BLOB NOT NULL,
                        ambiguous INTEGER NOT NULL, reserved INTEGER NOT NULL CHECK (reserved >= 0),
                        account TEXT NOT NULL, updated INTEGER NOT NULL) STRICT;
                     CREATE INDEX committing ON operations(scope) WHERE ambiguous=1;
                     CREATE UNIQUE INDEX sequence ON operations(updated);
                     CREATE INDEX recent ON operations(account,updated DESC);
                     CREATE TABLE directories (scope BLOB PRIMARY KEY, revision INTEGER NOT NULL, names BLOB NOT NULL, files BLOB NOT NULL) STRICT;
                     CREATE TABLE deadlines (scope TEXT PRIMARY KEY, seconds INTEGER NOT NULL, nanos INTEGER NOT NULL) STRICT;
                     "
                ).map_err(sql)?;
                tx.execute(
                    "INSERT INTO runtime VALUES (?1,?2,0,0)",
                    params![crate::folders::nonce()?, location],
                )
                .map_err(sql)?;
            }
            1..=8 => (),
            9.. => return Err(super::lasting(NEWER)),
            _ => return Err(invalid()),
        }
        let id: String = tx
            .query_row(
                "SELECT id FROM runtime WHERE location=?1",
                [location],
                |row| row.get(0),
            )
            .optional()
            .map_err(sql)?
            .ok_or_else(|| misplaced(&tx, root))?;
        if id.len() != 32 || (!expected.is_empty() && expected != id) {
            return Err(invalid());
        }
        let mut downloads = verify_checkpoints(&tx).map_err(unreadable)?;
        if version == 1 {
            tx.execute_batch(
                "DROP INDEX committing;
                 CREATE INDEX committing ON operations(scope) WHERE ambiguous=1;",
            )
            .map_err(sql)?;
        }
        if version < 3 {
            tx.execute_batch(
                "CREATE TABLE digests (scope BLOB NOT NULL, inode INTEGER NOT NULL, size INTEGER NOT NULL,
                    modified INTEGER NOT NULL, changed INTEGER NOT NULL, crc32 INTEGER NOT NULL,
                    sha256 BLOB NOT NULL, PRIMARY KEY (scope,inode)) STRICT, WITHOUT ROWID;",
            )
            .map_err(sql)?;
        }
        if version < 6 {
            tx.execute_batch(
                "CREATE TABLE restores (scope BLOB NOT NULL, id INTEGER NOT NULL,
                    PRIMARY KEY (scope,id)) STRICT, WITHOUT ROWID;",
            )
            .map_err(sql)?;
        }
        if version < 8 {
            tx.execute_batch("PRAGMA user_version=8;").map_err(sql)?;
            observe(Boundary::Migrating)?;
            if let Some(pin) = pin {
                check_pinned(root, pin)?;
            }
        }
        load_restores(&tx, &mut downloads).map_err(unreadable)?;
        for scope in ["api", "media"] {
            Deadlines::read(&tx, scope, SystemTime::now()).map_err(unreadable)?;
        }
        tx.commit().map_err(sql)?;
        if let Some(pin) = pin {
            check_pinned(root, pin)?;
        }
        if pending {
            check_identity(&db, root, &owner)?;
            set_stopped(&db, true)?;
            clear_pending(&owner)?;
        }
        if expected.is_empty() {
            observe(Boundary::SchemaCommitted)?;
            if let Some(pin) = pin {
                check_pinned(root, pin)?;
            }
            owner.write_all(id.as_bytes())?;
            owner.sync_all()?;
            directory.sync_all()?;
            observe(Boundary::Migrated)?;
            if let Some(pin) = pin {
                check_pinned(root, pin)?;
            }
        }
        Ok(Self {
            db: Arc::new(Database {
                connection: Mutex::new(db),
                refusals: Mutex::default(),
                ownership: Ownership {
                    owner,
                    directory,
                    #[cfg(target_os = "macos")]
                    _claim: claim,
                },
            }),
            downloads,
        })
    }

    pub(super) fn scratch(&self, root: &Path) -> io::Result<File> {
        let directory = &self.db.ownership.directory;
        if crate::folders::directory_key(&File::open(root)?)?
            != crate::folders::directory_key(directory)?
        {
            return Err(invalid());
        }
        directory.try_clone()
    }

    pub(super) fn deadlines(&self) -> Deadlines {
        Deadlines(self.db.clone())
    }

    pub(super) fn digests(&self) -> Digests {
        Digests(self.db.clone())
    }

    pub(super) fn runtime(&self) -> io::Result<(u64, bool)> {
        self.db.runtime()
    }

    pub(super) fn stop_on_exit(&self, root: &Path) -> io::Result<()> {
        stop_on_exit(&*self.db.lock()?, root, &self.db.ownership.owner)
    }

    pub(super) fn stop(&self, stopped: bool) -> io::Result<()> {
        set_stopped(&*self.db.lock()?, stopped)
    }

    pub(super) fn baseline(&self, directory: Directory, identity: &[u8]) -> io::Result<Baseline> {
        let key = scope(&directory, identity)?;
        Self::load_baseline(&*self.db.lock()?, directory, &key)
    }

    fn load_baseline(db: &Connection, directory: Directory, key: &[u8]) -> io::Result<Baseline> {
        let saved = db
            .query_row(
                "SELECT revision,names,files FROM directories WHERE scope=?1",
                [key],
                |r| Ok((r.get(0)?, r.get::<_, Vec<u8>>(1)?, r.get::<_, Vec<u8>>(2)?)),
            )
            .optional()
            .map_err(sql)?;
        match saved {
            Some((revision, names, files)) => {
                Baseline::reopen(directory, revision, &names, serde_json::from_slice(&files)?)
            }
            None => Baseline::empty(directory),
        }
    }

    pub(super) fn removals(
        &self,
        root: &Directory,
        identity: &[u8],
    ) -> io::Result<BTreeMap<u64, Version>> {
        let mut removed = BTreeMap::new();
        if let Some(downloads) = self.downloads.get(&scope(root, identity)?) {
            for (&id, op) in &downloads.files {
                if let Outcome::Removed(file) = op.outcome {
                    removed.insert(id, file.content.version);
                }
            }
        }
        Ok(removed)
    }

    /// Files whose last download is still recorded as present, and where it went.
    pub(super) fn installed(&self, key: &[u8]) -> BTreeMap<u64, Installed<'_>> {
        let files = self.downloads.get(key).into_iter();
        let files = files.flat_map(|pair| &pair.files);
        files
            .filter_map(|(&id, op)| match op.outcome {
                Outcome::Committed(file) | Outcome::Recovered(file) => {
                    let installed = Installed {
                        file,
                        parent: op.directory.parent,
                        folder: op.place().map_or(Path::new(""), |(_, path)| path),
                        name: &op.mapping,
                    };
                    Some((id, installed))
                }
                _ => None,
            })
            .collect()
    }

    /// The folder of every known download, also of a deleted file.
    pub(super) fn folders(&self, key: &[u8]) -> BTreeSet<PathBuf> {
        let files = self.downloads.get(key).into_iter();
        let files = files.flat_map(|pair| pair.files.values());
        files
            .filter_map(|op| Some(op.local_path().parent()?.to_owned()))
            .collect()
    }

    pub(super) fn restoring(&self, key: &[u8]) -> BTreeSet<u64> {
        let pair = self.downloads.get(key);
        pair.map(|pair| pair.restoring.keys().copied().collect())
            .unwrap_or_default()
    }

    pub(super) fn is_restoring(&self, key: &[u8], id: u64) -> bool {
        let pair = self.downloads.get(key);
        pair.is_some_and(|pair| pair.restoring.contains_key(&id))
    }

    /// The files that the user wanted back when this listing was made.
    pub(super) fn restoring_by(&self, key: &[u8], listing: Age) -> impl Iterator<Item = u64> {
        let pair = self.downloads.get(key).into_iter();
        let restoring = pair.flat_map(|pair| &pair.restoring);
        restoring.filter_map(move |(&id, &since)| (!listing.before(since)).then_some(id))
    }

    /// Remember that the user wants these files back.
    pub(super) fn begin_restores(&mut self, key: &[u8], ids: &[u64], at: Age) -> io::Result<()> {
        self.change_restores("INSERT OR IGNORE INTO restores VALUES (?1,?2)", key, ids)?;
        let pair = self.downloads.entry(key.to_vec()).or_default();
        pair.restoring.extend(ids.iter().map(|&id| (id, at)));
        Ok(())
    }

    pub(super) fn end_restores(&mut self, key: &[u8], ids: &[u64]) -> io::Result<()> {
        self.change_restores("DELETE FROM restores WHERE scope=?1 AND id=?2", key, ids)?;
        if let Some(pair) = self.downloads.get_mut(key) {
            for id in ids {
                pair.restoring.remove(id);
            }
        }
        Ok(())
    }

    fn change_restores(&self, statement: &str, key: &[u8], ids: &[u64]) -> io::Result<()> {
        if ids.is_empty() {
            return Ok(());
        }
        let mut db = self.db.lock()?;
        let tx = db.transaction().map_err(sql)?;
        let mut change = tx.prepare(statement).map_err(sql)?;
        for id in ids {
            change.execute(params![key, id]).map_err(sql)?;
        }
        drop(change);
        tx.commit().map_err(sql)
    }

    pub(super) fn has_restores(&self) -> bool {
        self.downloads
            .values()
            .any(|pair| !pair.restoring.is_empty())
    }

    /// Forget what the user wanted back in all other folder pairs.
    pub(super) fn keep_restores(&mut self, pairs: &BTreeSet<Vec<u8>>) -> io::Result<()> {
        let ended = self.downloads.iter();
        let ended = ended.filter(|(key, pair)| !pair.restoring.is_empty() && !pairs.contains(*key));
        let ended: Vec<_> = ended.map(|(key, _)| key.clone()).collect();
        for key in ended {
            let ids: Vec<_> = self.restoring(&key).into_iter().collect();
            self.end_restores(&key, &ids)?;
        }
        Ok(())
    }

    /// Every folder pair that this account ever had, its identity and its last settings revision.
    pub(super) fn histories(&self, account: u64) -> io::Result<Vec<(Directory, Vec<u8>, u64)>> {
        let mut found = Vec::new();
        for (key, pair) in &self.downloads {
            let (directory, identity): (Directory, _) = serde_json::from_slice(key)?;
            if directory.account == account {
                let cancelled = pair.cancelled.values().map(|(_, op)| op);
                let last = pair.files.values().chain(cancelled);
                let last = last.map(|op| op.revision).max().unwrap_or_default();
                found.push((directory, identity, last));
            }
        }
        Ok(found)
    }

    /// Whether one of these downloads arrived before, in any folder pair of the account. The user
    /// can have deleted it since, and only the pair with that name and folders knows it.
    pub(super) fn were_here(
        &self,
        account: u64,
        items: &[crate::folders::PlanItem],
    ) -> io::Result<bool> {
        let downloads = items
            .iter()
            .filter(|item| item.action == crate::planner::Action::Download);
        let downloads: BTreeSet<_> = downloads.filter_map(|item| item.remote).collect();
        for (key, pair) in &self.downloads {
            let (directory, _): (Directory, Vec<u8>) = serde_json::from_slice(key)?;
            let outcome = |id| pair.files.get(id).map(|op| op.outcome);
            let arrived = |id| {
                use Outcome::{Committed, Recovered, Removed};
                matches!(outcome(id), Some(Committed(_) | Recovered(_) | Removed(_)))
            };
            if directory.account == account && downloads.iter().any(arrived) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// The files that Sync put into this local folder, and every folder that it needed for them.
    pub(super) fn arrived(
        &self,
        account: u64,
        marker: &str,
        identity: &[u8],
    ) -> io::Result<Arrived> {
        let (mut files, mut folders) = (BTreeMap::new(), BTreeSet::new());
        for (key, pair) in &self.downloads {
            let (directory, root): (Directory, Vec<u8>) = serde_json::from_slice(key)?;
            if (directory.account, &*directory.root_marker, &*root) != (account, marker, identity) {
                continue;
            }
            let mut ops: Vec<_> = pair.files.values().cloned().collect();
            for id in pair.pending.values().flatten() {
                ops.extend(self.get(id)?);
            }
            for op in ops {
                let path = op.local_path();
                folders.extend(path.ancestors().skip(1).map(PathBuf::from));
                if let Outcome::Committed(file) | Outcome::Recovered(file) = op.outcome {
                    files.insert(path, (op.mapping.id, file));
                }
            }
        }
        Ok((files, folders))
    }

    /// The folder pairs with requests that can still have a staged file.
    pub(super) fn unfinished(&self) -> io::Result<Vec<(Directory, Vec<u8>)>> {
        let pairs = self.downloads.iter();
        let pairs = pairs.filter(|(_, p)| !p.pending.is_empty() || !p.reclaimable.is_empty());
        pairs
            .map(|(key, _)| Ok(serde_json::from_slice(key)?))
            .collect()
    }

    pub(super) fn pending_in(&self, key: &[u8]) -> impl Iterator<Item = &String> {
        self.downloads
            .get(key)
            .into_iter()
            .flat_map(|pair| pair.pending.values().flatten())
    }

    /// Dropped requests of one folder pair that still have to delete their staged file.
    pub(super) fn reclaimable(&self, key: &[u8]) -> impl Iterator<Item = String> {
        let pair = self.downloads.get(key).into_iter();
        pair.flat_map(|pair| pair.reclaimable.iter().cloned())
    }

    pub(super) fn all_reclaimable(&self) -> impl Iterator<Item = String> {
        let pairs = self.downloads.values();
        pairs.flat_map(|pair| pair.reclaimable.iter().cloned())
    }

    /// Finished updates that can still hold the version that they replaced.
    pub(super) fn previous(&self) -> Vec<String> {
        let pairs = self.downloads.values();
        pairs
            .flat_map(|pair| pair.previous.iter().cloned())
            .collect()
    }

    pub(super) fn forget_previous(&mut self, id: &str) {
        for pair in self.downloads.values_mut() {
            pair.previous.remove(id);
        }
    }

    pub(super) fn all_retained(&self) -> impl Iterator<Item = String> {
        self.downloads
            .values()
            .flat_map(|pair| pair.retained.iter().cloned())
    }

    pub(super) fn forget_retained(&mut self, op: &Operation) -> io::Result<()> {
        if let Some(pair) = self.downloads.get_mut(&op.pair_key()?) {
            pair.retained.remove(&op.id);
        }
        Ok(())
    }

    /// Whether a finished download ever lived in this folder.
    pub(super) fn held(&self, key: &[u8], folder: &Path) -> bool {
        let pair = self.downloads.get(key);
        pair.is_some_and(|pair| {
            let mut files = pair.files.values();
            files.any(|op| {
                let path = op.local_path();
                path.parent().is_some_and(|path| path.starts_with(folder))
            })
        })
    }

    pub(super) fn is_pending(&self, key: &[u8], id: u64) -> bool {
        let pair = self.downloads.get(key);
        pair.is_some_and(|pair| pair.pending.contains_key(&id))
    }

    pub(super) fn pending_files(&self, key: &[u8]) -> BTreeSet<u64> {
        let pair = self.downloads.get(key);
        pair.map(|pair| pair.pending.keys().copied().collect())
            .unwrap_or_default()
    }

    /// Whether an automatic download may run next to everything else in its folder pair.
    pub(super) fn can_resume(&self, key: &[u8]) -> bool {
        self.downloads
            .get(key)
            .is_none_or(|pair| pair.manual.is_empty())
    }

    pub(super) fn can_download(
        &self,
        key: &[u8],
        id: u64,
        version: Version,
        catalog: &crate::folders::Catalog,
        gone: &Gone,
    ) -> bool {
        let same = catalog.folded_name(id).and_then(|name| gone.get(&name));
        self.downloads.get(key).is_none_or(|pair| {
            pair.cancelled_before(id, version, catalog).is_none()
                && (!pair.settled.contains(&id) || pair.files.contains_key(&id))
                && (pair.files.contains_key(&id) || !same.into_iter().flatten().filter_map(|id| pair.files.get(id)).any(|op| {
                    !matches!(op.outcome, Outcome::Removed(file) if version != file.content.version)
                        && successors::held_place(op, id, catalog)
                }))
        })
    }

    pub(super) fn download(&self, key: &[u8], id: u64) -> io::Result<Option<Operation>> {
        let Some(downloads) = self.downloads.get(key) else {
            return Ok(None);
        };
        let previous = downloads.files.get(&id);
        let Some(pending) = downloads.pending.get(&id) else {
            return Ok(previous.cloned());
        };
        if pending.len() != 1 {
            return Ok(None);
        }
        let request = pending.first().ok_or_else(invalid)?;
        let op = self.get(request)?.ok_or_else(invalid)?;
        if op.pair_key()? != key || op.mapping.id != id {
            return Err(invalid());
        }
        Ok(Some(op))
    }

    /// The last finished download or removal of a file.
    pub(super) fn last_download(&self, key: &[u8], id: u64) -> Option<Operation> {
        self.downloads.get(key)?.files.get(&id).cloned()
    }

    pub(super) fn get(&self, id: &str) -> io::Result<Option<Operation>> {
        Self::read_operation(&*self.db.lock()?, id)
    }

    fn read_operation(db: &Connection, id: &str) -> io::Result<Option<Operation>> {
        let saved: Option<(Vec<u8>, Vec<u8>, bool)> = db
            .query_row(
                "SELECT data,scope,ambiguous FROM operations WHERE id=?1",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()
            .map_err(sql)?;
        let Some((data, key, ambiguous)) = saved else {
            return Ok(None);
        };
        decode(id, &data, &key, ambiguous).map(Some)
    }

    pub(super) fn pending_requests(&self) -> impl Iterator<Item = &String> {
        self.downloads
            .values()
            .flat_map(|pair| pair.pending.values().flatten())
    }

    pub(super) fn can_reconcile_upload(&self, op: &Operation, target: u64) -> io::Result<bool> {
        for request in self.pending_requests() {
            if request == &op.id {
                continue;
            }
            let other = self.get(request)?.ok_or_else(invalid)?;
            if other.directory.account != op.directory.account {
                continue;
            }
            if (target != op.mapping.id && other.mapping.id == target)
                || op
                    .confirmed_transfer()
                    .is_some_and(|id| other.confirmed_transfer() == Some(id))
                || (other.claimed() && other.mapping.id == op.mapping.id)
                || other
                    .confirmed_file()
                    .is_some_and(|id| id == target || id == op.mapping.id)
            {
                return Ok(false);
            }
        }
        if target != op.mapping.id {
            let db = self.db.lock()?;
            let mut directories = db
                .prepare("SELECT scope,files FROM directories")
                .map_err(sql)?;
            let mut rows = directories.query([]).map_err(sql)?;
            while let Some(row) = rows.next().map_err(sql)? {
                let (directory, _): (Directory, Vec<u8>) =
                    serde_json::from_slice(&row.get::<_, Vec<u8>>(0).map_err(sql)?)?;
                if directory.account == op.directory.account {
                    let files: BTreeMap<u64, Receipt> =
                        serde_json::from_slice(&row.get::<_, Vec<u8>>(1).map_err(sql)?)?;
                    if files.contains_key(&target) {
                        return Ok(false);
                    }
                }
            }
        }
        Ok(true)
    }

    pub(super) fn waiting_uploads(
        &self,
        account: u64,
        api: Option<SystemTime>,
    ) -> io::Result<Vec<(String, SystemTime)>> {
        let db = self.db.lock()?;
        let mut query = db.prepare(
            "SELECT id,data,scope FROM operations WHERE account=?1 AND ambiguous=1 ORDER BY updated",
        ).map_err(sql)?;
        let mut rows = query.query([account.to_string()]).map_err(sql)?;
        let mut waiting = Vec::new();
        while let Some(row) = rows.next().map_err(sql)? {
            let id: String = row.get(0).map_err(sql)?;
            let data: Vec<u8> = row.get(1).map_err(sql)?;
            let key: Vec<u8> = row.get(2).map_err(sql)?;
            let op = decode(&id, &data, &key, true)?;
            if op.directory.account != account {
                return Err(invalid());
            }
            if let Some(after) = op.upload_deadline(api) {
                waiting.push((id, after));
            }
        }
        Ok(waiting)
    }

    pub(super) fn latest(&self, account: u64) -> io::Result<Option<String>> {
        self.db
            .lock()?
            .query_row(
                "SELECT id FROM operations WHERE account=?1 ORDER BY updated DESC LIMIT 1",
                [account.to_string()],
                |row| row.get(0),
            )
            .optional()
            .map_err(sql)
    }

    /// The space that these requests need in total.
    fn reservations<'a>(
        &self,
        ids: impl Iterator<Item = &'a str>,
    ) -> io::Result<Vec<(Operation, u64)>> {
        let db = self.db.lock()?;
        let mut select = db
            .prepare(
                "SELECT data,scope,ambiguous,reserved FROM operations WHERE id=?1 AND reserved>0",
            )
            .map_err(sql)?;
        let mut found = Vec::new();
        for id in ids {
            let row: Option<(Vec<u8>, Vec<u8>, bool, u64)> = select
                .query_row([id], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
                })
                .optional()
                .map_err(sql)?;
            if let Some((data, key, ambiguous, reserved)) = row {
                found.push((decode(id, &data, &key, ambiguous)?, reserved));
            }
        }
        Ok(found)
    }

    /// Whether the missing bytes of this request fit next to those of the running downloads.
    pub(super) fn fits<'a>(
        &self,
        op: &Operation,
        scratch: &File,
        prefix: u64,
        running: impl Iterator<Item = &'a str>,
        staged: impl Fn(&Operation) -> u64,
    ) -> io::Result<bool> {
        let current = crate::folders::volume(scratch)?;
        let profile = crate::folders::volume(&self.db.ownership.directory)?;
        let required = op.reserved().checked_sub(prefix).ok_or_else(invalid)?;
        let mut others = 0_u64;
        for (other, reserved) in self.reservations(running.filter(|id| *id != op.id))? {
            let elsewhere = current
                .zip(other.reservation_volume(profile))
                .is_some_and(|(a, b)| a != b);
            if !elsewhere {
                others = others.saturating_add(reserved.saturating_sub(staged(&other)));
            }
        }
        let free = crate::folders::free(scratch)?;
        Ok(required <= free.saturating_sub(others))
    }

    pub(super) fn insert(&mut self, op: &Operation) -> io::Result<()> {
        self.write_and_record(op, Mutation::Insert, None, None, |_| Ok(()))
    }

    pub(super) fn save(
        &self,
        op: &Operation,
        observe: impl FnMut(Boundary) -> io::Result<()>,
    ) -> io::Result<()> {
        self.write(op, Mutation::Update, None, None, observe)
    }

    /// Save a detail of a finished operation. It keeps its place in the history.
    pub(super) fn annotate(&self, op: &Operation) -> io::Result<()> {
        op.validate(&op.id)?;
        let key = scope(&op.directory, &op.identity)?;
        let data = serde_json::to_vec(op)?;
        let changed = self.db.lock()?.execute(
            "UPDATE operations SET data=?3 WHERE id=?1 AND scope=?2",
            params![op.id, key, data],
        );
        if changed.map_err(sql)? != 1 {
            return Err(invalid());
        }
        Ok(())
    }

    pub(super) fn save_readback(&self, previous: &Operation, op: &Operation) -> io::Result<()> {
        self.write(op, Mutation::Readback(previous), None, None, |_| Ok(()))
    }

    pub(super) fn finish_readback(
        &mut self,
        previous: &Operation,
        op: &Operation,
        baseline: Baseline,
    ) -> io::Result<()> {
        let mutation = Mutation::Readback(previous);
        self.write_and_record(op, mutation, Some(baseline), None, |_| Ok(()))
    }

    pub(super) fn finish(
        &mut self,
        op: &Operation,
        baseline: Option<Baseline>,
        observe: impl FnMut(Boundary) -> io::Result<()>,
    ) -> io::Result<()> {
        self.write_and_record(op, Mutation::Update, baseline, None, observe)
    }

    /// Record files that the user removed, each group in its folder, all or none. `check` must
    /// confirm every group inside the transaction. Return the last record.
    pub(super) fn remove(
        &mut self,
        groups: Vec<(Vec<Operation>, Baseline)>,
        mut check: impl FnMut(Boundary, &[Operation]) -> io::Result<()>,
    ) -> io::Result<Option<Operation>> {
        let mut removed = Vec::new();
        let mut db = self.db.lock()?;
        let tx = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql)?;
        for (mut ops, mut baseline) in groups {
            let first = ops.first().ok_or_else(invalid)?;
            let key = scope(&first.directory, &first.identity)?;
            let revision = baseline.revision;
            for op in &mut ops {
                op.baseline = baseline.revision;
                op.validate(&op.id)?;
                let Outcome::Removed(file) = op.outcome else {
                    return Err(invalid());
                };
                if op.directory != baseline.directory
                    || scope(&op.directory, &op.identity)? != key
                    || baseline.files.remove(&op.mapping.id) != Some(file)
                    || baseline.names.get(op.mapping.id) != Some(&op.mapping)
                {
                    return Err(invalid());
                }
                baseline.names.forget(op.mapping.id);
                baseline.revision += 1;
                let (data, account) = (serde_json::to_vec(op)?, op.directory.account.to_string());
                tx.execute(
                    "INSERT INTO operations SELECT ?1,?2,?3,0,0,?4,cursor+1 FROM runtime",
                    params![op.id, key, data, account],
                )
                .map_err(sql)?;
                tx.execute("UPDATE runtime SET cursor=cursor+1", [])
                    .map_err(sql)?;
            }
            let names = baseline.names.checkpoint()?;
            let files = serde_json::to_vec(&baseline.files)?;
            let directory = baseline.directory;
            Baseline::reopen(directory, baseline.revision, &names, baseline.files)?;
            let saved = tx.execute(
                "UPDATE directories SET revision=?2,names=?3,files=?4 WHERE scope=?1 AND revision=?5",
                params![key, baseline.revision, names, files, revision],
            );
            if saved.map_err(sql)? != 1 {
                return Err(invalid());
            }
            check(Boundary::Recording, &ops)?;
            removed.append(&mut ops);
        }
        let written = tx.commit().map_err(sql);
        drop(db);
        if written.is_ok() || self.saved(removed.last()) {
            for op in &removed {
                self.downloads.entry(op.pair_key()?).or_default().record(op);
            }
        }
        written.map(|()| removed.pop())
    }

    /// Whether the journal has this record although its commit returned an error.
    fn saved(&self, last: Option<&Operation>) -> bool {
        last.is_some_and(|op| {
            self.get(&op.id)
                .is_ok_and(|saved| saved.as_ref() == Some(op))
        })
    }

    /// Finish an operation and remember what its file looks like, so that no plan reads it.
    pub(super) fn commit(
        &mut self,
        op: &Operation,
        baseline: Baseline,
        digest: Option<Digest>,
        observe: impl FnMut(Boundary) -> io::Result<()>,
    ) -> io::Result<()> {
        self.write_and_record(op, Mutation::Update, Some(baseline), digest, observe)
    }

    /// SQLite can save a request and still return an error, for example when only the sync of the
    /// directory failed. So read the request back after an error. When that fails too, keep the
    /// request, because it may be saved.
    fn write_and_record(
        &mut self,
        op: &Operation,
        mutation: Mutation<'_>,
        baseline: Option<Baseline>,
        digest: Option<Digest>,
        observe: impl FnMut(Boundary) -> io::Result<()>,
    ) -> io::Result<()> {
        let key = op.pair_key()?;
        let written = self.write(op, mutation, baseline, digest, observe);
        let saved = written.is_ok()
            || self
                .get(&op.id)
                .map_or(op.reserved() > 0, |saved| saved.as_ref() == Some(op));
        if saved {
            self.downloads.entry(key).or_default().record(op);
        }
        written
    }

    pub(super) fn check_stage_claims(&self, op: &Operation) -> io::Result<()> {
        let key = scope(&op.directory, &op.identity)?;
        let db = self.db.lock()?;
        Self::check_claims(&db, op, &key, Reservation::Stage)
    }

    fn check_claims(
        db: &Connection,
        op: &Operation,
        key: &[u8],
        reservation: Reservation,
    ) -> io::Result<()> {
        let resources = op.resources();
        let mut claims = db
            .prepare("SELECT id,data FROM operations WHERE scope=?1 AND ambiguous=1 AND id<>?2")
            .map_err(sql)?;
        let mut rows = claims.query(params![key, op.id]).map_err(sql)?;
        while let Some(row) = rows.next().map_err(sql)? {
            let id: String = row.get(0).map_err(sql)?;
            let pending = decode(&id, &row.get::<_, Vec<u8>>(1).map_err(sql)?, key, true)?;
            let blocked = match reservation {
                Reservation::Stage => {
                    !pending.remote_update() && pending.mapping.id == op.mapping.id
                }
                Reservation::Claim | Reservation::Update => {
                    (matches!(reservation, Reservation::Claim)
                        && pending.confirmed_file() == Some(op.mapping.id))
                        || pending
                            .resources()
                            .iter()
                            .any(|resource| resources.contains(resource))
                }
            };
            if blocked {
                return Err(io::Error::other(format!(
                    "File already reserved. Inspect request {id} before retrying."
                )));
            }
        }
        Ok(())
    }

    fn write(
        &self,
        op: &Operation,
        mutation: Mutation<'_>,
        commit: Option<Baseline>,
        digest: Option<Digest>,
        mut observe: impl FnMut(Boundary) -> io::Result<()>,
    ) -> io::Result<()> {
        op.validate(&op.id)?;
        if commit.is_some() != matches!(op.outcome, Outcome::Committed(_) | Outcome::Recovered(_)) {
            return Err(invalid());
        }
        let key = scope(&op.directory, &op.identity)?;
        let mut db = self.db.lock()?;
        let tx = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql)?;
        if let Mutation::Readback(previous) = mutation {
            Deadlines::check_running(&tx)?;
            if Self::read_operation(&tx, &op.id)?.as_ref() != Some(previous) {
                return Err(io::Error::other(
                    "Upload changed during readback. Inspect it again.",
                ));
            }
        }
        let insert = matches!(mutation, Mutation::Insert);
        if insert && op.remote_update() {
            Deadlines::check_running(&tx)?;
            Deadlines::check_api(&tx)?;
        }
        if insert && matches!(op.outcome, Outcome::Intent) {
            Self::check_claims(&tx, op, &key, Reservation::Stage)?;
        } else if op.claimed() {
            let reservation =
                if insert || (!op.remote_update() && matches!(op.outcome, Outcome::Ambiguous(_))) {
                    Reservation::Claim
                } else {
                    Reservation::Update
                };
            Self::check_claims(&tx, op, &key, reservation)?;
        }
        if let Some(mut baseline) = commit {
            if baseline.directory != op.directory || baseline.revision != op.baseline {
                return Err(invalid());
            }
            let receipt = op.receipt().ok_or_else(invalid)?;
            if let Some(original) =
                check_replacement(op, baseline.names.entries(), &baseline.files)?
            {
                baseline.names.forget(original);
                baseline.files.remove(&original);
            }
            baseline.files.insert(op.mapping.id, receipt);
            let names = baseline.names.promote(op.mapping.clone())?.checkpoint()?;
            let files = serde_json::to_vec(&baseline.files)?;
            Baseline::reopen(
                op.directory.clone(),
                baseline.revision,
                &names,
                baseline.files,
            )?;
            if tx.execute(
                "INSERT INTO directories VALUES (?1,?2+1,?3,?4)
                 ON CONFLICT(scope) DO UPDATE SET revision=excluded.revision,names=excluded.names,files=excluded.files
                 WHERE revision=?2",
                params![key, baseline.revision, names, files],
            ).map_err(sql)? != 1 {
                return Err(invalid());
            }
            Digests::insert(&tx, digest.as_slice())?;
            observe(Boundary::Recording)?;
        }
        let data = serde_json::to_vec(op)?;
        let statement = if insert {
            "INSERT INTO operations SELECT ?1,?2,?3,?4,?5,?6,cursor+1 FROM runtime"
        } else {
            "UPDATE operations SET data=?3,ambiguous=?4,reserved=?5,updated=(SELECT cursor+1 FROM runtime)
             WHERE id=?1 AND scope=?2 AND account=?6"
        };
        let changed = tx
            .execute(
                statement,
                params![
                    op.id,
                    key,
                    data,
                    op.claimed(),
                    op.reserved(),
                    op.directory.account.to_string()
                ],
            )
            .map_err(sql)?;
        if changed != 1 {
            return Err(invalid());
        }
        if ends_restore(op) {
            let (key, id) = (op.pair_key()?, op.original_id());
            if self.is_restoring(&key, id) {
                tx.execute(
                    "DELETE FROM restores WHERE scope=?1 AND id=?2",
                    params![key, id],
                )
                .map_err(sql)?;
            }
        }
        tx.execute("UPDATE runtime SET cursor=cursor+1", [])
            .map_err(sql)?;
        tx.commit().map_err(sql)
    }
}

impl Deadlines {
    pub fn require_running(&self) -> io::Result<()> {
        Self::check_running(&*self.0.lock()?)
    }

    fn check_running(db: &Connection) -> io::Result<()> {
        if db
            .query_row("SELECT stopped FROM runtime", [], |row| {
                row.get::<_, bool>(0)
            })
            .map_err(sql)?
        {
            return Err(io::Error::other(
                "Sync stopped. Start explicitly to continue.",
            ));
        }
        Ok(())
    }

    pub(super) fn require_api(&self) -> io::Result<()> {
        Self::check_api(&*self.0.lock()?)
    }

    fn check_api(db: &Connection) -> io::Result<()> {
        let now = SystemTime::now();
        if Self::read(db, "api", now)?.is_some_and(|at| at > now) {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "Rate limited. Wait before trying again.",
            ));
        }
        Ok(())
    }

    pub fn record_api(&self, deadline: SystemTime, now: SystemTime) -> io::Result<()> {
        Self::record(&*self.0.lock()?, "api", limit_wait(deadline, now))
    }

    pub fn record_media(&self, deadline: SystemTime, now: SystemTime) -> io::Result<()> {
        Self::record(&*self.0.lock()?, "media", limit_wait(deadline, now))
    }

    /// Take this before checking whether a download request may be sent.
    pub fn media_ticket(&self) -> MediaTicket {
        MediaTicket(self.refusals().pauses)
    }

    /// Pause the downloads of the whole account after a refusal without a wait time, and return
    /// when to ask again. The pause doubles up to one minute. An active pause stays as it is, and
    /// a request sent before the latest pause does not double the next one.
    pub fn refuse_media(&self, ticket: MediaTicket, now: SystemTime) -> io::Result<SystemTime> {
        let db = self.0.lock()?;
        let mut refusals = self.refusals();
        let late = ticket.0 != refusals.pauses;
        if let Some(at) = Self::read(&db, "media", now)?.filter(|at| *at > now) {
            return Ok(at);
        }
        let doubled = if late { 0 } else { refusals.in_a_row.min(6) };
        let pause = Duration::from_secs(1 << doubled).min(Duration::from_secs(60));
        let at = now.checked_add(pause).ok_or_else(invalid)?;
        Self::record(&db, "media", at)?;
        if !late {
            refusals.pauses += 1;
            refusals.in_a_row += 1;
        }
        Ok(at)
    }

    /// Start over with a short pause. A request sent before the latest pause proves nothing.
    pub fn accept_media(&self, ticket: MediaTicket) {
        let mut refusals = self.refusals();
        if ticket.0 == refusals.pauses {
            refusals.in_a_row = 0;
        }
    }

    fn refusals(&self) -> MutexGuard<'_, Refusals> {
        let refusals = self.0.refusals.lock();
        refusals.unwrap_or_else(PoisonError::into_inner)
    }

    fn record(db: &Connection, scope: &str, deadline: SystemTime) -> io::Result<()> {
        let delay = deadline
            .duration_since(UNIX_EPOCH)
            .map_err(io::Error::other)?;
        db.execute(
            "INSERT INTO deadlines VALUES (?3,?1,?2) ON CONFLICT(scope) DO UPDATE
             SET seconds=?1,nanos=?2 WHERE (seconds,nanos)<(?1,?2)",
            params![delay.as_secs(), delay.subsec_nanos(), scope],
        )
        .map_err(sql)?;
        Ok(())
    }

    pub fn api(&self, now: SystemTime) -> io::Result<Option<SystemTime>> {
        Self::read(&*self.0.lock()?, "api", now)
    }

    pub fn media(&self, now: SystemTime) -> io::Result<Option<SystemTime>> {
        Self::read(&*self.0.lock()?, "media", now)
    }

    /// A saved deadline can be too far ahead after an update or a clock change. Save the shorter
    /// one, or it would move with the clock.
    fn read(db: &Connection, scope: &str, now: SystemTime) -> io::Result<Option<SystemTime>> {
        let Some(saved) = Self::saved(db, scope)? else {
            return Ok(None);
        };
        let at = limit_wait(saved, now);
        if at < saved {
            let delay = at.duration_since(UNIX_EPOCH).map_err(io::Error::other)?;
            db.execute(
                "UPDATE deadlines SET seconds=?1,nanos=?2 WHERE scope=?3",
                params![delay.as_secs(), delay.subsec_nanos(), scope],
            )
            .map_err(sql)?;
        }
        Ok(Some(at))
    }

    fn saved(db: &Connection, scope: &str) -> io::Result<Option<SystemTime>> {
        db.query_row(
            "SELECT seconds,nanos FROM deadlines WHERE scope=?1",
            [scope],
            |row| Ok((row.get::<_, u64>(0)?, row.get::<_, u32>(1)?)),
        )
        .optional()
        .map_err(sql)?
        .map(|(s, n)| {
            if n >= 1_000_000_000 {
                return Err(invalid());
            }
            UNIX_EPOCH
                .checked_add(Duration::new(s, n))
                .ok_or_else(invalid)
        })
        .transpose()
    }
}

/// Digests of files in paired folders and private copies.
pub(super) struct Digests(Arc<Database>);

impl Digests {
    pub(super) fn save(&self, digests: &[Digest]) -> io::Result<()> {
        let mut db = self.0.lock()?;
        let tx = db.transaction().map_err(sql)?;
        Self::insert(&tx, digests)?;
        tx.commit().map_err(sql)
    }

    fn insert(db: &Connection, digests: &[Digest]) -> io::Result<()> {
        let mut insert = db
            .prepare("INSERT OR REPLACE INTO digests VALUES (?1,?2,?3,?4,?5,?6,?7)")
            .map_err(sql)?;
        for digest in digests {
            insert
                .execute(params![
                    digest.scope,
                    digest.inode.cast_signed(),
                    digest.stamp.size,
                    digest.stamp.modified,
                    digest.stamp.changed,
                    digest.content.version.crc32,
                    digest.content.sha256,
                ])
                .map_err(sql)?;
        }
        Ok(())
    }

    pub(super) fn load(
        &self,
        scope: &[u8],
    ) -> io::Result<BTreeMap<u64, (Stamp, Option<Verified>)>> {
        let db = self.0.lock()?;
        let mut select = db
            .prepare("SELECT inode,size,modified,changed,crc32,sha256 FROM digests WHERE scope=?1")
            .map_err(sql)?;
        let rows = select
            .query_map([scope], |row| {
                let (stamp, content) = Self::decode(row)?;
                Ok((
                    row.get::<_, i64>(0)?.cast_unsigned(),
                    (stamp, Some(content)),
                ))
            })
            .map_err(sql)?;
        rows.collect::<Result<_, _>>().map_err(sql)
    }

    pub(super) fn one(&self, scope: &[u8], inode: u64) -> io::Result<Option<(Stamp, Verified)>> {
        let db = self.0.lock()?;
        db.query_row(
            "SELECT inode,size,modified,changed,crc32,sha256 FROM digests WHERE scope=?1 AND inode=?2",
            params![scope, inode.cast_signed()],
            Self::decode,
        )
        .optional()
        .map_err(sql)
    }

    fn decode(row: &rusqlite::Row<'_>) -> rusqlite::Result<(Stamp, Verified)> {
        let size = row.get(1)?;
        let stamp = Stamp {
            size,
            modified: row.get(2)?,
            changed: row.get(3)?,
        };
        let version = Version {
            size,
            crc32: row.get(4)?,
        };
        let sha256 = row.get(5)?;
        Ok((stamp, Verified { version, sha256 }))
    }

    pub(super) fn forget(&self, scope: &[u8], inodes: &[u64]) -> io::Result<()> {
        if inodes.is_empty() {
            return Ok(());
        }
        let mut db = self.0.lock()?;
        let tx = db.transaction().map_err(sql)?;
        for inode in inodes {
            tx.execute(
                "DELETE FROM digests WHERE scope=?1 AND inode=?2",
                params![scope, inode.cast_signed()],
            )
            .map_err(sql)?;
        }
        tx.commit().map_err(sql)
    }

    /// Drop the digests of folders that are no longer paired.
    pub(super) fn keep(&self, scopes: &BTreeSet<Vec<u8>>) -> io::Result<()> {
        let db = self.0.lock()?;
        let mut select = db
            .prepare("SELECT DISTINCT scope FROM digests")
            .map_err(sql)?;
        let saved = select
            .query_map([], |row| row.get::<_, Vec<u8>>(0))
            .and_then(Iterator::collect::<Result<Vec<_>, _>>)
            .map_err(sql)?;
        // Private copies use their unique journal filename and can outlive their pair.
        for scope in saved.iter().filter(|scope| !scopes.contains(*scope)) {
            if scope.ends_with(b".previous") {
                continue;
            }
            db.execute("DELETE FROM digests WHERE scope=?1", [scope])
                .map_err(sql)?;
        }
        Ok(())
    }
}
