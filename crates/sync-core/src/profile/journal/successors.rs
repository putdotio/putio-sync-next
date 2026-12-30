//! put.io deletes an overwritten file and lists the new version under a new ID. These rules find
//! the new ID of each file that Sync knows, and never guess.

use super::{Boundary, Downloads, Journal, invalid, scope, sql};
use crate::filenames::{Directory, key};
use crate::folders::{Cancellation, Catalog, PlanItem, Shared, Successor};
use crate::planner::{Action, Baseline, Version};
use crate::profile::operation::{Operation, Outcome};
use crate::profile::reads::Digest;
use rusqlite::{Connection, TransactionBehavior, params};
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::Path;

/// How many files one survey records at most, so that commands and other work get their turn.
pub(in crate::profile) const RECORDS: usize = 64;

pub(super) fn removed(op: &Operation) -> bool {
    matches!(op.outcome, Outcome::Removed(_))
}

/// Where the folder of each file is now. A folder that is gone can have a new ID at its old path.
fn folders<'a>(
    files: impl Iterator<Item = &'a Operation>,
    catalog: &Catalog,
) -> Vec<(u64, &'a Operation)> {
    let files: Vec<_> = files.collect();
    let gone = |op: &&&Operation| !catalog.contains(op.directory.parent);
    let places: Vec<_> = files
        .iter()
        .filter(gone)
        .filter_map(|op| op.place())
        .collect();
    let root = places.first().map_or(0, |(root, _)| *root);
    let paths: BTreeSet<&Path> = places.into_iter().map(|(_, path)| path).collect();
    let found = catalog.folders_at(root, &paths);
    let folder = |op: &Operation| match catalog.contains(op.directory.parent) {
        true => Some(op.directory.parent),
        false => found.get(op.place()?.1).copied(),
    };
    let files = files.into_iter();
    files.filter_map(|op| Some((folder(op)?, op))).collect()
}

/// Whether a listed file has the folder and the name that this file had. A folder that is gone can
/// have a new ID at its old path.
pub(super) fn held_place(op: &Operation, id: u64, catalog: &Catalog) -> bool {
    let parent = op.directory.parent;
    match op.place() {
        Some((root, path)) if !catalog.contains(parent) => {
            catalog.folder_of(root, id) == Some(path) && catalog.has_name(id, &op.mapping.remote)
        }
        _ => catalog.occupies_name(id, parent, &op.mapping.remote),
    }
}

impl Operation {
    pub(in crate::profile) fn holds_cancelled_name(&self, id: u64, catalog: &Catalog) -> bool {
        !catalog.contains(self.mapping.id) && held_place(self, id, catalog)
    }
}

/// What a listing says about the files that Sync knows.
#[derive(Default)]
pub(in crate::profile) struct Renewed {
    pub successors: Vec<Successor>,
    /// Files whose `overtaken` mark is wrong, with the right one.
    marks: Vec<(u64, bool)>,
}

pub(in crate::profile) type Gone = BTreeMap<String, Vec<u64>>;

/// The file that a record follows.
pub(in crate::profile) struct Left {
    pub id: u64,
    /// The scope of its folder, when that folder had another ID.
    pub moved: Option<Vec<u8>>,
}

impl Downloads {
    fn renewed(&self, catalog: &Catalog) -> Renewed {
        let files = self.files.iter();
        let (listed, gone): (Vec<_>, Vec<_>) = files.partition(|(id, _)| catalog.contains(**id));
        let listed = listed.into_iter().filter(|(_, op)| op.overtaken);
        let mut marks: Vec<_> = listed.map(|(&id, _)| (id, false)).collect();
        let gone = folders(gone.into_iter().map(|(_, op)| op), catalog);
        if gone.is_empty() {
            return Renewed {
                marks,
                ..Renewed::default()
            };
        }
        let known = |id| self.files.contains_key(&id);
        let files = catalog.files_in(&gone.iter().map(|(folder, _)| *folder).collect(), known);
        let mut claims = BTreeMap::<u64, Vec<_>>::new();
        for (folder, op) in gone {
            let Some(&(id, name)) = files.get(&(folder, key(&op.mapping.remote))) else {
                continue;
            };
            if !self.settled.contains(&id) {
                claims.entry(id).or_default().push((folder, name, op));
            } else if !op.overtaken
                && let Some(other) = self.files.get(&id)
                && catalog.occupies_name(id, other.directory.parent, &other.mapping.remote)
            {
                marks.push((op.mapping.id, true));
            }
        }
        let mut successors = Vec::new();
        for (id, mut claims) in claims {
            let rank = |op: &Operation| (removed(op), op.overtaken);
            let first = claims.iter().map(|(_, _, op)| rank(op)).min();
            claims.retain(|(_, _, op)| Some(rank(op)) == first);
            if let [(folder, name, op)] = claims[..]
                && let Some(file) = op.receipt()
            {
                let mut mapping = op.mapping.clone();
                (mapping.id, mapping.remote) = (id, name.to_owned());
                successors.push(Successor {
                    from: op.mapping.id,
                    directory: Directory {
                        parent: folder,
                        ..op.directory.clone()
                    },
                    identity: op.identity.clone(),
                    subfolder: op.subfolder.clone(),
                    mapping,
                    file,
                    removed: removed(op),
                    over: None,
                    joined: false,
                });
            }
        }
        Renewed { successors, marks }
    }

