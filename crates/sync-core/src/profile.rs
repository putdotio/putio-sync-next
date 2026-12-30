use crate::folders::{
    self, Accounts, Bindings, Catalog, Change, FileId, Forbidden, Preview, Settings, Status, Totals,
};
use crate::limit::{self, KEY as LIMIT, MAX_CONFIG, STALE};
use rustix::fs::{CWD, Mode, OFlags, RenameFlags, openat, renameat_with};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::ops::Range;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

mod edits;
mod journal;
mod operation;
mod reads;
mod recovery;
use recovery::ConfigFiles;
mod review;
pub(crate) use edits::unwritten;
pub use journal::{Boundary, Deadlines, MediaTicket, limit_wait};
pub use operation::moves::MoveWake;
pub use operation::{
    CheckedFile, EditedVersion, Fetch, Fetched, Goal, Next, Operation, Outcome, Refusal,
    RemoteDecision, Rescan, Retry, SettingsRead, Source, Started, Survey, upload,
};
pub(crate) use reads::Unread;
pub use review::{Review, Reviewed, Waiting};

/// What the offline lab can observe around a checked rename.
#[cfg(feature = "lab")]
pub enum MoveEvent {
    BeforeCheck,
    Verifying,
    BeforeRename,
    WaitingForReply,
    BeforeReverse,
    Returned,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MoveState {
    MissingReply,
    Verifying,
}

pub struct MoveStatus<'a> {
    pub state: MoveState,
    pub from: &'a Path,
    pub to: &'a Path,
}

const CONFLICT: &str = "A command and an edit saved config.toml at the same moment. Sync keeps the old settings. Put the text that you want in config.toml, then remove config.pending.";
const EXPIRED: &str =
    "Preview expired. Something changed after it, so nothing was applied. Run the command again.";
/// What failed when Sync cannot save an accepted preview.
pub(crate) const SAVE: &str = "save this change and keeps the old settings";
const DEFAULT_CONFIG: &str = "download_limit_kib = 1048576\n";
/// The files that Sync itself keeps in the profile. A user can have others there.
const FILES: [&str; 10] = [
    "config.pending",
    "config.toml",
    "owner.claim",
    "owner.lock",
    "runtime.sqlite",
    "runtime.sqlite-journal",
    "runtime.sqlite-shm",
    "runtime.sqlite-wal",
    "sync.db",
    "sync.log",
];
const MAX_REVIEWED: usize = 65_536;
const MAX_DB: u64 = 4 * 1024 * 1024;

/// Open a regular file of the profile. This never follows a link or waits for a pipe.
pub fn open_regular(path: &Path) -> io::Result<File> {
    check_place(path)?;
    let flags = rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK;
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(flags.bits().cast_signed())
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(occupied(path));
    }
    Ok(file)
}

/// Name a link, a folder or a special file in the place of a file. It stays until the user moves
/// it, and the system reports each one with another error.
fn check_place(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if !meta.is_file() => Err(occupied(path)),
        _ => Ok(()),
    }
}

fn occupied(path: &Path) -> io::Error {
    let path = path.display();
    lasting(format!(
        "Sync needs a file at \"{path}\", but a link or a folder is there. Put the file itself there."
    ))
}

/// Replace a file of the profile in one step that survives a crash. This never follows a link.
pub fn replace(root: &Path, name: &str, text: &str) -> io::Result<()> {
    let temp = root.join(format!("{name}.new"));
    if exists(&temp)? {
        fs::remove_file(&temp)?;
    }
    write_new(&temp, text)?;
    fs::rename(&temp, root.join(name))?;
    File::open(root)?.sync_all()
}

fn read(path: &Path, limit: u64) -> io::Result<String> {
    let file = open_regular(path).map_err(|error| name_closed(path, error))?;
    read_text(file, limit)
}

fn read_text(file: File, limit: u64) -> io::Result<String> {
    let mut text = String::new();
    let mut file = file.take(limit + 1);
    file.read_to_string(&mut text)?;
    if file.limit() == 0 {
        return Err(io::Error::other("Profile file exceeds the size limit."));
    }
    Ok(text)
}

fn create_new(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(path)
}

fn write_new(path: &Path, text: &str) -> io::Result<()> {
    write_synced(&create_new(path)?, text)
}

fn write_synced(mut file: &File, text: &str) -> io::Result<()> {
    file.write_all(text.as_bytes())?;
    file.sync_all()
}

fn stage_pending(
    pending: &Path,
    next: &str,
    prepare: impl FnOnce(u64) -> io::Result<()>,
) -> io::Result<()> {
    let id = getrandom::u64().map_err(|_| io::Error::other("Cannot stage settings."))?;
    let staged = pending.with_file_name(format!("config.{id:016x}.tmp"));
    let file = create_new(&staged)?;
    let still_ours = || -> io::Result<bool> {
        let opened = file.metadata()?;
        let named = fs::symlink_metadata(&staged)?;
        Ok((opened.dev(), opened.ino()) == (named.dev(), named.ino()))
    };
    write_synced(&file, next)
        .and_then(|()| prepare(file.metadata()?.ino()))
        .and_then(|()| {
            if !still_ours()? {
                return Err(io::Error::other(STALE));
            }
            renameat_with(CWD, &staged, CWD, pending, RenameFlags::NOREPLACE)
                .map_err(io::Error::from)
        })
        .inspect_err(|_| {
            if matches!(still_ours(), Ok(true)) {
                let _ = fs::remove_file(&staged);
            }
        })
}

fn missing() -> io::Error {
    let text = "config.toml is missing from this profile. Restore the file.";
    io::Error::new(io::ErrorKind::NotFound, Lasting::Told(text.into()))
}

fn owned() -> io::Error {
    io::Error::new(
        io::ErrorKind::ResourceBusy,
        "Profile already owned. Use status.",
    )
}

pub(crate) fn lock(file: &File) -> io::Result<()> {
    file.try_lock().map_err(|error| match error {
        std::fs::TryLockError::WouldBlock => owned(),
        std::fs::TryLockError::Error(error) => error,
    })
}

/// Become the only owner of the profile. `ResourceBusy` when another process owns it.
fn own(root: &Path) -> io::Result<File> {
    let path = root.join("owner.lock");
    check_place(&path)?;
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits().cast_signed())
        .mode(0o600)
        .open(&path)
        .map_err(|error| name_closed(&path, error))?;
    lock(&file)?;
    Ok(file)
}

fn pinned_changed() -> io::Error {
    io::Error::other(
        "The profile moved or changed while Sync was finishing. The other profile was left alone. Run \"putio-sync status\", then try again.",
    )
}

fn open_profile_directory(root: &Path) -> io::Result<File> {
    Ok(File::from(openat(
        CWD,
        root,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )?))
}

/// Become the only owner of the pinned profile before it is read or changed.
fn own_pinned(root: &Path, pin: ProfilePin) -> io::Result<(File, File)> {
    let directory = open_profile_directory(root).map_err(|error| {
        if matches!(
            error.kind(),
            io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
        ) {
            pinned_changed()
        } else {
            error
        }
    })?;
    let meta = directory.metadata().map_err(|_| pinned_changed())?;
    if !meta.is_dir() || (meta.dev(), meta.ino()) != (pin.profile_dev, pin.profile_ino) {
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
            name_closed(&path, error)
        }
    })?;
    let file = File::from(file);
    let meta = file.metadata().map_err(|_| pinned_changed())?;
    if !meta.is_file() || (meta.dev(), meta.ino()) != (pin.lock_dev, pin.lock_ino) {
        return Err(pinned_changed());
    }
    lock(&file)?;
    journal::check_pinned(root, pin)?;
    Ok((file, directory))
}

/// A cause that stays until the user changes something.
#[derive(Debug)]
enum Lasting {
    Damaged(&'static str),
    Told(String),
}

impl std::fmt::Display for Lasting {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Damaged(text) => text,
            Self::Told(text) => text,
        })
    }
}

impl std::error::Error for Lasting {}

fn is_lasting(error: &io::Error) -> bool {
    error.get_ref().is_some_and(|source| source.is::<Lasting>())
}

/// An error that stays until the user follows this text.
pub fn lasting(text: impl std::fmt::Display) -> io::Error {
    io::Error::other(Lasting::Told(text.to_string()))
}

fn damaged(text: &'static str) -> io::Error {
    io::Error::other(Lasting::Damaged(text))
}

/// Why the profile does not open.
pub struct Unopened {
    pub text: String,
    /// A later try cannot succeed. Only for a known cause: a login service gives up then.
    pub stays: bool,
}

pub fn refusal(root: &Path, error: &io::Error) -> Unopened {
    let source = error.get_ref();
    let mut broken = false;
    let mut told = false;
    // Without a path of its own, the error can come from any file of Sync.
    let mut denied = false;
    if let Some(lasting) = source.and_then(|source| source.downcast_ref()) {
        broken = matches!(lasting, Lasting::Damaged(_));
        told = !broken;
    } else if let Some(error) = source.and_then(|source| source.downcast_ref()) {
        let kind = journal::kind(error);
        broken = kind == io::ErrorKind::InvalidData;
        denied = kind == io::ErrorKind::PermissionDenied;
    } else if source.is_none() {
        denied = error.kind() == io::ErrorKind::PermissionDenied;
    }
    let path = root.display().to_string();
    let closed = denied.then(|| FILES.iter().find_map(|name| closed(&root.join(name))));
    let (why, stays) = match closed.flatten() {
        Some(text) => (text, true),
        None if broken && journal::is_newer(root) => (journal::NEWER.into(), true),
        None if broken => (
            format!(
                "The saved state of Sync in \"{path}\" is damaged. A new one keeps your sign-in and your files, but you add your folders again, and files that you deleted on this computer can download again. Rename this folder."
            ),
            true,
        ),
        None => (error.to_string(), told),
    };
    let why = why.split(" (os error").next().unwrap_or(&why);
    let end = if why.ends_with('.') { "" } else { "." };
    let text = if why.contains(&path) {
        format!("{why}{end}")
    } else {
        format!("Sync cannot use the folder \"{path}\". {why}{end}")
    };
    Unopened { text, stays }
}

