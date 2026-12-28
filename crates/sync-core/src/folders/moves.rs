//! Files whose recorded place differs from the place that put.io lists. A record follows a file that
//! is already there. Sync moves an unchanged file that is still at its old place.

use super::plan::{Observed, room};
use super::{Catalog, Filters, PlanItem, Stamp};
use crate::filenames::{Mapping, keeps_name, key, local_name};
use crate::planner::{Action, Kind, Local, Receipt};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// What the last download of a file left in the folder pair, and where.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Installed<'a> {
    pub file: Receipt,
    pub parent: u64,
    /// Below the paired folder.
    pub folder: &'a Path,
    pub name: &'a Mapping,
}

impl Installed<'_> {
    pub fn path(&self) -> PathBuf {
        self.folder.join(&self.name.local)
    }

    /// The names that this file can have when put.io lists it with this name.
    fn names(&self, listed: &str) -> impl Iterator<Item = String> {
        let kept = keeps_name(&self.name.remote, listed).then(|| self.name.local.clone());
        kept.into_iter().chain(local_name(listed))
    }
}

/// A file at the place that put.io lists.
#[derive(Debug)]
pub(super) struct Arrival<'a> {
    pub id: u64,
    pub folder: &'a Path,
    pub parent: u64,
    pub mapping: Mapping,
    pub file: Receipt,
    /// A file that is gone, but whose record still has this name.
    pub over: Option<u64>,
    /// Record this one together with the one before it.
    pub joined: bool,
}

/// An unchanged file that Sync has to move.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Move {
    pub id: u64,
    /// Below the paired folder, like `folder`.
    pub path: PathBuf,
    pub folder: PathBuf,
    pub parent: u64,
    pub mapping: Mapping,
    pub file: Receipt,
    pub stamp: Stamp,
    pub over: Option<u64>,
}

/// A file or folder that Sync leaves alone, and why. One cause can stand for many files.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Kept {
    pub path: PathBuf,
    /// Where put.io has it.
    pub listed: PathBuf,
    pub remote: Option<u64>,
    /// How many put.io files wait behind this cause.
    pub files: u64,
    pub reason: Reason,
}

/// Another put.io item that keeps this one away.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Twin {
    pub listed: PathBuf,
    pub folder: bool,
}

/// Why a folder cannot have its put.io name here.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Taken {
    /// No folder here can have such a name.
    Never,
    /// Something else here has it, or a file that Sync knows had it.
    Here,
    By(Twin),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Reason {
    CancelledUpdate,
    Edited,
    NameTaken,
    /// Another item has the name of the new folder, or of one above it.
    FolderTaken,
    /// This is a folder, and put.io has its name in another form: with other capitals, with accents
    /// that are stored differently, or like `Show.` for `Show`. Nothing below it is followed.
    FolderCase,
    /// The file has a second name on this drive.
    Linked,
    /// Somebody moved the file here, and put.io has it at a third place.
    Elsewhere,
    /// Somebody removed the new folder here.
    FolderRemoved,
    /// This computer needs another name for the file or one of its folders, or the path is too long
    /// or too deep.
    Unusable,
    Failed(String),
    /// Another file or folder here has the name of this file.
    Conflict,
    /// The user changed the file, and put.io has a new version.
    Changed,
    /// The user changed the file, and put.io still has the version from before.
    OwnVersion,
    /// The user moved the file here, and put.io has a new version. `listed` is its place here.
    Moved,
    /// The same, but the folder where Sync downloaded it is not at its place here.
    MovedFolder,
    /// Sync cannot read the file here.
    Unreadable,
    /// The user deleted the file here, and put.io lists no checksum for it now.
    DeletedUnlisted,
    /// Nothing tells why the file is not here. The next comparison can.
    Unclear,
    /// This computer needs another name for the folder, or another item has its name.
    FolderName(Taken),
    /// put.io lists several items with this path, or one that can replace several known files.
    /// Holds the other items.
    SamePath(Vec<Twin>),
    /// put.io lists no checksum yet.
    Unlisted,
}

