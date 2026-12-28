use super::{Budget, Excess, Filters, Twin};
use crate::planner::Version;
pub use putio_sdk::FileId;
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

pub struct Entry {
    pub id: FileId,
    pub parent: FileId,
    /// Any name that put.io lists.
    pub name: String,
    pub directory: bool,
    pub version: Option<Version>,
}

/// When a listing was made, compared with the others of this process. Equal listings can have
/// different ages.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Age(u64);

impl Age {
    /// Newer than every earlier listing.
    pub(crate) fn now() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        Self(NEXT.fetch_add(1, Ordering::Relaxed))
    }

    pub(crate) fn before(self, other: Self) -> bool {
        self.0 < other.0
    }
}

impl PartialEq for Age {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl Eq for Age {}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Catalog {
    pub(crate) age: Age,
    pub(super) account: u64,
    pub(super) entries: BTreeMap<u64, Node>,
    pub(super) complete: BTreeSet<u64>,
    /// Folders that can be on put.io although the entries do not have them, and what went wrong.
    pub(super) unknown: BTreeMap<u64, Option<String>>,
    last_paths: BTreeMap<u64, PathBuf>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct Node {
    pub parent: Option<u64>,
    /// Path budget before shortening or escaping names.
    scan_bytes: usize,
    /// How many folders are above it.
    pub depth: usize,
    pub path: PathBuf,
    /// Escaping a folder name can make two different remote paths look identical.
    exact_path: bool,
    pub directory: bool,
    pub version: Option<Version>,
}

const MAX_NAME: usize = 4096;

/// The items that share a place, by folder and folded name.
pub(crate) type Shared = BTreeMap<(u64, String), Vec<u64>>;

/// The name of an item in every path: exactly one ordinary component, so that no item can leave its
/// folder. A folder whose name had to change also gets its ID, which keeps it apart from a normal
/// folder with the changed name.
pub fn listed_name(id: FileId, name: &str, directory: bool) -> Cow<'_, str> {
    let cut = &name[..name.floor_char_boundary(MAX_NAME)];
    let refused = |c: char| c == '/' || c.is_control();
    let safe = if matches!(cut, "" | "." | "..") {
        "_".into()
    } else if cut.contains(refused) {
        cut.replace(refused, "_").into()
    } else {
        Cow::Borrowed(cut)
    };
    if !directory || safe == name {
        return safe;
    }
    let suffix = format!("-{}", id.get());
    let end = safe.floor_char_boundary(crate::filenames::MAX_BYTES - suffix.len());
    format!("{}{suffix}", &safe[..end]).into()
}

/// An item below a folder pair, with its path in that pair.
pub(super) struct Below<'a> {
    pub id: u64,
    pub node: &'a Node,
    pub path: &'a Path,
    /// Whether a folder above it is excluded.
    pub hidden: bool,
    pub excluded: bool,
}

impl Catalog {
    /// Construct from verified paths and complete listings for the requested roots, parents first.
    pub fn new(account: u64, entries: impl IntoIterator<Item = Entry>) -> io::Result<Self> {
        let invalid = || io::Error::other("Refresh the account and complete folder listing.");
        if account == 0 {
            return Err(invalid());
        }
        let mut catalog = Self {
            age: Age::now(),
            account,
            entries: BTreeMap::new(),
            complete: BTreeSet::new(),
            unknown: BTreeMap::new(),
            last_paths: BTreeMap::new(),
        };
        catalog.entries.insert(
            FileId::ROOT.get(),
            Node {
                parent: None,
                scan_bytes: 0,
                depth: 0,
                path: PathBuf::from("/"),
                exact_path: true,
                directory: true,
                version: None,
            },
        );
        for entry in entries {
            let id = entry.id.get();
            let parent = entry.parent.get();
            let node = catalog.directory(parent)?;
            if catalog.entries.contains_key(&id) {
                return Err(invalid());
            }
            let name = listed_name(entry.id, &entry.name, entry.directory);
            let scan_bytes = node.scan_bytes + name.len().max(entry.name.len()) + 1;
            let (path, depth) = (node.path.join(&*name), node.depth + 1);
            let exact_path = node.exact_path && name == entry.name;
            catalog.entries.insert(
                id,
                Node {
                    parent: Some(parent),
                    scan_bytes,
                    depth,
                    path,
                    exact_path,
                    directory: entry.directory,
                    version: entry.version.filter(|_| !entry.directory),
                },
            );
        }
        Ok(catalog)
    }

    pub fn account(&self) -> u64 {
        self.account
    }