/// What gives Sync access to this file. `None` when its owner and permissions are right.
fn closed(path: &Path) -> Option<String> {
    let user = fs::metadata(path.parent()?).ok()?.uid();
    let meta = fs::symlink_metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    let path = path.display();
    if meta.uid() != user {
        return Some(foreign(&path));
    }
    (meta.mode() & 0o600 != 0o600)
        .then(|| format!("Sync has no access to \"{path}\". Run: chmod 600 \"{path}\""))
}

fn foreign(path: &impl std::fmt::Display) -> String {
    format!(
        "Sync has no access to \"{path}\", because it belongs to another user. Run: sudo chown \"$(id -un)\" \"{path}\""
    )
}

/// Keep the path of a file that did not open. The folder needs other permissions than its files.
fn name_closed(path: &Path, error: io::Error) -> io::Error {
    if error.kind() != io::ErrorKind::PermissionDenied {
        return error;
    }
    match closed(path) {
        Some(text) => io::Error::new(error.kind(), Lasting::Told(text)),
        None => {
            let text = format!("Sync has no access to \"{}\".", path.display());
            io::Error::new(error.kind(), text)
        }
    }
}

/// What the CLI can show without a signed-in session.
pub struct SavedStop {
    pub stopped: bool,
    pub pending_move: io::Result<bool>,
}

/// Read whether the user stopped Sync, without a daemon. `NotFound` when none ever ran here.
pub fn saved_stop(root: &Path) -> io::Result<SavedStop> {
    let owner = own_used(root)?;
    journal::saved_stop(root, &owner, None)
}

/// Save whether Sync stays stopped, without a daemon. `NotFound` when none ever ran here.
pub fn save_stop(root: &Path, stopped: bool) -> io::Result<SavedStop> {
    let owner = own_used(root)?;
    journal::saved_stop(root, &owner, Some(stopped))
}

/// Read whether the user stopped Sync, only while the profile and its lock
/// still have the identity tied before ending the previous owner.
pub fn saved_stop_pinned(root: &Path, pin: ProfilePin) -> io::Result<SavedStop> {
    journal::saved_stop_pinned(root, pin, None)
}

/// Save whether Sync stays stopped, only while the profile and its lock still
/// have the identity tied before ending the previous owner.
pub fn save_stop_pinned(root: &Path, pin: ProfilePin, stopped: bool) -> io::Result<SavedStop> {
    journal::saved_stop_pinned(root, pin, Some(stopped))
}

/// Check that the named profile and its owner lock are still the pinned ones.
pub fn check_pin(root: &Path, pin: ProfilePin) -> io::Result<()> {
    journal::check_pinned(root, pin)
}

/// The profile folder and owner lock tied to a peer exchange.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProfilePin {
    pub profile_dev: u64,
    pub profile_ino: u64,
    pub lock_dev: u64,
    pub lock_ino: u64,
}

/// The peer and profile identity tied across a Stop exchange.
#[derive(Clone, Copy, Debug)]
pub struct MarkStop {
    pub peer: i32,
    pub peer_start: Option<u64>,
    #[cfg(target_os = "macos")]
    pub token: [u32; 8],
    pub profile_dev: u64,
    pub profile_ino: u64,
    pub lock_dev: u64,
    pub lock_ino: u64,
}

impl MarkStop {
    /// The profile identity without the peer, for final saved-state changes.
    pub fn pin(&self) -> ProfilePin {
        ProfilePin {
            profile_dev: self.profile_dev,
            profile_ino: self.profile_ino,
            lock_dev: self.lock_dev,
            lock_ino: self.lock_ino,
        }
    }
}

/// Verify the running owner's private lock and database identity without marking it.
pub fn verify_stop(root: &Path, expected: MarkStop) -> io::Result<()> {
    journal::verify_stop(root, expected)
}

/// Mark the profile lock for a later owner while holding exclusive profile ownership.
/// A later owner stays off; an older owner rejects the longer lock and does not resume.
pub fn mark_stop(root: &Path, expected: MarkStop) -> io::Result<()> {
    journal::mark_stop(root, expected)
}

fn own_used(root: &Path) -> io::Result<File> {
    if !exists(&root.join("runtime.sqlite"))? {
        return Err(io::ErrorKind::NotFound.into());
    }
    own(root)
}

