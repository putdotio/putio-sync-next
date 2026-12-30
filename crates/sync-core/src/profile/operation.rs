use super::{Boundary, Profile};
use crate::filenames::{Directory, Mapping, NameMap};
use crate::folders::{Catalog, Poll, Seen, Staging, Stamp, Subfolder, WriteDenied, receipt};
use crate::planner::{Action, Baseline, Local, Receipt, Verified, Version};
use rustix::fs::{AtFlags, Mode, OFlags, RenameFlags, openat, renameat_with, statat, unlinkat};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, Write};
use std::os::unix::fs::MetadataExt;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

mod access;
mod fetch;
pub(super) mod moves;
mod previous;
mod removals;
mod restore;
mod rollback;
mod stage;
pub mod upload;

pub(in crate::profile) use fetch::Running;
pub use fetch::{Fetch, Fetched, Started};
pub(in crate::profile) use previous::Cleaning;
pub use previous::EditedVersion;
pub use removals::{CheckedFile, Next, SettingsRead, Survey};
use stage::{Stage, Stream};

pub struct Rescan<'a> {
    pub account: u64,
    pub revision: u64,
    pub pair: &'a str,
    pub now: SystemTime,
}

#[derive(Clone)]
pub struct Source {
    pub catalog: Arc<Catalog>,
    bytes: Arc<BTreeMap<u64, Vec<u8>>>,
}

impl Source {
    pub fn new(mut catalog: Catalog, bytes: BTreeMap<u64, Vec<u8>>) -> io::Result<Self> {
        for (&id, data) in &bytes {
            catalog.verify_bytes(id, data)?;
        }
        Ok(Self {
            catalog: Arc::new(catalog),
            bytes: Arc::new(bytes),
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum Outcome {
    Intent,
    /// The inode of the stage. Its content is unknown until every byte arrives.
    Allocated(u64),
    Staged(Receipt),
    Verified(Receipt),
    Ambiguous(Receipt),
    RollingBack(Receipt),
    RolledBack,
    Committed(Receipt),
    Recovered(Receipt),
    Removed(Receipt),
    Cancelled,
    /// An automatic download that no longer fits put.io or the folder. A new one may start.
    Dropped,
    /// A partial stage has no receipt.
    CleanupPending {
        identity: u64,
        file: Option<Receipt>,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Goal {
    Stage,
    Verify,
    Commit,
    Retry,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Retry {
    pub attempts: u8,
    pub after: SystemTime,
    reason: ReadFailure,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
enum ReadFailure {
    Timeout,
    Disconnected,
    Busy,
    Damaged,
    /// The staged file disappeared or changed.
    Lost,
    Refused(Refusal),
}

/// Why put.io did not send one file. Each refusal uses an attempt of that file.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum Refusal {
    Missing,
    Forbidden,
    Status(u16),
    Redirect,
    /// The reply is not the listed file.
    Reply,
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Missing => f.write_str("put.io no longer has this file."),
            Self::Forbidden => f.write_str("put.io does not allow access to this file."),
            Self::Status(status) => write!(f, "put.io refused this file (HTTP {status})."),
            Self::Redirect => f.write_str("put.io sent Sync to an address that it does not trust."),
            Self::Reply => f.write_str("put.io answered with something other than this file."),
        }
    }
}

impl std::error::Error for Refusal {}

impl From<Refusal> for io::Error {
    fn from(refusal: Refusal) -> Self {
        Self::new(io::ErrorKind::InvalidData, refusal)
    }
}

/// Whether this failure uses an attempt of the file. A person who repeats a refused step needs no
/// limit.
fn counts(error: &io::Error, automatic: bool) -> bool {
    let inner = error.get_ref();
    let refused = inner.is_some_and(|inner| inner.is::<Refusal>());
    (automatic && refused) || inner.is_some_and(|inner| inner.is::<StreamFailure>())
}

#[derive(Debug)]
struct StreamFailure(io::Error);

impl std::fmt::Display for StreamFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Download interrupted: {}", self.0.kind())
    }
}

impl std::error::Error for StreamFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.0)
    }
}

impl Retry {
    const LIMIT: u8 = 3;
    /// The longest wait that `wait` can choose.
    const LONGEST: Duration = Duration::from_secs(1350);

    /// Mark a transient media read failure. Never mark local writes, quota waits or integrity errors.
    pub fn stream_error(error: io::Error) -> io::Error {
        use io::ErrorKind;
        let kind = match error.kind() {
            ErrorKind::TimedOut | ErrorKind::WouldBlock => ErrorKind::TimedOut,
            ErrorKind::ConnectionReset
            | ErrorKind::ConnectionAborted
            | ErrorKind::NotConnected
            | ErrorKind::NetworkUnreachable
            | ErrorKind::HostUnreachable
            | ErrorKind::UnexpectedEof
            | ErrorKind::BrokenPipe
            | ErrorKind::ConnectionRefused => ErrorKind::ConnectionAborted,
            _ => return error,
        };
        io::Error::new(kind, StreamFailure(error))
    }

    /// New bytes do not prove that this problem is over.
    fn persists(&self) -> bool {
        self.reason == ReadFailure::Damaged
    }

    pub(super) fn refused(&self) -> bool {
        matches!(self.reason, ReadFailure::Refused(_))
    }

    pub fn automatic_after(&self) -> Option<SystemTime> {
        (self.attempts < Self::LIMIT).then_some(self.after)
    }

    fn next(previous: Option<Self>, now: SystemTime, error: io::Error) -> io::Result<Self> {
        use io::ErrorKind;
        let refusal = error.get_ref().and_then(|inner| inner.downcast_ref());
        let reason = match error.kind() {
            _ if let Some(refusal) = refusal => ReadFailure::Refused(*refusal),
            ErrorKind::TimedOut => ReadFailure::Timeout,
            ErrorKind::ConnectionReset
            | ErrorKind::ConnectionAborted
            | ErrorKind::NotConnected
            | ErrorKind::NetworkUnreachable
            | ErrorKind::HostUnreachable => ReadFailure::Disconnected,
            ErrorKind::WouldBlock | ErrorKind::Interrupted => ReadFailure::Busy,
            ErrorKind::InvalidData
                if error
                    .get_ref()
                    .is_some_and(|inner| inner.is::<StreamFailure>()) =>
            {
                ReadFailure::Damaged
            }
            _ => return Err(error),
        };
        let previous = previous.filter(|retry| retry.reason != ReadFailure::Lost);
        let attempts = previous.map_or(1, |r| (r.attempts + 1).min(Self::LIMIT));
        Self::wait(attempts, now, reason)
    }

    /// Shorten a wait that began while the clock was far ahead. Return whether it changed.
    pub(super) fn limit(&mut self, now: SystemTime) -> bool {
        let latest = now.checked_add(Self::LONGEST);
        let latest = latest.filter(|latest| *latest < self.after);
        self.after = latest.unwrap_or(self.after);
        latest.is_some()
    }

    fn wait(attempts: u8, now: SystemTime, reason: ReadFailure) -> io::Result<Self> {
        let backoff = match (reason, attempts) {
            // A short fault at put.io can refuse every file.
            (ReadFailure::Refused(_), 1) => 60_000,
            (ReadFailure::Refused(_), _) => 900_000,
            _ => 1000_u64 << (attempts - 1),
        };
        let jitter = getrandom::u64().map_err(|_| io::Error::other("Cannot schedule retry."))?
            % (backoff / 2);
        let after = now
            .checked_add(Duration::from_millis(backoff + jitter))
            .ok_or_else(stale)?;
        Ok(Self {
            attempts,
            after,
            reason,
        })
    }