    /// Whether this item was listed, or is a folder above one that was.
    pub fn holds(&self, id: u64) -> bool {
        self.entries.contains_key(&id)
    }

    pub fn file_parent(&self, id: u64) -> Option<u64> {
        self.place(id).map(|(parent, _)| parent)
    }

    pub fn can_list(&self, root: u64, parent: u64) -> bool {
        self.unknown.is_empty()
            && self.complete.contains(&root)
            && self.is_folder(parent)
            && (parent == root || self.inside(root, parent))
    }

    /// Can a direct listing verify the pair root against its previous path?
    /// The account root has no parent and skips ancestor lookup.
    pub fn can_verify_root(&self, root: u64, parent: Option<u64>) -> bool {
        root != FileId::ROOT.get()
            && self.can_list(root, root)
            && self.entries[&root].exact_path
            && parent.is_none_or(|p| self.lists(p, root))
    }

    /// `listed` includes the verified ancestry and every direct child of each parent.
    /// A change to the directory tree needs another complete scan.
    pub fn replace_children(
        &self,
        root: u64,
        parents: &BTreeSet<u64>,
        listed: Self,
    ) -> Option<Self> {
        if self.account != listed.account
            || !listed.unknown.is_empty()
            || parents.is_empty()
            || !parents
                .iter()
                .all(|&id| self.can_list(root, id) && listed.is_folder(id))
        {
            return None;
        }
        let direct = |node: &Node| node.parent.is_some_and(|id| parents.contains(&id));
        // Keep the old age: unlisted folders cannot settle newer restore wishes.
        let mut next = self.clone();
        for (&id, node) in &self.entries {
            if direct(node) {
                if node.directory {
                    if listed.entries.get(&id) != Some(node) {
                        return None;
                    }
                } else {
                    next.entries.remove(&id);
                }
            }
        }
        for (id, node) in listed.entries {
            if node.directory {
                if self.entries.get(&id) != Some(&node) {
                    return None;
                }
            } else if !direct(&node) || next.entries.insert(id, node).is_some() {
                return None;
            }
        }
        Some(next)
    }

    /// As in a full scan, count every descendant, including excluded items.
    pub fn charge_tree(&self, root: u64, budget: &mut Budget) -> Result<(), Excess> {
        let mut inside = BTreeMap::from([(root, true)]);
        for node in self.entries.values() {
            let Some(parent) = node.parent else { continue };
            if *inside
                .entry(parent)
                .or_insert_with(|| self.inside(root, parent))
            {
                budget.charge(node.scan_bytes, node.directory)?;
            }
        }
        Ok(())
    }

    /// Take the place of this folder from a newer listing.
    pub fn follow(&mut self, newer: &Self, folder: u64) {
        let node = newer.entries.get(&folder).map(|node| (folder, node));
        if node.is_some() {
            self.unknown.remove(&folder);
            self.last_paths.remove(&folder);
        }
        let chain: Vec<_> = node.into_iter().chain(newer.above(folder)).collect();
        if chain
            .iter()
            .any(|(id, node)| self.entries.get(id) != Some(node))
        {
            let chain = chain.into_iter().map(|(id, node)| (id, node.clone()));
            self.entries.extend(chain);
            self.complete.clear();
        }
    }

    /// A previous path can label a pair but cannot reserve a name in a new listing.
    pub fn keep(&mut self, older: &Self) {
        if older.account != self.account {
            return;
        }
        for &folder in self.unknown.keys() {
            if !self.entries.contains_key(&folder)
                && let Some(path) = older.display_path(folder)
            {
                self.last_paths.insert(folder, path.to_owned());
            }
        }
    }

    pub fn display_path(&self, folder: u64) -> Option<&Path> {
        self.entries
            .get(&folder)
            .filter(|node| node.directory)
            .map(|node| node.path.as_path())
            .or_else(|| self.last_paths.get(&folder).map(PathBuf::as_path))
    }

    pub(crate) fn check_locations(&self, settings: &super::Settings) -> io::Result<()> {
        for (name, pair) in &settings.pairs {
            if self.unknown.contains_key(&pair.remote) {
                return Err(super::absent(self, name, pair.remote));
            }
        }
        Ok(())
    }

    /// put.io no longer has this folder.
    pub fn forget(&mut self, folder: u64) {
        self.entries.remove(&folder);
        self.unknown.remove(&folder);
        self.last_paths.remove(&folder);
        self.complete.clear();
    }

