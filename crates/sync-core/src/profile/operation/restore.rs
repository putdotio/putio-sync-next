//! Files that the user deleted on this computer, and the wish to have them back.

#[cfg(test)]
mod tests;

use super::super::journal::{Gone, RECORDS, scope};
use super::{Boundary, Change, Operation, Outcome, Profile, Source, stale};
use crate::folders::{Catalog, Mode, PlanItem, Poll, nonce, root_was_missing};
use crate::planner::{Action, Side};
use rustix::fs::{AtFlags, statat};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io;

const MISSING: Action = Action::ReviewMissing(Side::Local);

pub(super) enum Confirmation {
    Direct,
    Unneeded,
    Checked(Box<Poll>),
}

impl Poll {
    /// Only the original poll queues move checks. A scheduled survey gets the
    /// second poll before it starts changing records, even if a hint is pending.
    pub(super) fn needs_confirmation(&self) -> bool {
        self.items
            .iter()
            .filter(|i| i.action == MISSING)
            .filter_map(|i| i.remote)
            .any(|id| {
                self.tracked
                    .get(&id)
                    .is_some_and(|place| !self.observed.holds(id, &place.file))
            })
    }

    pub(crate) fn cancelled_updates(&self) -> BTreeSet<u64> {
        self.restorable
            .iter()
            .filter(|item| item.action == Action::CancelledUpdate)
            .filter_map(|item| item.remote)
            .collect()
    }

    /// The proposed changes, then the restorable files with the folders that hold them, and the number
    /// of changes. A folder that only holds restorable files is no change.
    pub(in crate::profile) fn listed(mut self, catalog: &Catalog) -> (Vec<PlanItem>, usize) {
        let root = self.baseline.directory.parent;
        for item in &mut self.items {
            let wanted = item.remote.is_some_and(|id| self.restoring.contains(&id));
            if wanted && item.action == MISSING {
                item.action = Action::Download;
            }
        }
        let restorable: BTreeSet<_> = self.restorable.iter().map(|item| item.remote).collect();
        self.items.retain(|item| !restorable.contains(&item.remote));
        if self.mode == Mode::Download {
            let files = self.items.iter().filter(|i| i.action == Action::Download);
            let files = files.filter_map(|item| item.remote.filter(|id| !catalog.is_folder(*id)));
            let needed = files.flat_map(|id| catalog.folders_above(root, id));
            let needed: BTreeSet<_> = needed.map(|(id, _)| id).collect();
            self.items.retain(|item| {
                let folder = item.remote.filter(|id| catalog.is_folder(*id));
                item.action != Action::Download || folder.is_none_or(|id| needed.contains(&id))
            });
        }
        let ids = restorable.into_iter().flatten();
        let folders: BTreeMap<_, _> = ids.flat_map(|id| catalog.folders_above(root, id)).collect();
        let folders = folders.into_iter().map(|(id, path)| PlanItem {
            path: path.to_owned(),
            remote: Some(id),
            action: Action::Download,
        });
        self.restorable.extend(folders);
        self.restorable
            .sort_by(|a, b| (&a.path, a.remote).cmp(&(&b.path, b.remote)));
        let changes = self.items.len();
        self.items.append(&mut self.restorable);
        (self.items, changes)
    }
}

impl Profile {
    /// Remember that the user wants a file or update back, or every restorable file below a folder. The
    /// next surveys download them, with new attempts if they waited for `folders retry`. The wish
    /// lasts until the file is published, matches again or is gone from put.io, or until the folder
    /// pair ends or changes its mode.
    pub fn restore(&mut self, catalog: &Catalog, name: &str, id: u64) -> io::Result<()> {
        self.running()?;
        let poll = self.poll(catalog, name)?;
        if poll.mode != Mode::Download {
            return Err(io::Error::other(
                "Sync restores files only in download-only folder pairs.",
            ));
        }
        let root = poll.baseline.directory.parent;
        if id == root || catalog.inside(id, root) {
            return Err(io::Error::other(
                "Choose a file or folder inside this folder pair. Sync does not restore everything at once.",
            ));
        }
        let key = scope(&poll.baseline.directory, &poll.identity)?;
        let chosen = |file: &u64| *file == id || catalog.inside(id, *file);
        let files = poll.restorable.iter().filter_map(|item| item.remote);
        let files = files.chain(poll.restoring.iter().copied());
        let files: Vec<_> = files.filter(chosen).collect();
        if files.is_empty() {
            return Err(io::Error::other(format!(
                "Nothing with ID {id} can be restored. To list files and updates you can restore, run \"putio-sync plan {name}\"."
            )));
        }
        self.request_restores(catalog, &key, &files)
    }