    pub fn cause(&self) -> String {
        let text = match self.reason {
            ReadFailure::Refused(refusal) => return refusal.to_string(),
            ReadFailure::Timeout => "Source read timed out.",
            ReadFailure::Disconnected => "Source disconnected.",
            ReadFailure::Busy => "Source busy.",
            ReadFailure::Damaged => "Its bytes differ from what put.io lists.",
            ReadFailure::Lost => "Its unfinished file disappeared or changed.",
        };
        text.into()
    }

    pub fn message(&self) -> String {
        let cause = self.cause();
        let next = if self.attempts >= Self::LIMIT {
            "Check the source, then use operation retry before repeating the step."
        } else {
            "Repeat the step after the wait."
        };
        format!("{cause} {next}")
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
enum Change {
    Create,
    Remove,
    Rename { from: String, receipt: Receipt },
    Replace(Receipt),
    RemoteUpdate(Receipt),
    Rebind { from: u64, previous: Receipt },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
enum Download {
    Explicit,
    Rescan,
}

/// Which staged file of an automatic download never had a name in the folder pair. No other
/// program can have it open, so Sync may delete it once the request is dropped.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
enum Unpublished {
    Inode(u64),
    /// A crash hid the inode, so only an empty file is safe to delete.
    Empty,
}

#[derive(Debug, Eq, PartialEq)]
pub enum RemoteDecision<T = Receipt> {
    SubmitOnce(T),
    Inspect,
    Recovered,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Operation {
    pub id: String,
    pub directory: Directory,
    pub mapping: Mapping,
    pub outcome: Outcome,
    pub retry: Option<Retry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    upload: Option<upload::Progress>,
    pub(super) identity: Vec<u8>,
    #[serde(default)]
    download: Option<Download>,
    #[serde(default)]
    pub(super) subfolder: Option<Subfolder>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    staging: Option<Staging>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    streamed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    unpublished: Option<Unpublished>,
    /// When Sync first saw the version that this finished automatic update replaced. Its 30 days
    /// begin here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    replaced_at: Option<SystemTime>,
    /// How many staged files of this version disappeared or changed. Only a published file, a new
    /// version or `folders retry` ends this count.
    #[serde(default, skip_serializing_if = "none")]
    lost: u8,
    /// put.io deleted this file while another known file had its folder and name. The next file
    /// with that name replaces the other one.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) overtaken: bool,
    pub(super) revision: u64,
    pub(super) baseline: u64,
    local: [u8; 32],
    remote: [u8; 32],
    pub(super) content: Version,
    change: Change,
}

#[allow(clippy::trivially_copy_pass_by_ref)]
fn none(count: &u8) -> bool {
    *count == 0
}

const UNCLAIMED_STAGE: &str =
    "Cannot verify the existing staging file. Cancel this request and retry with a new request ID.";

#[derive(Debug)]
struct Stale;

impl std::fmt::Display for Stale {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(
            "Operation changed or lacks verified evidence. Keep both copies and rescan. For an interrupted local commit, inspect the request and use operation rollback.",
        )
    }
}

impl std::error::Error for Stale {}

fn stale() -> io::Error {
    io::Error::other(Stale)
}

#[derive(Debug)]
struct Unattended {
    text: &'static str,
    cause: io::Error,
}

impl std::fmt::Display for Unattended {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.text)
    }
}

impl std::error::Error for Unattended {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.cause)
    }
}

/// Sync recovers automatic downloads itself, so their errors never name an `operation` command.
fn unattended(error: io::Error) -> io::Error {
    let inner = error.get_ref();
    let text = if inner.is_some_and(|inner| inner.is::<Stale>()) {
        "The download no longer matches its file or folder. Sync checks both again."
    } else if inner.is_some_and(|inner| inner.is::<WriteDenied>()) {
        "Restore write access to the folder, so that Sync can continue."
    } else {
        return error;
    };
    io::Error::new(error.kind(), Unattended { text, cause: error })
}

fn generation(local: &[Local], target: &str, change: &Change) -> io::Result<[u8; 32]> {
    let others: Vec<_> = local
        .iter()
        .filter(|item| {
            item.name != target
                && !matches!(change, Change::Rename { from, .. } if from == &item.name)
        })
        .collect();
    Ok(Sha256::digest(serde_json::to_vec(&others)?).into())
}

fn move_exclusive(from: &File, name: &str, to: &File, target: &str) -> io::Result<()> {
    match renameat_with(from, name, to, target, RenameFlags::NOREPLACE) {
        Err(rustix::io::Errno::EXIST) => {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "Destination occupied. Keep both copies and move the new occupant aside before retrying.",
            ));
        }
        result => result.map_err(crate::folders::write_error)?,
    }
    to.sync_all()?;
    from.sync_all()
}

impl Operation {
    pub(super) fn download_only(&self) -> bool {
        self.download.is_some()
    }

    /// Sync repeats an automatic download itself, so the user needs only the cause.
    fn advice(&self, retry: &Retry) -> String {
        if self.automatic() {
            retry.cause()
        } else {
            retry.message()
        }
    }

    pub(super) fn automatic(&self) -> bool {
        self.download == Some(Download::Rescan)
    }

    fn cancelling(&self) -> bool {
        self.automatic() && matches!(self.outcome, Outcome::CleanupPending { .. })
    }

    fn check_cancel_stage(&self, scratch: &File, entry: &rustix::fs::Stat) -> io::Result<()> {
        let Outcome::CleanupPending { identity, file } = self.outcome else {
            return Err(stale());
        };
        let stamp = Stamp::of(entry).ok_or_else(stale)?;
        if entry.st_ino != identity
            || entry.st_dev != rustix::fs::fstat(scratch)?.st_dev
            || file.is_some_and(|f| f.content.version.size != stamp.size)
        {
            return Err(stale());
        }
        Ok(())
    }

    /// Whether a dropped request still has to delete its staged file.
    pub(super) fn reclaimable(&self) -> bool {
        self.outcome == Outcome::Dropped && self.unpublished.is_some()
    }

    fn unpublished_fits(&self) -> bool {
        match (self.unpublished, self.outcome) {
            (None, _) => true,
            (Some(_), Outcome::Dropped) => self.automatic(),
            (Some(Unpublished::Inode(inode)), Outcome::Allocated(identity)) => {
                self.automatic() && inode == identity
            }
            (Some(Unpublished::Inode(inode)), Outcome::Staged(file) | Outcome::Verified(file)) => {
                self.automatic() && inode == file.identity
            }
            _ => false,
        }
    }

    fn resumable_download(&self) -> bool {
        self.automatic()
            && matches!(self.change, Change::Create | Change::Replace(_))
            && matches!(
                self.outcome,
                Outcome::Intent
                    | Outcome::Allocated(_)
                    | Outcome::Staged(_)
                    | Outcome::Verified(_)
                    | Outcome::Ambiguous(_)
            )
    }

    pub fn local_path(&self) -> std::path::PathBuf {
        self.subfolder.as_ref().map_or_else(
            || self.mapping.local.clone().into(),
            |folder| folder.path.join(&self.mapping.local),
        )
    }

    pub(super) fn claimed(&self) -> bool {
        matches!(
            self.outcome,
            Outcome::Ambiguous(_) | Outcome::RollingBack(_)
        )
    }

    pub(super) fn resources(&self) -> Vec<String> {
        let mut keys = vec![
            format!("id:{}", self.mapping.id),
            format!("name:{}", crate::filenames::key(&self.mapping.local)),
        ];
        if let Change::Rename { from, .. } = &self.change {
            keys.push(format!("name:{}", crate::filenames::key(from)));
        }
        keys
    }

    pub(super) fn remote_update(&self) -> bool {
        match self.change {
            Change::RemoteUpdate(_) => true,
            Change::Rebind { .. } => !self.download_only(),
            _ => false,
        }
    }

    /// The old ID of a downloaded file that somebody overwrote or moved, and its local copy.
    pub(super) fn follows(&self) -> Option<(u64, Receipt)> {
        match self.change {
            Change::Rebind { from, previous } if self.download_only() => Some((from, previous)),
            _ => None,
        }
    }