#[derive(Debug, Default)]
pub(crate) struct Moves {
    /// Each file comes after the one that has its new name.
    pub ready: Vec<Move>,
    pub kept: Vec<Kept>,
    /// The IDs of the `kept` files, and of those that wait for a folder name. Nothing
    /// arrives at their new places.
    pub staying: BTreeSet<u64>,
    /// The folder and the folded name of each file that will move or may still move. No new file
    /// can have that name yet.
    pub leaving: BTreeSet<(PathBuf, String)>,
    /// A download must not create a folder where a file may arrive during this sweep.
    destinations: BTreeMap<PathBuf, BTreeSet<String>>,
}

impl Moves {
    fn reserve_destination(&mut self, folder: &Path, name: &str) {
        self.destinations
            .entry(folder.to_owned())
            .or_default()
            .insert(key(name));
    }

    /// Wait for a file to leave its old name or take the name of a proposed folder.
    pub fn holds_back(&self, item: &PlanItem, catalog: &Catalog) -> bool {
        if item.action != Action::Download
            || (self.leaving.is_empty() && self.destinations.is_empty())
        {
            return false;
        }
        for path in item.path.ancestors().skip(1) {
            if let Some(names) = path
                .parent()
                .and_then(|parent| self.destinations.get(parent))
                && let Some(name) = path.file_name().and_then(|name| name.to_str())
                && names.contains(&key(name))
            {
                return true;
            }
        }
        item.path
            .parent()
            .zip(item.remote.and_then(|id| catalog.folded_name(id)))
            .is_some_and(|(folder, name)| self.leaving.contains(&(folder.to_owned(), name)))
    }

    pub fn keep(&mut self, next: &Move, reason: Reason) {
        let waits = reason == Reason::NameTaken
            && self
                .leaving
                .contains(&(next.folder.clone(), key(&next.mapping.local)));
        if !waits && matches!(reason, Reason::FolderRemoved | Reason::NameTaken) {
            // It never leaves, so a new file does not wait for its name.
            let name = next.path.file_name().and_then(|name| name.to_str());
            if let Some((folder, name)) = next.path.parent().zip(name) {
                self.leaving.remove(&(folder.to_owned(), key(name)));
            }
        }
        let kept = Kept {
            path: next.path.clone(),
            listed: next.folder.join(&next.mapping.remote),
            remote: Some(next.id),
            files: 1,
            reason,
        };
        self.kept.push(kept);
    }
}

/// The folders here whose names on put.io have other capitals. `missing` are the folders on put.io
/// that are not here.
pub(super) fn other_case(
    missing: Vec<(u64, &Path)>,
    listed: &BTreeSet<&Path>,
    local: &BTreeMap<PathBuf, Local>,
) -> Vec<Kept> {
    if missing.is_empty() {
        return Vec::new();
    }
    let folders = local
        .iter()
        .filter(|(_, item)| item.kind == Kind::Directory);
    let folders = folders.filter(|(path, _)| !listed.contains(path.as_path()));
    let folders: BTreeMap<_, _> = folders
        .map(|(path, item)| ((path.parent(), key(&item.name)), path))
        .collect();
    let found = missing.into_iter().filter_map(|(id, folder)| {
        let name = folder.file_name()?.to_str()?;
        Some(Kept {
            path: (*folders.get(&(folder.parent(), key(name)))?).clone(),
            listed: folder.to_owned(),
            remote: Some(id),
            files: 0,
            reason: Reason::FolderCase,
        })
    });
    found.collect()
}

enum Name {
    Free,
    Taken,
    /// Another file in this list has the name until its own record moves.
    After(u64),
}

/// The paired folder as one scan saw it.
pub(super) struct View<'a, 'o> {
    pub catalog: &'a Catalog,
    pub root: u64,
    pub base: &'a Path,
    pub installed: &'a BTreeMap<u64, Installed<'a>>,
    pub local: &'a BTreeMap<PathBuf, Local>,
    pub places: &'a BTreeMap<u64, &'a PathBuf>,
    pub observed: &'o Observed,
    pub stamps: &'a BTreeMap<u64, Stamp>,
    pub filters: &'a Filters,
    /// Files with an unfinished request or an unrecorded new ID.
    pub busy: &'a BTreeSet<u64>,
    pub namesakes: &'a BTreeSet<u64>,
}

