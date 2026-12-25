//! The plan for two folders that were never synced, worked out without the daemon's code.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use sync_client::Action;
use sync_lab::Item;
use unicode_normalization::UnicodeNormalization;

pub const MARKER: &str = ".putio-sync-root";

/// Names that clash by letter case, Unicode form, device name or the folder marker,
/// each with the name it gets on disk.
pub const NAMES: [(&str, &str); 8] = [
    ("a", "a"),
    ("A", "A"),
    ("b.mkv", "b.mkv"),
    ("\u{e9}", "\u{e9}"),
    ("e\u{301}", "e\u{301}"),
    ("CON", "_CON"),
    ("x:y", "x_y"),
    (MARKER, MARKER),
];

/// Local paths, with the bytes of each file. A folder has none.
pub type Tree = BTreeMap<PathBuf, Option<Vec<u8>>>;
pub type Plan = BTreeMap<(PathBuf, Option<u64>), Action>;

/// What a preview says about one item: put.io ID, path, folder and excluded.
pub type Seen = (Option<u64>, PathBuf, bool, bool);

/// Names with the same key cannot share a folder.
pub fn key(name: &str) -> String {
    let lower = name.nfd().collect::<String>().to_lowercase();
    lower.nfd().collect()
}

fn on_disk(name: &str) -> &str {
    let known = NAMES.iter().find(|(remote, _)| *remote == name);
    known.map_or(name, |(_, saved)| saved)
}

fn numbered(name: &str, id: u64) -> String {
    match name.rsplit_once('.') {
        Some((stem, extension)) if !stem.is_empty() => format!("{stem}-{id}.{extension}"),
        _ => format!("{name}-{id}"),
    }
}

pub struct Folders<'a> {
    pub remote: &'a [Item],
    /// The bytes of each put.io file.
    pub bytes: &'a BTreeMap<u64, Vec<u8>>,
    pub local: &'a Tree,
    pub two_way: bool,
}

#[derive(Default)]
pub struct Expected {
    pub plan: Plan,
    /// Files that need nothing, because the local copy has the same bytes.
    pub matched: usize,
    /// Items whose local copy has the same size, so only its bytes can tell.
    pub unread: BTreeSet<(PathBuf, Option<u64>)>,
}

impl Folders<'_> {
    pub fn plan(&self, root: u64) -> Expected {
        let mut expected = Expected::default();
        self.level(Path::new(""), Some(root), true, &mut expected);
        expected
    }

    fn same_size(&self, item: &Item, siblings: &[&Item], path: &Path) -> bool {
        let clash = |other: &&&Item| key(&other.name) == key(&item.name);
        let local = self.local.get(path).and_then(Option::as_ref);
        siblings.iter().filter(clash).count() == 1
            && local.is_some_and(|local| {
                let remote = self.bytes.get(&item.id);
                remote.is_some_and(|remote| remote.len() == local.len())
            })
    }

    /// Every item a settings preview lists, with its original name.
    pub fn preview(&self, root: u64) -> BTreeSet<Seen> {
        let local = self
            .local
            .iter()
            .filter(|(path, _)| *path != Path::new(MARKER));
        let mut seen: BTreeSet<_> = local
            .map(|(path, bytes)| (None, path.clone(), bytes.is_none(), false))
            .collect();
        let mut open = vec![(root, PathBuf::new())];
        while let Some((parent, at)) = open.pop() {
            for item in self.remote.iter().filter(|item| item.parent == parent) {
                let (path, excluded) = (at.join(&item.name), item.name == MARKER);
                if item.folder && !excluded {
                    open.push((item.id, path.clone()));
                }
                seen.insert((Some(item.id), path, item.folder, excluded));
            }
        }
        seen
    }

    /// `named` means that every folder down to here has its put.io name. Return whether a file
    /// downloads into this folder or below it.
    fn level(&self, at: &Path, parent: Option<u64>, named: bool, expected: &mut Expected) -> bool {
        let mut downloads = false;
        let local: BTreeMap<_, _> = self
            .local
            .iter()
            .filter(|(path, _)| path.parent() == Some(at))
            .filter_map(|(path, bytes)| Some((path.file_name()?.to_str()?, bytes.is_none())))
            .collect();
        let mut remote: Vec<_> = self
            .remote
            .iter()
            .filter(|item| Some(item.parent) == parent && item.name != MARKER)
            .collect();
        // Folders get their names before files.
        remote.sort_by_key(|item| (!item.folder, item.id));
        let mut taken: BTreeSet<_> = local.keys().map(|name| key(name)).collect();
        taken.insert(key(MARKER));

        for item in &remote {
            let folders = remote.iter().filter(|other| other.folder);
            let folders = folders.filter(|other| other.name == item.name).count();
            let existing = local.get(item.name.as_str());
            // A file never competes with a folder for a folder on this computer.
            let beside = existing == Some(&true) && !item.folder && folders > 0;
            // A folder here belongs to the first of several folders with its exact name.
            let mut others = remote.iter().filter(|other| other.folder);
            let second = !self.two_way
                && existing == Some(&true)
                && item.folder
                && others.any(|other| other.name == item.name && other.id < item.id);
            if let Some(folder) = existing.filter(|_| !beside && !second) {
                let path = at.join(&item.name);
                let unread = self.same_size(item, &remote, &path);
                if unread {
                    expected.unread.insert((path.clone(), Some(item.id)));
                }
                let bytes = self.local.get(&path).and_then(Option::as_ref);
                if (folders == 1 || !self.two_way) && *folder && item.folder {
                    downloads |= self.level(&path, Some(item.id), named, expected);
                } else if unread && self.bytes.get(&item.id) == bytes {
                    expected.matched += 1;
                } else {
                    expected
                        .plan
                        .insert((path, Some(item.id)), Action::Conflict);
                }
                continue;
            }
            let plain = on_disk(&item.name);
            let name = if taken.insert(key(plain)) {
                plain.to_owned()
            } else {
                numbered(plain, item.id)
            };
            let same = named && name == item.name;
            let path = at.join(name);
            if item.folder {
                let filled = self.level(&path, Some(item.id), same, expected);
                downloads |= filled;
                // A download-only pair makes a folder only for a file that arrives in it.
                if !filled && !self.two_way {
                    continue;
                }
            }
            let action = if named || item.folder || self.two_way {
                Action::Download
            } else {
                Action::FolderName
            };
            downloads |= !item.folder && action == Action::Download;
            expected.plan.insert((path, Some(item.id)), action);
        }
        if !self.two_way {
            return downloads;
        }
        for (name, folder) in local {
            if name == MARKER || remote.iter().any(|item| item.name == name) {
                continue;
            }
            let path = at.join(name);
            if folder {
                self.level(&path, None, named, expected);
            }
            expected.plan.insert((path, None), Action::Upload);
        }
        downloads
    }
}
