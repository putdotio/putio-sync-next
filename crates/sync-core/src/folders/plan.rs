//! `plan ACCOUNT NAME` polls one configured pair against the last verified baseline.
//! A file that may match an unread local file waits for the reader.
//! Each local scan stops above 32,768 entries or 32 MiB of relative paths.
//! The local walk rejects depth 64. New names use a 1024-byte path budget including the
//! separator and terminator, and a 255-byte maximum per component.

use super::{Bindings, Catalog, Filters, Mode, Root, Seen, Settings, Stamp, local};
use crate::filenames::{Directory, Mapping};
use crate::planner::{
    Action, Baseline, Generation, Kind, Local, Observation, Plan, Receipt, Remote, Verified,
    Version,
};
use crate::profile::Unread;
use rustix::fs::FileType;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs::File;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

#[derive(Debug, Eq, PartialEq)]
pub struct PlanItem {
    pub path: PathBuf,
    pub remote: Option<u64>,
    pub action: Action,
}

#[derive(Debug)]
pub(crate) struct Poll {
    pub items: Vec<PlanItem>,
    pub dir: File,
    pub identity: Vec<u8>,
    pub baseline: Baseline,
    pub plan: Plan,
    pub local: Vec<Local>,
    pub remote: [u8; 32],
    pub mode: Mode,
    pub subfolder: Option<Subfolder>,
    pub observed: BTreeSet<u64>,
    /// Identity of the paired folder, which its saved digests belong to.
    pub scope: Vec<u8>,
    pub unread: VecDeque<Unread>,
    /// Saved digests of files that are gone.
    pub forgotten: Vec<u64>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Subfolder {
    pub root: u64,
    pub root_identity: Vec<u8>,
    pub path: PathBuf,
}

impl Subfolder {
    pub(crate) fn key(&self, dir: &File) -> io::Result<Vec<u8>> {
        Ok(serde_json::to_vec(&(self, local::directory_key(dir)?))?)
    }
}

pub(crate) struct Request<'a> {
    pub name: &'a str,
    pub revision: u64,
    pub file: Option<u64>,
    /// Look only at the folder of this file.
    pub alone: bool,
    /// Read this file when nothing is known about it.
    pub read: bool,
    pub seen: &'a Seen,
    pub saved: &'a SavedDigest<'a>,
}

/// The saved digest of one inode in a paired folder.
pub(crate) type SavedDigest<'a> = dyn Fn(&[u8], u64) -> io::Result<Option<(Stamp, Verified)>> + 'a;

#[derive(Default)]
pub(crate) struct PairHistory {
    /// Files with an unfinished request. A local copy may be its own unrecorded result.
    pub pending: BTreeSet<u64>,
    pub removed: BTreeMap<u64, Version>,
    /// New IDs that the journal has not recorded yet.
    pub successors: Vec<Successor>,
    pub known: BTreeMap<u64, (Stamp, Option<Verified>)>,
}

/// A file that put.io lists under a new ID, because somebody overwrote it.
pub(crate) struct Successor {
    pub from: u64,
    pub directory: Directory,
    pub identity: Vec<u8>,
    pub mapping: Mapping,
    pub file: Receipt,
    pub removed: bool,
}

fn incomplete() -> io::Error {
    io::Error::other("Incomplete or changed folder scan. Run plan again.")
}

fn excluded(filters: &Filters, path: &Path, directory: bool) -> bool {
    if directory {
        filters.excluded_directory(path)
    } else {
        filters.excluded(path)
    }
}