    fn is_removed(&self) -> bool {
        matches!(self.outcome, Outcome::Removed(_))
    }

    /// The folder of this file below its folder pair, and the ID of that pair's put.io folder.
    pub(super) fn place(&self) -> Option<(u64, &std::path::Path)> {
        let folder = self.subfolder.as_ref()?;
        Some((folder.root, &folder.path))
    }

    pub(super) fn original_id(&self) -> u64 {
        match self.change {
            Change::Rebind { from, .. } => from,
            _ => self.mapping.id,
        }
    }

    pub(super) fn confirmed_transfer(&self) -> Option<u64> {
        match self.upload.as_ref()?.phase() {
            upload::Phase::Confirmed(upload::Completion::Transfer(id)) => Some(id),
            _ => None,
        }
    }

    pub(super) fn confirmed_file(&self) -> Option<u64> {
        match self.upload.as_ref()?.phase() {
            upload::Phase::Confirmed(upload::Completion::File(id)) => Some(id),
            _ => None,
        }
    }

    pub(super) fn replacement(&self) -> Option<(Mapping, Receipt)> {
        let Change::Rebind { from, previous } = self.change else {
            return None;
        };
        let mut original = self.mapping.clone();
        original.id = from;
        Some((original, previous))
    }

    pub(super) fn reserved(&self) -> u64 {
        if matches!(self.change, Change::Create | Change::Replace(_))
            && matches!(self.outcome, Outcome::Intent | Outcome::Allocated(_))
        {
            self.content.size
        } else {
            0
        }
    }

    pub(super) fn reservation_volume(
        &self,
        profile: Option<crate::folders::Volume>,
    ) -> Option<crate::folders::Volume> {
        match &self.staging {
            Some(stage) => stage.volume(
                self.subfolder
                    .as_ref()
                    .map_or(&self.identity, |folder| &folder.root_identity),
            ),
            None => profile,
        }
    }

    pub(super) fn validate(&self, id: &str) -> io::Result<()> {
        if let Some((_, previous)) = self.follows() {
            if !matches!(self.outcome, Outcome::Recovered(_) | Outcome::Removed(_))
                || self.receipt() != Some(previous)
                || self.upload.is_some()
            {
                return Err(stale());
            }
        } else if let Change::Rebind { from, previous } = self.change {
            let progress = self.upload.as_ref().ok_or_else(stale)?;
            if self.outcome != Outcome::Recovered(progress.source())
                || self.confirmed_file() != Some(self.mapping.id)
                || previous.identity != progress.source().identity
                || from == self.mapping.id
                || self.subfolder.is_some()
            {
                return Err(stale());
            }
        } else if let Some(progress) = &self.upload
            && (!self.remote_update()
                || !(self.outcome == Outcome::Ambiguous(progress.source())
                    || (self.outcome == Outcome::Recovered(progress.source())
                        && progress.phase() == upload::Phase::ReceiptUnknown)))
        {
            return Err(stale());
        }
        if self.id != id
            || !self.unpublished_fits()
            || (self.replaced_at.is_some() && self.replaced_version().is_none())
            || self.lost > Retry::LIMIT
            || (self.lost > 0 && !self.resumable_download())
            || (self.staging.is_some() && self.remote_update())
            || (self.streamed && !matches!(self.change, Change::Create | Change::Replace(_)))
            || (matches!(self.change, Change::Remove)
                != matches!(self.outcome, Outcome::Removed(_))
                && self.follows().is_none())
            || (matches!(self.change, Change::Remove) && !self.download_only())
            || (self.download_only() && self.remote_update())
            || (self.download == Some(Download::Rescan)
                && !matches!(
                    self.change,
                    Change::Create | Change::Replace(_) | Change::Remove | Change::Rebind { .. }
                ))
            || self
                .retry
                .is_some_and(|r| !(1..=Retry::LIMIT).contains(&r.attempts))
            || id.len() != 32
            || !id
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        {
            return Err(stale());
        }
        NameMap::new(self.directory.clone())?.promote(self.mapping.clone())?;
        if let Some(folder) = &self.subfolder {
            let (saved, identity): (Subfolder, Vec<u8>) = serde_json::from_slice(&self.identity)?;
            if saved != *folder
                || (identity.is_empty()
                    && !(self.automatic()
                        && self.outcome == Outcome::Cancelled
                        && matches!(self.change, Change::Create)))
                || folder.path.as_os_str().is_empty()
                || folder.root == self.directory.parent
                || folder
                    .path
                    .components()
                    .any(|part| !matches!(part, std::path::Component::Normal(_)))
            {
                return Err(stale());
            }
        }
        if let Some(receipt) = self.receipt()
            && receipt.content.version != self.content
        {
            return Err(stale());
        }
        Ok(())
    }

    /// The put.io version this operation installs or replaces.
    pub fn version(&self) -> Version {
        self.content
    }

    pub fn receipt(&self) -> Option<Receipt> {
        match self.outcome {
            Outcome::Intent
            | Outcome::Allocated(_)
            | Outcome::Cancelled
            | Outcome::Dropped
            | Outcome::RolledBack => None,
            Outcome::Staged(r)
            | Outcome::Verified(r)
            | Outcome::Ambiguous(r)
            | Outcome::RollingBack(r)
            | Outcome::Committed(r)
            | Outcome::Recovered(r)
            | Outcome::Removed(r) => Some(r),
            Outcome::CleanupPending { file, .. } => file,
        }
    }

    fn stage(&self) -> String {
        format!("{}.stage", self.id)
    }

    fn backup(&self) -> String {
        format!("{}.previous", self.id)
    }

    fn check_prefix(&self, stage: u64, size: u64, source: &Source) -> io::Result<()> {
        if source.catalog.account() != self.directory.account
            || source.catalog.version(self.mapping.id) != Some(self.content)
            || !matches!(self.outcome,
                Outcome::Allocated(identity) | Outcome::CleanupPending { identity, .. }
                    if identity == stage)
            || size > self.content.size
        {
            return Err(stale());
        }
        Ok(())
    }

