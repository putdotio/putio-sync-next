//! Files that are no longer where Sync recorded them. put.io and the folder pair must agree on the
//! new place before a record follows.

use super::Catalog;
use super::plan::Observed;
use crate::filenames::{Mapping, keeps_name, key, local_name};
use crate::planner::{Kind, Local, Receipt};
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
    pub installed: &'a BTreeMap<u64, Installed<'a>>,
    pub local: &'a BTreeMap<PathBuf, Local>,
    pub places: &'a BTreeMap<u64, &'a PathBuf>,
    pub observed: &'o Observed,
    /// Files with an unfinished request or an unrecorded new ID.
    pub busy: &'a BTreeSet<u64>,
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
        let mut holders = BTreeMap::<_, u64>::new();
        for (&id, known) in self.installed {
            if folders.contains(known.folder) {
                holders.insert((known.folder, key(&known.name.local)), id);
            }
        }
        let (mut names, mut claimed) = (BTreeMap::new(), BTreeSet::new());
        for (&id, next) in &mut arrived {
            let place = (next.folder, key(&next.mapping.local));
            let holder = holders.get(&place).copied();
            let name = match holder.filter(|&holder| holder != id) {
                _ if !claimed.insert(place) => Name::Taken,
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
        let order = in_order(&names);
        let order = order.into_iter().filter_map(|(id, joined)| {
            let next = arrived.remove(&id)?;
            Some(Arrival { joined, ..next })
        });
        order.collect()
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

/// Put each file after the one that has its name. Files that trade names stay together, and files
/// behind a taken name are left out.
fn in_order(names: &BTreeMap<u64, Name>) -> Vec<(u64, bool)> {
    let (mut order, mut done) = (Vec::new(), BTreeMap::new());
    for &first in names.keys() {
        let (mut chain, mut seen) = (Vec::new(), BTreeMap::new());
        let mut at = first;
        let free = loop {
            if let Some(&free) = done.get(&at) {
                break free;
            }
            if let Some(&start) = seen.get(&at) {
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
    let order = |names: Vec<(u64, Name)>| in_order(&names.into_iter().collect());
    let chain = order(vec![(1, After(2)), (2, After(3)), (3, Free)]);
    assert_eq!(chain, [(3, false), (2, false), (1, false)]);
    let trade = order(vec![(1, After(2)), (2, After(3)), (3, After(2))]);
    assert_eq!(trade, [(2, false), (3, true), (1, false)]);
    let taken = order(vec![(1, After(2)), (2, Taken), (3, Free), (4, After(1))]);
    assert_eq!(taken, [(3, false)]);
}
