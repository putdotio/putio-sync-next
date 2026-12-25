//! Read-only reconciliation of one directory. A plan never establishes ownership.

use crate::filenames::{Blocked, Directory, Mapping, NameMap};
use crate::folders::Mode;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::io;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Generation {
    pub directory: Directory,
    pub revision: u64,
    pub baseline: u64,
    pub mode: Mode,
    pub local: u64,
    pub remote: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Side {
    Local,
    Remote,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Interruption {
    Changed,
    Overflow,
    Poll,
    Truncated,
    Inaccessible,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Observation<T> {
    Unavailable,
    Incomplete(Interruption),
    Complete(Generation, Vec<T>),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Pause {
    Unavailable(Side),
    Incomplete(Side, Interruption),
    Stale,
    Invalid(Side),
}

impl Generation {
    /// Discard pending scans too: a scan must return the generation at its start.
    pub fn invalidate_local(
        &mut self,
        local: &mut Observation<Local>,
        reason: Interruption,
    ) -> Result<(), Pause> {
        *local = Observation::Incomplete(reason);
        self.local = self.local.checked_add(1).ok_or(Pause::Stale)?;
        Ok(())
    }
}

impl<T> Observation<T> {
    fn entries(&self, current: &Generation, side: Side) -> Result<&[T], Pause> {
        match self {
            Self::Unavailable => Err(Pause::Unavailable(side)),
            Self::Incomplete(reason) => Err(Pause::Incomplete(side, *reason)),
            Self::Complete(generation, entries) if generation == current => Ok(entries),
            Self::Complete(..) => Err(Pause::Stale),
        }
    }
}

/// What put.io lists for the content of a file. Files that share a version count as equal.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Version {
    pub size: u64,
    pub crc32: u32,
}

impl Version {
    pub fn of(bytes: &[u8]) -> Self {
        Self {
            size: bytes.len() as u64,
            crc32: crc32fast::hash(bytes),
        }
    }
}

/// Digests of bytes read from disk. They decide whether a local file changed.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Verified {
    pub version: Version,
    pub sha256: [u8; 32],
}

impl Verified {
    pub fn of(bytes: &[u8]) -> Self {
        Self {
            version: Version::of(bytes),
            sha256: Sha256::digest(bytes).into(),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
pub enum Kind<Content> {
    File(Option<Content>),
    /// A local file that may match, with bytes nobody has read yet.
    Unread,
    Directory,
    /// Excluded items, links, metadata and other occupied names.
    Reserved,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct Local {
    pub name: String,
    pub identity: Option<u64>,
    pub kind: Kind<Verified>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct Remote {
    pub id: u64,
    pub name: String,
    pub kind: Kind<Version>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Receipt {
    pub identity: u64,
    pub content: Verified,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Baseline {
    pub(crate) directory: Directory,
    pub(crate) revision: u64,
    pub(crate) names: NameMap,
    pub(crate) files: BTreeMap<u64, Receipt>,
    identities: BTreeSet<u64>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Action {
    Upload,
    Download,
    Matched,
    /// Wait until the local file has been read.
    Checking,
    /// Wait until put.io lists a checksum.
    Unlisted,
    /// Wait until the folder has the same name on both sides.
    FolderName,
    /// Wait until put.io lists one file with this path. One of several could be a new version.
    SamePath,
    RenameLocal,
    Conflict,
    ReviewMissing(Side),
    Blocked(Blocked),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Change {
    pub local: String,
    pub remote: Option<u64>,
    pub action: Action,
}

#[derive(Debug, Eq, PartialEq)]
pub struct Plan {
    generation: Generation,
    pub proposed: NameMap,
    pub changes: Vec<Change>,
}

impl Plan {
    pub fn revalidate(
        &self,
        current: &Generation,
        local: &Observation<Local>,
        remote: &Observation<Remote>,
    ) -> Result<(), Pause> {
        if &self.generation != current {
            return Err(Pause::Stale);
        }
        local.entries(current, Side::Local)?;
        remote.entries(current, Side::Remote)?;
        Ok(())
    }
}

impl Baseline {
    pub fn empty(directory: Directory) -> io::Result<Self> {
        Ok(Self {
            names: NameMap::new(directory.clone())?,
            directory,
            revision: 0,
            files: BTreeMap::new(),
            identities: BTreeSet::new(),
        })
    }

    pub fn reopen(
        directory: Directory,
        revision: u64,
        checkpoint: &[u8],
        files: BTreeMap<u64, Receipt>,
    ) -> io::Result<Self> {
        let names = NameMap::reopen(directory.clone(), checkpoint)?;
        let mut identities = BTreeSet::new();
        for (&id, file) in &files {
            identities.insert(file.identity);
            if names.get(id).is_none() {
                return Err(io::Error::other("Check the verified file baseline."));
            }
        }
        Ok(Self {
            directory,
            revision,
            names,
            files,
            identities,
        })
    }

    /// The same records under another name of the folder pair.
    pub(crate) fn renamed(mut self, pair: String) -> Self {
        self.names.rename(pair.clone());
        self.directory.pair = pair;
        self
    }

    /// Whether this item is a saved file at its own name. File systems use the inode of a deleted
    /// or replaced file again, so the record of another file can have the same identity.
    pub(crate) fn is_at_home(&self, item: &Local) -> bool {
        let file = self.names.reverse(&item.name);
        let file = file.and_then(|mapping| self.files.get(&mapping.id));
        file.is_some_and(|file| Some(file.identity) == item.identity)
    }

    /// Move a saved file to its new ID on put.io. It can come from another folder ID. `false` when
    /// another file has its local name.
    pub(crate) fn rebind(&mut self, from: u64, mapping: &Mapping, file: Receipt) -> bool {
        let named = self.names.reverse(&mapping.local);
        if named.is_some_and(|other| other.id != from) {
            return false;
        }
        self.names.forget(from);
        self.files.remove(&from);
        self.names.insert(mapping.clone());
        self.files.insert(mapping.id, file);
        self.identities.insert(file.identity);
        true
    }

    fn owns(&self, item: &Local, remotes: &BTreeMap<u64, &Remote>) -> bool {
        let Some(mapping) = self.names.reverse(&item.name) else {
            return false;
        };
        remotes
            .get(&mapping.id)
            .is_some_and(|r| r.kind != Kind::Reserved)
            && matches!(item.kind, Kind::File(_) | Kind::Unread)
            && self
                .files
                .get(&mapping.id)
                .is_some_and(|file| Some(file.identity) == item.identity)
    }

    fn tracked(
        &self,
        old: &Mapping,
        target: &Mapping,
        local: Option<&Local>,
        remote: &Remote,
        mode: Mode,
    ) -> Action {
        let Some(file) = self.files.get(&old.id) else {
            return Action::Conflict;
        };
        let Some(item) = local else {
            let unchanged =
                remote.kind == Kind::File(Some(file.content.version)) && old.remote == remote.name;
            let follows = mode == Mode::Download && matches!(remote.kind, Kind::File(Some(_)));
            return if unchanged || follows {
                Action::ReviewMissing(Side::Local)
            } else {
                Action::Conflict
            };
        };
        let action = compare(item.kind, remote.kind, Some(file.content), mode);
        if target.local == old.local || action == Action::Checking {
            action
        } else if action == Action::Matched {
            Action::RenameLocal
        } else {
            Action::Conflict
        }
    }

    pub fn plan(
        &self,
        current: &Generation,
        local: &Observation<Local>,
        remote: &Observation<Remote>,
        remaining: usize,
    ) -> Result<Plan, Pause> {
        self.plan_without(&BTreeSet::new(), current, local, remote, remaining)
    }

    /// Plan like `plan`, but these `namesakes` leave their names to other folders.
    pub(crate) fn plan_without(
        &self,
        namesakes: &BTreeSet<u64>,
        current: &Generation,
        local: &Observation<Local>,
        remote: &Observation<Remote>,
        remaining: usize,
    ) -> Result<Plan, Pause> {
        if self.directory != current.directory || self.revision != current.baseline {
            return Err(Pause::Stale);
        }
        let mut locals = BTreeMap::new();
        let mut observed_ids = BTreeSet::new();
        for item in local.entries(current, Side::Local)? {
            if let Some(id) = item.identity
                && !self.is_at_home(item)
            {
                observed_ids.insert(id);
            }
            if matches!(item.name.as_str(), "" | "." | "..")
                || item.name.contains(['/', '\0'])
                || locals.insert(item.name.as_str(), item).is_some()
            {
                return Err(Pause::Invalid(Side::Local));
            }
        }
        let mut remotes = BTreeMap::new();
        let mut counts = BTreeMap::<_, usize>::new();
        let mut folders = BTreeMap::<_, usize>::new();
        for item in remote.entries(current, Side::Remote)? {
            if item.id == 0
                || item.id == self.directory.parent
                || item.name.is_empty()
                || remotes.insert(item.id, item).is_some()
            {
                return Err(Pause::Invalid(Side::Remote));
            }
            *counts.entry(item.name.as_str()).or_default() += 1;
            if item.kind == Kind::Directory && !namesakes.contains(&item.id) {
                *folders.entry(item.name.as_str()).or_default() += 1;
            }
        }
        let mut changes = Vec::new();
        let mut siblings = Vec::new();
        let mut paired = BTreeSet::new();
        for (&id, item) in &remotes {
            if item.kind == Kind::Reserved {
                continue;
            }
            if self.names.get(id).is_none()
                && let Some(existing) = locals.get(item.name.as_str())
                && existing.kind != Kind::Reserved
                && (existing.kind != Kind::Directory || !namesakes.contains(&id))
                && self.names.reverse(&item.name).is_none()
                && (existing.kind != Kind::Directory
                    || item.kind == Kind::Directory
                    || !folders.contains_key(item.name.as_str()))
            {
                let rivals = match existing.kind {
                    Kind::Directory => folders.get(item.name.as_str()).unwrap_or(&1),
                    _ => &counts[item.name.as_str()],
                };
                paired.insert(item.name.as_str());
                let action = if *rivals == 1
                    && existing
                        .identity
                        .is_none_or(|id| !self.identities.contains(&id))
                {
                    compare(existing.kind, item.kind, None, current.mode)
                } else {
                    Action::Conflict
                };
                changes.push(Change {
                    local: item.name.clone(),
                    remote: Some(id),
                    action,
                });
            } else {
                siblings.push((id, item.name.as_str()));
            }
        }
        let unowned = locals
            .values()
            .filter(|item| !self.owns(item, &remotes))
            .map(|item| item.name.as_str());
        // Files in a folder download only while the folder keeps its put.io name.
        let folder = |id| remotes[&id].kind == Kind::Directory && !namesakes.contains(&id);
        let ordered = siblings.iter().copied();
        let names = self.names.plan_first(folder, ordered, unowned, remaining);
        for (id, name) in siblings {
            let old = self.names.get(id);
            let target = names.proposed.get(id);
            let action = if let Some(&reason) = names.blocked.get(&id) {
                Action::Blocked(reason)
            } else if let Some(old) = old {
                let item = locals.get(old.local.as_str()).copied();
                if item.is_none()
                    && self
                        .files
                        .get(&id)
                        .is_some_and(|f| observed_ids.contains(&f.identity))
                {
                    Action::Conflict
                } else {
                    self.tracked(
                        old,
                        target.ok_or(Pause::Invalid(Side::Remote))?,
                        item,
                        remotes[&id],
                        current.mode,
                    )
                }
            } else {
                Action::Download
            };
            changes.push(Change {
                local: target.map_or_else(|| name.to_owned(), |entry| entry.local.clone()),
                remote: Some(id),
                action,
            });
        }
        for (&name, item) in &locals {
            if item.kind == Kind::Reserved || paired.contains(name) {
                continue;
            }
            let (remote, action) = if let Some(old) = self.names.reverse(name) {
                if remotes.contains_key(&old.id) {
                    continue;
                }
                let unchanged = self.files.get(&old.id).is_some_and(|file| {
                    Some(file.identity) == item.identity
                        && item.kind == Kind::File(Some(file.content))
                });
                let action = if item.kind == Kind::Unread {
                    Action::Checking
                } else if unchanged && !counts.contains_key(old.remote.as_str()) {
                    Action::ReviewMissing(Side::Remote)
                } else {
                    Action::Conflict
                };
                (Some(old.id), action)
            } else if item
                .identity
                .is_some_and(|id| self.identities.contains(&id))
            {
                (None, Action::Conflict)
            } else if current.mode == Mode::TwoWay && !counts.contains_key(name) {
                (None, Action::Upload)
            } else {
                continue;
            };
            changes.push(Change {
                local: name.to_owned(),
                remote,
                action,
            });
        }
        Ok(Plan {
            generation: current.clone(),
            proposed: names.proposed,
            changes,
        })
    }
}

fn compare(
    local: Kind<Verified>,
    remote: Kind<Version>,
    baseline: Option<Verified>,
    mode: Mode,
) -> Action {
    match (local, remote) {
        (Kind::Directory, Kind::Directory) if baseline.is_none() => Action::Matched,
        (Kind::Unread, Kind::File(Some(_))) => Action::Checking,
        (Kind::File(Some(a)), Kind::File(Some(b))) => {
            if a.version == b {
                Action::Matched
            } else if Some(a) == baseline {
                Action::Download
            } else if Some(b) == baseline.map(|old| old.version) && mode == Mode::TwoWay {
                Action::Upload
            } else {
                Action::Conflict
            }
        }
        (Kind::File(Some(a)), Kind::File(None))
            if Some(a) == baseline && mode == Mode::Download =>
        {
            Action::Download
        }
        _ => Action::Conflict,
    }
}
