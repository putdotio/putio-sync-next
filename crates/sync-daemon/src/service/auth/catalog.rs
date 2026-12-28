use super::transport::{Https, PATIENCE};
use super::{Auth, revoked, signed_out};
use putio_sdk::{ApiCode, Cause, Client, ErrorKind, File, FileId};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;
use sync_client::Refusal;
use sync_core::folders::{Budget, Excess, Limit, listed_name};
use tokio::task::JoinSet;
use tokio::time::{Instant, sleep};

pub(in super::super) enum Scope {
    Status,
    Browse(FileId),
    Direct {
        pair: FileId,
    },
    Review {
        existing: Vec<FileId>,
        synced: Vec<FileId>,
    },
}

/// Items in one page.
const PAGE: usize = 1000;
/// How many folders can be above another.
const MAX_DEPTH: usize = 4096;
const LANES: usize = 8;
const MAX_BACKOFF: Duration = Duration::from_secs(15);

fn incomplete() -> io::Error {
    io::Error::other("Incomplete or changed folder tree. Refresh before confirming.")
}

fn limited(error: &putio_sdk::Error) -> bool {
    error.kind == ErrorKind::RateLimited
        || matches!(&error.cause, Some(Cause::Transport(cause)) if cause.kind() == io::ErrorKind::WouldBlock)
}

/// A folder that Sync does not list to its end.
#[derive(Clone, Debug)]
pub(in super::super) enum TooLarge {
    /// A folder to sync.
    Folder {
        id: FileId,
        path: PathBuf,
        excess: Excess,
        /// What each part of it can have as a pair of its own.
        new: Limit,
    },
    /// The folder that must hold it.
    Above { path: PathBuf, excess: Excess },
}

impl std::fmt::Display for TooLarge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Folder { path, excess, .. } => {
                write!(f, "The put.io folder {} has {excess}.", path.display())
            }
            Self::Above { path, excess } => write!(
                f,
                "The put.io folder {} has {excess} directly in it, so Sync cannot find a folder there. On put.io, move some of these items into another folder.",
                path.display()
            ),
        }
    }
}

impl std::error::Error for TooLarge {}

pub(in super::super) fn too_large(error: &io::Error) -> Option<&TooLarge> {
    error.get_ref()?.downcast_ref()
}

/// The folder to sync that is above its limit, and what to tell the user.
pub(super) fn oversized(error: &io::Error) -> Option<(FileId, Refusal)> {
    let TooLarge::Folder {
        id, path, excess, ..
    } = too_large(error)?
    else {
        return None;
    };
    let (path, excess) = (path.clone(), excess.to_string());
    Some((*id, Refusal::TooLarge { path, excess }))
}

/// Enough pages to see that a folder has more items than this.
fn pages(items: usize) -> usize {
    items / PAGE + 1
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

#[derive(Debug)]
pub(super) struct OutsidePair;

impl std::fmt::Display for OutsidePair {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("The changed folder has moved outside the folder pair.")
    }
}

impl std::error::Error for OutsidePair {}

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
}