    /// Prefer this ID's decision, then the latest one at the same place under a retired ID.
    pub(super) fn cancelled_before(
        &self,
        id: u64,
        version: Version,
        catalog: &Catalog,
    ) -> Option<Cancellation> {
        let current = self
            .cancelled
            .get(&id)
            .filter(|(_, op)| op.content == version);
        let (_, op) = current.or_else(|| {
            self.cancelled
                .values()
                .filter(|(_, op)| op.content == version && op.holds_cancelled_name(id, catalog))
                .max_by_key(|(order, _)| *order)
        })?;
        Some(match op.outcome {
            Outcome::RolledBack => Cancellation::RolledBack,
            _ => Cancellation::Cancelled,
        })
    }

    /// A new ID keeps the file, its local name and its folder on this computer. A file that keeps
    /// its ID has a new place.
    pub(in crate::profile) fn check_successor(
        &self,
        op: &Operation,
        scope: &[u8],
    ) -> io::Result<Left> {
        let (id, file) = op.follows().ok_or_else(invalid)?;
        let known = self.files.get(&id).ok_or_else(invalid)?;
        let directory = Directory {
            parent: op.directory.parent,
            ..known.directory.clone()
        };
        let old = super::scope(&known.directory, &known.identity)?;
        let place = if id == op.mapping.id {
            old != scope || known.mapping != op.mapping
        } else {
            !self.files.contains_key(&op.mapping.id)
                && known.identity == op.identity
                && known.mapping.local == op.mapping.local
        };
        if !place
            || known.receipt() != Some(file)
            || removed(known) != removed(op)
            || directory != op.directory
        {
            return Err(invalid());
        }
        let moved = (old != scope).then_some(old);
        Ok(Left { id, moved })
    }
}

impl Downloads {
    /// A file that is gone releases its name.
    fn check_release(&self, op: &Operation) -> io::Result<Left> {
        let id = op.mapping.id;
        let known = self.files.get(&id).ok_or_else(invalid)?;
        if !removed(op)
            || removed(known)
            || known.receipt() != op.receipt()
            || known.mapping != op.mapping
            || known.directory != op.directory
            || known.identity != op.identity
        {
            return Err(invalid());
        }
        Ok(Left { id, moved: None })
    }
}

impl Journal {
    #[cfg(test)]
    pub(in crate::profile) fn downloads(&self, key: &[u8]) -> Option<&Downloads> {
        self.downloads.get(key)
    }

    /// Find the files of one folder pair that have a new ID on put.io. The catalog must be complete.
    pub(in crate::profile) fn renewed(&self, key: &[u8], catalog: &Catalog) -> Renewed {
        let pair = self.downloads.get(key);
        pair.map_or_else(Renewed::default, |pair| pair.renewed(catalog))
    }

    /// The files whose listed version the user cancelled.
    pub(in crate::profile) fn cancelled(
        &self,
        key: &[u8],
        catalog: &Catalog,
    ) -> BTreeMap<u64, Cancellation> {
        let Some(pair) = self.downloads.get(key).filter(|p| !p.cancelled.is_empty()) else {
            return BTreeMap::new();
        };
        let sizes: BTreeSet<_> = pair
            .cancelled
            .values()
            .map(|(_, op)| op.content.size)
            .collect();
        catalog
            .versions()
            .filter(|(_, version)| sizes.contains(&version.size))
            .filter_map(|(id, version)| Some((id, pair.cancelled_before(id, version, catalog)?)))
            .collect()
    }

