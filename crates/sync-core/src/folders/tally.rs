//! Where each put.io file of one folder pair stands after a comparison. The counts have one place
//! for each file, and each blocked file has a cause in the list of what Sync leaves alone.

use super::plan::Poll;
use super::{Catalog, Kept, PlanItem, Reason, Taken};
use crate::filenames::{Blocked, key, local_name};
use crate::planner::{Action, Side};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, Default)]
pub struct Tally {
    /// Files that belong here: listed, not excluded and not deleted by the user.
    pub total: u64,
    pub deleted: u64,
    pub checking: u64,
    pub blocked: u64,
    /// Every other file that is not here, by its ID, with its path here. The survey offers it, or
    /// the next survey follows at once.
    pub missing: BTreeMap<u64, PathBuf>,
}

/// The highest folder whose name here differs from its name on put.io, as both paths.
fn renamed<'a>(here: &'a Path, listed: &'a Path) -> (PathBuf, PathBuf) {
    let pairs = here.components().zip(listed.components());
    let same = pairs.take_while(|(a, b)| a == b).count();
    let cut = |path: &Path| path.components().take(same + 1).collect();
    (cut(here), cut(listed))
}

enum Stand<'a> {
    /// The user moved the file, and its bytes are the ones that put.io lists.
    Here,
    /// A download or the next comparison follows.
    Waits,
    /// Something holds the file back, and this path names it best.
    Held(Reason, &'a Path),
}

/// Where a file stands that is not at its place with the listed bytes.
fn stand<'a>(scan: &'a Poll, catalog: &Catalog, item: &'a PlanItem, id: u64) -> Stand<'a> {
    use Stand::{Held, Here};
    let (path, version) = (item.path.as_path(), catalog.version(id));
    let own = scan.tracked.get(&id);
    let own = own.and_then(|own| Some((own.file, own.here.as_deref()?)));
    let mut paths = own.map(|(_, path)| path).into_iter().chain([path]);
    if let Some(path) = paths.find(|path| scan.unreadable.contains(*path)) {
        return Held(Reason::Unreadable, path);
    }
    let occupied = item.action == Action::Blocked(Blocked::Occupied);
    if let Some(away) = scan.away.get(&id) {
        let same = version == Some(away.file.content.version);
        return match scan.observed.content(&away.file) {
            Some(Some(_)) if same => Here,
            Some(None) if same => Held(Reason::Unreadable, &away.path),
            _ if version.is_none() => Held(Reason::Unlisted, path),
            // Sync only reads files with one name.
            None => Held(Reason::Linked, &away.path),
            _ if !scan.tracked.contains_key(&id) => Held(Reason::MovedFolder, &away.path),
            _ if own.is_some() || occupied => Held(Reason::Conflict, path),
            _ => Held(Reason::Moved, &away.path),
        };
    }
    if !occupied && item.action != Action::Conflict {
        return Held(Reason::Unclear, path);
    }
    let reason = match own.map(|(file, _)| file) {
        _ if scan.unchecked.contains(&id) => Reason::DeletedUnlisted,
        None => Reason::Conflict,
        Some(_) if version.is_none() => Reason::Unlisted,
        // Sync only reads files with one name.
        Some(file)
            if scan.observed.is_home(id, &file)
                && scan.observed.holds(id, &file)
                && scan.observed.content(&file).is_none() =>
        {
            Reason::Linked
        }
        Some(file) if version == Some(file.content.version) => Reason::OwnVersion,
        Some(_) => Reason::Changed,
    };
    Held(reason, path)
}

/// Whether a file is here, but Sync does not read it, because it has a second name.
pub(super) fn linked_here(scan: &Poll, catalog: &Catalog, item: &PlanItem, id: u64) -> bool {
    matches!(
        stand(scan, catalog, item, id),
        Stand::Held(Reason::Linked, _)
    )
}

/// Why a folder has another name here than on put.io.
fn why_taken(scan: &Poll, catalog: &Catalog, id: u64) -> Taken {
    let twin = catalog.twin(scan.baseline.directory.parent, id);
    let name = twin
        .as_ref()
        .and_then(|own| own.listed.file_name()?.to_str());
    if name.is_some_and(|name| local_name(name).as_deref() != Some(name)) {
        return Taken::Never;
    }
    let owner = scan.owners.get(&id);
    let owner = owner.and_then(|owner| catalog.twin(scan.baseline.directory.parent, *owner));
    owner.map_or(Taken::Here, Taken::By)
}

/// The entry of a file that Sync could not move, and whose name this new file waits for.
fn waits_for(kept: &[Kept], path: &Path, name: &str) -> Option<usize> {
    let mut kept = kept.iter();
    kept.position(|kept| {
        let held = kept.path.file_name().and_then(|name| name.to_str());
        matches!(kept.reason, Reason::Failed(_))
            && kept.path.parent() == path.parent()
            && held.is_some_and(|held| key(held) == name)
    })
}