    fn suffix<'a>(&self, prefix: Receipt, source: &'a Source) -> io::Result<&'a [u8]> {
        self.check_prefix(prefix.identity, prefix.content.version.size, source)?;
        let data = source.bytes.get(&self.mapping.id).ok_or_else(stale)?;
        let offset = usize::try_from(prefix.content.version.size).map_err(|_| stale())?;
        if offset > data.len()
            || prefix.content.sha256 != <[u8; 32]>::from(Sha256::digest(&data[..offset]))
        {
            return Err(stale());
        }
        Ok(&data[offset..])
    }

    fn check_baseline(&self, saved: &Baseline) -> io::Result<()> {
        let old = saved.files.get(&self.mapping.id).copied();
        let name = saved.names.get(self.mapping.id).map(|m| &m.local);
        let same = match &self.change {
            Change::Remove | Change::Rebind { .. } => false,
            Change::Create => old.is_none() && name.is_none(),
            Change::Replace(file) | Change::RemoteUpdate(file) => {
                old == Some(*file) && name == Some(&self.mapping.local)
            }
            Change::Rename { from, receipt } => {
                old == Some(*receipt) && name == Some(from) && from != &self.mapping.local
            }
        };
        if !same || self.directory != saved.directory || self.baseline > saved.revision {
            return Err(stale());
        }
        Ok(())
    }

    fn check(&self, poll: &Poll) -> io::Result<()> {
        self.check_baseline(&poll.baseline)?;
        if self.identity != poll.identity
            || self.subfolder != poll.subfolder
            || (self.automatic() && !self.claimed() && poll.mode != crate::folders::Mode::Download)
            || (!self.automatic()
                && !self.claimed()
                && (self.baseline != poll.baseline.revision
                    || self.remote != poll.remote
                    || self.local != generation(&poll.local, &self.mapping.local, &self.change)?))
        {
            return Err(stale());
        }
        Ok(())
    }

    fn upload_target(&self, source: &Source, poll: &Poll) -> Option<u64> {
        use upload::{Completion, Phase};
        if self.upload_cleanup_pending() {
            return None;
        }
        let original = self.mapping.id;
        let target = match self.upload.as_ref().map(upload::Progress::phase) {
            None | Some(Phase::ReceiptUnknown) => original,
            Some(Phase::Confirmed(Completion::File(id))) => {
                let bytes = source.bytes.get(&id)?;
                if self.receipt()?.content != Verified::of(bytes) {
                    return None;
                }
                id
            }
            Some(Phase::Confirmed(Completion::Transfer(_)) | Phase::Review | Phase::Bound) => {
                return None;
            }
        };
        if poll.mode != crate::folders::Mode::TwoWay
            || !source.catalog.unique_file(
                target,
                self.directory.parent,
                &self.mapping.remote,
                original,
            )
            || source.catalog.version(target) != Some(self.content)
        {
            return None;
        }
        let change = poll
            .plan
            .changes
            .iter()
            .find(|change| change.remote == Some(target))?;
        if target == original {
            return (poll.plan.proposed.get(target) == Some(&self.mapping)
                && matches!(
                    change.action,
                    Action::Matched
                        | Action::Conflict
                        | Action::Download
                        | Action::Blocked(crate::filenames::Blocked::Occupied)
                ))
            .then_some(target);
        }
        let key = crate::filenames::key(&self.mapping.local);
        (change.action == Action::Download
            && poll.baseline.names.get(target).is_none()
            && !poll.local.iter().any(|entry| {
                crate::filenames::key(&entry.name) == key
                    && (entry.name != self.mapping.local
                        || !matches!(entry.kind, crate::planner::Kind::File(_)))
            }))
        .then_some(target)
    }

    fn original(&self, seen: &Seen, poll: &Poll) -> io::Result<()> {
        let action = match self.change {
            Change::Rename { .. } => Action::RenameLocal,
            Change::Replace(_) | Change::Create => Action::Download,
            Change::RemoteUpdate(_) | Change::Rebind { .. } | Change::Remove => return Err(stale()),
        };
        if !poll.items.iter().any(|item| {
            item.remote == Some(self.mapping.id)
                && item.action == action
                && item.path == self.local_path()
        }) || poll.plan.proposed.get(self.mapping.id) != Some(&self.mapping)
        {
            return Err(stale());
        }
        let target = if self.automatic() {
            seen.known(&poll.dir, &self.mapping.local)?
        } else {
            seen.receipt(&poll.dir, &self.mapping.local)?
        };
        let valid = match &self.change {
            Change::RemoteUpdate(_) | Change::Rebind { .. } | Change::Remove => false,
            Change::Create => target.is_none(),
            Change::Replace(old) => target == Some(*old),
            Change::Rename { from, receipt: old } => {
                target.is_none() && seen.receipt(&poll.dir, from)? == Some(*old)
            }
        };
        if !valid {
            return Err(stale());
        }
        Ok(())
    }

    fn staged(&self, seen: &Seen, scratch: &File, poll: &Poll) -> io::Result<Receipt> {
        match &self.change {
            Change::Rename { from, .. } => self.accept(seen.receipt(&poll.dir, from)?),
            _ => self.staged_copy(seen, scratch),
        }
    }

    fn staged_copy(&self, seen: &Seen, scratch: &File) -> io::Result<Receipt> {
        self.accept(seen.receipt(scratch, &self.stage())?)
    }

    fn accept(&self, file: Option<Receipt>) -> io::Result<Receipt> {
        let file = file.ok_or_else(stale)?;
        let recorded = match self.outcome {
            Outcome::Allocated(identity) => identity == file.identity,
            _ => self.receipt().is_none_or(|staged| staged == file),
        };
        if file.content.version != self.content || !recorded {
            return Err(stale());
        }
        Ok(file)
    }

    fn installed(
        &self,
        seen: &Seen,
        scratch: &File,
        poll: &Poll,
        file: Receipt,
    ) -> io::Result<bool> {
        if seen.receipt(&poll.dir, &self.mapping.local)? != Some(file) {
            return Ok(false);
        }
        let done = match &self.change {
            Change::RemoteUpdate(_) | Change::Rebind { .. } | Change::Remove => false,
            Change::Create => seen.receipt(scratch, &self.stage())?.is_none(),
            Change::Rename { from, .. } => seen.receipt(&poll.dir, from)?.is_none(),
            Change::Replace(old) => {
                seen.receipt(scratch, &self.stage())?.is_none()
                    && seen.receipt(scratch, &self.backup())? == Some(*old)
            }
        };
        if !done {
            return Err(stale());
        }
        Ok(true)
    }
}

impl Profile {
    fn running(&self) -> io::Result<()> {
        self.deadlines().require_running()
    }

    /// Read a bounded part of a pending upload from the same stream used to
    /// verify its submitted receipt. Reading does not authorize transmission.
    pub fn upload_bytes(
        &self,
        source: &Source,
        request: &str,
        range: std::ops::Range<u64>,
    ) -> io::Result<Vec<u8>> {
        if range.is_empty() || range.end - range.start > upload::MAX_CHUNK {
            return Err(stale());
        }
        let mut bytes = vec![0; usize::try_from(range.end - range.start).map_err(|_| stale())?];
        self.capture_upload(source, request, range.start, &mut bytes)?;
        Ok(bytes)
    }

    fn capture_upload(
        &self,
        source: &Source,
        request: &str,
        offset: u64,
        bytes: &mut [u8],
    ) -> io::Result<Receipt> {
        self.running()?;
        let op = self.operation(source.catalog.account(), request)?;
        let (Change::RemoteUpdate(old), Outcome::Ambiguous(submitted)) = (&op.change, op.outcome)
        else {
            return Err(stale());
        };
        if op.revision != self.revision {
            return Err(stale());
        }
        let poll = self.poll(&source.catalog, &op.directory.pair)?;
        op.check(&poll)?;
        let id = op.mapping.id;
        if source.catalog.version(id) != Some(old.content.version)
            || poll.plan.proposed.get(id) != Some(&op.mapping)
            || !poll
                .items
                .iter()
                .any(|item| item.remote == Some(id) && item.action == Action::Upload)
        {
            return Err(stale());
        }
        if crate::folders::capture(&poll.dir, &op.mapping.local, offset, bytes)? != Some(submitted)
        {
            return Err(stale());
        }
        Ok(submitted)
    }

    /// Only the first call can authorize one remote effect. Supply a fresh,
    /// complete listing on each retry. A lost reply can
    /// only recover the original ID. Later edits stay outside the baseline.
    pub fn remote_update(
        &mut self,
        source: &Source,
        revision: u64,
        pair: &str,
        remote: u64,
        request: &str,
    ) -> io::Result<RemoteDecision> {
        self.reserve_remote(source, revision, pair, remote, request, Ok)
    }

    fn can_reconcile_upload(&self, op: &Operation, target: u64) -> io::Result<bool> {
        let settings = Self::saved_settings(&self.active, op.directory.account)?;
        let pair = settings.pairs.get(&op.directory.pair).ok_or_else(stale)?;
        let filters = crate::folders::Filters::new(&settings.exclude, &pair.exclude)?;
        Ok(!filters.excluded(op.mapping.local.as_ref())
            && self.journal.can_reconcile_upload(op, target)?)
    }

