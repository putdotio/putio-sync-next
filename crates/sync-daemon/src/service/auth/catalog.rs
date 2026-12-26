use super::transport::{Https, PATIENCE};
use super::{Auth, revoked, signed_out};
use putio_sdk::{ApiCode, Cause, Client, ErrorKind, File, FileId};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::io;
use std::time::Duration;
use sync_core::folders::listed_name;
use tokio::task::JoinSet;
use tokio::time::{Instant, sleep};

pub(in super::super) enum Scope {
    Status,
    Browse(FileId),
    Review { existing: Vec<FileId> },
}

const MAX_PAGES: usize = 32;
const MAX_DIRECTORIES: usize = 4096;
const LANES: usize = 8;
const MAX_BACKOFF: Duration = Duration::from_secs(15);
const MAX_ITEMS: usize = 32_768;

fn incomplete() -> io::Error {
    io::Error::other("Incomplete or changed folder tree. Refresh before confirming.")
}

fn limited(error: &putio_sdk::Error) -> bool {
    error.kind == ErrorKind::RateLimited
        || matches!(&error.cause, Some(Cause::Transport(cause)) if cause.kind() == io::ErrorKind::WouldBlock)
}

#[derive(Debug)]
struct TooLarge;

impl std::fmt::Display for TooLarge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Folder scan exceeded its limit. Select a smaller folder.")
    }
}

impl std::error::Error for TooLarge {}

fn too_large() -> io::Error {
    io::Error::other(TooLarge)
}

pub(super) fn is_too_large(error: &io::Error) -> bool {
    error
        .get_ref()
        .is_some_and(|source| source.is::<TooLarge>())
}

/// put.io has no item with the ID of a listed folder.
#[derive(Debug)]
pub(super) struct Gone {
    pub id: FileId,
    /// What to tell the user, once the folder pair is known.
    pub text: Option<String>,
}

impl std::fmt::Display for Gone {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.text {
            Some(text) => f.write_str(text),
            None => write!(f, "put.io has no folder with the ID {}.", self.id.get()),
        }
    }
}

impl std::error::Error for Gone {}

pub(in super::super) fn is_gone(error: &io::Error) -> bool {
    lost(error).is_some()
}

/// The folder that put.io does not have.
pub(super) fn lost(error: &io::Error) -> Option<FileId> {
    let source = error.get_ref()?.downcast_ref::<Gone>()?;
    Some(source.id)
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
        let listed = listed_name(file.id, &file.name, file.folder);
        let size = prefix + listed.len().max(file.name.len()) + 1;
        self.bytes += size;
        if self.entries.len() >= MAX_ITEMS || self.bytes > 32 * 1024 * 1024 {
            return Err(too_large());
        }
        self.paths.insert(file.id, size);
        self.positions.insert(file.id, self.entries.len());
        self.entries.push(file);
        Ok(())
    }
}

impl Auth {
    /// Wait for the server deadline, and longer the longer it keeps refusing.
    async fn pause(&self, since: Instant) -> io::Result<()> {
        let refused = since.elapsed();
        self.transport.settle().await?;
        sleep(refused.min(MAX_BACKOFF)).await;
        Ok(())
    }

    async fn patiently<T>(
        &mut self,
        mut call: impl AsyncFnMut(&mut Client<Https>) -> putio_sdk::Result<T>,
    ) -> putio_sdk::Result<T> {
        let since = Instant::now();
        loop {
            match call(&mut self.client).await {
                Err(error) if limited(&error) && since.elapsed() < PATIENCE => {
                    if self.pause(since).await.is_err() {
                        return Err(error);
                    }
                }
                result => return result,
            }
        }
    }

    /// Everything directly in one folder.
    pub(super) async fn level(&mut self, parent: FileId) -> io::Result<Vec<File>> {
        self.ready()?;
        let files = self.patiently(async |client| client.files(parent, MAX_PAGES).await);
        files.await.map_err(|error| self.failure(error))
    }

    async fn ancestors(
        &mut self,
        tree: &mut Tree,
        mut id: FileId,
        required: bool,
    ) -> io::Result<()> {
        let folder = id;
        let mut chain = Vec::new();
        let mut seen = HashSet::new();
        while id != FileId::ROOT && !tree.positions.contains_key(&id) {
            if tree.unavailable.contains(&id) || !seen.insert(id) || seen.len() > MAX_DIRECTORIES {
                return Err(incomplete());
            }
            let optional_root = !required && chain.is_empty();
            let file = match self.patiently(async |client| client.file(id).await).await {
                Ok(file) if file.folder => file,
                Ok(_) if optional_root => {
                    tree.unavailable.insert(id);
                    return Ok(());
                }
                Ok(_) => return Err(incomplete()),
                // A server between here and put.io can send its own 404.
                Err(error)
                    if chain.is_empty()
                        && (error.status, error.code)
                            == (Some(404), Some(ApiCode::FileNotFound)) =>
                {
                    if required {
                        return Err(io::Error::other(Gone { id, text: None }));
                    }
                    tree.unavailable.insert(id);
                    return Ok(());
                }
                // One folder must not hold up the others.
                Err(error)
                    if !required
                        && !matches!(error.status, None | Some(404))
                        && !limited(&error)
                        && !revoked(&error) =>
                {
                    let why = format!("Cannot check put.io: {error}");
                    self.unknown.push((folder, Some(why)));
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
        self.unknown.clear();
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
        let mut refused = None;
        let mut resumed = Instant::now();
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
                    let began = Instant::now();
                    let files = client.files(parent, MAX_PAGES).await;
                    (client, parent, began, files)
                });
            }
            let (parent, files) = if let Some(kept) = widened.pop() {
                kept
            } else {
                let Some(listed) = lanes.join_next().await else {
                    break;
                };
                let (client, parent, began, files) = listed.map_err(io::Error::other)?;
                match files {
                    Ok(files) => {
                        idle.push(client);
                        refused = None;
                        (parent, files)
                    }
                    Err(error) if error.kind == ErrorKind::PageLimit => return Err(too_large()),
                    Err(error) => {
                        if limited(&error) {
                            if began >= resumed {
                                let since = *refused.get_or_insert_with(Instant::now);
                                if since.elapsed() >= PATIENCE {
                                    self.ready()?;
                                    return Err(self.failure(error));
                                }
                                self.pause(since).await?;
                                resumed = Instant::now();
                            }
                            visited.remove(&parent);
                            queue.push_front(parent);
                            continue;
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
        let session = self.patiently(async |client| client.validate().await).await;
        self.confirm(session)?;
        Ok(tree.entries)
    }
}