/// Count every file once, and add the causes that hold files back to `kept`. A file only counts as
/// missing when it is `offered`, or when the folders are not `settled` and compared again at once.
pub(crate) fn tally(
    scan: &Poll,
    catalog: &Catalog,
    offered: &BTreeSet<u64>,
    settled: bool,
    kept: &mut Vec<Kept>,
) -> Tally {
    let root = scan.baseline.directory.parent;
    let listed = |id: &u64| scan.files.binary_search(id).is_ok();
    let cancelled = scan.cancelled_updates();
    let deleted = scan.restorable.iter().filter_map(|item| item.remote);
    let deleted: BTreeSet<_> = deleted
        .filter(|id| listed(id) && !cancelled.contains(id))
        .collect();
    let open = |id: &u64| listed(id) && !deleted.contains(id);
    let mut blocked: BTreeSet<_> = kept.iter().filter_map(|kept| kept.remote).collect();
    blocked.retain(open);
    let mut checking = BTreeSet::new();
    let mut missing = BTreeMap::new();
    let mut closed = BTreeMap::new();
    let mut unlisted = None;
    let folders = kept.iter().enumerate();
    let folders = folders.filter(|(_, kept)| kept.reason == Reason::FolderCase);
    // The entry of each folder that keeps files away, by its path on put.io.
    let mut folders: BTreeMap<_, _> = folders
        .map(|(at, kept)| (kept.listed.clone(), at))
        .collect();
    let mut paths = BTreeMap::new();
    for item in &scan.items {
        let Some(id) = item.remote else {
            continue;
        };
        let folder = catalog.is_folder(id);
        if blocked.contains(&id) || !(folder || open(&id)) {
            continue;
        }
        let mut here = item.path.as_path();
        let reason = match item.action {
            Action::Conflict | Action::Blocked(Blocked::Occupied) if folder => Reason::FolderTaken,
            Action::Blocked(Blocked::InvalidEntry | Blocked::PathLimit) => Reason::Unusable,
            Action::Unlisted => Reason::Unlisted,
            Action::FolderName => Reason::FolderName(Taken::Here),
            Action::SamePath => Reason::SamePath(Vec::new()),
            _ if folder => continue,
            // A copy at the old place of a file that put.io lists elsewhere now.
            Action::ReviewMissing(Side::Remote) => continue,
            _ if cancelled.contains(&id) => Reason::CancelledUpdate,
            Action::Checking => {
                missing.remove(&id);
                checking.insert(id);
                continue;
            }
            _ => {
                let stand = match offered.contains(&id) {
                    true => Stand::Waits,
                    false => stand(scan, catalog, item, id),
                };
                match stand {
                    Stand::Here => continue,
                    Stand::Held(reason, at) if settled || reason != Reason::Unclear => {
                        here = at;
                        reason
                    }
                    _ => {
                        if !checking.contains(&id) {
                            missing.insert(id, item.path.clone());
                        }
                        continue;
                    }
                }
            }
        };
        let above = catalog.folder_of(root, id).unwrap_or(Path::new(""));
        let name = catalog.place(id).map_or("", |(_, name)| name);
        let mut next = Kept {
            path: here.to_owned(),
            listed: match reason {
                Reason::Moved | Reason::MovedFolder => item.path.clone(),
                Reason::Linked => here.to_owned(),
                _ => above.join(name),
            },
            remote: Some(id),
            files: 0,
            reason,
        };
        if folder {
            next.listed.clone_from(&next.path);
            closed.insert(id, kept.len());
            folders.insert(next.listed.clone(), kept.len());
            kept.push(next);
            continue;
        }
        blocked.insert(id);
        checking.remove(&id);
        missing.remove(&id);
        let new = kept.len();
        let at = match next.reason {
            Reason::Unlisted => *unlisted.get_or_insert(new),
            Reason::SamePath(_) => {
                next.path.clone_from(&next.listed);
                let folded = catalog.folded_name(id);
                *paths.entry((above.to_owned(), folded)).or_insert(new)
            }
            Reason::FolderName(_) => {
                let here = item.path.parent().unwrap_or(Path::new(""));
                (next.path, next.listed) = renamed(here, above);
                let mut above = catalog.folders_above(root, id);
                let above = above.find(|(_, path)| *path == next.listed);
                next.remote = above.map(|(id, _)| id);
                *folders.entry(next.listed.clone()).or_insert(new)
            }
            Reason::Unclear => {
                let name = catalog.folded_name(id);
                name.and_then(|name| waits_for(kept, &item.path, &name))
                    .unwrap_or(new)
            }
            _ => new,
        };
        if at == new {
            kept.push(next);
        }
        kept[at].files += 1;
    }
    if !closed.is_empty() {
        for &id in scan.files.iter().filter(|id| open(id)) {
            let mut above = catalog.above(id);
            if let Some(&at) = above.find_map(|(id, _)| closed.get(&id))
                && blocked.insert(id)
            {
                kept[at].files += 1;
            }
        }
    }
    let mut merged = BTreeSet::new();
    for at in 0..kept.len() {
        if kept[at].reason != Reason::FolderTaken {
            continue;
        }
        let mut above = kept[at].listed.ancestors().skip(1);
        if let Some(&cause) = above.find_map(|path| folders.get(path)) {
            kept[cause].files += kept[at].files;
            merged.insert(at);
        }
    }
    let mut at = 0..;
    kept.retain(|_| at.next().is_none_or(|at| !merged.contains(&at)));
    for kept in &mut *kept {
        let Some(id) = kept.remote else {
            continue;
        };
        match &mut kept.reason {
            Reason::FolderName(taken) => *taken = why_taken(scan, catalog, id),
            Reason::SamePath(others) => {
                let at = catalog.place(id).map(|(parent, name)| (parent, key(name)));
                let items = at.and_then(|at| scan.shared.get(&at)).into_iter().flatten();
                let items = items.filter(|other| **other != id);
                *others = items.filter_map(|id| catalog.twin(root, *id)).collect();
            }
            _ => (),
        }
    }
    let total = scan.files.len() - deleted.len();
    debug_assert!(checking.len() + blocked.len() + missing.len() <= total);
    Tally {
        total: total as u64,
        deleted: deleted.len() as u64,
        checking: checking.len() as u64,
        blocked: blocked.len() as u64,
        missing,
    }
}