    fn reserve_remote<T>(
        &mut self,
        source: &Source,
        revision: u64,
        pair: &str,
        remote: u64,
        request: &str,
        prepare: impl FnOnce(Receipt) -> io::Result<T>,
    ) -> io::Result<RemoteDecision<T>> {
        self.running()?;
        self.deadlines().require_api()?;
        if revision != self.revision {
            return Err(stale());
        }
        let poll = self.poll(&source.catalog, pair)?;
        let saved = &poll.baseline;
        if let Some(mut op) = self.journal.get(request)? {
            if !op.remote_update()
                || op.directory != saved.directory
                || op.identity != poll.identity
                || op.original_id() != remote
            {
                return Err(stale());
            }
            if matches!(op.outcome, Outcome::Recovered(_)) {
                return Ok(RemoteDecision::Recovered);
            }
            op.check(&poll)?;
            let (Change::RemoteUpdate(previous), Outcome::Ambiguous(file)) =
                (&op.change, op.outcome)
            else {
                return Err(stale());
            };
            if saved.names.get(remote) != Some(&op.mapping) {
                return Err(stale());
            }
            let Some(target) = op.upload_target(source, &poll) else {
                return Ok(RemoteDecision::Inspect);
            };
            if !self.can_reconcile_upload(&op, target)? {
                return Ok(RemoteDecision::Inspect);
            }
            let pending = op.clone();
            if target == remote && op.confirmed_file().is_some() {
                op.upload = None;
            } else if target != remote {
                op.change = Change::Rebind {
                    from: remote,
                    previous: *previous,
                };
                op.mapping.id = target;
            }
            op.baseline = poll.baseline.revision;
            op.outcome = Outcome::Recovered(file);
            self.journal.finish_readback(&pending, &op, poll.baseline)?;
            return Ok(RemoteDecision::Recovered);
        }
        let mapping = saved.names.get(remote).ok_or_else(stale)?;
        let old = *saved.files.get(&remote).ok_or_else(stale)?;
        let file = receipt(&poll.dir, &mapping.local)?.ok_or_else(stale)?;
        if old.identity != file.identity
            || source.catalog.version(remote) != Some(old.content.version)
            || poll.plan.proposed.get(remote) != Some(mapping)
            || !poll
                .items
                .iter()
                .any(|item| item.remote == Some(remote) && item.action == Action::Upload)
        {
            return Err(stale());
        }
        let change = Change::RemoteUpdate(old);
        let op = Operation {
            id: request.into(),
            directory: saved.directory.clone(),
            identity: poll.identity,
            download: None,
            subfolder: None,
            staging: None,
            streamed: false,
            unpublished: None,
            replaced_at: None,
            lost: 0,
            overtaken: false,
            revision,
            baseline: saved.revision,
            local: generation(&poll.local, &mapping.local, &change)?,
            remote: poll.remote,
            mapping: mapping.clone(),
            content: file.content.version,
            change,
            outcome: Outcome::Ambiguous(file),
            upload: None,
            retry: None,
        };
        let prepared = prepare(file)?;
        let settings = Self::saved_settings(&self.active, op.directory.account)?;
        let dir = op.destination(&self.root, &self.bindings, &settings)?;
        if receipt(&dir, &op.mapping.local)? != Some(file) {
            return Err(stale());
        }
        self.journal.insert(&op)?;
        Ok(RemoteDecision::SubmitOnce(prepared))
    }

    pub fn prepare_local(
        &mut self,
        source: &Source,
        revision: u64,
        pair: &str,
        remote: u64,
        request: &str,
        observe: impl FnMut(Boundary) -> io::Result<()>,
    ) -> io::Result<Operation> {
        if let Some(op) = self.journal.get(request)? {
            if matches!(op.change, Change::Remove)
                || op.remote_update()
                || op.directory.account != source.catalog.account()
                || op.directory.pair != pair
                || op.revision != revision
                || op.mapping.id != remote
            {
                return Err(stale());
            }
            return Ok(op);
        }
        self.running()?;
        if revision != self.revision {
            return Err(stale());
        }
        self.prepare(source, pair, remote, request, Download::Explicit, observe)
    }

    fn prepare(
        &mut self,
        source: &Source,
        pair: &str,
        remote: u64,
        request: &str,
        download: Download,
        mut observe: impl FnMut(Boundary) -> io::Result<()>,
    ) -> io::Result<Operation> {
        let (mut op, dir) = self.planned_download(source, pair, remote, request, download)?;
        self.check_download_overlap(&op)?;
        let key = (op.pair_key()?, remote);
        let scratch = self.prepare_scratch(&mut op, &dir)?;
        self.check_space(&op, &scratch, 0)?;
        self.journal.insert(&op)?;
        if !op.automatic() {
            self.reads.end_sweep(op.directory.account, pair);
        }
        self.running.forget_attempts(&key);
        observe(Boundary::Intent)?;
        Ok(op)
    }

    fn planned_download(
        &self,
        source: &Source,
        pair: &str,
        remote: u64,
        request: &str,
        download: Download,
    ) -> io::Result<(Operation, File)> {
        let alone = download == Download::Rescan;
        let poll = self.poll_file(&source.catalog, pair, Some(remote), (alone, !alone))?;
        let content = source.catalog.version(remote).ok_or_else(stale)?;
        let mapping = poll.plan.proposed.get(remote).cloned().ok_or_else(stale)?;
        let saved = &poll.baseline;
        let change = match (saved.names.get(remote), saved.files.get(&remote)) {
            (None, None) => Change::Create,
            (Some(old), Some(file)) if old.local == mapping.local => Change::Replace(*file),
            (Some(old), Some(file)) if file.content.version == content => Change::Rename {
                from: old.local.clone(),
                receipt: *file,
            },
            _ => return Err(stale()),
        };
        let mut op = Operation {
            id: request.to_owned(),
            directory: saved.directory.clone(),
            identity: poll.identity.clone(),
            download: (poll.mode == crate::folders::Mode::Download).then_some(download),
            subfolder: poll.subfolder.clone(),
            staging: None,
            streamed: false,
            unpublished: None,
            replaced_at: None,
            lost: 0,
            overtaken: false,
            revision: self.revision,
            baseline: saved.revision,
            local: generation(&poll.local, &mapping.local, &change)?,
            remote: poll.remote,
            mapping,
            content,
            change,
            outcome: Outcome::Intent,
            upload: None,
            retry: None,
        };
        if op.automatic() {
            (op.lost, op.retry) = self.running.attempts(&(op.pair_key()?, remote), content);
        }
        op.validate(request)?;
        op.original(&self.seen, &poll)?;
        Ok((op, poll.dir))
    }

    pub fn operation(&self, account: u64, id: &str) -> io::Result<Operation> {
        let op = self.journal.get(id)?.ok_or_else(|| {
            io::Error::other("Unknown operation. Check the profile and request ID.")
        })?;
        if op.directory.account != account {
            return Err(stale());
        }
        Ok(op)
    }