    /// The known files that put.io no longer lists, by folded name.
    pub(in crate::profile) fn gone(&self, scope: &[u8], catalog: &Catalog) -> Gone {
        let mut gone = Gone::new();
        let files = self.downloads.get(scope).into_iter();
        for (&id, op) in files.flat_map(|pair| &pair.files) {
            if !catalog.contains(id) {
                gone.entry(key(&op.mapping.remote)).or_default().push(id);
            }
        }
        gone
    }

    /// Name the files that wait because nothing tells which known file they replace: put.io lists
    /// several items with one path, or several known files had that path. Return the items of each
    /// path that put.io lists more than once.
    pub(in crate::profile) fn hold_shared(
        &self,
        scope: &[u8],
        catalog: &Catalog,
        gone: &Gone,
        items: &mut [PlanItem],
    ) -> Shared {
        if gone.is_empty() {
            return Shared::new();
        }
        let place = |item: &PlanItem| {
            let id = item.remote.filter(|_| item.action == Action::Download)?;
            let (parent, name) = catalog.place(id)?;
            let waits = !self.is_pending(scope, id)
                && !self.is_restoring(scope, id)
                && !self.can_download(scope, id, catalog.version(id)?, catalog, gone);
            waits.then(|| (parent, key(name)))
        };
        let held: Vec<_> = items.iter().map(place).collect();
        let folders: BTreeSet<_> = held.iter().flatten().map(|(parent, _)| *parent).collect();
        if folders.is_empty() {
            return Shared::new();
        }
        let mut shared = BTreeSet::new();
        let pair = self.downloads.get(scope);
        let known = |id| pair.is_some_and(|pair| pair.files.contains_key(&id));
        let alone = catalog.files_in(&folders, known);
        let renewed = self.renewed(scope, catalog).successors;
        let renewed: BTreeSet<_> = renewed.iter().map(|next| next.mapping.id).collect();
        let cancelled = self.cancelled(scope, catalog);
        for (item, place) in items.iter_mut().zip(held) {
            let known = |id: &u64| renewed.contains(id) || cancelled.contains_key(id);
            let Some(place) = place else {
                continue;
            };
            if !alone.contains_key(&place) {
                item.action = Action::SamePath;
                shared.insert(place);
            } else if !item.remote.as_ref().is_some_and(known) {
                item.action = Action::SamePath;
            }
        }
        match shared.is_empty() {
            true => Shared::new(),
            false => catalog.items_at(shared),
        }
    }

    /// Remember which files lost their name on put.io to another known file. Return whether more
    /// are left.
    pub(in crate::profile) fn mark(&mut self, key: &[u8], renewed: &Renewed) -> io::Result<bool> {
        let marks = &renewed.marks[..renewed.marks.len().min(RECORDS)];
        let Some(pair) = self.downloads.get_mut(key).filter(|_| !marks.is_empty()) else {
            return Ok(false);
        };
        let mut db = self.db.lock()?;
        let tx = db.transaction().map_err(sql)?;
        for (id, overtaken) in marks {
            let known = pair.files.get(id).ok_or_else(invalid)?;
            let mut op = Self::read_operation(&tx, &known.id)?.ok_or_else(invalid)?;
            op.overtaken = *overtaken;
            let data = serde_json::to_vec(&op)?;
            let saved = tx.execute(
                "UPDATE operations SET data=?2 WHERE id=?1",
                params![op.id, data],
            );
            if saved.map_err(sql)? != 1 {
                return Err(invalid());
            }
        }
        tx.commit().map_err(sql)?;
        for (id, overtaken) in marks {
            pair.files.get_mut(id).ok_or_else(invalid)?.overtaken = *overtaken;
        }
        Ok(marks.len() < renewed.marks.len())
    }

    /// Record new IDs and new places, all or none. Each folder forgets what left it before another
    /// file takes a name, so files can trade names. A file that is gone releases its name with a
    /// removal, which comes first.
    pub(in crate::profile) fn follow(
        &mut self,
        ops: Vec<Operation>,
        digests: &[Digest],
        observe: impl FnMut(Boundary) -> io::Result<()>,
    ) -> io::Result<()> {
        for op in &ops {
            self.check_move(&op.directory, &op.identity)?;
        }
        self.record_successors(ops, digests, None, observe)
    }