    pub fn verify_bytes(&mut self, id: u64, bytes: &[u8]) -> io::Result<()> {
        let node = self
            .entries
            .get_mut(&id)
            .filter(|node| !node.directory)
            .ok_or_else(|| io::Error::other("Verify a listed file."))?;
        node.version = Some(Version::of(bytes));
        Ok(())
    }

    /// The folder that holds this file, below the given folder.
    pub(crate) fn folder_of(&self, root: u64, id: u64) -> Option<&std::path::Path> {
        let entry = self.entries.get(&id)?;
        let base = &self.entries.get(&root)?.path;
        let inside = !entry.directory && self.inside(root, id);
        entry
            .path
            .strip_prefix(base)
            .ok()?
            .parent()
            .filter(|_| inside)
    }

    pub(crate) fn is_folder(&self, id: u64) -> bool {
        self.entries.get(&id).is_some_and(|entry| entry.directory)
    }

    /// The folder and the name of a file.
    pub(crate) fn place(&self, id: u64) -> Option<(u64, &str)> {
        let entry = self.entries.get(&id).filter(|entry| !entry.directory)?;
        let name = entry.path.file_name()?.to_str()?;
        Some((entry.parent?, name))
    }

    /// Whether this folder lists the item itself.
    pub(crate) fn lists(&self, folder: u64, id: u64) -> bool {
        let entry = self.entries.get(&id);
        entry.is_some_and(|entry| entry.parent == Some(folder))
    }

    pub(crate) fn contains(&self, id: u64) -> bool {
        self.entries.contains_key(&id)
    }

