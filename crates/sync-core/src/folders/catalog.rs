use crate::planner::Version;
pub use putio_sdk::FileId;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

pub struct Entry {
    pub id: FileId,
    pub parent: FileId,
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
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct Node {
    pub ancestors: Vec<u64>,
    pub path: PathBuf,
    pub directory: bool,
    pub version: Option<Version>,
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
        };
        catalog.entries.insert(
            FileId::ROOT.get(),
            Node {
                ancestors: vec![],
                path: PathBuf::from("/"),
                directory: true,
                version: None,
            },
        );
        for entry in entries {
            let id = entry.id.get();
            let parent = entry.parent.get();
            let node = catalog.directory(parent)?;
            if matches!(entry.name.as_str(), "" | "." | "..")
                || entry.name.contains('/')
                || entry.name.chars().any(char::is_control)
                || node.ancestors.len() >= 64
                || catalog.entries.contains_key(&id)
            {
                return Err(invalid());
            }
            let mut ancestors = node.ancestors.clone();
            ancestors.push(parent);
            let path = node.path.join(entry.name);
            catalog.entries.insert(
                id,
                Node {
                    ancestors,
                    path,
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
        let inside = !entry.directory && entry.ancestors.contains(&root);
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

    /// Where a folder is below the given folder.
    pub(crate) fn folder(&self, root: u64, id: u64) -> Option<&std::path::Path> {
        let entry = self.entries.get(&id)?;
        let base = &self.entries.get(&root)?.path;
        let inside = entry.directory && entry.ancestors.contains(&root);
        entry.path.strip_prefix(base).ok().filter(|_| inside)
    }

    /// Every folder below the given folder, by its path.
    pub(crate) fn folders(&self, root: u64) -> BTreeMap<&std::path::Path, u64> {
        let folders = self.entries.keys();
        let folders = folders.filter_map(|&id| Some((self.folder(root, id)?, id)));
        folders.collect()
    }

    /// The folder and the name of a file.
    pub(super) fn place(&self, id: u64) -> Option<(u64, &str)> {
        let entry = self.entries.get(&id).filter(|entry| !entry.directory)?;
        let name = entry.path.file_name()?.to_str()?;
        Some((*entry.ancestors.last()?, name))
    }

    /// Whether this folder lists the item itself.
    pub(crate) fn lists(&self, folder: u64, id: u64) -> bool {
        let entry = self.entries.get(&id);
        entry.is_some_and(|entry| entry.ancestors.last() == Some(&folder))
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
    /// no file.
    pub(crate) fn files_in(&self, folders: &BTreeSet<u64>) -> BTreeMap<(u64, String), (u64, &str)> {
        let mut found = BTreeMap::new();
        for (&id, node) in &self.entries {
            let parent = node.ancestors.last().filter(|id| folders.contains(id));
            let name = node.path.file_name().and_then(|name| name.to_str());
            if let (Some(&parent), Some(name)) = (parent, name) {
                let file = (!node.directory).then_some((id, name));
                found
                    .entry((parent, crate::filenames::key(name)))
                    .and_modify(|other| *other = None)
                    .or_insert(file);
            }
        }
        let found = found.into_iter();
        found.filter_map(|(at, file)| Some((at, file?))).collect()
    }

    /// Whether an item lies anywhere below this folder.
    pub(crate) fn inside(&self, folder: u64, id: u64) -> bool {
        let entry = self.entries.get(&id);
        entry.is_some_and(|entry| entry.ancestors.contains(&folder))
    }

    /// The folders between this folder and an item, from the top.
    pub(crate) fn folders_above(
        &self,
        root: u64,
        id: u64,
    ) -> impl Iterator<Item = (u64, &std::path::Path)> {
        let above = self.entries.get(&id).map(|entry| &entry.ancestors);
        let above = above.into_iter().flatten();
        let base = self.entries.get(&root).map(|entry| &entry.path);
        above
            .skip_while(move |&&folder| folder != root)
            .skip(1)
            .filter_map(move |folder| {
                let path = self.entries.get(folder)?.path.strip_prefix(base?).ok()?;
                Some((*folder, path))
            })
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
        node.is_some_and(|node| node.ancestors.last() == Some(&parent)) && self.has_name(id, name)
    }

    pub(crate) fn matches_file(&self, id: u64, parent: u64, name: &str) -> bool {
        self.entries.get(&id).is_some_and(|node| {
            !node.directory
                && node.ancestors.last() == Some(&parent)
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
                    && node.ancestors.last() == Some(&parent)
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
        let visible = move |id, node: &Node| {
            node.directory && (id == parent || node.ancestors.last() == Some(&parent))
        };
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
        let contains = |parent, child| {
            parent == FileId::ROOT.get()
                || self
                    .entries
                    .get(&child)
                    .is_some_and(|node| node.ancestors.contains(&parent))
        };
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