fn exists(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn parse(text: &str) -> io::Result<(u32, Range<usize>, Accounts)> {
    let (kib, span, doc) = limit::parse(text)?;
    Ok((kib, span, folders::accounts(doc.as_table())?))
}

pub struct Profile {
    moving: Option<operation::moves::Worker>,
    move_plan: Option<Box<operation::moves::MovePlan>>,
    move_epoch: std::sync::atomic::AtomicU64,
    reads: reads::Reads,
    root: PathBuf,
    journal: journal::Journal,
    running: operation::Running,
    cleaning: operation::Cleaning,
    seen: folders::Seen,
    active: String,
    revision: u64,
    bindings: Bindings,
    left: Vec<folders::Left>,
    proposals: std::collections::VecDeque<Proposal>,
    planned: Option<Planned>,
    clock: fn() -> SystemTime,
    limits: folders::Limits,
    edits: edits::Edits,
}

#[derive(Serialize, Deserialize)]
struct Checkpoint {
    active: String,
    bindings: Bindings,
    prepared: Option<(String, Bindings)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    staged_inode: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    left: Vec<folders::Left>,
}

pub struct Planned {
    pub token: String,
    pub account: u64,
    pub name: String,
    /// Every proposed change, then deleted files and cancelled updates available to restore.
    pub items: Vec<folders::PlanItem>,
    /// How many of the items are proposed changes.
    pub changes: usize,
    revision: u64,
    scope: Vec<u8>,
    versions: BTreeMap<u64, crate::planner::Version>,
}

pub struct Proposal {
    pub token: String,
    pub preview: Preview,
    revision: u64,
    text: String,
    observed: String,
    change: Change,
}

/// What a new download-only pair would do. Its proposal has the token.
pub struct Added {
    pub token: String,
    pub name: String,
    pub pair: folders::Pair,
    /// The local folder is missing, and applying creates it.
    pub create: bool,
    pub totals: Totals,
    /// Free bytes on the drive of the local folder.
    pub free: u64,
    pub fits: bool,
    drive: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SavePhase {
    Staged,
    Checked,
    Exchanged,
}

impl Profile {
    pub fn open(root: &Path) -> io::Result<Self> {
        Self::open_with(root, |_| Ok(()))
    }

    /// Open the profile only while it is still the folder and lock that were pinned.
    pub fn open_pinned(root: &Path, pin: ProfilePin) -> io::Result<Self> {
        Self::open_with_pinned(root, pin, |_| Ok(()))
    }

    /// Use this clock for the waits of downloads.
    #[must_use]
    pub fn with_clock(self, clock: fn() -> SystemTime) -> Self {
        Self { clock, ..self }
    }

    /// Stop at other folder sizes.
    #[must_use]
    pub fn with_limits(self, limits: folders::Limits) -> Self {
        Self { limits, ..self }
    }

    pub fn now(&self) -> SystemTime {
        (self.clock)()
    }

    pub fn open_with(
        root: &Path,
        observe: impl FnMut(Boundary) -> io::Result<()>,
    ) -> io::Result<Self> {
        let lock = own(root)?;
        Self::open_locked(root, lock, observe, None)
    }

    pub fn open_with_pinned(
        root: &Path,
        pin: ProfilePin,
        observe: impl FnMut(Boundary) -> io::Result<()>,
    ) -> io::Result<Self> {
        let (lock, directory) = own_pinned(root, pin)?;
        Self::open_locked(root, lock, observe, Some((pin, &directory)))
    }

    fn open_locked(
        root: &Path,
        lock: File,
        mut observe: impl FnMut(Boundary) -> io::Result<()>,
        pinned: Option<(ProfilePin, &File)>,
    ) -> io::Result<Self> {
        let pin = pinned.map(|(pin, _)| pin);
        let files = ConfigFiles::new(root, pinned.map(|(_, directory)| directory));
        if let Some(pin) = pin {
            journal::check_pinned(root, pin)?;
        }
        let broken = || damaged("Invalid checkpoint.");
        let record = files.read("sync.db", MAX_DB);
        let (revision, active, bindings, prepared, staged_inode, left) = match record {
            Ok(record) => {
                let (revision, active) = record.split_once('\n').ok_or_else(broken)?;
                let checkpoint = match active.strip_prefix('\0') {
                    Some(json) => serde_json::from_str::<Checkpoint>(json).map_err(|_| broken())?,
                    None => Checkpoint {
                        active: active.to_owned(),
                        bindings: Bindings::default(),
                        prepared: None,
                        staged_inode: None,
                        left: Vec::new(),
                    },
                };
                let accounts = parse(&checkpoint.active).map_err(|_| broken())?.2;
                checkpoint.bindings.check(&accounts).map_err(|_| broken())?;
                (
                    revision.parse().map_err(|_| broken())?,
                    checkpoint.active,
                    checkpoint.bindings,
                    checkpoint.prepared,
                    checkpoint.staged_inode,
                    checkpoint.left,
                )
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                if let Some(pin) = pin {
                    journal::check_pinned(root, pin)?;
                    #[cfg(test)]
                    observe(Boundary::StartingConfig)?;
                }
                files.start_new(&lock)?;
                (
                    0,
                    String::new(),
                    Bindings::default(),
                    None,
                    None,
                    Vec::new(),
                )
            }
            Err(error)
                if !is_lasting(&error)
                    && error.raw_os_error().is_none()
                    && error.kind() != io::ErrorKind::PermissionDenied =>
            {
                return Err(broken());
            }
            Err(error) => return Err(error),
        };
        // A previous rename can be visible even though syncing the directory failed.
        #[cfg(target_os = "linux")]
        if let Err(error) = bindings.confirm_serials(|| files.sync()) {
            let _ = writeln!(io::stderr(), "Cannot confirm SMB checkpoint: {error}");
        }
        let journal = journal::Journal::open(root, lock, &mut observe, pin)?;
        journal.check_bindings(revision, &bindings)?;
        let held = journal.runtime()?.1;
        let mut profile = Self {
            moving: None,
            move_plan: None,
            move_epoch: Default::default(),
            reads: reads::Reads::new(root.to_owned(), journal.digests(), held),
            root: root.to_owned(),
            journal,
            running: Default::default(),
            cleaning: Default::default(),
            seen: Default::default(),
            active,
            revision,
            bindings,
            left,
            proposals: Default::default(),
            planned: None,
            clock: SystemTime::now,
            limits: folders::Limits::SHIPPED,
            edits: edits::Edits::new(root),
        };
        #[cfg(test)]
        if pin.is_some() {
            observe(Boundary::RecoveringConfig)?;
        }
        let mut conflict = files.pending()?;
        if conflict {
            let kept = files.read("config.pending", MAX_CONFIG);
            let metadata = files.pending_inode();
            let readable = kept.is_ok() && metadata.is_ok();
            // Even an exact match can be the editor's only copy after an exchange.
            let known = |text: String| {
                text == profile.active
                    || files.config().is_ok_and(|config| config == text)
                    || (prepared.as_ref().is_some_and(|(next, _)| text == *next)
                        && metadata
                            .as_ref()
                            .is_ok_and(|inode| Some(*inode) == staged_inode))
            };
            if kept.is_ok_and(known) {
                files.remove("config.pending")?;
                conflict = false;
            } else if profile.revision == 0 {
                return Err(lasting(CONFLICT));
            } else if readable && prepared.is_some() {
                profile.persist_at(
                    &files,
                    profile.revision,
                    &profile.active,
                    &profile.bindings,
                    None,
                )?;
            }
        }
        if let Some((text, bindings)) = prepared
            && !conflict
            && let Ok(config) = files.config()
        {
            if config == text {
                profile.commit_at(&files, text, bindings)?;
            } else {
                profile.persist_at(
                    &files,
                    profile.revision,
                    &profile.active,
                    &profile.bindings,
                    None,
                )?;
            }
        }
        if profile.revision == 0 {
            let text = files.config()?;
            let (limit, _, accounts) = parse(&text)
                .map_err(|error| lasting(format!("Sync cannot use config.toml. {error}")))?;
            let initial = if accounts.is_empty() {
                text
            } else {
                format!("{LIMIT} = {limit}\n")
            };
            profile.commit_at(&files, initial, Bindings::default())?;
        }
        profile.end_restores_elsewhere()?;
        let scopes = profile.bindings.scopes()?;
        profile.journal.digests().keep(&scopes)?;
        if let Some(pin) = pin {
            journal::check_pinned(root, pin)?;
        }
        Ok(profile)
    }

    pub fn deadlines(&self) -> Deadlines {
        self.journal.deadlines()
    }

    pub fn runtime(&self) -> io::Result<(u64, bool)> {
        self.journal.runtime()
    }

    /// Save Stop just before exiting. On a full drive the next owner reconciles
    /// the choice with SQLite, so this owner must not resume work.
    pub fn stop_on_exit(&self) -> io::Result<()> {
        self.reads.hold(true);
        self.cleaning.cancel();
        self.journal.stop_on_exit(&self.root)
    }

    pub fn stop(&self, stopped: bool) -> io::Result<()> {
        self.journal.stop(stopped)?;
        self.reads.hold(stopped);
        if stopped {
            self.move_epoch
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            self.cleaning.cancel();
        }
        Ok(())
    }

    fn config(&self) -> io::Result<String> {
        ConfigFiles::new(&self.root, None).config()
    }

    pub fn current(&self) -> io::Result<(u64, u32)> {
        Ok((self.revision, parse(&self.active)?.0))
    }

    fn persist(
        &self,
        revision: u64,
        text: &str,
        bindings: &Bindings,
        prepared: Option<(String, Bindings, u64)>,
    ) -> io::Result<()> {
        self.persist_at(
            &ConfigFiles::new(&self.root, None),
            revision,
            text,
            bindings,
            prepared,
        )
    }

    fn persist_at(
        &self,
        files: &ConfigFiles<'_>,
        revision: u64,
        text: &str,
        bindings: &Bindings,
        prepared: Option<(String, Bindings, u64)>,
    ) -> io::Result<()> {
        let mut record = format!("{revision}\n");
        if bindings == &Bindings::default() && prepared.is_none() && self.left.is_empty() {
            record.push_str(text);
        } else {
            record.push('\0');
            record.push_str(&serde_json::to_string(&Checkpoint {
                active: text.to_owned(),
                bindings: bindings.clone(),
                staged_inode: prepared.as_ref().map(|(_, _, inode)| *inode),
                prepared: prepared.map(|(text, bindings, _)| (text, bindings)),
                left: self.left.clone(),
            })?);
        }
        if record.len() > MAX_DB as usize {
            return Err(io::Error::other(
                "Reduce the number or depth of folder pairs.",
            ));
        }
        files.checkpoint(&record)?;
        #[cfg(target_os = "linux")]
        bindings.confirm_serials(|| Ok(()))?;
        Ok(())
    }

    /// Forget which files the user wanted back in pairs that are gone or no longer download-only.
    fn end_restores_elsewhere(&mut self) -> io::Result<()> {
        if !self.journal.has_restores() {
            return Ok(());
        }
        let mut pairs = std::collections::BTreeSet::new();
        for (account, settings) in parse(&self.active)?.2 {
            for (name, pair) in settings.pairs {
                if pair.mode == folders::Mode::Download
                    && let Some(root) = self.bindings.root(account, &name)
                    && let Some(root_marker) = root.marker.clone()
                {
                    let directory = crate::filenames::Directory {
                        account,
                        pair: name,
                        root_marker,
                        parent: pair.remote,
                    };
                    pairs.insert(journal::scope(&directory, &root.key()?)?);
                }
            }
        }
        self.journal.keep_restores(&pairs)
    }

    fn commit(&mut self, text: String, bindings: Bindings) -> io::Result<()> {
        let root = self.root.clone();
        self.commit_at(&ConfigFiles::new(&root, None), text, bindings)
    }

    fn commit_at(
        &mut self,
        files: &ConfigFiles<'_>,
        text: String,
        bindings: Bindings,
    ) -> io::Result<()> {
        self.journal.check_settings(&self.active, &text)?;
        self.journal.check_bindings(self.revision, &bindings)?;
        self.end_restores_elsewhere()?;
        let revision = self
            .revision
            .checked_add(1)
            .ok_or_else(|| io::Error::other("Revision exhausted."))?;
        bindings.check(&parse(&text)?.2)?;
        self.persist_at(files, revision, &text, &bindings, None)?;
        self.reads.retain(|account, name| {
            let root = bindings.active(account, name);
            root.is_some() && root == self.bindings.root(account, name)
        });
        self.bindings = bindings;
        self.active = text;
        self.revision = revision;
        self.discard_previews();
        if let Err(error) = self.end_restores_elsewhere() {
            eprintln!("Cannot forget old restores yet: {error}");
        }
        Ok(())
    }

    pub fn discard_previews(&mut self) {
        self.proposals.clear();
        self.planned = None;
    }

    /// Forget which files still need reading. The next plan finds them again.
    pub fn discard_reads(&self) {
        self.reads.retain(|_, _| false);
    }

    pub fn plan_pages(&mut self, catalog: &Catalog, name: String) -> io::Result<&Planned> {
        self.planned = None;
        let mut poll = self.poll(catalog, &name)?;
        self.hold_shared(catalog, &mut poll)?;
        let scope = journal::scope(&poll.baseline.directory, &poll.identity)?;
        let versions = poll
            .restorable
            .iter()
            .filter_map(|item| item.remote)
            .filter_map(|id| Some((id, catalog.version(id)?)))
            .collect();
        let (items, changes) = poll.listed(catalog);
        Ok(self.planned.insert(Planned {
            token: folders::nonce()?,
            account: catalog.account(),
            name,
            items,
            changes,
            revision: self.revision,
            scope,
            versions,
        }))
    }

    fn hold_shared(&self, catalog: &Catalog, poll: &mut folders::Poll) -> io::Result<()> {
        if poll.mode == folders::Mode::Download {
            let key = journal::scope(&poll.baseline.directory, &poll.identity)?;
            let gone = self.journal.gone(&key, catalog);
            poll.shared = self
                .journal
                .hold_shared(&key, catalog, &gone, &mut poll.items);
        }
        Ok(())
    }

    fn unchanged(&self, observed: &str) -> bool {
        self.config().is_ok_and(|text| text == observed)
    }

    pub fn planned(&self, token: &str) -> Option<&Planned> {
        self.planned.as_ref().filter(|plan| plan.token == token)
    }

    pub fn proposal(&self, token: &str) -> Option<&Proposal> {
        let proposal = self.proposals.iter().find(|p| p.token == token)?;
        self.unchanged(&proposal.observed).then_some(proposal)
    }

    /// The error when an edit or another command ended this preview.
    pub fn check_preview(&self, token: &str) -> io::Result<()> {
        let proposal = self.proposal(token);
        proposal.map(drop).ok_or_else(|| io::Error::other(EXPIRED))
    }

    pub fn first_add(&self, token: &str) -> io::Result<bool> {
        let Some(proposal) = self.proposal(token) else {
            return Ok(false);
        };
        Ok(proposal.change == Change::Add
            && Self::saved_settings(&self.active, proposal.preview.account())?
                .pairs
                .is_empty())
    }

    pub fn remote_roots(&self, account: u64) -> io::Result<Vec<FileId>> {
        let active = parse(&self.active)?.2.remove(&account).unwrap_or_default();
        Ok(active
            .pairs
            .values()
            .map(|pair| FileId::new(pair.remote))
            .collect())
    }

    pub fn preview_roots(&self, account: u64, config: &str) -> io::Result<folders::ReviewRoots> {
        self.roots(account, config, Change::Edit)
    }

    fn roots(
        &self,
        account: u64,
        config: &str,
        change: Change,
    ) -> io::Result<folders::ReviewRoots> {
        let mut accounts = parse(config)?.2;
        let settings = accounts.remove(&account).unwrap_or_default();
        let mut active = parse(&self.active)?.2;
        let previous = active.remove(&account).unwrap_or_default();
        if active != accounts {
            return Err(folders::other_account(&active, &accounts));
        }
        folders::ReviewPlan::remote_trees(
            &self.bindings,
            account,
            &self.root,
            &previous,
            &settings,
            change,
        )
    }

    pub fn proposed_roots(
        &mut self,
        account: u64,
        token: &str,
    ) -> io::Result<folders::ReviewRoots> {
        let proposal = self.proposal(token);
        let proposal = proposal.ok_or_else(|| io::Error::other(EXPIRED))?;
        let roots = self.roots(account, &proposal.text, proposal.change);
        if roots.is_err() {
            self.proposals.retain(|p| p.token != token);
        }
        roots
    }

    pub fn folders(&self, catalog: &Catalog) -> io::Result<(Settings, Vec<Status>)> {
        let (settings, statuses) = self.folder_status(catalog)?;
        Ok((
            settings,
            statuses.into_iter().map(Status::display).collect(),
        ))
    }

    pub fn folder_status(
        &self,
        catalog: &Catalog,
    ) -> io::Result<(Settings, Vec<Status<io::Error>>)> {
        let settings = parse(&self.active)?
            .2
            .remove(&catalog.account())
            .unwrap_or_default();
        let statuses = self.bindings.status(
            &self.root,
            catalog,
            &settings,
            #[cfg(target_os = "linux")]
            || {
                if !self.unchanged(&self.active) || self.root.join("config.pending").try_exists()? {
                    return Ok(());
                }
                self.persist(self.revision, &self.active, &self.bindings, None)
            },
        );
        Ok((settings, statuses))
    }

    /// The settings in use. An edit of the file can wait.
    fn saved_settings(active: &str, account: u64) -> io::Result<Settings> {
        Ok(parse(active)?.2.remove(&account).unwrap_or_default())
    }

    /// The folder pairs that download and are not paused.
    pub fn download_pairs(&self, account: u64) -> io::Result<Vec<(String, folders::Pair)>> {
        let settings = Self::saved_settings(&self.active, account)?;
        let pairs = settings.pairs.into_iter().filter(|(name, pair)| {
            pair.mode == folders::Mode::Download && self.bindings.active(account, name).is_some()
        });
        Ok(pairs.collect())
    }

    /// True until the owner can confirm the outcome of this pair's scheduled rename.
    pub fn unresolved_move(&self, account: u64, pair: &str) -> bool {
        self.move_status(account, pair).is_some()
    }

    /// Without a verified account the CLI may only disclose that a move is outstanding.
    pub fn has_unresolved_moves(&self) -> bool {
        self.journal.has_moves()
    }

    /// Relative names are private to the signed-in account and this pair.
    pub fn move_status(&self, account: u64, pair: &str) -> Option<MoveStatus<'_>> {
        let claim = self.journal.reserved_move(account, pair)?;
        Some(MoveStatus {
            state: if claim.returned {
                MoveState::Verifying
            } else {
                MoveState::MissingReply
            },
            from: &claim.from,
            to: &claim.to,
        })
    }

    /// Whether existing files are still being read.
    pub fn reading(&self) -> bool {
        self.reads.busy()
    }

    /// A failed or interrupted listing ends this pair's batch of move checks.
    pub fn end_move_sweep(&self, account: u64, pair: &str) {
        self.reads.end_sweep(account, pair);
    }

    pub fn plan_root(&self, account: u64, name: &str) -> io::Result<FileId> {
        Self::saved_settings(&self.active, account)?
            .pairs
            .get(name)
            .map(|pair| FileId::new(pair.remote))
            .ok_or_else(|| io::Error::other("Choose a configured folder pair."))
    }

    pub fn plan(&self, catalog: &Catalog, name: &str) -> io::Result<Vec<folders::PlanItem>> {
        let mut poll = self.poll(catalog, name)?;
        let cancelled = poll.cancelled_updates();
        for item in &mut poll.items {
            if item.remote.is_some_and(|id| cancelled.contains(&id)) {
                item.action = crate::planner::Action::CancelledUpdate;
            }
        }
        Ok(poll.items)
    }

    /// Compare a whole folder pair, and read the files that need it in the background.
    fn poll(&self, catalog: &Catalog, name: &str) -> io::Result<folders::Poll> {
        let poll = self.poll_file(catalog, name, None, (false, true))?;
        self.schedule_reads(catalog, name, poll, reads::Purpose::Poll)
    }

    fn schedule_reads(
        &self,
        catalog: &Catalog,
        name: &str,
        mut poll: folders::Poll,
        purpose: reads::Purpose,
    ) -> io::Result<folders::Poll> {
        self.journal
            .digests()
            .forget(&poll.scope, &poll.forgotten)?;
        let account = catalog.account();
        let settings = Self::saved_settings(&self.active, account)?;
        if let (Some(root), Some(pair)) =
            (self.bindings.root(account, name), settings.pairs.get(name))
        {
            let files = std::mem::take(&mut poll.unread);
            let folder = reads::Folder {
                scope: poll.scope.clone(),
                local: pair.local.clone(),
                root: root.clone(),
                files,
                moves: Default::default(),
            };
            if self.reads.want(account, name, folder, &mut poll, purpose)? {
                // A partial chain could release a name for a competing download.
                poll.moves.ready.clear();
                poll.checking = true;
            }
        } else {
            poll.moves.ready.clear();
        }
        Ok(poll)
    }

    fn poll_file(
        &self,
        catalog: &Catalog,
        name: &str,
        file: Option<u64>,
        flags: (bool, bool),
    ) -> io::Result<folders::Poll> {
        self.poll_with(catalog, name, file, flags, None)?
            .ok_or_else(|| io::Error::other("A synchronous scan did not finish."))
    }

    fn available_settings(&self, catalog: &Catalog, name: &str) -> io::Result<Settings> {
        let (settings, statuses) = self.folder_status(catalog)?;
        let status = statuses
            .into_iter()
            .find(|s| s.name == name)
            .ok_or_else(|| io::Error::other("Choose a configured folder pair."))?;
        if let Some(reason) = status.unavailable {
            return Err(reason);
        }
        Ok(settings)
    }

    fn poll_with(
        &self,
        catalog: &Catalog,
        name: &str,
        file: Option<u64>,
        (alone, read): (bool, bool),
        mut scan: Option<&mut folders::SurveyScan>,
    ) -> io::Result<Option<folders::Poll>> {
        self.journal.check_pair(catalog.account(), name)?;
        if let Some(worker) = scan.as_deref_mut()
            && !worker.ready(self.revision, self.runtime()?.0)?
        {
            return Ok(None);
        }
        let settings = self.available_settings(catalog, name)?;
        let items = self.bindings.plan(
            &self.root,
            catalog,
            (&settings, scan),
            folders::Request {
                name,
                revision: self.revision,
                file,
                alone,
                read,
                limit: self.limits.synced,
                seen: &self.seen,
                saved: &|scope, inode| self.reads.saved(scope, inode),
            },
            |directory, identity| {
                self.journal.check_move(&directory, identity)?;
                self.journal.baseline(directory, identity)
            },
            |root, identity| self.history(catalog, root, identity, file, alone),
        )?;
        Ok(items)
    }

    /// What the journal knows about one folder pair.
    fn history(
        &self,
        catalog: &Catalog,
        root: &crate::filenames::Directory,
        identity: &[u8],
        file: Option<u64>,
        alone: bool,
    ) -> io::Result<folders::PairHistory<'_>> {
        let key = journal::scope(root, identity)?;
        Ok(folders::PairHistory {
            pending: self.journal.pending_files(&key),
            successors: match file {
                None => self.journal.renewed(&key, catalog).successors,
                Some(_) => Vec::new(),
            },
            installed: if alone {
                Default::default()
            } else {
                self.journal.installed(&key)
            },
            folders: if alone {
                Default::default()
            } else {
                self.journal.folders(&key)
            },
            cancelled: if alone {
                Default::default()
            } else {
                self.journal.cancelled(&key, catalog)
            },
            restoring: self.journal.restoring(&key),
            known: if alone {
                Default::default()
            } else {
                self.reads.known(identity)?
            },
            removed: self.journal.removals(root, identity)?,
        })
    }

    pub fn pause(
        &mut self,
        catalog: &Catalog,
        revision: u64,
        name: &str,
        paused: bool,
    ) -> io::Result<()> {
        self.journal.check_pair(catalog.account(), name)?;
        if revision != self.revision {
            return Err(io::Error::other(STALE));
        }
        let (settings, statuses) = self.folder_status(catalog)?;
        let status = statuses
            .into_iter()
            .find(|s| s.name == name)
            .ok_or_else(|| io::Error::other("Choose a configured folder pair."))?;
        if !paused {
            if let Some(reason) = status.unavailable {
                return Err(reason);
            }
            catalog.check_locations(&settings)?;
        }
        if paused && !status.paused {
            let account = catalog.account();
            self.return_files(|of| of.account == account && of.pair == name)?;
        }
        // Taking an edit advances the revision. Wait until no reader can defer this command.
        let _ = self.refresh();
        if paused == status.paused {
            return Ok(());
        }
        let mut bindings = self.bindings.clone();
        bindings.pause(catalog.account(), name, paused)?;
        self.commit(self.active.clone(), bindings)
    }

    fn inspect(&self, catalog: &Catalog, text: &str, change: Change) -> io::Result<Preview> {
        let (limit, _, accounts) = parse(&self.active)?;
        let (next, _, proposed) = parse(text)?;
        if next != limit && change != Change::File {
            return Err(io::Error::other(
                "Edit the global download limit separately.",
            ));
        }
        let (root, bindings) = (&self.root, &self.bindings);
        Preview::inspect(
            root,
            catalog,
            accounts,
            proposed,
            bindings,
            change,
            self.limits,
        )
    }

    pub fn preview(
        &mut self,
        catalog: &Catalog,
        revision: u64,
        text: String,
    ) -> io::Result<&Proposal> {
        let preview = self.inspect(catalog, &text, Change::Edit)?;
        self.propose(revision, text, Change::Edit, preview)
    }

    fn propose(
        &mut self,
        revision: u64,
        text: String,
        change: Change,
        preview: Preview,
    ) -> io::Result<&Proposal> {
        let observed = self.config()?;
        let known = observed == self.active && change != Change::File;
        if revision != self.revision || !(known || observed == text) {
            return Err(io::Error::other(STALE));
        }
        let mut reviewed = preview.observations.len();
        let recent = self.proposals.iter().rev().take(7).take_while(|proposal| {
            reviewed += proposal.preview.observations.len();
            reviewed <= MAX_REVIEWED
        });
        let kept = recent.count();
        self.proposals.drain(..self.proposals.len() - kept);
        self.proposals.push_back(Proposal {
            token: folders::nonce()?,
            preview,
            revision,
            text,
            observed,
            change,
        });
        self.proposals.back().ok_or_else(|| io::Error::other(STALE))
    }

    /// The settings of an account before one pair is added or removed.
    fn settled(&mut self, account: u64) -> io::Result<Settings> {
        self.refresh()?;
        Self::saved_settings(&self.active, account)
    }

    /// Preview one new download-only pair on the current settings.
    pub fn add(&mut self, catalog: &Catalog, remote: u64, local: &Path) -> io::Result<Added> {
        let account = catalog.account();
        let settings = self.settled(account)?;
        let local = folders::place(local)?;
        let (name, taken) = self.name(catalog, remote, &local, &settings)?;
        let path = local.to_str().ok_or(io::ErrorKind::InvalidInput)?;
        let text = folders::with_pair(&self.active, account, &name, path, remote);
        let preview = self.inspect(catalog, &text, Change::Add)?;
        if let Some(pair) = taken {
            let text = format!("{pair} is the name of another folder pair now.");
            let reason = Forbidden::NameTaken(pair);
            return Err(folders::forbid(reason, io::Error::other(text)));
        }
        self.clear_left()?;
        self.check_copy(account, &local)?;
        let token = self.propose(self.revision, text, Change::Add, preview)?;
        let token = token.token.clone();
        Ok(self.measure(catalog, &token, &name)?.0)
    }

    /// What this preview does with one pair, and whether files that were here before download again.
    fn measure(&self, catalog: &Catalog, token: &str, name: &str) -> io::Result<(Added, bool)> {
        let proposal = self.proposal(token);
        let preview = &proposal.ok_or_else(|| io::Error::other(STALE))?.preview;
        let pair = preview.settings.pairs[name].clone();
        let (mut totals, mut again) = (Totals::default(), false);
        if pair.mode == folders::Mode::Download {
            let mut poll = preview.poll(
                &self.root,
                folders::Request {
                    name,
                    revision: self.revision,
                    file: None,
                    alone: false,
                    read: false,
                    limit: self.limits.synced,
                    seen: &self.seen,
                    saved: &|scope, inode| self.reads.saved(scope, inode),
                },
                |directory, identity| self.journal.baseline(directory, identity),
                |root, identity| self.history(catalog, root, identity, None, false),
            )?;
            self.hold_shared(catalog, &mut poll)?;
            totals = preview.totals(name, &poll)?;
            again = self.journal.were_here(catalog.account(), &poll.items)?;
        }
        let nearest = folders::nearest(&pair.local)?;
        let free = folders::free(&nearest)?;
        let added = Added {
            create: preview.creates(name),
            fits: totals.download.bytes <= free,
            totals,
            free,
            drive: nearest.metadata()?.dev(),
            pair,
            token: token.to_owned(),
            name: name.to_owned(),
        };
        Ok((added, again))
    }

    /// The name for a new pair. The history of a folder belongs to its pair name, so a folder that
    /// Sync knows keeps its last name, and no other folder gets that name. The second name is set
    /// when another pair has the last name already.
    fn name(
        &self,
        catalog: &Catalog,
        remote: u64,
        local: &Path,
        settings: &Settings,
    ) -> io::Result<(String, Option<String>)> {
        let histories = self.journal.histories(catalog.account())?;
        let mut last = None;
        if let Some((marker, identity, _)) = folders::known(local, &self.root)? {
            let same = histories.iter().filter(|(directory, id, _)| {
                directory.root_marker == marker && directory.parent == remote && *id == identity
            });
            let latest = same.max_by_key(|(_, _, revision)| *revision);
            last = latest.map(|(directory, ..)| directory.pair.clone());
        }
        if let Some(name) = &last
            && !settings.pairs.contains_key(name)
        {
            return Ok((name.clone(), None));
        }
        let known = histories.into_iter().map(|(directory, ..)| directory.pair);
        let taken = known.chain(settings.pairs.keys().cloned()).collect();
        let folder = folders::folder_name(catalog, remote)?;
        Ok((folders::pair_name(&folder, remote, &taken), last))
    }

    /// Preview the end of one pair without put.io. Both copies stay. Without an account, the name
    /// must be the only one.
    pub fn remove(
        &mut self,
        account: Option<u64>,
        name: &str,
    ) -> io::Result<(&Proposal, folders::Pair)> {
        self.refresh()?;
        let accounts = parse(&self.active)?.2;
        let found = accounts.iter().filter_map(|(id, settings)| {
            let pair = settings.pairs.get(name)?;
            account
                .is_none_or(|account| account == *id)
                .then_some((*id, pair))
        });
        let found: Vec<_> = found.collect();
        let (account, pair) = match found[..] {
            [(id, pair)] => (id, pair.clone()),
            [] => {
                let error = io::Error::other("Choose a configured folder pair.");
                let mine = |id: &u64| account.is_none_or(|account| account == *id);
                let known = accounts.iter().filter(|(id, _)| mine(id));
                let known = known.flat_map(|(_, settings)| settings.pairs.keys().cloned());
                let reason = Forbidden::NoPair(name.to_owned(), known.collect());
                return Err(folders::forbid(reason, error));
            }
            _ => {
                return Err(io::Error::other(format!(
                    "More than one put.io account has a folder named {name}. Sign in first."
                )));
            }
        };
        let text = folders::without_pair(&self.active, account, name)?;
        let preview = Preview::without(accounts, &self.bindings, account, name)?;
        let proposal = self.propose(self.revision, text, Change::Remove, preview)?;
        Ok((proposal, pair))
    }

    /// Whether this is the preview of a removal, which needs no listing.
    pub fn removes(&self, token: &str) -> bool {
        let mut proposals = self.proposals.iter();
        proposals.any(|p| p.token == token && p.change == Change::Remove)
    }

    /// Apply the preview of a removal. The private folder on another drive is deleted later.
    pub fn apply_removal(
        &mut self,
        token: &str,
        observe: impl FnMut(SavePhase) -> io::Result<()>,
    ) -> io::Result<()> {
        self.accept(None, token, observe)
    }

    pub fn apply(
        &mut self,
        catalog: &Catalog,
        token: &str,
        observe: impl FnMut(SavePhase) -> io::Result<()>,
    ) -> io::Result<()> {
        self.accept(Some(catalog), token, observe)
    }

    fn accept(
        &mut self,
        catalog: Option<&Catalog>,
        token: &str,
        observe: impl FnMut(SavePhase) -> io::Result<()>,
    ) -> io::Result<()> {
        let stale = || io::Error::other(EXPIRED);
        let proposal = self
            .proposals
            .iter()
            .position(|p| p.token == token)
            .and_then(|index| self.proposals.remove(index))
            .ok_or_else(stale)?;
        if self.revision != proposal.revision
            || self.config()? != proposal.observed
            || self.root.join("config.pending").try_exists()?
        {
            return Err(stale());
        }
        let checked = self.check_change(catalog, &proposal);
        if let Err(error) = checked {
            if SettingsRead::needed(&error) {
                self.proposals.push_back(proposal);
            }
            return Err(error);
        }
        if proposal.text == self.active {
            return Ok(());
        }
        let bindings = proposal.preview.bind(&self.root)?;
        let saved = self.save(proposal.observed, proposal.text, bindings, observe);
        saved.map_err(|error| unwritten(SAVE, &self.root, error))
    }

    fn check_change(&mut self, catalog: Option<&Catalog>, proposal: &Proposal) -> io::Result<()> {
        self.journal.check_settings(&self.active, &proposal.text)?;
        let stale = || io::Error::other(EXPIRED);
        if proposal.change != Change::Remove {
            let catalog = catalog.ok_or_else(stale)?;
            let mut current = self.inspect(catalog, &proposal.text, proposal.change)?;
            self.forgive_arrivals(&proposal.preview, &mut current)?;
            if current != proposal.preview {
                return Err(stale());
            }
        }
        if proposal.text == self.active {
            return Ok(());
        }
        self.return_changed(&proposal.text)
    }

    /// Return the user's files before these settings change their pairs.
    fn return_changed(&mut self, text: &str) -> io::Result<()> {
        self.journal.check_settings(&self.active, text)?;
        let (now, next) = (parse(&self.active)?.2, parse(text)?.2);
        self.return_files(|of| {
            let [now, next] = [&now, &next].map(|all| all.get(&of.account)?.pairs.get(&of.pair));
            now != next
        })
    }

    fn save(
        &mut self,
        observed: String,
        text: String,
        mut bindings: Bindings,
        mut observe: impl FnMut(SavePhase) -> io::Result<()>,
    ) -> io::Result<()> {
        self.journal.check_settings(&self.active, &text)?;
        self.clear_left()?;
        let leaving = self.bindings.leaving(&bindings, &parse(&self.active)?.2);
        let left = [&self.left[..], &leaving].concat();
        bindings.claim(&self.bindings, &left, &parse(&text)?.2, &self.root)?;
        self.left = left;
        if observed == text {
            if self.config()? != text {
                return Err(io::Error::other(EXPIRED));
            }
            observe(SavePhase::Staged)?;
            self.commit(text, bindings)?;
            return observe(SavePhase::Exchanged);
        }
        self.exchange(text, bindings, observe)
    }

    /// Delete the empty private folders of removed pairs. One that is out of reach, still has a
    /// file or is not ours stays, and so does what Sync knows about it.
    fn clear_left(&mut self) -> io::Result<()> {
        if self.left.is_empty() || !self.unchanged(&self.active) {
            return Ok(());
        }
        let busy = self.journal.unfinished()?;
        let all = std::mem::take(&mut self.left);
        let mut kept = all.clone();
        kept.retain(|left| {
            let mut busy = busy.iter();
            let busy = busy.any(|(directory, identity)| {
                let same = left.is(directory.account, &directory.root_marker, identity);
                same.unwrap_or(true)
            });
            !self.bindings.uses(left) && (busy || !left.discard(&self.root).unwrap_or(false))
        });
        let changed = kept != all;
        self.left = kept;
        if changed
            && let Err(error) = self.persist(self.revision, &self.active, &self.bindings, None)
        {
            self.left = all;
            return Err(error);
        }
        Ok(())
    }

    pub fn set_limit(
        &mut self,
        revision: u64,
        kib: u32,
        observe: impl FnMut(SavePhase) -> io::Result<()>,
    ) -> io::Result<()> {
        self.edit_limit(revision, |text| limit::edit(text, kib), observe)
    }

    /// Set a pair's download limit, or clear it to use only the global limit.
    pub fn set_folder_limit(
        &mut self,
        account: u64,
        revision: u64,
        name: &str,
        kib: Option<u32>,
        observe: impl FnMut(SavePhase) -> io::Result<()>,
    ) -> io::Result<()> {
        self.edit_limit(
            revision,
            |text| limit::edit_folder(text, account, name, kib),
            observe,
        )
    }

    fn edit_limit(
        &mut self,
        revision: u64,
        edit: impl FnOnce(&str) -> io::Result<String>,
        observe: impl FnMut(SavePhase) -> io::Result<()>,
    ) -> io::Result<()> {
        self.refresh()?;
        if revision != self.revision {
            return Err(io::Error::other(STALE));
        }
        let next = edit(&self.active)?;
        if next == self.active {
            return Ok(());
        }
        self.exchange(next, self.bindings.clone(), observe)
    }

    fn exchange(
        &mut self,
        next: String,
        bindings: Bindings,
        mut observe: impl FnMut(SavePhase) -> io::Result<()>,
    ) -> io::Result<()> {
        self.journal.check_settings(&self.active, &next)?;
        self.journal.check_bindings(self.revision, &bindings)?;
        parse(&next)?;
        let pending = self.root.join("config.pending");
        let path = self.root.join("config.toml");
        stage_pending(&pending, &next, |inode| {
            self.persist(
                self.revision,
                &self.active,
                &self.bindings,
                Some((next.clone(), bindings.clone(), inode)),
            )
        })?;
        observe(SavePhase::Staged)?;
        if self.config()? != self.active {
            fs::remove_file(pending)?;
            return Err(io::Error::other(STALE));
        }
        observe(SavePhase::Checked)?;
        renameat_with(CWD, &pending, CWD, &path, RenameFlags::EXCHANGE)?;
        File::open(&self.root)?.sync_all()?;
        observe(SavePhase::Exchanged)?;
        let displaced = read(&pending, MAX_CONFIG)?;
        if displaced != self.active {
            // Older readers identify a staged command by its text alone.
            self.persist(self.revision, &self.active, &self.bindings, None)?;
            return Err(io::Error::other(CONFLICT));
        }
        fs::remove_file(pending)?;
        if self.config()? != next {
            return Err(io::Error::other(STALE));
        }
        self.commit(next, bindings)
    }
}

