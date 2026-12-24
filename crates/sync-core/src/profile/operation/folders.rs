//! Folders that follow their place on put.io, with everything inside. A rename keeps the identity
//! of a folder. After a crash, that identity at the new place shows that only the records are left.
//!
//! A folder moves only when nothing recorded in it is already at the place that put.io lists. Each
//! move then brings records to their place and takes none away, so the moves always end.

use super::super::journal::scope;
use super::{Boundary, Profile, Source, stale};
use crate::filenames::{Directory, local_name};
use crate::folders::{
    Catalog, Filters, Mode, Poll, Subfolder, Successor, descendant, directory_key,
};
use rustix::fs::{AtFlags, RenameFlags, renameat_with, statat};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io;
use std::ops::Bound;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

/// How many files one survey records at most after their folder moved.
pub(super) const RECORDS: usize = if cfg!(test) { 40 } else { 1_000 };
#[cfg(test)]
thread_local! {
    /// A lower limit for one test.
    pub(super) static LIMIT: std::cell::Cell<usize> = const { std::cell::Cell::new(RECORDS) };
}

fn limit() -> usize {
    #[cfg(test)]
    return LIMIT.get();
    #[cfg(not(test))]
    RECORDS
}

/// How many folders one survey moves at most, so that commands get their turn.
const FOLDERS: usize = 16;

/// One folder on its way, below the paired folder.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct Trip {
    from: PathBuf,
    to: PathBuf,
}

impl Trip {
    fn touches(&self, path: &Path) -> bool {
        let related = |own: &Path| own.starts_with(path) || path.starts_with(own);
        related(&self.from) || related(&self.to)
    }

    fn covers(&self, path: &Path) -> bool {
        path.starts_with(&self.from) || path.starts_with(&self.to)
    }
}

/// A folder that Sync recorded, and another place where put.io lists it.
struct Moved {
    id: u64,
    from: PathBuf,
    to: PathBuf,
    /// The identities of the folder in the records of its files.
    known: BTreeSet<Vec<u8>>,
    /// The names and inodes of the files that Sync put there.
    files: Vec<(String, u64)>,
}

/// Whether one of these paths is this folder or something in it.
fn any_inside(paths: &BTreeSet<PathBuf>, folder: &Path) -> bool {
    let mut after = paths.range::<Path, _>((Bound::Included(folder), Bound::Unbounded));
    after.next().is_some_and(|path| path.starts_with(folder))
}

#[derive(Default)]
pub(super) struct Trips {
    /// Whether a folder moved or records changed, so that a scan is out of date.
    pub changed: bool,
    /// Whether another survey can do more.
    pub again: bool,
    waiting: Vec<Trip>,
}

impl Trips {
    /// Whether the files of this folder stay for now, because the folder can still move as a whole.
    pub fn keeps(&self, path: &Path) -> bool {
        self.again || self.hold(path)
    }

    /// Whether this path belongs to a folder that waits for a download before it moves.
    pub fn hold(&self, path: &Path) -> bool {
        self.waiting.iter().any(|trip| trip.covers(path))
    }
}

enum Step {
    /// The folder is at its new place.
    Done,
    /// It could move, but an unfinished download inside comes first.
    Waits,
    /// Something else has the new place, or the old place holds another folder.
    Blocked,
}

/// The place of a folder in the identity of its records.
fn split(identity: &[u8]) -> io::Result<(Subfolder, Vec<u8>)> {
    Ok(serde_json::from_slice(identity)?)
}

fn open(root: &File, path: &Path) -> io::Result<Option<File>> {
    match descendant(root, path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        found => found.map(Some),
    }
}