    /// The folders at these paths below `root`. When two items share a path, neither that path nor
    /// anything below it names a folder.
    pub(crate) fn folders_at<'a>(
        &self,
        root: u64,
        paths: &BTreeSet<&'a Path>,
    ) -> BTreeMap<&'a Path, u64> {
        let above = paths.iter().flat_map(|path| path.ancestors());
        let mut found: BTreeMap<&Path, Option<u64>> = above.map(|path| (path, None)).collect();
        let mut shared = BTreeSet::new();
        if let Some(base) = self.entries.get(&root).filter(|_| !paths.is_empty()) {
            for (&id, node) in &self.entries {
                let path = node.path.strip_prefix(&base.path).ok();
                if let Some((&path, folder)) = path.and_then(|path| found.get_key_value(path)) {
                    if folder.is_some() || !node.directory {
                        shared.insert(path);
                    }
                    found.insert(path, Some(id));
                }
            }
        }
        let alone = |path: &Path| !path.ancestors().any(|path| shared.contains(path));
        let paths = paths.iter().filter(|path| alone(path));
        paths
            .filter_map(|&path| Some((path, (*found.get(path)?)?)))
            .collect()
    }

    /// The files in these folders, by folder and folded name. A name that two items share names
    /// no file, but a `known` file leaves its name to an unknown one.
    pub(crate) fn files_in(
        &self,
        folders: &BTreeSet<u64>,
        known: impl Fn(u64) -> bool,
    ) -> BTreeMap<(u64, String), (u64, &str)> {
        let mut found = BTreeMap::<_, (bool, Option<(u64, &str)>)>::new();
        for (&id, node) in &self.entries {
            let parent = node.parent.filter(|id| folders.contains(id));
            let name = node.path.file_name().and_then(|name| name.to_str());
            if let (Some(parent), Some(name)) = (parent, name) {
                let next = (known(id), (!node.directory).then_some((id, name)));
                found
                    .entry((parent, crate::filenames::key(name)))
                    .and_modify(|other| match (other.0, next.0) {
                        (true, false) => *other = next,
                        (false, true) => (),
                        _ => other.1 = None,
                    })
                    .or_insert(next);
            }
        }
        let found = found.into_iter();
        found
            .filter_map(|(at, (_, file))| Some((at, file?)))
            .collect()
    }

    /// Every item at these places, by folder and folded name.
    pub(crate) fn items_at(&self, places: BTreeSet<(u64, String)>) -> Shared {
        let parents: BTreeSet<_> = places.iter().map(|(parent, _)| *parent).collect();
        let mut found: Shared = places.into_iter().map(|at| (at, Vec::new())).collect();
        for (&id, node) in &self.entries {
            if let Some(parent) = node.parent.filter(|id| parents.contains(id))
                && let Some(name) = self.folded_name(id)
                && let Some(items) = found.get_mut(&(parent, name))
            {
                items.push(id);
            }
        }
        found
    }

    pub(super) fn twin(&self, root: u64, id: u64) -> Option<Twin> {
        let (node, base) = (self.entries.get(&id)?, self.entries.get(&root)?);
        Some(Twin {
            listed: node.path.strip_prefix(&base.path).ok()?.to_owned(),
            folder: node.directory,
        })
    }

    /// Whether an item lies anywhere below this folder.
    pub fn inside(&self, folder: u64, id: u64) -> bool {
        let Some(top) = self.entries.get(&folder).map(|node| node.depth) else {
            return false;
        };
        let mut above = self.above(id);
        above.find(|(_, node)| node.depth <= top).map(|(id, _)| id) == Some(folder)
    }

    /// Every folder above an item, from the bottom.
    pub fn ancestors(&self, id: u64) -> impl Iterator<Item = u64> {
        self.above(id).map(|(id, _)| id)
    }

    pub(super) fn above(&self, id: u64) -> impl Iterator<Item = (u64, &Node)> {
        let up = |node: &Node| Some((node.parent?, self.entries.get(&node.parent?)?));
        let first = self.entries.get(&id).and_then(up);
        std::iter::successors(first, move |(_, node)| up(node))
    }

    /// The items below `top` by ID, or only those directly in it. `top` is `root` or a folder inside
    /// it that is not excluded. The cost does not grow with the depth of each item.
    pub(super) fn below(
        &self,
        root: u64,
        top: u64,
        deep: bool,
        filters: &Filters,
    ) -> io::Result<Vec<Below<'_>>> {
        let base = &self.directory(root)?.path;
        let start = self.directory(top)?.depth;
        let wanted = |node: &Node| node.parent == Some(top) || (deep && node.depth > start);
        let nodes = self.entries.iter().filter(|(_, node)| wanted(node));
        let mut nodes: Vec<_> = nodes.collect();
        nodes.sort_by_key(|(_, node)| node.depth);
        let mut folders = BTreeMap::from([(top, false)]);
        let mut found = Vec::with_capacity(nodes.len());
        for (&id, node) in nodes {
            let Some(&hidden) = node.parent.and_then(|id| folders.get(&id)) else {
                continue;
            };
            let path = node.path.strip_prefix(base).map_err(io::Error::other)?;
            let excluded = hidden || filters.matches(path, node.directory);
            if deep && node.directory {
                folders.insert(id, excluded);
            }
            found.push(Below {
                id,
                node,
                path,
                hidden,
                excluded,
            });
        }
        found.sort_unstable_by_key(|item| item.id);
        Ok(found)
    }

    /// The folders between this folder and an item, from the bottom.
    pub(crate) fn folders_above(
        &self,
        root: u64,
        id: u64,
    ) -> impl Iterator<Item = (u64, &std::path::Path)> {
        let base = self.entries.get(&root).filter(|_| self.inside(root, id));
        let above = self.above(id).take_while(move |(id, _)| *id != root);
        above.filter_map(move |(id, node)| Some((id, node.path.strip_prefix(&base?.path).ok()?)))
    }

    pub(crate) fn versions(&self) -> impl Iterator<Item = (u64, Version)> {
        let entries = self.entries.iter();
        entries.filter_map(|(&id, entry)| Some((id, entry.version?)))
    }

    pub(crate) fn version(&self, id: u64) -> Option<Version> {
        self.entries.get(&id)?.version
    }

    /// Whether an item has this name in any form.
    pub(crate) fn has_name(&self, id: u64, name: &str) -> bool {
        self.folded_name(id) == Some(crate::filenames::key(name))
    }

    pub(crate) fn folded_name(&self, id: u64) -> Option<String> {
        let leaf = self.entries.get(&id)?.path.file_name()?.to_str()?;
        Some(crate::filenames::key(leaf))
    }

    pub(crate) fn occupies_name(&self, id: u64, parent: u64, name: &str) -> bool {
        let node = self.entries.get(&id);
        node.is_some_and(|node| node.parent == Some(parent)) && self.has_name(id, name)
    }

    pub(crate) fn matches_file(&self, id: u64, parent: u64, name: &str) -> bool {
        self.entries.get(&id).is_some_and(|node| {
            !node.directory
                && node.parent == Some(parent)
                && node.path.file_name().is_some_and(|leaf| leaf == name)
        })
    }

    pub(crate) fn unique_file(&self, id: u64, parent: u64, name: &str, original: u64) -> bool {
        let key = crate::filenames::key(name);
        self.complete.contains(&parent)
            && (original == id || !self.entries.contains_key(&original))
            && self.matches_file(id, parent, name)
            && !self.entries.iter().any(|(&other, node)| {
                other != id
                    && node.parent == Some(parent)
                    && node
                        .path
                        .file_name()
                        .and_then(|s| s.to_str())
                        .is_some_and(|leaf| crate::filenames::key(leaf) == key)
            })
    }

    /// Call only after every page and descendant of each root has been verified.
    pub fn with_complete_trees(mut self, roots: &[FileId]) -> io::Result<Self> {
        for root in roots {
            self.directory(root.get())?;
            self.complete.insert(root.get());
        }
        Ok(self)
    }

    pub fn with_unknown(
        mut self,
        folders: impl IntoIterator<Item = (FileId, Option<String>)>,
    ) -> Self {
        let folders = folders.into_iter().map(|(id, why)| (id.get(), why));
        self.unknown.extend(folders);
        self
    }

    pub fn directories(&self) -> impl Iterator<Item = (u64, &std::path::Path)> {
        self.entries
            .iter()
            .filter(|(_, n)| n.directory)
            .map(|(&id, n)| (id, n.path.as_path()))
    }

    pub fn choices(
        &self,
        parent: u64,
        after: Option<u64>,
    ) -> io::Result<impl Iterator<Item = (u64, &std::path::Path)>> {
        self.directory(parent)?;
        let visible =
            move |id, node: &Node| node.directory && (id == parent || node.parent == Some(parent));
        if let Some(id) = after
            && !visible(id, self.directory(id)?)
        {
            return Err(io::Error::other("Folder page changed. List folders again."));
        }
        Ok(self.entries.iter().filter_map(move |(&id, node)| {
            (after.is_none_or(|last| id > last) && visible(id, node))
                .then_some((id, node.path.as_path()))
        }))
    }

    pub(super) fn overlaps(&self, a: u64, b: u64) -> bool {
        let contains = |parent, child| parent == FileId::ROOT.get() || self.inside(parent, child);
        a == b || contains(a, b) || contains(b, a)
    }

    pub(super) fn directory(&self, id: u64) -> io::Result<&Node> {
        self.entries
            .get(&id)
            .filter(|n| n.directory)
            .ok_or_else(|| {
                io::Error::other(format!("Select an available remote folder (ID {id})."))
            })
    }
}