    pub fn inspect_operation(
        &self,
        account: u64,
        id: &str,
    ) -> io::Result<(Operation, Option<&'static str>)> {
        let op = self.operation(account, id)?;
        if matches!(op.outcome, Outcome::Recovered(_))
            && op
                .upload
                .as_ref()
                .is_some_and(|progress| progress.phase() == upload::Phase::ReceiptUnknown)
        {
            return Ok((
                op,
                Some(
                    "The original file matched. Sync kept the upload session reference because the final receipt is missing. Do not resubmit this upload.",
                ),
            ));
        }
        if op.upload_cleanup_pending() {
            return Ok((
                op,
                Some(
                    "Upload receipt saved. Check secure storage and the saved session before reconciliation.",
                ),
            ));
        }
        if let Some(schedule) = op.upload_schedule() {
            let warning = match schedule {
                upload::Schedule::Cancelled { .. } => Some(
                    "Upload retries cancelled. Use operation retry to check the same session. Do not resubmit.",
                ),
                upload::Schedule::Exhausted => Some(
                    "Upload retry limit reached. Check the remote file, then use operation retry for one attempt.",
                ),
                upload::Schedule::Inspect => Some(
                    "Upload retries stopped. Check the source, then use operation retry for one attempt.",
                ),
                _ => None,
            };
            return Ok((op, warning));
        }
        if matches!(op.outcome, Outcome::Ambiguous(_)) && op.remote_update() {
            use upload::{Completion, Phase};
            let Some(progress) = &op.upload else {
                return Ok((
                    op,
                    Some(
                        "Sync cannot confirm the upload session. Check the destination folder. Do not resubmit the upload.",
                    ),
                ));
            };
            let warning = match progress.phase() {
                Phase::Review => Some(
                    "Sync could not verify the upload session. Check the remote file before taking further action. Do not resubmit the upload.",
                ),
                Phase::ReceiptUnknown => Some(
                    "Sync could not confirm the upload. Check the original file and the destination folder. Do not resubmit the upload.",
                ),
                Phase::Confirmed(Completion::Transfer(_)) if progress.transfer_failed() => Some(
                    "The server reported a failed transfer. Sync kept the upload session reference. Check Transfers and the destination folder. Do not resubmit the upload.",
                ),
                Phase::Confirmed(Completion::Transfer(_)) => Some(
                    "Sync received a transfer ID instead of a file ID. Check Transfers and the destination folder. Do not resubmit the upload.",
                ),
                Phase::Bound | Phase::Confirmed(Completion::File(_)) => None,
            };
            return Ok((op, warning));
        }
        if !matches!(op.change, Change::Create | Change::Replace(_)) {
            return Ok((op, None));
        }
        let warning = match op.outcome {
            Outcome::Intent => UNCLAIMED_STAGE,
            Outcome::Cancelled | Outcome::Dropped if op.staging.is_some() => {
                "A staging entry remains in the paired folder for this cancelled request. It may still use disk space."
            }
            Outcome::Cancelled | Outcome::Dropped => {
                "An unverified staging entry remains for this cancelled request. It may still use disk space."
            }
            _ => return Ok((op, None)),
        };
        let Ok(scratch) = self.scratch(&op) else {
            let message = if op.staging.is_some() {
                "Could not check staging. Reconnect the original folder and check its private staging directory."
            } else {
                "Could not check staging. Verify the profile directory before retrying."
            };
            return Ok((op, Some(message)));
        };
        match rustix::fs::statat(&scratch, op.stage(), AtFlags::SYMLINK_NOFOLLOW) {
            Ok(_) => Ok((op, Some(warning))),
            Err(rustix::io::Errno::NOENT) => Ok((op, None)),
            Err(_) => Ok((
                op,
                Some("Could not check the staging entry. Its disk usage is unknown."),
            )),
        }
    }

    pub fn latest(&self, account: u64) -> io::Result<Option<Operation>> {
        self.journal
            .latest(account)?
            .map(|id| self.operation(account, &id))
            .transpose()
    }

    /// Retain destination-volume stages and unverified streams in their private
    /// request slots while releasing the destination for a new request.
    pub fn cancel(
        &mut self,
        account: u64,
        id: &str,
        read: impl FnOnce() -> io::Result<Source>,
        mut observe: impl FnMut(Boundary) -> io::Result<()>,
    ) -> io::Result<Operation> {
        self.running.check(id)?;
        let mut op = self.operation(account, id)?;
        if let Some(progress) = op.upload.as_mut()
            && progress.phase() == upload::Phase::Bound
        {
            progress.cancel_retries();
            self.journal.save(&op, observe)?;
            return Ok(op);
        }
        (op.lost, op.retry) = (0, None);
        if op.outcome != Outcome::Dropped {
            op.unpublished = None;
        }
        match op.outcome {
            Outcome::Ambiguous(_) | Outcome::RollingBack(_) => {
                return Err(io::Error::other(if op.remote_update() {
                    "Inspect the remote update. Only matching remote evidence can resolve it."
                } else {
                    "Inspect the local commit. Retry commit or use operation rollback with the same request ID."
                }));
            }
            Outcome::Committed(_)
            | Outcome::Recovered(_)
            | Outcome::Removed(_)
            | Outcome::Cancelled
            | Outcome::Dropped
            | Outcome::RolledBack => return Ok(op),
            Outcome::Allocated(_)
            | Outcome::Staged(_)
            | Outcome::Verified(_)
            | Outcome::CleanupPending { .. }
                if !matches!(op.change, Change::Rename { .. }) =>
            {
                let (identity, file) = match (op.outcome, op.receipt()) {
                    (
                        Outcome::Allocated(identity) | Outcome::CleanupPending { identity, .. },
                        file,
                    ) => (identity, file),
                    (_, file) => (file.ok_or_else(stale)?.identity, file),
                };
                if !matches!(op.outcome, Outcome::CleanupPending { .. }) {
                    op.outcome = Outcome::CleanupPending { identity, file };
                    self.journal.save(&op, &mut observe)?;
                    observe(Boundary::CleanupPending)?;
                }
            }
            _ => (),
        }
        self.finish_cancel(op, read, observe, Seen::receipt)
    }

    fn finish_cancel(
        &mut self,
        mut op: Operation,
        read: impl FnOnce() -> io::Result<Source>,
        mut observe: impl FnMut(Boundary) -> io::Result<()>,
        receipt: fn(&Seen, &File, &str) -> io::Result<Option<Receipt>>,
    ) -> io::Result<Operation> {
        if let Outcome::CleanupPending { identity, file } = op.outcome
            && let Some(scratch) = self.cancellation_scratch(&op)?
        {
            let name = op.stage();
            if file.is_none() && op.streamed {
                // No receipt to compare. Keep the private prefix, even if it grew.
                match statat(&scratch, &name, AtFlags::SYMLINK_NOFOLLOW) {
                    Err(rustix::io::Errno::NOENT) => (),
                    Err(error) => return Err(error.into()),
                    Ok(entry) => op.check_cancel_stage(&scratch, &entry)?,
                }
            } else if let Some(found) = receipt(&self.seen, &scratch, &name)? {
                if found.identity != identity || file.is_some_and(|file| file != found) {
                    return Err(stale());
                }
                if op.staging.is_none() {
                    if file.is_none() {
                        op.suffix(found, &read()?)?;
                        if receipt(&self.seen, &scratch, &name)? != Some(found) {
                            return Err(stale());
                        }
                    }
                    unlinkat(&scratch, name, AtFlags::empty())?;
                    scratch.sync_all()?;
                    observe(Boundary::Cleaned)?;
                }
            }
        }
        op.outcome = Outcome::Cancelled;
        self.journal.finish(&op, None, &mut observe)?;
        observe(Boundary::Cancelled)?;
        Ok(op)
    }

    pub fn advance(
        &mut self,
        account: u64,
        id: &str,
        goal: Goal,
        now: SystemTime,
        read: impl Fn() -> io::Result<Source>,
        observe: impl FnMut(Boundary) -> io::Result<()>,
    ) -> io::Result<Operation> {
        let op = self.operation(account, id)?;
        let automatic = op.automatic();
        let result = self.advance_local(op, goal, now, read, observe);
        result.map_err(|error| if automatic { unattended(error) } else { error })
    }

