//! Where each put.io file of one folder pair stands after a comparison. The counts have one place
//! for each file, and each blocked file has a cause in the list of what Sync leaves alone.

use super::plan::Poll;
use super::{Catalog, Kept, Reason};
use crate::filenames::Blocked;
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
    /// Every other file that is not here, by its ID, with its path here.
    pub missing: BTreeMap<u64, PathBuf>,
}

/// The highest folder whose name here differs from its name on put.io, as both paths.
fn renamed<'a>(here: &'a Path, listed: &'a Path) -> (PathBuf, PathBuf) {
    let pairs = here.components().zip(listed.components());
    let same = pairs.take_while(|(a, b)| a == b).count();
    let cut = |path: &Path| path.components().take(same + 1).collect();
    (cut(here), cut(listed))
}

/// Count every file once, and add the causes that hold files back to `kept`.
/// `moved` tells whether the user moved a file here that still has the bytes that put.io lists.
pub(crate) fn tally(
    scan: &Poll,
    catalog: &Catalog,
    root: u64,
    moved: impl Fn(u64) -> bool,
    kept: &mut Vec<Kept>,
) -> Tally {
    let listed = |id: &u64| scan.files.contains(id);
    let deleted = scan.deleted.iter().filter_map(|item| item.remote);
    let deleted: BTreeSet<_> = deleted.filter(listed).collect();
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
        let reason = match item.action {
            Action::Conflict if folder => Reason::FolderTaken,
            Action::Conflict if moved(id) => continue,
            // An editor can save a file by replacing it.
            Action::Conflict | Action::Blocked(Blocked::Occupied) => Reason::Conflict,
            Action::Blocked(Blocked::InvalidEntry | Blocked::PathLimit) => Reason::Unusable,
            Action::Unlisted => Reason::Unlisted,
            Action::FolderName => Reason::FolderName,
            Action::SamePath => Reason::SamePath,
            _ if folder => continue,
            // A copy at the old place of a file that put.io lists elsewhere now.
            Action::ReviewMissing(Side::Remote) => continue,
            Action::Checking => {
                missing.remove(&id);
                checking.insert(id);
                continue;
            }
            _ => {
                if !checking.contains(&id) {
                    missing.insert(id, item.path.clone());
                }
                continue;
            }
        };
        let above = catalog.folder_of(root, id).unwrap_or(Path::new(""));
        let name = catalog.place(id).map_or("", |(_, name)| name);
        let mut next = Kept {
            path: item.path.clone(),
            listed: above.join(name),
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
            Reason::SamePath => {
                next.path.clone_from(&next.listed);
                let folded = catalog.folded_name(id);
                *paths.entry((above.to_owned(), folded)).or_insert(new)
            }
            Reason::FolderName => {
                let here = item.path.parent().unwrap_or(Path::new(""));
                (next.path, next.listed) = renamed(here, above);
                let mut above = catalog.folders_above(root, id);
                let above = above.find(|(_, path)| *path == next.listed);
                next.remote = above.map(|(id, _)| id);
                *folders.entry(next.listed.clone()).or_insert(new)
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