    /// Accept one file from the last plan only while its pair, path, action and version
    /// still match. After acceptance the usual restore rules apply.
    pub fn restore_file(
        &mut self,
        catalog: &Catalog,
        name: &str,
        id: u64,
        token: &str,
    ) -> io::Result<()> {
        self.running()?;
        let expired = || io::Error::other("Restore expired. Refresh the file list and try again.");
        let plan = self.planned(token).ok_or_else(expired)?;
        let account = catalog.account();
        if plan.account != account || plan.name != name || plan.revision != self.revision {
            return Err(expired());
        }
        let version = plan.versions.get(&id).ok_or_else(expired)?;
        if catalog.is_folder(id) || catalog.version(id) != Some(*version) {
            return Err(expired());
        }
        let expected = plan.items[plan.changes..]
            .iter()
            .find(|item| item.remote == Some(id))
            .ok_or_else(expired)?;
        let poll = self.poll(catalog, name)?;
        let key = scope(&poll.baseline.directory, &poll.identity)?;
        if poll.mode != Mode::Download || key != plan.scope || !poll.restorable.contains(expected) {
            return Err(expired());
        }
        self.request_restores(catalog, &key, &[id])?;
        self.planned = None;
        Ok(())
    }

    fn request_restores(&mut self, catalog: &Catalog, key: &[u8], files: &[u64]) -> io::Result<()> {
        for &file in files {
            self.running.forget_attempts(&(key.to_vec(), file));
            if let Some(op) = self.journal.download(key, file)? {
                self.renew_attempts(op)?;
            }
        }
        self.journal.begin_restores(key, files, catalog.age)
    }

    /// Forget the wish for files that match again or that left the folder on put.io. A listing from
    /// before the wish proves nothing. `moving` files have a new ID, and their wish follows them.
    pub(super) fn end_restores(
        &mut self,
        key: &[u8],
        scan: &Poll,
        catalog: &Catalog,
        moving: &BTreeSet<u64>,
        pending: &dyn Fn(u64) -> bool,
    ) -> io::Result<()> {
        let root = scan.baseline.directory.parent;
        let restoring = self.journal.restoring_by(key, catalog.age);
        let ended = |id: &u64| !catalog.inside(root, *id) || scan.returned.contains(id);
        let ended = restoring.filter(|id| !moving.contains(id)).filter(ended);
        let ended: Vec<_> = ended.filter(|id| !pending(*id)).collect();
        self.journal.end_restores(key, &ended)
    }

