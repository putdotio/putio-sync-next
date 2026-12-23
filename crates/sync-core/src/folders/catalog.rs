use crate::planner::Version;
pub use putio_sdk::FileId;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::io;
use std::path::PathBuf;

pub struct Entry {
    pub id: FileId,
    pub parent: FileId,
    pub name: String,
    pub directory: bool,
    pub version: Option<Version>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Catalog {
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

    pub(crate) fn version(&self, id: u64) -> Option<Version> {
        self.entries.get(&id)?.version
    }

    pub(crate) fn occupies_name(&self, id: u64, parent: u64, name: &str) -> bool {
        self.entries.get(&id).is_some_and(|node| {
            node.ancestors.last() == Some(&parent)
                && node
                    .path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .is_some_and(|leaf| crate::filenames::key(leaf) == crate::filenames::key(name))
        })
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
