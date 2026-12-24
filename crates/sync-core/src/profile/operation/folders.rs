//! Folders that follow their place on put.io, with everything inside. A rename keeps the identity
//! of a folder. After a crash, that identity at the new place shows that only the records are left.

use super::super::journal::scope;
use super::{Boundary, Profile, Source, stale};
use crate::filenames::{Directory, local_name};
use crate::folders::{Catalog, Filters, Mode, Subfolder, Successor, descendant, directory_key};
use rustix::fs::{RenameFlags, renameat_with};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};

/// How many files one survey records at most after their folder moved.
pub(super) const RECORDS: usize = if cfg!(test) { 40 } else { 1_000 };

/// One folder on its way, below the paired folder.
#[derive(Clone, Debug, Eq, PartialEq)]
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
fn trips(next: &Moved, listed: &BTreeMap<&Path, u64>, moved: &[Moved]) -> Vec<Trip> {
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
        let together = moved
            .iter()
            .filter(|other| other.from.starts_with(from))
            .all(|other| {
                let rest = other.from.strip_prefix(from).unwrap_or(Path::new(""));
                join(to, rest) == other.to
            });
        if !together || listed.contains_key(from) {
            break;
        }
        found.push(Trip {
            from: from.to_owned(),
            to: to.to_owned(),
        });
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
        root: &Directory,
        identity: &[u8],
        source: &Source,
        read: &impl Fn() -> io::Result<Source>,
        observe: &mut impl FnMut(Boundary) -> io::Result<()>,
    ) -> io::Result<Trips> {
        let key = scope(root, identity)?;
        let mut trips = Trips::default();
        let mut moved = self.moved_folders(&key, root.parent, &source.catalog)?;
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
            busy.push(self.journal.get(&id)?.ok_or_else(stale)?.local_path());
        }
        let (mut done, mut batch) = (Vec::<Trip>::new(), Vec::new());
        let mut left: Vec<_> = moved.iter().collect();
        loop {
            let before = done.len();
            let mut blocked = Vec::new();
            for next in left {
                if batch.len() >= RECORDS {
                    trips.again = true;
                    break;
                }
                let past = done.iter().chain(&trips.waiting);
                if past
                    .clone()
                    .any(|trip| trip.touches(&next.from) || trip.touches(&next.to))
                {
                    continue;
                }
                let mut arrived = None;
                for trip in self::trips(next, &listed, &moved) {
                    if busy.iter().any(|path| trip.covers(path)) {
                        trips.waiting.push(trip.clone());
                        arrived = Some(None);
                        break;
                    }
                    self.running()?;
                    let step = self.take(&dir, source, &root.pair, next, &trip, observe)?;
                    if matches!(step, Step::Done) {
                        arrived = Some(Some(trip));
                        break;
                    }
                }
                match arrived {
                    None => blocked.push(next),
                    Some(None) => (),
                    Some(Some(trip)) => {
                        batch.extend(self.inside(&key, &trip, &moved)?);
                        done.push(trip);
                    }
                }
            }
            if done.len() == before || trips.again {
                break;
            }
            left = blocked;
        }
        if done.is_empty() {
            return Ok(trips);
        }
        trips.changed = true;
        observe(Boundary::Moved)?;
        batch.truncate(RECORDS);
        self.keep_free_names(&key, &mut batch)?;
        let recorded = !batch.is_empty();
        if recorded {
            let ops = self.records(&key, batch)?;
            self.journal.follow(ops, &[], observe)?;
        }
        trips.again = recorded;
        Ok(trips)
    }

    /// The recorded folders that put.io lists elsewhere, parents first.
    fn moved_folders(&self, key: &[u8], root: u64, catalog: &Catalog) -> io::Result<Vec<Moved>> {
        let mut found = BTreeMap::<(&Path, u64), BTreeSet<&[u8]>>::new();
        for op in self.journal.finished_in(key) {
            if let Some((_, path)) = op.place() {
                let known = found.entry((path, op.directory.parent)).or_default();
                known.insert(&op.identity);
            }
        }
        let mut moved = Vec::new();
        for ((from, id), known) in found {
            match catalog.folder(root, id) {
                Some(to) if to != from && !to.as_os_str().is_empty() => moved.push(Moved {
                    id,
                    from: from.to_owned(),
                    to: to.to_owned(),
                    known: known.into_iter().map(<[u8]>::to_vec).collect(),
                }),
                _ => (),
            }
        }
        Ok(moved)
    }

    /// Rename one folder without replacing anything, unless it is already at its new place.
    fn take(
        &self,
        dir: &File,
        source: &Source,
        pair: &str,
        next: &Moved,
        trip: &Trip,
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
            let there = new.is_some().then(|| open(dir, &join(&trip.to, inner)));
            return Ok(match there {
                Some(Ok(Some(folder))) if is_known(&folder)? => Step::Done,
                _ => Step::Blocked,
            });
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
        from.sync_all()?;
        to.sync_all()?;
        Ok(Step::Done)
    }

    /// The new places of all files that were ever downloaded into this folder. Files in a folder
    /// that put.io no longer lists come first, because only the others show later that it moved.
    fn inside(&self, key: &[u8], trip: &Trip, moved: &[Moved]) -> io::Result<Vec<Successor>> {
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
            let Some(file) = op.receipt() else { continue };
            let rest = path.strip_prefix(&trip.from).map_err(io::Error::other)?;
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