    /// Record files that the user removed, after a second complete scan. Each record goes to the
    /// folder where the scan missed the file. A file without enough evidence waits for a later
    /// survey. Return the last record.
    pub(super) fn record_removals(
        &mut self,
        key: &[u8],
        (scan, confirmation): (&Poll, Confirmation),
        listing: &super::removals::Listing<'_>,
        gone: &Gone,
        read: &impl Fn() -> io::Result<Source>,
        observe: &mut impl FnMut(Boundary) -> io::Result<()>,
    ) -> io::Result<Option<Operation>> {
        let catalog = &listing.source.catalog;
        if !self.journal.can_resume(key) {
            return Ok(None);
        }
        let pending = listing.pending;
        let missed = scan.items.iter().filter_map(|item| {
            let id = item.remote.filter(|_| item.action == MISSING)?;
            if pending(id) {
                return None;
            }
            let place = scan.tracked.get(&id)?;
            let version = catalog.version(id)?;
            let removed = !scan.observed.holds(id, &place.file)
                && !self.journal.is_pending(key, id)
                && (version == place.file.content.version
                    || self.journal.is_restoring(key, id)
                    || self.journal.can_download(key, id, version, catalog, gone));
            removed.then_some((id, item))
        });
        let mut missed = missed.peekable();
        if missed.peek().is_none() {
            return Ok(None);
        }
        observe(Boundary::ConfirmingRemoval)?;
        // Confirm the deletion without replacing the survey's queue of move checks.
        let again = match confirmation {
            Confirmation::Direct => {
                self.poll_file(catalog, &scan.baseline.directory.pair, None, (false, true))?
            }
            Confirmation::Checked(again) => *again,
            Confirmation::Unneeded => return Err(stale()),
        };
        let missing = again.items.iter().map(|item| (item.remote, item));
        let missing: BTreeMap<_, _> = missing.collect();
        let account = catalog.account();
        let settings = Self::saved_settings(&self.active, account)?;
        let mut folders = BTreeMap::<_, Vec<Operation>>::new();
        let (mut open, mut count) = (None, 0);
        for (id, item) in missed {
            if count == RECORDS {
                break;
            }
            let (Some(place), Some(mut op)) =
                (again.tracked.get(&id), self.journal.last_download(key, id))
            else {
                continue;
            };
            if missing.get(&Some(id)) != Some(&item) || again.observed.holds(id, &place.file) {
                continue;
            }
            op.id = nonce()?;
            op.directory = place.directory.clone();
            op.identity.clone_from(&place.identity);
            op.subfolder.clone_from(&place.subfolder);
            op.mapping = place.mapping.clone();
            op.content = place.file.content.version;
            op.revision = self.revision;
            op.change = Change::Remove;
            op.streamed = false;
            op.unpublished = None;
            op.replaced_at = None;
            op.lost = 0;
            op.overtaken = false;
            op.outcome = Outcome::Removed(place.file);
            op.remote = again.remote;
            let folder = scope(&op.directory, &op.identity)?;
            if open.as_ref().is_none_or(|(at, _)| *at != folder) {
                match op.destination(&self.root, &self.bindings, &settings) {
                    Err(error) if root_was_missing(&error) => return Err(error),
                    Err(error) => {
                        let path = item.path.display();
                        eprintln!("Cannot record yet that {path} was deleted: {error}");
                        continue;
                    }
                    Ok(dir) => open = Some((folder.clone(), dir)),
                }
            }
            if let Some((_, dir)) = &open
                && left(dir, &op)?
            {
                folders.entry(folder).or_default().push(op);
                count += 1;
            }
        }
        let mut groups = Vec::new();
        for ops in folders.into_values() {
            let first = ops.first().ok_or_else(stale)?;
            let baseline = self
                .journal
                .baseline(first.directory.clone(), &first.identity)?;
            groups.push((ops, baseline));
        }
        if groups.is_empty() {
            return Ok(None);
        }
        // All folders commit together. A later callback can also invalidate an
        // earlier folder in the same transaction.
        let mut ids = Vec::with_capacity(count);
        let mut changed = false;
        let (profile, bindings) = (&self.root, &self.bindings);
        let recorded = self.journal.remove(groups, |phase, ops| {
            observe(phase)?;
            let now = read()?;
            if !std::sync::Arc::ptr_eq(&now.catalog, catalog) && now.catalog != *catalog {
                return Err(stale());
            }
            let first = ops.first().ok_or_else(stale)?;
            let dir = first.destination(profile, bindings, &settings)?;
            for op in ops {
                ids.push(op.mapping.id);
                if !left(&dir, op)? {
                    changed = true;
                    return Err(stale());
                }
            }
            if ids.len() == count && ids.iter().copied().any(pending) {
                changed = true;
                return Err(stale());
            }
            Ok(())
        });
        let last = match recorded {
            Err(_) if changed => return Ok(None),
            recorded => recorded?,
        };
        observe(Boundary::Removed)?;
        Ok(last)
    }
}

/// Whether nothing has the name of this file in its folder.
fn left(dir: &File, op: &Operation) -> io::Result<bool> {
    match statat(dir, &op.mapping.local, AtFlags::SYMLINK_NOFOLLOW) {
        Err(rustix::io::Errno::NOENT) => Ok(true),
        Err(error) => Err(error.into()),
        Ok(_) => Ok(false),
    }
}