impl<'a> View<'a, '_> {
    /// The files that somebody moved here to the place that put.io lists. Each one comes after the
    /// file whose recorded name it takes. A file that was not read yet waits.
    pub fn arrivals(&self) -> Vec<Arrival<'a>> {
        let mut arrived = BTreeMap::new();
        for (&id, known) in self.installed {
            if self.busy.contains(&id) {
                continue;
            }
            let Some((parent, name)) = self.catalog.place(id) else {
                continue;
            };
            let home = self.observed.is_home(id, &known.file);
            if home && parent == known.parent {
                continue;
            }
            let Some(folder) = self.catalog.folder_of(self.root, id) else {
                continue;
            };
            let local = if home {
                let same = folder == known.folder && keeps_name(&known.name.remote, name);
                same.then(|| known.name.local.clone())
            } else {
                self.at(known, folder, name)
            };
            let Some(local) = local else {
                continue;
            };
            if !home && !self.observed.is_known(&known.file) {
                continue;
            }
            let remote = name.to_owned();
            let arrival = Arrival {
                id,
                folder,
                parent,
                mapping: Mapping { id, remote, local },
                file: known.file,
                over: None,
                joined: false,
            };
            arrived.insert(id, arrival);
        }
        if arrived.is_empty() {
            return Vec::new();
        }
        self.in_order(arrived)
    }

    /// The name of this file, if it is in this folder under a name that fits.
    fn at(&self, known: &Installed<'_>, folder: &Path, listed: &str) -> Option<String> {
        let path = *self.places.get(&known.file.identity)?;
        let name = path.file_name()?.to_str()?;
        let fits = path.parent() == Some(folder)
            && matches!(self.local.get(path)?.kind, Kind::File(_))
            && known.names(listed).any(|expected| expected == name);
        fits.then(|| name.to_owned())
    }

    fn in_order(&self, mut arrived: BTreeMap<u64, Arrival<'a>>) -> Vec<Arrival<'a>> {
        let folders: BTreeSet<_> = arrived.values().map(|next| next.folder).collect();
        let holders = self.holders(|folder| folders.contains(folder));
        let mut names = BTreeMap::new();
        for (&id, next) in &mut arrived {
            let place = (next.folder, key(&next.mapping.local));
            let holder = holders.get(&place).copied();
            let name = match holder.filter(|&holder| holder != id) {
                None => Name::Free,
                Some(other) if self.is_gone(other) => {
                    next.over = Some(other);
                    Name::Free
                }
                Some(other) => Name::After(other),
            };
            names.insert(id, name);
        }
        for name in names.values_mut() {
            if matches!(name, Name::After(other) if !arrived.contains_key(other)) {
                *name = Name::Taken;
            }
        }
        let order = in_order(&names, true);
        let order = order.into_iter().filter_map(|(id, joined)| {
            let next = arrived.remove(&id)?;
            Some(Arrival { joined, ..next })
        });
        order.collect()
    }

    /// The files that Sync has to move, and those that stay. `arrived` files are already there.
    pub fn moves(&self, arrived: &BTreeSet<u64>) -> Moves {
        let mut found = Moves::default();
        let mut ready = BTreeMap::new();
        let mut unread = BTreeSet::new();
        for (&id, known) in self.installed {
            let Some((parent, name)) = self.catalog.place(id) else {
                continue;
            };
            if self.busy.contains(&id) || arrived.contains(&id) {
                continue;
            }
            let Some(folder) = self.catalog.folder_of(self.root, id) else {
                continue;
            };
            let keeps = keeps_name(&known.name.remote, name);
            if folder == known.folder && keeps {
                continue;
            }
            let mut above = self.catalog.above(id);
            if !self.namesakes.is_empty() && above.any(|(id, _)| self.namesakes.contains(&id)) {
                found.staying.insert(id);
                continue;
            }
            let (path, listed) = (known.path(), folder.join(name));
            let file = self.local.get(&path);
            if !self.observed.is_home(id, &known.file) {
                if self.filters.excluded(&listed) {
                    continue;
                }
                let inode = file.and_then(|item| item.identity);
                let holds = self.observed.holds(id, &known.file);
                let place = self.places.get(&known.file.identity);
                let (path, reason) =
                    if inode.is_some_and(|inode| self.observed.owner(inode).is_none()) && !holds {
                        (path, Reason::Edited)
                    } else if let Some(place) = place.filter(|place| **place != listed.as_path())
                        && holds
                        && self.observed.is_known(&known.file)
                    {
                        ((*place).clone(), Reason::Elsewhere)
                    } else {
                        continue;
                    };
                found.staying.insert(id);
                found.kept.push(Kept {
                    path,
                    listed,
                    remote: Some(id),
                    files: 1,
                    reason,
                });
                continue;
            }
            if self.filters.excluded(&listed) {
                continue;
            }
            if file.is_none_or(|item| !matches!(item.kind, Kind::File(_))) {
                continue;
            }
            let leaving = (known.folder.to_owned(), key(&known.name.local));
            if !self.stamps.contains_key(&known.file.identity) {
                found.staying.insert(id);
                let reason = Reason::Linked;
                found.kept.push(Kept {
                    path,
                    listed,
                    remote: Some(id),
                    files: 1,
                    reason,
                });
                continue;
            }
            let content = self.observed.content(&known.file);
            let local = match keeps {
                true => Some(known.name.local.clone()),
                false => local_name(name),
            };
            if content.is_none() && self.observed.holds(id, &known.file) {
                found.leaving.insert(leaving);
                if let Some(local) = local {
                    found.reserve_destination(folder, &local);
                }
                unread.insert(id);
                continue;
            }
            let usable = |name: &std::ffi::OsStr| {
                let name = name.to_str();
                name.is_some_and(|name| local_name(name).as_deref() == Some(name))
            };
            let reason = match (content, local) {
                (Some(None), _) => continue,
                (Some(Some(content)), Some(local))
                    if content == known.file.content
                        && folder.iter().all(usable)
                        && local.len() <= room(self.base, folder) =>
                {
                    let remote = name.to_owned();
                    let next = Move {
                        id,
                        path,
                        folder: folder.to_owned(),
                        parent,
                        mapping: Mapping { id, remote, local },
                        file: known.file,
                        stamp: self.stamps[&known.file.identity],
                        over: None,
                    };
                    ready.insert(id, (next, leaving));
                    continue;
                }
                (Some(Some(content)), _) if content == known.file.content => Reason::Unusable,
                _ => Reason::Edited,
            };
            found.staying.insert(id);
            found.kept.push(Kept {
                path,
                listed,
                remote: Some(id),
                files: 1,
                reason,
            });
        }
        if !ready.is_empty() {
            self.find_names(ready, unread, &mut found);
        }
        found.kept.sort_by(|a, b| a.path.cmp(&b.path));
        found
    }

    fn find_names(
        &self,
        mut ready: BTreeMap<u64, (Move, (PathBuf, String))>,
        mut waiting: BTreeSet<u64>,
        found: &mut Moves,
    ) {
        let folders: BTreeSet<_> = ready
            .values()
            .map(|(next, _)| next.folder.clone())
            .collect();
        let mut present = BTreeSet::new();
        if folders
            .iter()
            .any(|folder| !self.local.contains_key(folder))
        {
            let all = self.local.iter();
            present.extend(all.map(|(path, item)| (path.parent(), key(&item.name))));
        }
        let open: BTreeMap<_, _> = folders
            .iter()
            .map(|folder| (folder.as_path(), self.can_hold(folder, &present)))
            .collect();
        let mut occupied = BTreeMap::new();
        for (path, item) in self.local {
            if let Some(folder) = path.parent().filter(|folder| folders.contains(*folder)) {
                occupied.insert((folder, key(&item.name)), item.identity);
            }
        }
        let holders = self.holders(|folder| folders.contains(folder));
        let mut names = BTreeMap::new();
        for (&id, (next, _)) in &mut ready {
            let place = (next.folder.as_path(), key(&next.mapping.local));
            let other = match (occupied.get(&place), holders.get(&place)) {
                (Some(inode), _) => match inode.and_then(|inode| self.observed.owner(inode)) {
                    Some(owner) => Name::After(owner),
                    None => Name::Taken,
                },
                (None, Some(&holder)) if self.is_gone(holder) => {
                    next.over = Some(holder);
                    Name::Free
                }
                (None, Some(_)) => Name::Taken,
                (None, None) => Name::Free,
            };
            names.insert(id, if open[place.0] { other } else { Name::Taken });
        }
        // Order chains behind unread files too, but only reserve their names until the read finishes.
        names.extend(waiting.iter().map(|&id| (id, Name::Free)));
        for (id, _) in in_order(&names, false) {
            if let Some((next, leaving)) = ready.remove(&id) {
                found.leaving.insert(leaving);
                found.reserve_destination(&next.folder, &next.mapping.local);
                if matches!(names[&id], Name::After(other) if waiting.contains(&other)) {
                    waiting.insert(id);
                } else {
                    found.ready.push(next);
                }
            }
        }
        found.staying.extend(ready.keys());
        found.kept.extend(ready.into_values().map(|(next, _)| Kept {
            listed: next.folder.join(&next.mapping.remote),
            remote: Some(next.id),
            files: 1,
            path: next.path,
            reason: match open[next.folder.as_path()] {
                true => Reason::NameTaken,
                false => Reason::FolderTaken,
            },
        }));
    }

    /// Whether this folder is here or can be created under exactly this name.
    fn can_hold(&self, folder: &Path, present: &BTreeSet<(Option<&Path>, String)>) -> bool {
        let above: Vec<_> = folder.ancestors().collect();
        for path in above.into_iter().rev().skip(1) {
            if let Some(item) = self.local.get(path) {
                if item.kind != Kind::Directory {
                    return false;
                }
                continue;
            }
            let name = path.file_name().and_then(|name| name.to_str()).map(key);
            return !name.is_some_and(|name| present.contains(&(path.parent(), name)));
        }
        true
    }

    /// The files whose records have the names in these folders.
    fn holders(&self, wanted: impl Fn(&Path) -> bool) -> BTreeMap<(&'a Path, String), u64> {
        let known = self.installed.iter();
        let known = known.filter(|(_, known)| wanted(known.folder));
        known
            .map(|(&id, known)| ((known.folder, key(&known.name.local)), id))
            .collect()
    }

    /// Whether nothing is left of a file at its recorded place. The user deleted it, or put.io no
    /// longer lists it and it is not here.
    fn is_gone(&self, id: u64) -> bool {
        self.installed.get(&id).is_some_and(|known| {
            !self.busy.contains(&id)
                && !self.observed.is_home(id, &known.file)
                && (!self.catalog.contains(id) || !self.observed.holds(id, &known.file))
        })
    }
}