/// The highest folder that moved as a whole comes first, and the folder itself comes last.
fn trips(
    next: &Moved,
    listed: &BTreeMap<&Path, u64>,
    moved: &[Moved],
    parted: &mut BTreeMap<Trip, bool>,
) -> Vec<Trip> {
    let mut found = vec![Trip {
        from: next.from.clone(),
        to: next.to.clone(),
    }];
    let (mut from, mut to) = (next.from.as_path(), next.to.as_path());
    while from.file_name() == to.file_name()
        && let (Some(above), Some(new)) = (from.parent(), to.parent())
        && !above.as_os_str().is_empty()
        && !new.as_os_str().is_empty()
        && above != new
    {
        (from, to) = (above, new);
        let trip = Trip {
            from: from.to_owned(),
            to: to.to_owned(),
        };
        let parted = *parted.entry(trip.clone()).or_insert_with(|| {
            let mut inside = moved.iter().filter(|other| other.from.starts_with(from));
            inside.any(|other| {
                let rest = other.from.strip_prefix(from).unwrap_or(Path::new(""));
                join(to, rest) != other.to
            })
        });
        if parted || listed.contains_key(from) {
            break;
        }
        found.push(trip);
    }
    found.reverse();
    found.retain(|trip| !trip.to.starts_with(&trip.from));
    found
}

fn join(folder: &Path, rest: &Path) -> PathBuf {
    match rest.as_os_str().is_empty() {
        true => folder.to_owned(),
        false => folder.join(rest),
    }
}

impl Profile {
    /// Move some folders to the place that put.io lists, and record the new place of every file
    /// that was ever downloaded into them.
    pub(super) fn move_folders(
        &mut self,
        scan: &Poll,
        source: &Source,
        read: &impl Fn() -> io::Result<Source>,
        observe: &mut impl FnMut(Boundary) -> io::Result<()>,
    ) -> io::Result<Trips> {
        let (root, identity) = (&scan.baseline.directory, scan.identity.as_slice());
        let key = scope(root, identity)?;
        let mut trips = Trips::default();
        let (mut moved, mut home) = self.moved_folders(&key, root.parent, &source.catalog)?;
        if moved.is_empty() || !self.journal.can_resume(&key) {
            return Ok(trips);
        }
        let (dir, filters) = self.open_to_move(root, identity, source, read)?;
        moved.retain(|next| {
            let usable = |name: &std::ffi::OsStr| {
                let name = name.to_str();
                name.is_some_and(|name| local_name(name).as_deref() == Some(name))
            };
            next.to.iter().all(usable) && !filters.excluded_directory(&next.to)
        });
        let listed = source.catalog.folders(root.parent);
        let pending: Vec<_> = self.journal.pending_in(&key).cloned().collect();
        let mut busy = Vec::new();
        for id in pending {
            let op = self.journal.get(&id)?.ok_or_else(stale)?;
            let path = op.place().map(|(_, path)| path);
            if let Some(path) = path
                && source.catalog.folder(root.parent, op.directory.parent) == Some(path)
            {
                home.insert(path.to_owned());
            }
            busy.push(op.local_path());
        }
        let (mut done, mut batch, mut full) = (Vec::<Trip>::new(), Vec::new(), false);
        let mut steps = 0;
        let (mut parted, mut touched) = (BTreeMap::new(), BTreeMap::new());
        let place = (&dir, source, root.pair.as_str());
        // Another folder still has records there, also when it left before a crash.
        let old: BTreeSet<_> = moved.iter().map(|next| next.from.clone()).collect();
        let is_left = |to: &Path| any_inside(&old, to) || to.ancestors().any(|at| old.contains(at));
        let mut left: Vec<_> = moved.iter().collect();
        loop {
            let before = done.len();
            let mut blocked = Vec::new();
            for next in left {
                if batch.len() >= limit() || steps >= FOLDERS {
                    full = true;
                    break;
                }
                let mut arrived = None;
                for trip in self::trips(next, &listed, &moved, &mut parted) {
                    let mut past = done.iter().chain(&trips.waiting);
                    if past.any(|other| other.touches(&trip.from)) {
                        arrived = Some(None);
                        break;
                    }
                    self.running()?;
                    let step = match any_inside(&home, &trip.from) || is_left(&trip.to) {
                        true => Step::Blocked,
                        false => {
                            let waits = busy.iter().any(|path| path.starts_with(&trip.from));
                            self.take(&place, (next, waits), &trip, &mut touched, observe)?
                        }
                    };
                    match step {
                        Step::Done => arrived = Some(Some(trip)),
                        Step::Waits => {
                            trips.waiting.push(trip);
                            arrived = Some(None);
                        }
                        Step::Blocked => continue,
                    }
                    break;
                }
                match arrived {
                    None => blocked.push(next),
                    Some(None) => (),
                    Some(Some(trip)) => {
                        let inside = self.inside(&dir, &key, &trip, &moved)?;
                        steps += usize::from(!inside.is_empty());
                        batch.extend(inside);
                        done.push(trip);
                    }
                }
            }
            if done.len() == before || full {
                break;
            }
            left = blocked;
        }
        if done.is_empty() {
            return Ok(trips);
        }
        trips.changed = true;
        for folder in touched.values() {
            folder.sync_all()?;
        }
        observe(Boundary::Moved)?;
        batch.truncate(limit());
        trips.again = !self.record_places(&key, batch, &[], observe)?.is_empty();
        Ok(trips)
    }