#[test]
fn only_a_known_cause_stays() -> io::Result<()> {
    use rusqlite::{Error, ffi};
    let root = tempfile::tempdir()?;
    drop(Profile::open(root.path())?);
    let sqlite = |code| io::Error::other(Error::SqliteFailure(ffi::Error::new(code), None));
    let system = |errno: rustix::io::Errno| io::Error::from(errno);
    use rustix::io::Errno;
    for error in [
        sqlite(ffi::SQLITE_CANTOPEN),
        sqlite(ffi::SQLITE_FULL),
        sqlite(ffi::SQLITE_IOERR),
        sqlite(ffi::SQLITE_NOMEM),
        sqlite(ffi::SQLITE_BUSY),
        system(Errno::NOSPC),
        system(Errno::DQUOT),
        system(Errno::IO),
        system(Errno::MFILE),
        system(Errno::NFILE),
        system(Errno::NOENT),
        system(Errno::ACCESS),
        system(Errno::ROFS),
        io::Error::other("something new"),
    ] {
        let refusal = refusal(root.path(), &error);
        assert!(!refusal.stays, "{}", refusal.text);
    }
    for error in [sqlite(ffi::SQLITE_NOTADB), sqlite(ffi::SQLITE_CORRUPT)] {
        assert!(refusal(root.path(), &error).stays);
    }
    let lock = root.path().join("owner.lock");
    fs::set_permissions(lock, std::os::unix::fs::PermissionsExt::from_mode(0o000))?;
    for error in [sqlite(ffi::SQLITE_CANTOPEN), system(Errno::ACCESS)] {
        assert!(refusal(root.path(), &error).stays, "a named file");
    }
    Ok(())
}

