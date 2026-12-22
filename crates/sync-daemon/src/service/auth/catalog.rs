use super::{Auth, signed_out};
use putio_sdk::{ErrorKind, File, FileId};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::io;
use tokio::task::JoinSet;

pub(in super::super) enum Scope {
    Status,
    Browse(FileId),
    Review { existing: Vec<FileId> },
}

const MAX_PAGES: usize = 32;
const MAX_DIRECTORIES: usize = 4096;
const LANES: usize = 8;
const MAX_REFUSED: usize = 64;
const MAX_ITEMS: usize = 32_768;

fn incomplete() -> io::Error {
    io::Error::other("Incomplete or changed folder tree. Refresh before confirming.")
}

fn too_large() -> io::Error {
    io::Error::other("Folder scan exceeded its limit. Select a smaller folder.")
}

#[derive(Default)]
struct Tree {
    positions: HashMap<FileId, usize>,
    unavailable: HashSet<FileId>,
    entries: Vec<File>,
    paths: HashMap<FileId, usize>,
    bytes: usize,
}

impl Tree {
    fn insert(&mut self, file: File) -> io::Result<()> {
        if self.unavailable.contains(&file.id) {
            return Err(incomplete());
        }
        let parent = file.parent.ok_or_else(incomplete)?;
        if let Some(&index) = self.positions.get(&file.id) {
            let known = &self.entries[index];
            if known.parent != file.parent || known.name != file.name || known.folder != file.folder
            {
                return Err(incomplete());
            }
            return Ok(());
        }
        let prefix = if parent == FileId::ROOT {
            0
        } else {
            *self.paths.get(&parent).ok_or_else(incomplete)?
        };
        let size = prefix + file.name.len() + 1;
        self.bytes += size;
        if self.entries.len() >= MAX_ITEMS || size > 4096 || self.bytes > 32 * 1024 * 1024 {
            return Err(too_large());
        }
        self.paths.insert(file.id, size);
        self.positions.insert(file.id, self.entries.len());
        self.entries.push(file);
        Ok(())
    }
}

impl Auth {
    async fn ancestors(
        &mut self,
        tree: &mut Tree,
        mut id: FileId,
        required: bool,
    ) -> io::Result<()> {
        let mut chain = Vec::new();
        let mut seen = HashSet::new();
        while id != FileId::ROOT && !tree.positions.contains_key(&id) {
            if tree.unavailable.contains(&id) || !seen.insert(id) || seen.len() > 64 {
                return Err(incomplete());
            }
            let optional_root = !required && chain.is_empty();
            let file = match self.client.file(id).await {
                Ok(file) if file.folder => file,
                Ok(_) if optional_root => {
                    tree.unavailable.insert(id);
                    return Ok(());
                }
                Ok(_) => return Err(incomplete()),
                Err(error)
                    if optional_root && error.status == Some(404) && !super::revoked(&error) =>
                {
                    tree.unavailable.insert(id);
                    return Ok(());
                }
                Err(error) => return Err(self.failure(error)),
            };
            id = file.parent.ok_or_else(incomplete)?;
            chain.push(file);
        }
        for file in chain.into_iter().rev() {
            tree.insert(file)?;
        }
        Ok(())
    }

    pub(in super::super) async fn catalog(
        &mut self,
        account: u64,
        roots: &[FileId],
        scope: Scope,
    ) -> io::Result<Vec<File>> {
        let active = self.account().ok_or_else(signed_out)?;
        if active != account {
            return Err(super::changed());
        }
        self.ready()?;
        self.scan(roots, scope).await
    }

    async fn scan(&mut self, roots: &[FileId], scope: Scope) -> io::Result<Vec<File>> {
        self.verify().await?;
        let mut tree = Tree::default();
        let mut expand = HashSet::new();
        let review = matches!(scope, Scope::Review { .. });
        if let Scope::Review { existing } = &scope {
            for &id in existing {
                if !roots.contains(&id) {
                    self.ancestors(&mut tree, id, false).await?;
                }
            }
        }
        for &root in roots {
            self.ancestors(&mut tree, root, review).await?;
            if review {
                expand.insert(root);
            }
        }
        if let Scope::Browse(parent) = scope {
            self.ancestors(&mut tree, parent, true).await?;
            expand.insert(parent);
        }
        let mut required = BTreeMap::<u64, HashSet<FileId>>::new();
        for file in &tree.entries {
            let parent = file.parent.ok_or_else(incomplete)?;
            required.entry(parent.get()).or_default().insert(file.id);
        }
        let mut queue: VecDeque<_> = required.keys().copied().map(FileId::new).collect();
        let mut trees: Vec<_> = roots
            .iter()
            .copied()
            .filter(|id| expand.contains(id))
            .collect();
        if let Scope::Browse(parent) = scope {
            trees.push(parent);
        }
        let mut visited = HashSet::new();
        let mut lanes = JoinSet::new();
        let mut idle = Vec::new();
        let mut narrow = HashMap::new();
        let mut widened = Vec::new();
        let mut refused = 0;
        loop {
            if queue.is_empty() && lanes.is_empty() {
                queue.extend(std::mem::take(&mut trees));
            }
            while lanes.len() < LANES
                && let Some(parent) = queue.pop_front()
            {
                if !visited.insert(parent) {
                    widened.extend(narrow.remove(&parent).map(|files| (parent, files)));
                    continue;
                }
                if visited.len() > MAX_DIRECTORIES {
                    return Err(too_large());
                }
                self.transport.settle().await?;
                let mut client = idle.pop().unwrap_or_else(|| self.client.fork());
                lanes.spawn(async move {
                    let files = client.files(parent, MAX_PAGES).await;
                    (client, parent, files)
                });
            }
            let (parent, files) = if let Some(kept) = widened.pop() {
                kept
            } else {
                let Some(listed) = lanes.join_next().await else {
                    break;
                };
                let (client, parent, files) = listed.map_err(io::Error::other)?;
                match files {
                    Ok(files) => {
                        idle.push(client);
                        (parent, files)
                    }
                    Err(error) => {
                        let limited = error.kind == ErrorKind::RateLimited
                            || (error.kind == ErrorKind::Transport && self.ready().is_err());
                        if limited && refused < MAX_REFUSED {
                            refused += 1;
                            self.transport.settle().await?;
                            visited.remove(&parent);
                            queue.push_front(parent);
                            continue;
                        }
                        if limited {
                            self.ready()?;
                        }
                        return Err(self.failure(error));
                    }
                }
            };
            let mut children = required.remove(&parent.get()).unwrap_or_default();
            let listing = expand.contains(&parent);
            if review && !listing {
                narrow.insert(parent, files.clone());
            }
            for file in files {
                if listing && file.folder && review {
                    expand.insert(file.id);
                    queue.push_back(file.id);
                }
                if children.remove(&file.id) || (listing && (file.folder || review)) {
                    tree.insert(file)?;
                }
            }
            if !children.is_empty() {
                return Err(incomplete());
            }
        }
        self.transport.settle().await?;
        self.verify().await?;
        Ok(tree.entries)
    }
}