    /// The recorded folders that put.io lists elsewhere, parents first, and those at their place.
    fn moved_folders(
        &self,
        key: &[u8],
        root: u64,
        catalog: &Catalog,
    ) -> io::Result<(Vec<Moved>, BTreeSet<PathBuf>)> {
        let mut found = BTreeMap::<(&Path, u64), (BTreeSet<&[u8]>, Vec<(&str, u64)>)>::new();

        for op in self.journal.finished_in(key) {
            if let Some((_, path)) = op.place() {
                let (known, files) = found.entry((path, op.directory.parent)).or_default();
                known.insert(&op.identity);
                if let Some(file) = op.receipt().filter(|_| !op.is_removed()) {
                    files.push((&op.mapping.local, file.identity));
                }
            }
        }
        let (mut moved, mut home) = (Vec::new(), BTreeSet::new());
        for ((from, id), (known, files)) in found {
            match catalog.folder(root, id) {
                Some(to) if to == from => {
                    home.insert(from.to_owned());
                }
                Some(to) if !to.as_os_str().is_empty() => moved.push(Moved {
                    id,
                    from: from.to_owned(),
                    to: to.to_owned(),
                    known: known.into_iter().map(<[u8]>::to_vec).collect(),
                    files: files
                        .into_iter()
                        .map(|(name, at)| (name.into(), at))
                        .collect(),
                }),
                _ => (),
            }
        }
        Ok((moved, home))
    }

    /// Rename one folder without replacing anything, unless it is already at its new place.
    fn take(
        &self,
        &(dir, source, pair): &(&File, &Source, &str),
        (next, waits): (&Moved, bool),
        trip: &Trip,
        touched: &mut BTreeMap<u64, File>,
        observe: &mut impl FnMut(Boundary) -> io::Result<()>,
    ) -> io::Result<Step> {
        let is_known = |folder: &File| -> io::Result<bool> {
            let own = directory_key(folder)?;
            for identity in &next.known {
                if split(identity)?.1 == own {
                    return Ok(true);
                }
            }
            Ok(false)
        };
        let inner = next
            .from
            .strip_prefix(&trip.from)
            .map_err(io::Error::other)?;
        let (old, new) = (open(dir, &trip.from), open(dir, &trip.to));
        let (Ok(old), Ok(new)) = (old, new) else {
            return Ok(Step::Blocked);
        };
        let Some(old) = old else {
            // A drive can give a new folder the number of a deleted one, so one file must be there.
            let holds = |folder: &File, (name, inode): &(String, u64)| {
                let found = statat(folder, name.as_str(), AtFlags::SYMLINK_NOFOLLOW);
                found.is_ok_and(|found| found.st_ino == *inode)
            };
            let ours = match open(dir, &join(&trip.to, inner)) {
                Ok(Some(folder)) => {
                    is_known(&folder)? && next.files.iter().any(|file| holds(&folder, file))
                }
                _ => false,
            };
            if !ours {
                return Ok(Step::Blocked);
            }
            if waits {
                return Ok(Step::Waits);
            }
            // The rename can be from before a crash, and not on the disk yet.
            for path in [&trip.from, &trip.to] {
                if let Some(folder) = open(dir, path.parent().unwrap_or(Path::new("")))? {
                    touched.insert(folder.metadata()?.ino(), folder);
                }
            }
            return Ok(Step::Done);
        };
        let same = match &new {
            Some(new) => directory_key(new)? == directory_key(&old)?,
            None => false,
        };
        let Ok(Some(folder)) = open(dir, &join(&trip.from, inner)) else {
            return Ok(Step::Blocked);
        };
        if (new.is_some() && !same) || !is_known(&folder)? {
            return Ok(Step::Blocked);
        }
        if waits {
            return Ok(Step::Waits);
        }
        let parent = trip.to.parent().unwrap_or(Path::new(""));
        if !self
            .open_folder(source, pair, next.id, parent)
            .unwrap_or(false)
        {
            return Ok(Step::Blocked);
        }
        let from = descendant(dir, trip.from.parent().unwrap_or(Path::new("")))?;
        let to = descendant(dir, parent)?;
        let names = trip.from.file_name().zip(trip.to.file_name());
        let (name, target) = names.ok_or_else(stale)?;
        observe(Boundary::Moving)?;
        match renameat_with(&from, name, &to, target, RenameFlags::NOREPLACE) {
            Err(rustix::io::Errno::EXIST) if same => (),
            Err(_) => return Ok(Step::Blocked),
            Ok(()) => (),
        }
        for folder in [from, to] {
            touched.insert(folder.metadata()?.ino(), folder);
        }
        Ok(Step::Done)
    }