#[test]
fn a_merged_budget_counts_both_branches_but_not_the_pair_or_its_ancestors() -> io::Result<()> {
    let folder = |id, parent, name: &str| Entry {
        id: FileId::new(id),
        parent: FileId::new(parent),
        name: name.into(),
        directory: true,
        version: None,
    };
    let above = || [folder(1, 0, "a"), folder(2, 1, "b"), folder(3, 2, "c")];
    let known = Catalog::new(1, above().into_iter().chain([folder(4, 2, "d")]))?
        .with_complete_trees(&[FileId::new(2)])?;
    let file = Entry {
        directory: false,
        ..folder(5, 3, "é")
    };
    let listed = Catalog::new(1, above().into_iter().chain([file]))?;
    let merged = known.replace_children(2, &[3].into(), listed).unwrap();
    let charge = |items, folders, paths| {
        let limit = super::Limit {
            items,
            folders,
            paths,
        };
        merged.charge_tree(2, &mut Budget::new(limit))
    };
    let bytes = "/a/b/c".len() + "/a/b/d".len() + "/a/b/c/é".len();
    assert_eq!(charge(3, 2, bytes), Ok(()));
    assert_eq!(charge(2, 2, bytes), Err(Excess::Items(2)));
    assert_eq!(charge(3, 1, bytes), Err(Excess::Folders(1)));
    assert_eq!(charge(3, 2, bytes - 1), Err(Excess::Paths(bytes - 1)));
    Ok(())
}

#[test]
fn only_a_complete_tree_can_be_refreshed_and_it_keeps_its_age() -> io::Result<()> {
    let folder = || Entry {
        id: FileId::new(1),
        parent: FileId::ROOT,
        name: "Films".into(),
        directory: true,
        version: None,
    };
    let file = Entry {
        id: FileId::new(2),
        parent: FileId::new(1),
        name: "film".into(),
        directory: false,
        version: None,
    };
    let known = Catalog::new(1, [folder(), file])?;
    let parents = BTreeSet::from([1]);
    let listed = Catalog::new(1, [folder()])?;
    let incomplete = known.replace_children(1, &parents, listed.clone());
    assert!(incomplete.is_none());
    let known = known.with_complete_trees(&[FileId::new(1)])?;
    let age = listed.age;
    let next = known.replace_children(1, &parents, listed).unwrap();
    assert!(next.age.before(age));
    assert!(!next.holds(2));
    assert!(known.holds(2));
    Ok(())
}