/// Put each file after the one that has its name. Files that trade names stay together or, without
/// `trades`, are left out like the files behind a taken name.
fn in_order(names: &BTreeMap<u64, Name>, trades: bool) -> Vec<(u64, bool)> {
    let (mut order, mut done) = (Vec::new(), BTreeMap::new());
    for &first in names.keys() {
        let (mut chain, mut seen) = (Vec::new(), BTreeMap::new());
        let mut at = first;
        let free = loop {
            if let Some(&free) = done.get(&at) {
                break free;
            }
            if let Some(&start) = seen.get(&at) {
                if !trades {
                    break false;
                }
                for (position, id) in chain.drain(start..).enumerate() {
                    order.push((id, position > 0));
                    done.insert(id, true);
                }
                break true;
            }
            seen.insert(at, chain.len());
            chain.push(at);
            match names.get(&at) {
                Some(Name::Free) => break true,
                Some(Name::After(other)) => at = *other,
                Some(Name::Taken) | None => break false,
            }
        };
        for id in chain.into_iter().rev() {
            done.insert(id, free);
            if free {
                order.push((id, false));
            }
        }
    }
    order
}

#[test]
fn each_file_waits_for_the_name_that_it_takes() {
    use Name::{After, Free, Taken};
    let order = |names: Vec<(u64, Name)>| in_order(&names.into_iter().collect(), true);
    let chain = order(vec![(1, After(2)), (2, After(3)), (3, Free)]);
    assert_eq!(chain, [(3, false), (2, false), (1, false)]);
    let trade = order(vec![(1, After(2)), (2, After(3)), (3, After(2))]);
    assert_eq!(trade, [(2, false), (3, true), (1, false)]);
    let taken = order(vec![(1, After(2)), (2, Taken), (3, Free), (4, After(1))]);
    assert_eq!(taken, [(3, false)]);
    let trade = [(1, After(2)), (2, After(3)), (3, After(2)), (4, Free)];
    assert_eq!(in_order(&trade.into_iter().collect(), false), [(4, false)]);
}