    pub(super) fn record_successors(
        &mut self,
        mut ops: Vec<Operation>,
        digests: &[Digest],
        attempt: Option<&str>,
        mut observe: impl FnMut(Boundary) -> io::Result<()>,
    ) -> io::Result<()> {
        let mut db = self.db.lock()?;
        let tx = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql)?;
        let mut folders = BTreeMap::<Vec<u8>, (u64, Baseline)>::new();
        let mut open = |directory: &Directory, key: &[u8]| -> io::Result<()> {
            if !folders.contains_key(key) {
                let saved = Self::load_baseline(&tx, directory.clone(), key)?;
                folders.insert(key.to_owned(), (saved.revision, saved));
            }
            Ok(())
        };
        let mut places = Vec::new();
        for op in &ops {
            op.validate(&op.id)?;
            let key = scope(&op.directory, &op.identity)?;
            open(&op.directory, &key)?;
            let pair = self.downloads.get(&op.pair_key()?).ok_or_else(invalid)?;
            let left = match op.follows() {
                Some(_) => pair.check_successor(op, &key)?,
                None => pair.check_release(op)?,
            };
            if let Some(old) = &left.moved {
                open(&pair.files[&left.id].directory, old)?;
            }
            places.push((key, left));
        }
        for (op, (key, left)) in ops.iter().zip(&places) {
            if removed(op) && op.follows().is_some() {
                continue;
            }
            let old = left.moved.as_ref().unwrap_or(key);
            let (_, saved) = folders.get_mut(old).ok_or_else(invalid)?;
            if saved.files.remove(&left.id) != op.receipt() {
                return Err(invalid());
            }
            saved.names.forget(left.id);
        }
        for (op, (key, left)) in ops.iter_mut().zip(&places) {
            if let Some(old) = left.moved.as_ref().filter(|_| !removed(op)) {
                folders.get_mut(old).ok_or_else(invalid)?.1.revision += 1;
            }
            let (_, saved) = folders.get_mut(key).ok_or_else(invalid)?;
            op.baseline = saved.revision;
            saved.revision += 1;
            let file = op.receipt().ok_or_else(invalid)?;
            if !removed(op) && !saved.rebind(left.id, &op.mapping, file) {
                return Err(invalid());
            }
            let pair = op.pair_key()?;
            if left.id != op.mapping.id
                && self
                    .downloads
                    .get(&pair)
                    .is_some_and(|known| known.restoring.contains_key(&left.id))
            {
                tx.execute(
                    "UPDATE OR REPLACE restores SET id=?3 WHERE scope=?1 AND id=?2",
                    params![pair, left.id, op.mapping.id],
                )
                .map_err(sql)?;
            }
            let (data, account) = (serde_json::to_vec(op)?, op.directory.account.to_string());
            tx.execute(
                "INSERT INTO operations SELECT ?1,?2,?3,0,0,?4,cursor+1 FROM runtime",
                params![op.id, key, data, account],
            )
            .map_err(sql)?;
            tx.execute("UPDATE runtime SET cursor=cursor+1", [])
                .map_err(sql)?;
        }
        for (key, (revision, saved)) in folders {
            Self::save_baseline(&tx, &key, revision, saved)?;
        }
        super::Digests::insert(&tx, digests)?;
        if let Some(id) = attempt {
            self.release_move(&tx, id, true)?;
        }
        observe(Boundary::Recording)?;
        let written = tx.commit().map_err(sql);
        drop(db);
        if written.is_ok() || self.saved(ops.last()) {
            if let Some(id) = attempt {
                self.moves.remove(id);
            }
            for op in &ops {
                self.downloads.entry(op.pair_key()?).or_default().record(op);
            }
        }
        written
    }

    fn save_baseline(
        db: &Connection,
        key: &[u8],
        previous: u64,
        baseline: Baseline,
    ) -> io::Result<()> {
        let names = baseline.names.checkpoint()?;
        let files = serde_json::to_vec(&baseline.files)?;
        let revision = baseline.revision;
        Baseline::reopen(baseline.directory, revision, &names, baseline.files)?;
        let saved = db.execute(
            "INSERT INTO directories VALUES (?1,?2,?3,?4)
             ON CONFLICT(scope) DO UPDATE SET revision=excluded.revision,names=excluded.names,files=excluded.files
             WHERE revision=?5",
            params![key, revision, names, files, previous],
        );
        if saved.map_err(sql)? != 1 {
            return Err(invalid());
        }
        Ok(())
    }
}