fn scan(
    dir: &File,
    only: Option<&Path>,
    filters: &Filters,
    staging: Option<&local::Staging>,
    mut stamps: Option<&mut BTreeMap<u64, Stamp>>,
) -> io::Result<BTreeMap<PathBuf, Local>> {
    let mut budget = local::Budget::default();
    let mut entries = BTreeMap::new();
    let folder = match only {
        Some(path) => local::open_folder(dir, path)?,
        None => dir.try_clone()?,
    };
    local::walk(
        &folder,
        only.unwrap_or(Path::new("")),
        filters,
        staging,
        only.is_none(),
        &mut |path, kind, stat| {
            let identity = stat.st_ino;
            if let Some(stamps) = &mut stamps
                && let Some(stamp) = Stamp::of(stat)
            {
                stamps.insert(identity, stamp);
            }
            budget.charge(path)?;
            let kind = if excluded(filters, path, kind == FileType::Directory) {
                Kind::Reserved
            } else {
                match kind {
                    FileType::Directory => Kind::Directory,
                    FileType::RegularFile => Kind::File(None),
                    _ => Kind::Reserved,
                }
            };
            let item = Local {
                name: path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .ok_or_else(incomplete)?
                    .into(),
                identity: Some(identity),
                kind,
            };
            if entries.insert(path.to_owned(), item).is_some() {
                return Err(incomplete());
            }
            Ok(())
        },
    )?;
    Ok(entries)
}

impl Bindings {
    pub(crate) fn plan(
        &self,
        profile: &Path,
        catalog: &Catalog,
        settings: &Settings,
        request: Request<'_>,
        load: impl Fn(Directory, &[u8]) -> io::Result<Baseline>,
        history: impl FnOnce(&Directory, &[u8]) -> io::Result<PairHistory>,
    ) -> io::Result<Poll> {
        let name = request.name;
        let binding = self
            .0
            .get(&catalog.account)
            .and_then(|m| m.get(name))
            .ok_or_else(incomplete)?;
        let pair = &settings.pairs[name];
        if binding.paused {
            return Err(io::Error::other("Resume this folder pair before planning."));
        }
        if !catalog.complete.contains(&pair.remote) {
            return Err(incomplete());
        }
        let inspect = || binding.inspect(&pair.local, profile);
        settings.poll(
            catalog,
            request,
            inspect,
            binding.staging.as_ref(),
            load,
            history,
        )
    }
}