#[test]
fn only_the_files_of_sync_are_blamed() -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let root = tempfile::tempdir()?;
    drop(Profile::open(root.path())?);
    let note = root.path().join("a-note.txt");
    fs::write(&note, "mine")?;
    fs::set_permissions(&note, fs::Permissions::from_mode(0o444))?;
    let denied = io::Error::from(io::ErrorKind::PermissionDenied);
    assert!(!refusal(root.path(), &denied).stays);
    let path = root.path().join("sync.db");
    let kept = name_closed(&path, io::ErrorKind::PermissionDenied.into());
    let kept = refusal(root.path(), &kept);
    assert!(kept.text.contains("sync.db"), "{}", kept.text);
    assert!(!kept.stays, "nothing explains it");
    assert!(foreign(&path.display()).contains("Run: sudo chown"));
    Ok(())
}

#[test]
fn a_file_without_permission_is_named_without_a_system_error() -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let root = tempfile::tempdir()?;
    let mut profile = Profile::open(root.path())?;
    let config = root.path().join("config.toml");
    fs::set_permissions(&config, fs::Permissions::from_mode(0o000))?;
    let text = profile.refresh().unwrap_err().to_string();
    let named = format!("chmod 600 \"{}\"", config.display());
    assert!(text.contains(&named), "{text}");
    assert!(!text.contains("os error"), "{text}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::SavePhase::{Checked, Exchanged, Staged};
    use super::*;

    fn swap_during_open(at: Boundary, prepared: bool) -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().join("profile");
        let moved = dir.path().join("moved");
        let other = dir.path().join("other");
        fs::create_dir(&root)?;
        fs::create_dir(&other)?;
        if at == Boundary::StartingConfig {
            fs::write(root.join("owner.lock"), "")?;
            fs::write(other.join("config.new"), "other settings")?;
        } else {
            fs::write(root.join("config.toml"), ORIGINAL)?;
            let mut profile = Profile::open(&root)?;
            if prepared {
                let crash = profile.set_limit(1, 3, |_| Err(io::Error::other("process exit")));
                assert_eq!(crash.unwrap_err().to_string(), "process exit");
            } else {
                fs::write(root.join("config.pending"), ORIGINAL)?;
            }
            fs::write(other.join("config.pending"), ORIGINAL)?;
            fs::write(other.join("config.toml"), PROPOSED)?;
            fs::write(other.join("sync.db"), "other checkpoint")?;
            fs::write(other.join("sync.db.new"), "other staging")?;
        }
        let folder = root.metadata()?;
        let owner = root.join("owner.lock").metadata()?;
        let pin = ProfilePin {
            profile_dev: folder.dev(),
            profile_ino: folder.ino(),
            lock_dev: owner.dev(),
            lock_ino: owner.ino(),
        };
        let result = Profile::open_with_pinned(&root, pin, |phase| {
            if phase == at {
                fs::rename(&root, &moved)?;
                fs::rename(&other, &root)?;
            }
            Ok(())
        });
        assert!(moved.exists());
        if at == Boundary::StartingConfig {
            assert!(!root.join("config.toml").try_exists()?);
            assert_eq!(
                fs::read_to_string(moved.join("config.toml"))?,
                DEFAULT_CONFIG
            );
            assert_eq!(
                fs::read_to_string(root.join("config.new"))?,
                "other settings"
            );
        } else {
            assert_eq!(
                fs::read_to_string(root.join("sync.db"))?,
                "other checkpoint"
            );
            assert_eq!(
                fs::read_to_string(root.join("sync.db.new"))?,
                "other staging"
            );
            assert_eq!(fs::read_to_string(root.join("config.pending"))?, ORIGINAL);
            assert_eq!(
                fs::read_to_string(moved.join("sync.db"))?,
                format!("1\n{ORIGINAL}")
            );
            assert!(!moved.join("config.pending").try_exists()?);
        }
        assert_eq!(
            result.err().expect("profile moved").to_string(),
            pinned_changed().to_string()
        );
        Ok(())
    }

    #[test]
    fn pinned_config_start_survives_a_swap() -> io::Result<()> {
        swap_during_open(Boundary::StartingConfig, false)
    }

    #[test]
    fn pinned_config_recovery_survives_a_swap() -> io::Result<()> {
        swap_during_open(Boundary::RecoveringConfig, true)
    }

    #[test]
    fn pinned_config_cleanup_survives_a_swap() -> io::Result<()> {
        swap_during_open(Boundary::RecoveringConfig, false)
    }

    #[test]
    fn only_an_empty_profile_receives_default_settings() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let config = dir.path().join("config.toml");
        fs::write(dir.path().join("config.new"), "interrupted")?;
        assert_eq!(Profile::open(dir.path())?.current()?, (1, 1_048_576));
        assert_eq!(fs::read_to_string(&config)?, DEFAULT_CONFIG);
        assert!(!dir.path().join("config.new").exists());

        fs::remove_file(&config)?;
        let mut profile = Profile::open(dir.path())?;
        assert_eq!(profile.current()?, (1, 1_048_576));
        let error = profile.refresh().unwrap_err().to_string();
        assert!(error.starts_with("config.toml is missing."), "{error}");
        assert!(!config.exists());
        Ok(())
    }

    #[test]
    fn any_saved_state_prevents_default_settings() -> io::Result<()> {
        for name in ["owner.lock", "runtime.sqlite", "config.pending"] {
            let dir = tempfile::tempdir()?;
            fs::write(dir.path().join(name), "saved")?;
            let error = Profile::open(dir.path()).err().expect("missing settings");
            assert_eq!(error.to_string(), missing().to_string(), "{name}");
            assert!(!dir.path().join("config.toml").exists(), "{name}");
        }
        let dir = tempfile::tempdir()?;
        let config = dir.path().join("config.toml");
        std::os::unix::fs::symlink("elsewhere", &config)?;
        assert!(Profile::open(dir.path()).is_err());
        assert_eq!(fs::read_link(&config)?, Path::new("elsewhere"));
        assert!(!dir.path().join("elsewhere").exists());
        Ok(())
    }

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
                    let mut profile = recovered?;
                    assert_eq!(profile.refresh().unwrap_err().to_string(), CONFLICT);
                    assert_eq!(profile.current()?, (1, 1));
                    assert_eq!(current, proposed);
                    assert_eq!(fs::read_to_string(&pending)?, manual);
                    fs::rename(&pending, &path)?;
                    profile.refresh()?;
                    assert_eq!(profile.current()?, (2, 2));
                } else if edited {
                    assert_eq!(current, manual);
                    let mut profile = recovered?;
                    if pending.exists() {
                        assert_eq!(profile.refresh().unwrap_err().to_string(), CONFLICT);
                        assert_eq!(fs::read_to_string(&pending)?, proposed);
                        fs::remove_file(&pending)?;
                    }
                    profile.refresh()?;
                    assert_eq!(profile.current()?, (2, 2));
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

    #[test]
    fn a_restart_keeps_the_only_copy_of_an_edit() -> io::Result<()> {
        let (old, mine) = (
            "download_limit_kib = 1\n",
            "# mine\ndownload_limit_kib = 2\n",
        );
        let saved = "download_limit_kib = 3\n";
        for (config, kept) in [(old, true), (saved, true), (mine, false)] {
            let dir = tempfile::tempdir()?;
            let path = dir.path().join("config.toml");
            let pending = dir.path().join("config.pending");
            fs::write(&path, old)?;
            let mut profile = Profile::open(dir.path())?;
            let edited = profile.set_limit(1, 3, |phase| match phase {
                Checked => fs::write(&path, mine),
                _ => Ok(()),
            });
            assert_eq!(edited.unwrap_err().to_string(), CONFLICT);
            assert_eq!(fs::read_to_string(&pending)?, mine);
            fs::write(&path, config)?;
            drop(profile);
            for _ in 0..2 {
                let mut profile = Profile::open(dir.path())?;
                assert_eq!(profile.refresh().is_err(), kept, "{config}");
                assert_eq!(pending.exists(), kept, "{config}");
            }
            if kept {
                assert_eq!(fs::read_to_string(&pending)?, mine);
            }
        }
        Ok(())
    }

    const ORIGINAL: &str = "download_limit_kib = 1\n# one\n# two\n";
    const PROPOSED: &str = "download_limit_kib = 3\n# one\n# two\n";
    const PREFIX: &str = "download_limit_kib = 3\n# one\n";

    #[test]
    fn a_restart_keeps_an_identical_edit_after_a_third_edit() -> io::Result<()> {
        saved_conflict(PROPOSED, "download_limit_kib = 4\n")
    }

    #[test]
    fn an_exit_at_exchange_keeps_an_identical_edit_after_a_third_edit() -> io::Result<()> {
        for config in ["download_limit_kib = 4\n", ORIGINAL] {
            let dir = tempfile::tempdir()?;
            let path = dir.path().join("config.toml");
            fs::write(&path, ORIGINAL)?;
            let mut profile = Profile::open(dir.path())?;
            let result = profile.set_limit(1, 3, |phase| match phase {
                Checked => fs::write(&path, PROPOSED),
                Exchanged => Err(io::Error::other("process exit")),
                Staged => Ok(()),
            });
            assert_eq!(result.unwrap_err().to_string(), "process exit");
            drop(profile);
            check_restarts(dir.path(), PROPOSED, config)?;
        }
        Ok(())
    }

    #[test]
    fn an_unreadable_pending_file_keeps_the_prepared_save() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let pending = root.join("config.pending");
        let checkpoint = root.join("sync.db");
        fs::write(root.join("config.toml"), ORIGINAL)?;
        let mut profile = Profile::open(root)?;
        let crash = profile.set_limit(1, 3, |_| Err(io::Error::other("process exit")));
        assert_eq!(crash.unwrap_err().to_string(), "process exit");
        drop(profile);
        let prepared = fs::read(&checkpoint)?;
        fs::write(&pending, [0xff])?;
        let mut profile = Profile::open(root)?;
        assert_eq!(profile.refresh().unwrap_err().to_string(), CONFLICT);
        assert_eq!(fs::read(&checkpoint)?, prepared);
        assert_eq!(fs::read(&pending)?, [0xff]);
        drop(profile);
        fs::write(&pending, PROPOSED)?;
        let mut profile = Profile::open(root)?;
        profile.refresh()?;
        assert_eq!(profile.current()?, (1, 1));
        assert!(!pending.try_exists()?);
        Ok(())
    }

    #[test]
    fn a_legacy_checkpoint_keeps_an_ambiguous_edit() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        fs::write(root.join("config.toml"), ORIGINAL)?;
        let profile = Profile::open(root)?;
        drop(profile);
        let legacy = serde_json::json!({
            "active": ORIGINAL,
            "bindings": Bindings::default(),
            "prepared": [PROPOSED, Bindings::default()],
        });
        for config in [ORIGINAL, "download_limit_kib = 4\n"] {
            fs::write(root.join("sync.db"), format!("1\n\0{legacy}"))?;
            fs::write(root.join("config.pending"), PROPOSED)?;
            check_restarts(root, PROPOSED, config)?;
        }
        Ok(())
    }

    #[test]
    fn a_restart_keeps_an_identical_edit_after_restoring_the_original() -> io::Result<()> {
        saved_conflict(PROPOSED, ORIGINAL)
    }

    #[test]
    fn a_restart_keeps_an_edit_that_only_removed_lines() -> io::Result<()> {
        prefix_conflict(PROPOSED)
    }

    #[test]
    fn a_restart_keeps_a_prefix_after_a_third_edit() -> io::Result<()> {
        prefix_conflict("download_limit_kib = 4\n")
    }

    #[test]
    fn a_restart_keeps_a_prefix_after_restoring_the_original() -> io::Result<()> {
        prefix_conflict(ORIGINAL)
    }

    fn prefix_conflict(config: &str) -> io::Result<()> {
        saved_conflict(PREFIX, config)?;
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        fs::write(root.join("config.toml"), ORIGINAL)?;
        let mut profile = Profile::open(root)?;
        let crash = profile.set_limit(1, 3, |_| Err(io::Error::other("process exit")));
        assert_eq!(crash.unwrap_err().to_string(), "process exit");
        drop(profile);
        fs::write(root.join("config.pending"), PREFIX)?;
        check_restarts(root, PREFIX, config)
    }

    fn saved_conflict(mine: &str, config: &str) -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("config.toml");
        let pending = dir.path().join("config.pending");
        fs::write(&path, ORIGINAL)?;
        let mut profile = Profile::open(dir.path())?;
        let edited = profile.set_limit(1, 3, |phase| match phase {
            Checked => fs::write(&path, mine),
            _ => Ok(()),
        });
        assert_eq!(edited.unwrap_err().to_string(), CONFLICT);
        assert_eq!(fs::read_to_string(&pending)?, mine);
        let checkpoint = fs::read_to_string(dir.path().join("sync.db"))?;
        assert_eq!(checkpoint, format!("1\n{ORIGINAL}"));
        drop(profile);
        check_restarts(dir.path(), mine, config)
    }

    fn check_restarts(root: &Path, mine: &str, config: &str) -> io::Result<()> {
        let path = root.join("config.toml");
        let pending = root.join("config.pending");
        fs::write(&path, config)?;
        for _ in 0..2 {
            let mut profile = Profile::open(root)?;
            assert_eq!(fs::read_to_string(&path)?, config);
            assert!(pending.try_exists()?, "restart deleted the editor's copy");
            assert_eq!(profile.current()?, (1, 1));
            assert_eq!(profile.refresh().unwrap_err().to_string(), CONFLICT);
            assert_eq!(fs::read_to_string(&pending)?, mine);
            let checkpoint = fs::read_to_string(root.join("sync.db"))?;
            assert_eq!(checkpoint, format!("1\n{ORIGINAL}"));
        }
        Ok(())
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn staging_cleans_up_a_failed_write() -> io::Result<()> {
        if std::env::var_os("SYNC_TEST_LIMIT_FILE_SIZE").is_none() {
            let output = std::process::Command::new("sh")
                .args(["-ec", "trap '' XFSZ; ulimit -f 0; exec \"$@\"", "sh"])
                .arg(std::env::current_exe()?)
                .args([
                    "--exact",
                    "profile::tests::staging_cleans_up_a_failed_write",
                ])
                .env("SYNC_TEST_LIMIT_FILE_SIZE", "1")
                .output()?;
            assert!(output.status.success(), "{output:?}");
            assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
            return Ok(());
        }
        let dir = tempfile::tempdir()?;
        let pending = dir.path().join("config.pending");
        let error = stage_pending(&pending, DEFAULT_CONFIG, |_| unreachable!()).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::FileTooLarge);
        assert_eq!(fs::read_dir(dir.path())?.count(), 0);
        Ok(())
    }

    #[test]
    fn staging_leaves_a_replacement_alone() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let pending = dir.path().join("config.pending");
        for fail in [true, false] {
            let mut staged = PathBuf::new();
            let error = stage_pending(&pending, DEFAULT_CONFIG, |_| {
                staged = fs::read_dir(dir.path())?.next().unwrap()?.path();
                fs::remove_file(&staged)?;
                fs::write(&staged, "mine")?;
                if fail {
                    return Err(io::ErrorKind::StorageFull.into());
                }
                Ok(())
            })
            .unwrap_err();
            if fail {
                assert_eq!(error.kind(), io::ErrorKind::StorageFull);
            }
            assert!(!pending.try_exists()?);
            let collision = create_new(&staged).unwrap_err();
            assert_eq!(collision.kind(), io::ErrorKind::AlreadyExists);
            assert_eq!(fs::read_to_string(&staged)?, "mine");
            fs::remove_file(staged)?;
        }
        Ok(())
    }

    #[test]
    fn staging_never_replaces_an_existing_pending_edit() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let pending = dir.path().join("config.pending");
        fs::write(&pending, "mine")?;
        let error = stage_pending(&pending, DEFAULT_CONFIG, |_| Ok(())).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read_to_string(&pending)?, "mine");
        assert_eq!(fs::read_dir(dir.path())?.count(), 1);
        Ok(())
    }

    #[test]
    fn an_interrupted_stage_does_not_block_the_next_save() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let profile = Profile::open(dir.path())?;
        let next = "download_limit_kib = 3\n";
        profile.persist(
            1,
            DEFAULT_CONFIG,
            &profile.bindings,
            Some((next.into(), Bindings::default(), 1)),
        )?;
        let other = dir.path().join("config.0123456789abcdef.tmp");
        fs::write(&other, "download_li")?;
        drop(profile);
        let mut profile = Profile::open(dir.path())?;
        profile.refresh()?;
        assert_eq!(profile.current()?, (1, 1_048_576));
        profile.set_limit(1, 3, |_| Ok(()))?;
        assert_eq!(fs::read_to_string(dir.path().join("config.toml"))?, next);
        assert_eq!(fs::read_to_string(other)?, "download_li");
        Ok(())
    }

    #[test]
    fn a_restart_keeps_an_ambiguous_partial_save() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("config.toml");
        let pending = dir.path().join("config.pending");
        fs::write(&path, "download_limit_kib = 1\n")?;
        let mut profile = Profile::open(dir.path())?;
        let crash = profile.set_limit(1, 3, |_| Err(io::Error::other("process exit")));
        assert!(crash.is_err());
        drop(profile);
        fs::write(&pending, "download_li")?;
        for _ in 0..2 {
            let mut profile = Profile::open(dir.path())?;
            assert_eq!(profile.refresh().unwrap_err().to_string(), CONFLICT);
            assert_eq!(fs::read_to_string(&pending)?, "download_li");
            assert_eq!(profile.current()?, (1, 1));
        }
        Ok(())
    }

    #[test]
    fn a_new_pair_is_saved_in_full_or_not_at_all_at_each_boundary() -> io::Result<()> {
        for crash in [Some(Staged), Some(Checked), Some(Exchanged), None] {
            let dir = tempfile::tempdir()?;
            let base = dir.path().canonicalize()?;
            let (root, local) = (base.join("profile"), base.join("Media/Films"));
            fs::create_dir(&root)?;
            let original = "# mine\ndownload_limit_kib = 1\n";
            fs::write(root.join("config.toml"), original)?;
            let films = folders::Entry {
                id: FileId::new(1),
                parent: FileId::ROOT,
                name: "Films".into(),
                directory: true,
                version: None,
            };
            let catalog = Catalog::new(7, [films])?.with_complete_trees(&[FileId::new(1)])?;
            let mut profile = Profile::open(&root)?;
            let added = profile.add(&catalog, 1, &local)?;
            assert!(added.create && !local.exists());
            assert_eq!(fs::read_to_string(root.join("config.toml"))?, original);
            let result = profile.apply(&catalog, &added.token, |phase| match crash {
                Some(crash) if crash == phase => Err(io::Error::other("process exit")),
                _ => Ok(()),
            });
            assert_eq!(result.is_ok(), crash.is_none(), "{crash:?}");
            drop(profile);

            let mut profile = Profile::open(&root)?;
            let text = fs::read_to_string(root.join("config.toml"))?;
            let saved = matches!(crash, Some(Exchanged) | None);
            assert_eq!(profile.download_pairs(7)?.len(), usize::from(saved));
            assert_eq!(text == original, !saved, "{crash:?}");
            assert!(text.starts_with(original) && local.is_dir());
            if !saved {
                let added = profile.add(&catalog, 1, &local)?;
                assert!(!added.create);
                profile.apply(&catalog, &added.token, |_| Ok(()))?;
            }
            let (removal, _) = profile.remove(None, "Films")?;
            let token = removal.token.clone();
            profile.apply_removal(&token, |_| Ok(()))?;
            assert_eq!(fs::read_to_string(root.join("config.toml"))?, original);
            assert!(profile.download_pairs(7)?.is_empty() && local.is_dir());
        }
        Ok(())
    }
}