    /// The new places of all files that were ever downloaded into this folder. A file that
    /// downloads elsewhere now gets its new record there. Files in a folder that put.io no longer
    /// lists come first, because only the others show later that the folder moved. A missing
    /// subfolder was deleted here, and its records stay.
    fn inside(
        &self,
        dir: &File,
        key: &[u8],
        trip: &Trip,
        moved: &[Moved],
    ) -> io::Result<Vec<Successor>> {
        let mut here = BTreeMap::new();
        let listed: BTreeSet<_> = moved
            .iter()
            .map(|next| (next.from.as_path(), next.id))
            .collect();
        let (mut first, mut last) = (Vec::new(), Vec::new());
        for op in self.journal.finished_in(key) {
            let Some((_, path)) = op.place().filter(|(_, path)| path.starts_with(&trip.from))
            else {
                continue;
            };
            let Some(file) = op
                .receipt()
                .filter(|_| !self.journal.is_pending(key, op.mapping.id))
            else {
                continue;
            };
            let rest = path.strip_prefix(&trip.from).map_err(io::Error::other)?;
            if !*here
                .entry(path)
                .or_insert_with(|| matches!(open(dir, &join(&trip.to, rest)), Ok(Some(_))))
            {
                continue;
            }
            let (mut subfolder, own) = split(&op.identity)?;
            subfolder.path = join(&trip.to, rest);
            let next = Successor {
                from: op.mapping.id,
                directory: op.directory.clone(),
                identity: subfolder.key_of(own)?,
                subfolder: Some(subfolder),
                mapping: op.mapping.clone(),
                file,
                removed: op.is_removed(),
                over: None,
                joined: false,
            };
            match listed.contains(&(path, op.directory.parent)) {
                true => last.push(next),
                false => first.push(next),
            }
        }
        first.append(&mut last);
        Ok(first)
    }

    /// The paired folder and its filters, if nothing changed since this listing.
    pub(super) fn open_to_move(
        &self,
        root: &Directory,
        identity: &[u8],
        source: &Source,
        read: &impl Fn() -> io::Result<Source>,
    ) -> io::Result<(File, Filters)> {
        if read()?.catalog != source.catalog {
            return Err(stale());
        }
        let account = root.account;
        let settings = Self::checked_settings(&self.root, &self.active, account)?;
        let open = self
            .bindings
            .open(&self.root, &settings, account, &root.pair);
        let (binding, dir) = open?;
        let pair = &settings.pairs[&root.pair];
        if binding.key()? != identity || pair.mode != Mode::Download {
            return Err(stale());
        }
        Ok((dir, Filters::new(&settings.exclude, &pair.exclude)?))
    }
}