impl Tree {
    /// Add an item below its folder. Return the length of its path, unless it is known.
    fn insert(&mut self, file: File) -> io::Result<Option<usize>> {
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
            return Ok(None);
        }
        let prefix = if parent == FileId::ROOT {
            0
        } else {
            *self.paths.get(&parent).ok_or_else(incomplete)?
        };
        let listed = listed_name(file.id, &file.name, file.folder);
        let size = prefix + listed.len().max(file.name.len()) + 1;
        self.paths.insert(file.id, size);
        self.positions.insert(file.id, self.entries.len());
        self.entries.push(file);
        Ok(Some(size))
    }

    /// Every folder above this one, from itself up.
    fn above(&self, id: FileId) -> impl Iterator<Item = &File> {
        let find = |id: FileId| self.positions.get(&id).map(|&at| &self.entries[at]);
        std::iter::successors(find(id), move |file| file.parent.and_then(find))
    }

    fn path(&self, id: FileId) -> PathBuf {
        let mut names: Vec<_> = self.above(id).collect();
        names.reverse();
        let names = names.into_iter();
        let names = names.map(|file| listed_name(file.id, &file.name, true).into_owned());
        std::iter::once("/".to_owned()).chain(names).collect()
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
    pub(super) async fn level(&mut self, parent: FileId, path: &Path) -> io::Result<Vec<File>> {
        self.ready()?;
        let most = self.transport.limits.synced.items;
        let files = self.patiently(async |client| client.files(parent, pages(most)).await);
        files.await.map_err(|error| match error.kind {
            ErrorKind::PageLimit => io::Error::other(TooLarge::Above {
                path: path.to_owned(),
                excess: Excess::Items(most),
            }),
            _ => self.failure(error),
        })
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
            if tree.unavailable.contains(&id) || !seen.insert(id) || seen.len() > MAX_DEPTH {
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
        let limits = self.transport.limits;
        let _ = super::super::LISTING.try_with(|count| count.set(Some((0, 0))));
        let direct = matches!(scope, Scope::Direct { .. });
        let mut budgets = vec![Budget::new(if direct { limits.synced } else { limits.new })];
        let mut expand = HashMap::new();
        let mut needed = HashSet::new();
        let too_large = |tree: &Tree, at, excess| {
            let id = if let Scope::Browse(parent) | Scope::Direct { pair: parent } = scope {
                parent
            } else {
                let mut above = tree.above(at).map(|file| file.id);
                above.find(|id| roots.contains(id)).unwrap_or(FileId::ROOT)
            };
            io::Error::other(TooLarge::Folder {
                id,
                path: tree.path(id),
                excess,
                new: limits.new,
            })
        };
        let review = matches!(scope, Scope::Review { .. });
        if let Scope::Review { existing, .. } = &scope {
            for &id in existing {
                if !roots.contains(&id) {
                    self.ancestors(&mut tree, id, false).await?;
                }
            }
        }
        for &root in roots {
            self.ancestors(&mut tree, root, review || direct).await?;
            if let Scope::Direct { pair } = scope {
                if pair != FileId::ROOT && !tree.above(root).any(|file| file.id == pair) {
                    return Err(io::Error::other(OutsidePair));
                }
                expand.insert(root, 0);
            } else if let Scope::Review { synced, .. } = &scope {
                let known = synced.contains(&root);
                let limit = if known { limits.synced } else { limits.new };
                expand.insert(root, budgets.len());
                budgets.push(Budget::new(limit));
                needed.extend(tree.above(root).filter_map(|file| file.parent));
            }
        }
        if let Scope::Browse(parent) = scope {
            self.ancestors(&mut tree, parent, true).await?;
            expand.insert(parent, 0);
            needed.extend(tree.above(parent).filter_map(|file| file.parent));
        }
        let mut required = BTreeMap::<u64, HashSet<FileId>>::new();
        for file in &tree.entries {
            let parent = file.parent.ok_or_else(incomplete)?;
            if direct && !expand.contains_key(&parent) {
                continue;
            }
            required.entry(parent.get()).or_default().insert(file.id);
        }
        let mut queue: VecDeque<_> = required.keys().copied().map(FileId::new).collect();
        let mut trees: Vec<_> = roots
            .iter()
            .copied()
            .filter(|id| expand.contains_key(id))
            .collect();
        if let Scope::Browse(parent) = scope {
            trees.push(parent);
        }
        let mut visited = HashSet::new();
        let mut lanes = JoinSet::new();
        let mut idle = Vec::new();
        let mut narrow = HashMap::new();
        let mut widened = Vec::new();
        let mut unlisted = HashMap::new();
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
                self.transport.settle().await?;
                let mut client = idle.pop().unwrap_or_else(|| self.client.fork());
                let own = expand.get(&parent).map(|&at: &usize| budgets[at].limit);
                let pages = pages(own.unwrap_or(limits.synced).items);
                lanes.spawn(async move {
                    let began = Instant::now();
                    let files = client.files(parent, pages).await;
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
                    Err(error) if error.kind == ErrorKind::PageLimit => {
                        if let Some(&at) = expand.get(&parent) {
                            let excess = Excess::Items(budgets[at].limit.items);
                            return Err(too_large(&tree, parent, excess));
                        }
                        if needed.contains(&parent) {
                            return Err(io::Error::other(TooLarge::Above {
                                path: tree.path(parent),
                                excess: Excess::Items(limits.synced.items),
                            }));
                        }
                        // It holds only other pairs. Their own checks say this.
                        visited.remove(&parent);
                        required.remove(&parent.get());
                        continue;
                    }
                    Err(error)
                        if matches!(scope, Scope::Status)
                            && parent != FileId::ROOT
                            && matches!(error.status, Some(403 | 500..=599))
                            && error.code != Some(ApiCode::InvalidScope)
                            && !revoked(&error)
                            && !limited(&error) =>
                    {
                        unlisted.insert(parent, format!("Cannot check put.io: {error}"));
                        continue;
                    }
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
            let listing = expand.get(&parent).copied();
            if review && listing.is_none() {
                narrow.insert(parent, files.clone());
            }
            for file in files {
                let wanted = children.remove(&file.id);
                let folder = file.folder && (review || direct);
                let Some(at) = listing.filter(|_| file.folder || review || direct) else {
                    if wanted {
                        tree.insert(file)?;
                    }
                    continue;
                };
                if folder && review {
                    expand.insert(file.id, at);
                    queue.push_back(file.id);
                }
                if let Some(path) = tree.insert(file)?
                    && let Err(excess) = budgets[at].charge(path, folder)
                {
                    return Err(too_large(&tree, parent, excess));
                }
            }
            if let Some(at) = listing {
                let _ =
                    super::super::LISTING.try_with(|count| count.set(Some(budgets[at].counts())));
            }
            if !children.is_empty() {
                return Err(incomplete());
            }
        }
        // Keep paths from metadata for overlap checks. Only a full listing can
        // clear the uncertainty and supply a tree for downloads.
        if !unlisted.is_empty() {
            for &root in roots {
                let mut parents = tree.above(root).filter_map(|file| file.parent);
                if let Some(why) = parents.find_map(|id| unlisted.get(&id)) {
                    self.unknown.push((root, Some(why.clone())));
                }
            }
        }
        self.transport.settle().await?;
        let session = self.patiently(async |client| client.validate().await).await;
        self.confirm(session)?;
        Ok(tree.entries)
    }
}