    /// Append to an allocated download. The adapter must verify the existing
    /// prefix before requesting a suffix. Verification and commit remain separate.
    pub fn stage_with(
        &mut self,
        account: u64,
        id: &str,
        now: SystemTime,
        read: impl Fn() -> io::Result<Source>,
        write: impl FnOnce(&Operation, u64, &mut Stage<'_>) -> io::Result<()>,
        mut observe: impl FnMut(Boundary) -> io::Result<()>,
    ) -> io::Result<Operation> {
        let op = self.operation(account, id)?;
        if op.claimed() {
            return Ok(op);
        }
        match self.start_fetch(account, id, now, read, &mut observe)? {
            Started::Settled(op) => Ok(op),
            Started::Fetch(fetch) => self.finish_fetch(fetch.run(|| false, write), now, observe),
        }
    }

    fn check_download_overlap(&self, op: &Operation) -> io::Result<()> {
        if op.download.is_none() {
            return Ok(());
        }
        for id in self.journal.pending_in(&op.pair_key()?) {
            if id == &op.id {
                continue;
            }
            let other = self.journal.get(id)?.ok_or_else(stale)?;
            let shared = || {
                let names = other.resources();
                // A pending request still holds the name if its folder disappears
                // or another directory takes its place before cancellation.
                let together = if op.outcome == Outcome::Cancelled {
                    op.place() == other.place()
                } else {
                    op.directory == other.directory && op.identity == other.identity
                };
                op.mapping.id == other.mapping.id
                    || (together && op.resources().iter().any(|name| names.contains(name)))
            };
            if (op.automatic() && other.automatic() && shared())
                || op.automatic() != other.automatic()
            {
                let action = match other.outcome {
                    _ if op.automatic() && other.automatic() => {
                        "Sync downloads this file after that request ends."
                    }
                    Outcome::Ambiguous(_) | Outcome::RollingBack(_) if !other.remote_update() => {
                        "Inspect the interrupted commit and use operation rollback to undo it."
                    }
                    _ => {
                        "Inspect the request before continuing. Cancel it if you no longer need it."
                    }
                };
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    format!("Request {id} is pending in this folder pair. {action}"),
                ));
            }
        }
        Ok(())
    }

    /// Whether this step still has work to do.
    fn admit(
        &self,
        op: &mut Operation,
        goal: Goal,
        now: SystemTime,
        observe: &mut dyn FnMut(Boundary) -> io::Result<()>,
    ) -> io::Result<bool> {
        self.journal.check_move(&op.directory, &op.identity)?;
        self.running.check(&op.id)?;
        if op.remote_update() {
            return Err(io::Error::other(
                "Reconcile the remote update before retrying.",
            ));
        }
        if matches!(op.outcome, Outcome::RollingBack(_)) {
            return Err(io::Error::other(
                "Repeat operation rollback with the same request ID.",
            ));
        }
        if let Some(retry) = op.retry {
            if now < retry.after {
                return Err(io::Error::other(op.advice(&retry)));
            }
            if goal == Goal::Retry && retry.attempts == Retry::LIMIT {
                self.running()?;
                (op.lost, op.retry) = (0, None);
                self.journal.save(op, observe)?;
                return Ok(false);
            }
            if retry.attempts >= Retry::LIMIT {
                return Err(io::Error::other(op.advice(&retry)));
            }
        } else if goal == Goal::Retry {
            return Ok(false);
        }
        match (goal, op.outcome) {
            (Goal::Stage, Outcome::Intent | Outcome::Allocated(_))
            | (Goal::Verify, Outcome::Staged(_))
            | (Goal::Commit, Outcome::Verified(_) | Outcome::Ambiguous(_)) => (),
            (_, Outcome::Intent | Outcome::Allocated(_)) | (Goal::Commit, Outcome::Staged(_)) => {
                return Err(io::Error::other(
                    "Stage and verify the operation before committing.",
                ));
            }
            _ => return Ok(false),
        }
        self.running()?;
        Ok(true)
    }

    fn advance_local(
        &mut self,
        op: Operation,
        goal: Goal,
        now: SystemTime,
        read: impl Fn() -> io::Result<Source>,
        observe: impl FnMut(Boundary) -> io::Result<()>,
    ) -> io::Result<Operation> {
        self.advance_guarded(op, goal, now, read, observe, &|| false)
    }

    /// False leaves a verified download waiting for another listing. The last notification
    /// check precedes each exclusive move. A message arriving between that decision and the
    /// rename syscall belongs to the next check; no listener lock spans filesystem I/O.
    pub fn commit_download(
        &mut self,
        source: &Source,
        request: &str,
        superseded: impl Fn() -> bool,
        observe: impl FnMut(Boundary) -> io::Result<()>,
    ) -> io::Result<bool> {
        let op = self.operation(source.catalog.account(), request)?;
        if !op.automatic() {
            return Err(stale());
        }
        let read = || Ok(source.clone());
        let result = self.advance_guarded(op, Goal::Commit, self.now(), read, observe, &superseded);
        result
            .map(|op| !matches!(op.outcome, Outcome::Verified(_)))
            .map_err(unattended)
    }

    fn advance_guarded(
        &mut self,
        mut op: Operation,
        goal: Goal,
        now: SystemTime,
        read: impl Fn() -> io::Result<Source>,
        mut observe: impl FnMut(Boundary) -> io::Result<()>,
        superseded: &dyn Fn() -> bool,
    ) -> io::Result<Operation> {
        if !self.admit(&mut op, goal, now, &mut observe)? {
            return Ok(op);
        }
        let mut replaced = None;
        if goal == Goal::Commit {
            replaced = self.running.take_replaced(&op.id);
            self.check_download_overlap(&op)?;
        }
        if matches!(op.outcome, Outcome::Intent | Outcome::Allocated(_)) {
            self.journal.check_stage_claims(&op)?;
        }
        let scratch = self.scratch(&op)?;
        let inspect = |op: &mut Operation, callback: &mut dyn FnMut(Boundary) -> io::Result<()>| {
            self.inspect_local(op, &scratch, now, &read, callback)
        };
        let (source, poll) = inspect(&mut op, &mut observe)?;
        let phase = match op.outcome {
            Outcome::Intent | Outcome::Allocated(_) => {
                op.original(&self.seen, &poll)?;
                if !matches!(op.change, Change::Rename { .. }) {
                    self.write_stage(&mut op, &scratch, &source, &mut observe)?;
                }
                op.outcome = Outcome::Staged(op.staged(&self.seen, &scratch, &poll)?);
                Boundary::Staged
            }
            Outcome::Staged(_) => {
                op.original(&self.seen, &poll)?;
                op.outcome = Outcome::Verified(op.staged(&self.seen, &scratch, &poll)?);
                Boundary::Verified
            }
            Outcome::Verified(file) | Outcome::Ambiguous(file) => {
                let recovering = matches!(op.outcome, Outcome::Ambiguous(_));
                let unpublished = op.unpublished;
                let defer = |mut op: Operation| {
                    op.outcome = Outcome::Verified(file);
                    op.unpublished = unpublished;
                    self.journal.save(&op, |_| Ok(()))?;
                    Ok(op)
                };
                if !recovering {
                    if let Some(reading) = &replaced
                        && !reading.describes(&poll.dir, &op.mapping.local)?
                    {
                        return Err(stale());
                    }
                    op.original(&self.seen, &poll)?;
                    op.staged(&self.seen, &scratch, &poll)?;
                    self.give_access(&op, &scratch, &poll.dir, file)?;
                    op.outcome = Outcome::Ambiguous(file);
                    op.unpublished = None;
                    self.journal.save(&op, &mut observe)?;
                    observe(Boundary::Ambiguous)?;
                }
                let (_, poll) = inspect(&mut op, &mut observe)?;
                if !op.installed(&self.seen, &scratch, &poll, file)? {
                    op.staged(&self.seen, &scratch, &poll)?;
                    let target = op.mapping.local.clone();
                    match &op.change {
                        Change::RemoteUpdate(_) | Change::Rebind { .. } | Change::Remove => {
                            return Err(stale());
                        }
                        Change::Rename { from, receipt: old } => {
                            op.original(&self.seen, &poll)?;
                            if receipt(&poll.dir, from)? != Some(*old) {
                                return Err(stale());
                            }
                            if superseded() {
                                return defer(op);
                            }
                            move_exclusive(&poll.dir, from, &poll.dir, &target)?;
                            self.seen.moved(&poll.dir, &target)?;
                        }
                        Change::Create => {
                            op.original(&self.seen, &poll)?;
                            observe(Boundary::Publishing)?;
                            let (_, poll) = inspect(&mut op, &mut observe)?;
                            op.original(&self.seen, &poll)?;
                            observe(Boundary::BeforeInstall)?;
                            self.check_install(&op, &scratch, &poll)?;
                            let stage = op.stage();
                            if superseded() {
                                return defer(op);
                            }
                            move_exclusive(&scratch, &stage, &poll.dir, &target)?;
                            self.seen.moved(&poll.dir, &target)?;
                        }
                        Change::Replace(old) => {
                            let old = *old;
                            if self.seen.receipt(&scratch, &op.backup())?.is_none() {
                                observe(Boundary::BeforeBackup)?;
                                let (_, poll) = inspect(&mut op, &mut observe)?;
                                op.staged(&self.seen, &scratch, &poll)?;
                                op.original(&self.seen, &poll)?;
                                let current = match replaced {
                                    Some(reading) if reading.describes(&poll.dir, &target)? => {
                                        Some(reading.receipt())
                                    }
                                    Some(_) => return Err(stale()),
                                    None => receipt(&poll.dir, &target)?,
                                };
                                if current != Some(old) {
                                    return Err(stale());
                                }
                                let backup = op.backup();
                                if superseded() {
                                    return defer(op);
                                }
                                move_exclusive(&poll.dir, &target, &scratch, &backup)?;
                                self.seen.moved(&scratch, &op.backup())?;
                                observe(Boundary::Backup)?;
                            }
                            let (_, poll) = inspect(&mut op, &mut observe)?;
                            if self.seen.receipt(&scratch, &op.backup())? != Some(old)
                                || self.seen.receipt(&poll.dir, &target)?.is_some()
                                || poll.plan.proposed.get(op.mapping.id) != Some(&op.mapping)
                                || poll.plan.changes.iter().any(|item| {
                                    item.remote == Some(op.mapping.id)
                                        && matches!(item.action, Action::Blocked(_))
                                })
                            {
                                return Err(stale());
                            }
                            observe(Boundary::BeforeInstall)?;
                            self.check_install(&op, &scratch, &poll)?;
                            let stage = op.stage();
                            if superseded() {
                                move_exclusive(&scratch, &op.backup(), &poll.dir, &target)?;
                                self.seen.moved(&poll.dir, &target)?;
                                return defer(op);
                            }
                            move_exclusive(&scratch, &stage, &poll.dir, &target)?;
                            self.seen.moved(&poll.dir, &target)?;
                        }
                    }
                    observe(Boundary::Installed)?;
                }
                let (_, poll) = inspect(&mut op, &mut observe)?;
                if !op.installed(&self.seen, &scratch, &poll, file)? {
                    return Err(stale());
                }
                op.baseline = poll.baseline.revision;
                op.outcome = if recovering {
                    Outcome::Recovered(file)
                } else {
                    Outcome::Committed(file)
                };
                (op.lost, op.retry) = (0, None);
                let digest = self.digest(&op, &poll.dir, file)?;
                self.journal
                    .commit(&op, poll.baseline, digest, &mut observe)?;
                observe(Boundary::Committed)?;
                return Ok(op);
            }
            Outcome::Cancelled
            | Outcome::Dropped
            | Outcome::RollingBack(_)
            | Outcome::RolledBack
            | Outcome::CleanupPending { .. }
            | Outcome::Committed(_)
            | Outcome::Removed(_)
            | Outcome::Recovered(_) => return Ok(op),
        };
        op.retry = None;
        self.journal.save(&op, &mut observe)?;
        observe(phase)?;
        Ok(op)
    }

    fn defer_read<T>(
        &self,
        op: &mut Operation,
        now: SystemTime,
        error: io::Error,
        observe: &mut dyn FnMut(Boundary) -> io::Result<()>,
    ) -> io::Result<T> {
        let kind = error.kind();
        let retry = Retry::next(op.retry, now, error)?;
        op.retry = Some(retry);
        self.journal.save(op, |_| Ok(()))?;
        observe(Boundary::Deferred)?;
        Err(io::Error::new(kind, op.advice(&retry)))
    }

    fn inspect_local(
        &self,
        op: &mut Operation,
        scratch: &File,
        now: SystemTime,
        read: &impl Fn() -> io::Result<Source>,
        observe: &mut dyn FnMut(Boundary) -> io::Result<()>,
    ) -> io::Result<(Source, Poll)> {
        if !op.automatic() && self.revision != op.revision {
            return Err(stale());
        }
        let source = match read() {
            Ok(source) => source,
            Err(error)
                if error.kind() == io::ErrorKind::WouldBlock
                    && self.deadlines().api(now)?.is_some_and(|at| at > now) =>
            {
                return Err(error);
            }
            Err(error) => return self.defer_read(op, now, error, observe),
        };
        if source.catalog.account() != op.directory.account
            || source.catalog.version(op.mapping.id) != Some(op.content)
            || !source
                .catalog
                .matches_file(op.mapping.id, op.directory.parent, &op.mapping.remote)
        {
            return Err(stale());
        }
        let recovering = matches!(op.outcome, Outcome::Ambiguous(_));
        let poll = self.poll_file(
            &source.catalog,
            &op.directory.pair,
            Some(op.mapping.id),
            (op.automatic(), recovering || !op.automatic()),
        )?;
        op.check(&poll)?;
        self.check_scratch(op)?;
        if poll.dir.metadata()?.dev() != scratch.metadata()?.dev() {
            return Err(io::Error::other(
                "Keep recovery copies on the destination volume.",
            ));
        }
        Ok((source, poll))
    }

    fn open_stage(
        &self,
        op: &mut Operation,
        scratch: &File,
        source: &Source,
        streamed: bool,
        observe: &mut dyn FnMut(Boundary) -> io::Result<()>,
    ) -> io::Result<File> {
        if op.outcome != Outcome::Intent && op.streamed != streamed {
            return Err(stale());
        }
        let mode = if streamed {
            OFlags::RDWR | OFlags::APPEND
        } else if source.bytes.contains_key(&op.mapping.id) {
            OFlags::WRONLY
        } else {
            return Err(stale());
        };
        let access = match op.outcome {
            Outcome::Intent => {
                self.check_space(op, scratch, 0)?;
                OFlags::CREATE | OFlags::EXCL
            }
            _ => OFlags::APPEND,
        };
        let stage = match openat(
            scratch,
            op.stage(),
            mode | access | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
            Mode::RUSR | Mode::WUSR,
        ) {
            Err(rustix::io::Errno::EXIST) if op.outcome == Outcome::Intent => {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    UNCLAIMED_STAGE,
                ));
            }
            result => File::from(result?),
        };
        let identity = stage.metadata()?.ino();
        if op.outcome == Outcome::Intent {
            scratch.sync_all()?;
            observe(Boundary::Created)?;
            op.streamed = streamed;
            op.outcome = Outcome::Allocated(identity);
            op.unpublished = op.automatic().then_some(Unpublished::Inode(identity));
            self.journal.save(op, &mut *observe)?;
            observe(Boundary::Allocated)?;
        }
        self.check_scratch(op)?;
        let entry = statat(scratch, op.stage(), AtFlags::SYMLINK_NOFOLLOW)?;
        if entry.st_ino != identity || Stamp::of(&entry).is_none() {
            return Err(stale());
        }
        Ok(stage)
    }

    fn write_stage(
        &self,
        op: &mut Operation,
        scratch: &File,
        source: &Source,
        observe: &mut dyn FnMut(Boundary) -> io::Result<()>,
    ) -> io::Result<()> {
        let mut stage = self.open_stage(op, scratch, source, false, observe)?;
        let prefix = self.seen.receipt(scratch, &op.stage())?.ok_or_else(stale)?;
        let suffix = op.suffix(prefix, source)?;
        self.check_space(op, scratch, prefix.content.version.size)?;
        stage.write_all(suffix)?;
        stage.sync_all()?;
        scratch.sync_all()?;
        observe(Boundary::StageWritten)?;
        self.check_scratch(op)
    }
}