impl Settings {
    fn poll(
        &self,
        catalog: &Catalog,
        request: Request<'_>,
        mut inspect: impl FnMut() -> io::Result<(Root, File)>,
        staging: Option<&local::Staging>,
        load: impl Fn(Directory, &[u8]) -> io::Result<Baseline>,
        history: impl FnOnce(&Directory, &[u8]) -> io::Result<PairHistory>,
    ) -> io::Result<Poll> {
        let Request {
            name,
            revision,
            file,
            alone,
            read,
            seen,
            saved: digest,
        } = request;
        let pair = &self.pairs[name];
        let focus = match file {
            None => pair.remote,
            Some(id) => *catalog
                .entries
                .get(&id)
                .filter(|entry| !entry.directory && entry.ancestors.contains(&pair.remote))
                .and_then(|entry| entry.ancestors.last())
                .ok_or_else(incomplete)?,
        };
        let filters = Filters::new(&self.exclude, &pair.exclude)?;
        let (root, dir) = inspect()?;
        let identity = root.key()?;
        let scope = identity.clone();
        let root = Directory {
            account: catalog.account,
            pair: name.into(),
            root_marker: root.marker.ok_or_else(incomplete)?,
            parent: pair.remote,
        };
        let history = history(&root, &identity)?;
        let mut stamps = BTreeMap::new();
        let mut unread = VecDeque::new();
        let (mut removed, successors) = match pair.mode {
            Mode::Download => (history.removed, history.successors),
            Mode::TwoWay => Default::default(),
        };
        let mut renewed = BTreeMap::<_, Vec<_>>::new();
        for next in successors {
            if next.removed {
                removed.insert(next.mapping.id, next.file.content.version);
            } else {
                renewed.entry(next.directory.parent).or_default().push(next);
            }
        }
        let only = match file {
            Some(id) if alone => {
                let folder = catalog.folder_of(pair.remote, id).ok_or_else(incomplete)?;
                if filters.excluded_directory(folder) {
                    return Err(incomplete());
                }
                Some(folder)
            }
            _ => None,
        };
        let local = scan(&dir, only, &filters, staging, Some(&mut stamps))?;
        let mut locals = BTreeMap::<_, Vec<_>>::new();
        for (path, item) in &local {
            locals
                .entry(path.parent().ok_or_else(incomplete)?)
                .or_default()
                .push(item.clone());
        }
        let mut remotes = BTreeMap::<_, Vec<_>>::new();
        let base = &catalog.directory(pair.remote)?.path;
        for (&id, node) in &catalog.entries {
            if !node.ancestors.contains(&pair.remote) {
                continue;
            }
            let path = node.path.strip_prefix(base).map_err(io::Error::other)?;
            let parent = *node.ancestors.last().ok_or_else(incomplete)?;
            if only.is_some() && parent != focus {
                continue;
            }
            let kind = if excluded(&filters, path, node.directory) {
                Kind::Reserved
            } else if node.directory {
                Kind::Directory
            } else {
                Kind::File(node.version)
            };
            remotes.entry(parent).or_default().push(Remote {
                id,
                name: path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .ok_or_else(incomplete)?
                    .into(),
                kind,
            });
        }
        let mut items = Vec::new();
        let remote = Sha256::digest(serde_json::to_vec(&remotes)?).into();
        let mut selected = None;
        let mut missing_parents = BTreeSet::new();
        let mut queue = VecDeque::from([match only {
            Some(folder) => (folder.to_owned(), Some(focus)),
            None => (PathBuf::new(), Some(pair.remote)),
        }]);
        let epoch = getrandom::u64().map_err(|_| incomplete())?;
        while let Some((prefix, parent)) = queue.pop_front() {
            let directory = Directory {
                parent: parent.unwrap_or_default(),
                ..root.clone()
            };
            let (handle, key, subfolder) = if prefix.as_os_str().is_empty() {
                (Some(dir.try_clone()?), identity.clone(), None)
            } else if pair.mode == Mode::Download
                && parent.is_some()
                && (only.is_some()
                    || local
                        .get(&prefix)
                        .is_some_and(|item| item.kind == Kind::Directory))
            {
                let handle = if parent == Some(focus) {
                    local::destination_parent(&dir, &prefix)?
                } else {
                    local::descendant(&dir, &prefix)?
                };
                if only.is_none() && Some(handle.metadata()?.ino()) != local[&prefix].identity {
                    return Err(incomplete());
                }
                let folder = Subfolder {
                    root: pair.remote,
                    root_identity: identity.clone(),
                    path: prefix.clone(),
                };
                let key = folder.key(&handle)?;
                (Some(handle), key, Some(folder))
            } else {
                if !local.contains_key(&prefix) {
                    missing_parents.insert(prefix.clone());
                }
                (None, Vec::new(), None)
            };
            let mut saved = if handle.is_some() {
                load(directory.clone(), &key)?
            } else {
                Baseline::empty(directory.clone())?
            };
            for next in renewed.remove(&directory.parent).into_iter().flatten() {
                if next.directory == directory && next.identity == key {
                    saved.rebind(next.from, &next.mapping, next.file);
                }
            }
            let generation = Generation {
                directory: directory.clone(),
                revision,
                baseline: saved.revision,
                mode: pair.mode,
                local: epoch,
                remote: epoch,
            };
            let mut children = parent
                .and_then(|id| remotes.remove(&id))
                .unwrap_or_default();
            children.retain(|entry| match entry.kind {
                Kind::File(Some(version)) => removed.get(&entry.id) != Some(&version),
                _ => true,
            });
            let mut leaves = locals.remove(prefix.as_path()).unwrap_or_default();
            let mut verified_names = BTreeMap::new();
            for entry in &children {
                let candidate = match entry.kind {
                    Kind::File(Some(content))
                        if saved.names.get(entry.id).is_none()
                            && !history.pending.contains(&entry.id) =>
                    {
                        Some((entry.name.as_str(), content.size))
                    }
                    _ => None,
                };
                verified_names
                    .entry(crate::filenames::key(&entry.name))
                    .and_modify(|candidate| *candidate = None)
                    .or_insert(candidate);
            }
            let mut observations = leaves.clone();
            for (item, observed) in leaves.iter_mut().zip(&mut observations) {
                if matches!(item.kind, Kind::File(None))
                    && let Some(&Some((name, size))) =
                        verified_names.get(&crate::filenames::key(&item.name))
                    && item.name == name
                    && saved.names.reverse(&item.name).is_none()
                    && let Some(inode) = item.identity
                    && let Some(&stamp) = stamps.get(&inode)
                    && stamp.size == size
                {
                    let known = history.known.get(&inode).filter(|(at, _)| *at == stamp);
                    observed.kind = known.map_or(Kind::Unread, |(_, content)| Kind::File(*content));
                    if !matches!(observed.kind, Kind::File(Some(_))) {
                        unread.push_back(Unread {
                            path: prefix.join(&item.name),
                            inode,
                            stamp,
                        });
                    }
                    continue;
                }
                if let Some(entry) = saved.names.reverse(&item.name)
                    && let Some(old) = saved.files.get(&entry.id)
                    && item.identity == Some(old.identity)
                    && matches!(item.kind, Kind::File(_))
                {
                    let stamp = stamps.get(&old.identity).copied();
                    let known = history.known.get(&old.identity);
                    let known = known.filter(|(at, _)| Some(*at) == stamp);
                    if let Some(&(_, content)) = known {
                        item.kind = Kind::File(content);
                        observed.kind = item.kind;
                    }
                    if matches!(known, Some((_, Some(_)))) {
                        continue;
                    }
                    if pair.mode == Mode::Download && file.is_none() {
                        let listed = catalog.version(entry.id).map(|version| version.size);
                        let may_match =
                            |size| size == old.content.version.size || Some(size) == listed;
                        if let Some(stamp) = stamp.filter(|at| may_match(at.size)) {
                            unread.push_back(Unread {
                                path: prefix.join(&item.name),
                                inode: old.identity,
                                stamp,
                            });
                            if known.is_none() {
                                observed.kind = Kind::Unread;
                            }
                        }
                    } else if (known.is_none() || pair.mode == Mode::TwoWay)
                        && (!alone || file == Some(entry.id))
                    {
                        let dir = handle.as_ref().ok_or_else(incomplete)?;
                        let found = if alone && pair.mode == Mode::Download {
                            seen.recall(dir, &item.name, |inode| digest(&scope, inode))?;
                            if read {
                                seen.receipt(dir, &item.name)
                            } else {
                                seen.known(dir, &item.name)
                            }
                        } else {
                            seen.receipt(dir, &item.name)
                        };
                        let found = match found {
                            Err(_) if pair.mode == Mode::Download && file != Some(entry.id) => None,
                            found => found?,
                        };
                        if let Some(found) = found.filter(|found| found.identity == old.identity) {
                            item.kind = Kind::File(Some(found.content));
                            observed.kind = item.kind;
                        }
                    }
                }
            }
            let used = pair.local.join(&prefix).as_os_str().len() + 2;
            let mut plan = saved
                .plan(
                    &generation,
                    &Observation::Complete(generation.clone(), observations),
                    &Observation::Complete(generation.clone(), children),
                    1024usize.saturating_sub(used),
                )
                .map_err(|_| incomplete())?;
            for change in &mut plan.changes {
                if let Some(id) = change.remote
                    && removed.contains_key(&id)
                    && catalog.version(id).is_none()
                {
                    change.action = Action::Conflict;
                }
                let path = prefix.join(&change.local);
                let folder = match change.remote {
                    Some(id) => catalog
                        .entries
                        .get(&id)
                        .is_some_and(|entry| entry.directory),
                    None => local
                        .get(&path)
                        .is_some_and(|item| item.kind == Kind::Directory),
                };
                if excluded(&filters, &path, folder) {
                    continue;
                }
                if change.action == Action::Download
                    && !folder
                    && change
                        .remote
                        .is_some_and(|id| catalog.version(id).is_none())
                {
                    change.action = Action::Unlisted;
                }
                if change.action == Action::Download
                    && !folder
                    && pair.mode == Mode::Download
                    && let Some(id) = change.remote
                    && catalog.folder_of(pair.remote, id) != Some(&prefix)
                {
                    change.action = Action::FolderName;
                }
                if folder
                    && only.is_none()
                    && matches!(
                        change.action,
                        Action::Matched | Action::Download | Action::Upload
                    )
                {
                    queue.push_back((path.clone(), change.remote));
                }
                if change.action != Action::Matched {
                    items.push(PlanItem {
                        path,
                        remote: change.remote,
                        action: change.action,
                    });
                }
            }
            if parent == Some(focus) {
                if missing_parents.contains(&prefix) {
                    return Err(local::missing_parent(incomplete()));
                }
                selected = Some((
                    saved,
                    plan,
                    leaves,
                    handle.ok_or_else(incomplete)?,
                    key,
                    subfolder,
                ));
            }
        }
        if scan(&inspect()?.1, only, &filters, staging, None)? != local {
            return Err(incomplete());
        }
        inspect()?;
        items.sort_by(|a, b| (&a.path, a.remote).cmp(&(&b.path, b.remote)));
        let observed: BTreeSet<_> = local.values().filter_map(|item| item.identity).collect();
        let known = history.known.keys().copied();
        let forgotten = known.filter(|inode| !observed.contains(inode)).collect();
        let (baseline, plan, local, dir, identity, subfolder) = selected.ok_or_else(incomplete)?;
        Ok(Poll {
            items,
            dir,
            identity,
            baseline,
            plan,
            local,
            remote,
            mode: pair.mode,
            subfolder,
            observed,
            scope,
            unread,
            forgotten,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::folders::{Entry, FileId, Mode, Pair};
    use std::fs;

    #[test]
    fn late_occupant_discards_the_entire_plan_until_a_fresh_scan() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let base = dir.path().canonicalize()?;
        let profile = base.join("profile");
        let library = base.join("library");
        fs::create_dir(&profile)?;
        fs::create_dir(&library)?;
        let (mut root, handle) = Root::inspect(&library, &profile, None)?;
        root.mark(handle)?;
        let catalog = Catalog::new(
            7,
            [(2, "film"), (3, "extras")].map(|(id, name)| Entry {
                id: FileId::new(id),
                parent: FileId::ROOT,
                name: name.into(),
                directory: false,
                version: None,
            }),
        )?
        .with_complete_trees(&[FileId::ROOT])?;
        let pair = Pair {
            local: library.clone(),
            remote: 0,
            mode: Mode::Download,
            download_limit_kib: None,
            exclude: vec![],
        };
        let settings = Settings {
            pairs: BTreeMap::from([("films".into(), pair)]),
            ..Settings::default()
        };
        let inspect = || Root::inspect(&library, &profile, Some(&root));
        let mut opens = 0;
        let empty = |directory, _: &[u8]| Baseline::empty(directory);
        let no_removals = |_: &Directory, _: &[u8]| Ok(PairHistory::default());
        let seen = Seen::default();
        let request = || Request {
            seen: &seen,
            saved: &|_, _| Ok(None),
            name: "films",
            revision: 1,
            file: None,
            alone: false,
            read: true,
        };
        let result = settings.poll(
            &catalog,
            request(),
            || {
                opens += 1;
                if opens == 2 {
                    fs::write(library.join("film"), b"local edit")?;
                }
                inspect()
            },
            None,
            empty,
            no_removals,
        );
        assert_eq!(result.unwrap_err().to_string(), incomplete().to_string());
        assert_eq!(fs::read(library.join("film"))?, b"local edit");
        assert!(!library.join("extras").try_exists()?);
        assert_eq!(
            settings
                .poll(&catalog, request(), inspect, None, empty, no_removals)?
                .items,
            [
                PlanItem {
                    path: "extras".into(),
                    remote: Some(3),
                    action: Action::Unlisted
                },
                PlanItem {
                    path: "film".into(),
                    remote: Some(2),
                    action: Action::Conflict
                },
            ]
        );
        Ok(())
    }
}
