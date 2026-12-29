//! `plan ACCOUNT NAME` polls one configured pair against the last verified baseline.
//! A file that may match an unread local file waits for the reader.
//! Each local scan stops above its limit of entries and bytes of relative paths.
//! The local walk rejects depth 64, so remote items that deep are blocked. New names use a
//! 1024-byte path budget including the separator and terminator, and a 255-byte maximum per
//! component.

mod enumeration;
pub(crate) use enumeration::OriginalSurvey;
pub use enumeration::SurveyScan;

use super::catalog::Below;
use super::moves::{Arrival, Installed, Moves, View, other_case};
use super::{
    Bindings, Budget, Catalog, Filters, Limit, Mode, Root, Seen, Settings, Shared, Stamp, local,
};
use crate::filenames::{Blocked, Directory, Mapping, key};
use crate::planner::{
    Action, Baseline, Change, Generation, Kind, Local, Observation, Plan, Receipt, Remote, Side,
    Verified, Version,
};
use crate::profile::Unread;
use rustix::fs::FileType;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs::File;
use std::io;
use std::ops::Bound;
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
    /// Deleted files and cancelled updates available through `folders restore`.
    pub restorable: Vec<PlanItem>,
    /// The listed files that no rule excludes, in the order of their IDs.
    pub files: Vec<u64>,
    /// Files and updates requested through restore, by the IDs in this listing.
    pub restoring: BTreeSet<u64>,
    /// Files that the user wanted back and that already match.
    pub returned: Vec<u64>,
    /// Whether a moved file waits for the reader, which `items` cannot always show.
    pub checking: bool,
    /// Files that somebody moved here to the place that put.io lists, in the order in which their
    /// records can follow. `items` and `tracked` already use the new places.
    pub arrived: Vec<Successor>,
    pub moves: Moves,
    /// The records of the listed files in the folders where this scan found their places.
    pub tracked: BTreeMap<u64, Tracked>,
    /// Known files that the user moved here, away from their recorded place.
    pub away: BTreeMap<u64, Away>,
    /// Files here that cannot be read.
    pub unreadable: BTreeSet<PathBuf>,
    /// Files that the user deleted here, while put.io lists no checksum for them.
    pub unchecked: BTreeSet<u64>,
    /// The item with the name of each folder that got another name here.
    pub owners: BTreeMap<u64, u64>,
    /// The put.io items with one path, when files wait because of it.
    pub shared: Shared,
    pub dir: File,
    pub identity: Vec<u8>,
    pub baseline: Baseline,
    pub plan: Plan,
    pub local: Vec<Local>,
    pub remote: [u8; 32],
    pub mode: Mode,
    pub subfolder: Option<Subfolder>,
    pub observed: Observed,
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
        self.key_of(local::directory_key(dir)?)
    }

    pub(crate) fn key_of(&self, dir: Vec<u8>) -> io::Result<Vec<u8>> {
        Ok(serde_json::to_vec(&(self, dir))?)
    }
}

/// What one folder remembers about a file. Another folder can have had the same place later, so the
/// last download of a file can belong elsewhere.
#[derive(Clone, Debug)]
pub(crate) struct Tracked {
    pub directory: Directory,
    pub identity: Vec<u8>,
    pub subfolder: Option<Subfolder>,
    pub mapping: Mapping,
    pub file: Receipt,
    /// Its recorded path, if anything has that name here.
    pub here: Option<PathBuf>,
}

#[derive(Debug)]
pub(crate) struct Away {
    pub path: PathBuf,
    pub file: Receipt,
}

/// Every local item, and what is known about its content.
#[derive(Debug, Default)]
pub(crate) struct Observed {
    items: BTreeSet<u64>,
    /// The size of each file.
    sizes: BTreeMap<u64, u64>,
    /// The files that Sync downloaded and that still have their names.
    owners: BTreeMap<u64, u64>,
    /// What is known about unchanged files. `None` stands for a file that cannot be read.
    contents: BTreeMap<u64, Option<Verified>>,
}

/// Whether the user deleted this missing folder, or one above it. It stays deleted with everything
/// that put.io keeps in it. `known` are the folders that ever got a download.
fn deleted_folder(
    folder: &Path,
    known: &BTreeSet<PathBuf>,
    local: &BTreeMap<PathBuf, Local>,
) -> bool {
    let missing = folder
        .ancestors()
        .take_while(|path| !path.as_os_str().is_empty() && !local.contains_key(*path));
    let Some(top) = missing.last() else {
        return false;
    };
    let mut known = known.range::<Path, _>((Bound::Included(top), Bound::Unbounded));
    known.next().is_some_and(|path| path.starts_with(top))
}

impl Observed {
    pub fn contains(&self, identity: u64) -> bool {
        self.items.contains(&identity)
    }

    /// Whether the folder pair still holds this file. The number of a deleted file can belong to
    /// another file now.
    pub fn holds(&self, id: u64, file: &Receipt) -> bool {
        let content = self.contents.get(&file.identity).copied().flatten();
        let owner = self.owners.get(&file.identity);
        self.sizes.get(&file.identity) == Some(&file.content.version.size)
            && owner.is_none_or(|owner| *owner == id)
            && content.is_none_or(|content| content == file.content)
    }

    /// Whether this file still has its recorded name.
    pub fn is_home(&self, id: u64, file: &Receipt) -> bool {
        self.owners.get(&file.identity) == Some(&id)
    }

    pub fn owner(&self, identity: u64) -> Option<u64> {
        self.owners.get(&identity).copied()
    }

    /// The bytes of the file with this inode, if they are known. It can be unreadable.
    pub fn content(&self, file: &Receipt) -> Option<Option<Verified>> {
        self.contents.get(&file.identity).copied()
    }

    /// Whether the file with this inode is known to have the saved bytes.
    pub fn is_known(&self, file: &Receipt) -> bool {
        self.content(file) == Some(Some(file.content))
    }

    /// Whether only the bytes of another file can tell if it is this one.
    fn unsure(&self, id: u64, file: &Receipt) -> bool {
        self.holds(id, file) && !self.contents.contains_key(&file.identity)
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
    pub limit: Limit,
    pub seen: &'a Seen,
    pub saved: &'a SavedDigest<'a>,
}

/// The saved digest of one inode in a paired folder.
pub(crate) type SavedDigest<'a> = dyn Fn(&[u8], u64) -> io::Result<Option<(Stamp, Verified)>> + 'a;

pub(crate) enum Cancellation {
    Cancelled,
    RolledBack,
}

#[derive(Default)]
pub(crate) struct PairHistory<'a> {
    /// Files with an unfinished request. A local copy may be its own unrecorded result.
    pub pending: BTreeSet<u64>,
    pub removed: BTreeMap<u64, Version>,
    /// New IDs that the journal has not recorded yet.
    pub successors: Vec<Successor>,
    /// What the last download of each other file left in the folder.
    pub installed: BTreeMap<u64, Installed<'a>>,
    /// Every folder that ever got a download, by its path.
    pub folders: BTreeSet<PathBuf>,
    /// Files whose listed version the user cancelled or rolled back.
    pub cancelled: BTreeMap<u64, Cancellation>,
    /// Files and updates requested through restore.
    pub restoring: BTreeSet<u64>,
    pub known: BTreeMap<u64, (Stamp, Option<Verified>)>,
}

/// A file whose record must change: put.io lists it under a new ID, because somebody overwrote it,
/// or the file has a new place under its old ID.
#[derive(Debug)]
pub(crate) struct Successor {
    pub from: u64,
    pub directory: Directory,
    pub identity: Vec<u8>,
    pub subfolder: Option<Subfolder>,
    pub mapping: Mapping,
    pub file: Receipt,
    pub removed: bool,
    /// A file that is gone, but whose record still has the new name.
    pub over: Option<u64>,
    /// Record this one together with the one before it.
    pub joined: bool,
}

fn incomplete() -> io::Error {
    io::Error::other("Incomplete or changed folder scan. Run plan again.")
}

/// How long the name of an item in this folder can be.
pub(super) fn room(root: &Path, folder: &Path) -> usize {
    let used = root.join(folder).as_os_str().len() + 2;
    match folder.components().count() + 1 {
        local::LEVELS.. => 0,
        _ => 1024usize.saturating_sub(used),
    }
}

fn excluded(filters: &Filters, path: &Path, directory: bool) -> bool {
    if directory {
        filters.excluded_directory(path)
    } else {
        filters.excluded(path)
    }
}

/// The folders whose exact name another folder beside them has here. A name belongs to the folder
/// whose files Sync put there, or else to the first one.
fn namesakes(
    catalog: &Catalog,
    listed: &[Below<'_>],
    installed: &BTreeMap<u64, Installed<'_>>,
    observed: &Observed,
) -> BTreeSet<u64> {
    let folders = listed.iter();
    let folders = folders.filter(|item| item.node.directory && !item.excluded);
    let mut folders: Vec<_> = folders
        .map(|item| (item.node.parent, item.path, item.id))
        .collect();
    folders.sort_unstable();
    let mut found = BTreeSet::new();
    for same in folders.chunk_by(|a, b| (a.0, a.1) == (b.0, b.1)) {
        let [(_, path, first), _, ..] = *same else {
            continue;
        };
        let (mut home, mut recorded) = (BTreeSet::new(), BTreeSet::new());
        for (&id, known) in installed {
            if known.folder.starts_with(path) {
                let above = catalog.above(known.parent).map(|(id, _)| id);
                let above = above.chain([known.parent]);
                match observed.is_home(id, &known.file) {
                    true => home.extend(above),
                    false => recorded.extend(above),
                }
            }
        }
        let ids = || same.iter().map(|(.., id)| *id);
        let owner = ids().find(|id| home.contains(id));
        let owner = owner.or_else(|| ids().find(|id| recorded.contains(id)));
        let owner = owner.unwrap_or(first);
        found.extend(ids().filter(|id| *id != owner));
    }
    found
}

/// The item that has the name of each folder with another name here. An item that waits itself does
/// not have it.
fn displaced(catalog: &Catalog, changes: &[Change]) -> Vec<(u64, u64)> {
    let away = changes.iter().filter_map(|change| {
        let id = change.remote.filter(|id| catalog.is_folder(*id))?;
        let path = &catalog.entries.get(&id)?.path;
        let away = path.file_name()? != change.local.as_str();
        let name = catalog.folded_name(id).filter(|_| away)?;
        (key(&change.local) != name).then_some((id, name))
    });
    let away: Vec<_> = away.collect();
    if away.is_empty() {
        return Vec::new();
    }
    let owners = changes
        .iter()
        .filter(|change| !matches!(change.action, Action::Conflict | Action::Blocked(_)));
    let owners = owners.filter_map(|change| {
        let id = change.remote?;
        let name = key(&change.local);
        (catalog.folded_name(id)? == name).then_some((name, id))
    });
    let owners: BTreeMap<_, _> = owners.collect();
    let away = away.into_iter();
    away.filter_map(|(id, name)| Some((id, *owners.get(&name)?)))
        .collect()
}

/// What a scan learns about each file by its inode: its stamp and its size.
type Found<'a> = (&'a mut BTreeMap<u64, Stamp>, &'a mut BTreeMap<u64, u64>);

fn scan(
    dir: &File,
    only: Option<&Path>,
    filters: &Filters,
    limit: Limit,
    staging: Option<&local::Staging>,
    mut found: Option<Found<'_>>,
    cancelled: impl Fn() -> bool,
) -> io::Result<BTreeMap<PathBuf, Local>> {
    let mut budget = Budget::new(limit);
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
            if cancelled() {
                return Err(io::ErrorKind::Interrupted.into());
            }
            let identity = stat.st_ino;
            if let Some((stamps, sizes)) = &mut found
                && kind == FileType::RegularFile
            {
                sizes.insert(identity, u64::try_from(stat.st_size).unwrap_or_default());
                if let Some(stamp) = Stamp::of(stat) {
                    stamps.insert(identity, stamp);
                }
            }
            super::charge(&mut budget, path)?;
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
    pub(crate) fn plan<'h>(
        &self,
        profile: &Path,
        catalog: &Catalog,
        (settings, scan): (&Settings, Option<&mut SurveyScan>),
        request: Request<'_>,
        load: impl Fn(Directory, &[u8]) -> io::Result<Baseline>,
        history: impl FnOnce(&Directory, &[u8]) -> io::Result<PairHistory<'h>>,
    ) -> io::Result<Option<Poll>> {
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
        settings.poll_with(
            catalog,
            request,
            inspect,
            (binding.staging.as_ref(), scan),
            load,
            history,
        )
    }
}

impl Below<'_> {
    fn remote(&self) -> io::Result<Remote> {
        let kind = if self.excluded {
            Kind::Reserved
        } else if self.node.directory {
            Kind::Directory
        } else {
            Kind::File(self.node.version)
        };
        Ok(Remote {
            id: self.id,
            name: self
                .path
                .file_name()
                .and_then(|s| s.to_str())
                .ok_or_else(incomplete)?
                .into(),
            kind,
        })
    }
}

impl Settings {
    /// Plan the siblings of a queued file whose parent does not exist locally. There is
    /// no directory handle or saved baseline to load for this folder.
    pub(crate) fn missing_download(
        &self,
        catalog: &Catalog,
        directory: &Directory,
        id: u64,
        revision: u64,
        history: &PairHistory<'_>,
    ) -> io::Result<(Mapping, [u8; 32])> {
        let pair = &self.pairs[&directory.pair];
        let folder = catalog.folder_of(pair.remote, id).ok_or_else(incomplete)?;
        let filters = Filters::new(&self.exclude, &pair.exclude)?;
        if !catalog.complete.contains(&pair.remote) || filters.excluded_directory(folder) {
            return Err(incomplete());
        }
        let below = catalog.below(pair.remote, directory.parent, false, &filters)?;
        let namesakes = namesakes(catalog, &below, &history.installed, &Observed::default());
        let mut children = below
            .iter()
            .map(Below::remote)
            .collect::<io::Result<Vec<_>>>()?;
        let remote = Sha256::digest(serde_json::to_vec(&BTreeMap::from([(
            directory.parent,
            &children,
        )]))?)
        .into();
        children.retain(|entry| {
            !matches!(entry.kind, Kind::File(Some(version))
                if history.removed.get(&entry.id) == Some(&version)
                    && !history.restoring.contains(&entry.id))
        });
        let saved = Baseline::empty(directory.clone())?;
        let epoch = getrandom::u64().map_err(|_| incomplete())?;
        let generation = Generation {
            directory: directory.clone(),
            revision,
            baseline: saved.revision,
            mode: pair.mode,
            local: epoch,
            remote: epoch,
        };
        let plan = saved
            .plan_without(
                &namesakes,
                &generation,
                &Observation::Complete(generation.clone(), Vec::new()),
                &Observation::Complete(generation.clone(), children),
                room(&pair.local, folder),
            )
            .map_err(|_| incomplete())?;
        let mapping = plan.proposed.get(id).ok_or_else(incomplete)?;
        if filters.excluded(&folder.join(&mapping.local))
            || !plan.changes.iter().any(|change| {
                change.remote == Some(id)
                    && change.local == mapping.local
                    && change.action == Action::Download
            })
        {
            return Err(incomplete());
        }
        Ok((mapping.clone(), remote))
    }

    pub(super) fn poll<'h>(
        &self,
        catalog: &Catalog,
        request: Request<'_>,
        inspect: impl FnMut() -> io::Result<(Root, File)>,
        staging: Option<&local::Staging>,
        load: impl Fn(Directory, &[u8]) -> io::Result<Baseline>,
        history: impl FnOnce(&Directory, &[u8]) -> io::Result<PairHistory<'h>>,
    ) -> io::Result<Poll> {
        self.poll_with(catalog, request, inspect, (staging, None), load, history)?
            .ok_or_else(incomplete)
    }

    fn poll_with<'h>(
        &self,
        catalog: &Catalog,
        request: Request<'_>,
        mut inspect: impl FnMut() -> io::Result<(Root, File)>,
        walks: (Option<&local::Staging>, Option<&mut SurveyScan>),
        load: impl Fn(Directory, &[u8]) -> io::Result<Baseline>,
        history: impl FnOnce(&Directory, &[u8]) -> io::Result<PairHistory<'h>>,
    ) -> io::Result<Option<Poll>> {
        let pair = &self.pairs[request.name];
        let Some(poll) =
            self.compare(catalog, (pair, request), &mut inspect, walks, load, history)?
        else {
            return Ok(None);
        };
        let Poll { mut items, .. } = poll;
        inspect()?;
        items.sort_by(|a, b| (&a.path, a.remote).cmp(&(&b.path, b.remote)));
        Ok(Some(Poll { items, ..poll }))
    }

    fn compare<'h>(
        &self,
        catalog: &Catalog,
        (pair, request): (&super::Pair, Request<'_>),
        mut inspect: impl FnMut() -> io::Result<(Root, File)>,
        (staging, mut background): (Option<&local::Staging>, Option<&mut SurveyScan>),
        load: impl Fn(Directory, &[u8]) -> io::Result<Baseline>,
        history: impl FnOnce(&Directory, &[u8]) -> io::Result<PairHistory<'h>>,
    ) -> io::Result<Option<Poll>> {
        let Request {
            name,
            revision,
            file,
            alone,
            read,
            limit,
            seen,
            saved: digest,
        } = request;
        let focus = match file {
            None => pair.remote,
            Some(id) => catalog
                .entries
                .get(&id)
                .filter(|entry| !entry.directory && catalog.inside(pair.remote, id))
                .and_then(|entry| entry.parent)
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
        let resumed = if let Some(worker) = background.as_deref_mut() {
            if file.is_some() || pair.mode != Mode::Download {
                return Err(incomplete());
            }
            match worker.read(
                &pair.local,
                dir.try_clone()?,
                &filters,
                limit,
                staging,
                None,
            )? {
                Some(enumeration::Complete::Read(entries)) => Some(entries),
                Some(enumeration::Complete::Checked(checked)) => {
                    if checked.scope != identity || checked.baseline.directory != root {
                        return Err(incomplete());
                    }
                    return Ok(Some(*checked));
                }
                None => return Ok(None),
            }
        } else {
            None
        };
        let history = history(&root, &identity)?;
        let (mut stamps, mut sizes) = (BTreeMap::new(), BTreeMap::new());
        let (mut unread, mut checking) = (VecDeque::new(), false);
        let (mut removed, successors) = match pair.mode {
            Mode::Download => (history.removed, history.successors),
            Mode::TwoWay => Default::default(),
        };
        let mut renewed = BTreeMap::<_, Vec<_>>::new();
        let mut busy = history.pending.clone();
        let (mut installed, mut restoring) = (history.installed, history.restoring);
        for next in successors {
            let id = next.mapping.id;
            busy.insert(id);
            if restoring.remove(&next.from) {
                restoring.insert(id);
            }
            if let Some(known) = installed.remove(&next.from) {
                installed.insert(
                    id,
                    Installed {
                        file: next.file,
                        ..known
                    },
                );
            }
            if next.removed {
                removed.insert(id, next.file.content.version);
            } else {
                renewed.entry(next.directory.parent).or_default().push(next);
            }
        }
        let remembered = |id: u64, version: Version| {
            removed.get(&id) == Some(&version) && !restoring.contains(&id)
        };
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
        let local = if let Some(entries) = resumed {
            stamps = entries.stamps;
            sizes = entries.sizes;
            entries.local
        } else {
            scan(
                &dir,
                only,
                &filters,
                limit,
                staging,
                Some((&mut stamps, &mut sizes)),
                || false,
            )?
        };
        let current = history.known.iter();
        let current = current.filter(|(inode, (at, _))| stamps.get(inode) == Some(at));
        let mut observed = Observed {
            items: local.values().filter_map(|item| item.identity).collect(),
            sizes,
            owners: installed
                .iter()
                .filter(|(_, known)| {
                    let item = local.get(&known.path());
                    item.is_some_and(|item| item.identity == Some(known.file.identity))
                })
                .map(|(&id, known)| (known.file.identity, id))
                .collect(),
            contents: current
                .map(|(&inode, &(_, content))| (inode, content))
                .collect(),
        };
        let top = if only.is_some() { focus } else { pair.remote };
        let below = catalog.below(pair.remote, top, only.is_none(), &filters)?;
        let namesakes = match pair.mode {
            Mode::Download => namesakes(catalog, &below, &installed, &observed),
            Mode::TwoWay => BTreeSet::new(),
        };
        let places = local.iter();
        let places: BTreeMap<_, _> = places
            .filter(|(_, item)| matches!(item.kind, Kind::File(_)))
            .filter_map(|(path, item)| Some((item.identity?, path)))
            .collect();
        let mut arrivals = BTreeMap::<_, Vec<(usize, Arrival<'_>)>>::new();
        let mut leaving = BTreeMap::<_, Vec<(u64, Receipt)>>::new();
        let mut moves = Moves::default();
        if pair.mode == Mode::Download && file.is_none() {
            let view = View {
                catalog,
                root: pair.remote,
                base: &pair.local,
                installed: &installed,
                local: &local,
                places: &places,
                observed: &observed,
                busy: &busy,
                namesakes: &namesakes,
                stamps: &stamps,
                filters: &filters,
            };
            let found = view.arrivals();
            moves = view.moves(&found.iter().map(|next| next.id).collect());
            for (at, next) in found.into_iter().enumerate() {
                observed.owners.insert(next.file.identity, next.id);
                for id in [Some(next.id), next.over].into_iter().flatten() {
                    let known = installed[&id];
                    let files = leaving.entry(known.folder).or_default();
                    files.push((id, known.file));
                }
                arrivals.entry(next.parent).or_default().push((at, next));
            }
        }
        let left = installed.iter().filter(|(id, known)| {
            !observed.is_home(**id, &known.file) && observed.holds(**id, &known.file)
        });
        let left: Vec<_> = left.collect();
        let inodes: BTreeSet<_> = left.iter().map(|(_, known)| known.file.identity).collect();
        let found = local.iter().filter(|_| !inodes.is_empty());
        let found = found.filter_map(|(path, item)| Some((item.identity?, path)));
        let found: BTreeMap<_, _> = found.filter(|(id, _)| inodes.contains(id)).collect();
        let away = left.into_iter().filter_map(|(&id, known)| {
            let path = (*found.get(&known.file.identity)?).clone();
            let file = known.file;
            Some((id, Away { path, file }))
        });
        let mut away: BTreeMap<_, _> = away.collect();
        let mut arrived = Vec::new();
        let mut locals = BTreeMap::<_, Vec<_>>::new();
        for (path, item) in &local {
            locals
                .entry(path.parent().ok_or_else(incomplete)?)
                .or_default()
                .push(item.clone());
        }
        let mut remotes = BTreeMap::<_, Vec<_>>::new();
        let (mut listed, mut missing) = (BTreeSet::new(), Vec::new());
        let mut files = Vec::new();
        for item in below {
            let (path, node) = (item.path, item.node);
            let parent = node.parent.ok_or_else(incomplete)?;
            if node.directory {
                listed.insert(path);
                if !item.excluded && !local.contains_key(path) {
                    missing.push((item.id, path));
                }
            } else if !item.excluded {
                files.push(item.id);
            }
            remotes.entry(parent).or_default().push(item.remote()?);
        }
        if pair.mode == Mode::Download && file.is_none() {
            let folders = other_case(missing, &listed, &local);
            moves.kept.retain(|kept| {
                !folders.iter().any(|folder| {
                    kept.path.starts_with(&folder.path) && kept.listed.starts_with(&folder.listed)
                })
            });
            moves.kept.splice(0..0, folders);
        }
        let mut items = Vec::new();
        let (mut restorable, mut returned) = (Vec::new(), Vec::new());
        let (mut tracked, mut unchecked) = (BTreeMap::new(), BTreeSet::new());
        let mut owners = BTreeMap::new();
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
            for (id, file) in leaving.get(prefix.as_path()).into_iter().flatten() {
                if saved.files.get(id) == Some(file) {
                    saved.files.remove(id);
                    saved.names.forget(*id);
                }
            }
            for (at, next) in arrivals.remove(&directory.parent).into_iter().flatten() {
                if handle.is_some()
                    && next.folder == prefix
                    && saved.rebind(next.id, &next.mapping, next.file)
                {
                    let next = Successor {
                        from: next.id,
                        directory: directory.clone(),
                        identity: key.clone(),
                        subfolder: subfolder.clone(),
                        mapping: next.mapping,
                        file: next.file,
                        removed: false,
                        over: next.over,
                        joined: next.joined,
                    };
                    arrived.push((at, next));
                }
            }
            for next in renewed.remove(&directory.parent).into_iter().flatten() {
                if next.directory == directory && next.identity == key {
                    saved.rebind(next.from, &next.mapping, next.file);
                }
            }
            if subfolder.is_some()
                && !away.is_empty()
                && let Some(folder) = &handle
            {
                for (id, file) in &saved.files {
                    let version = catalog.version(*id);
                    if away.contains_key(id)
                        && !moves.staying.contains(id)
                        && catalog.lists(directory.parent, *id)
                        && version.is_some_and(|version| version != file.content.version)
                        && let Some(stamp) = stamps.get(&file.identity)
                        && local::born_after(folder, stamp)
                    {
                        // The file left with the deleted folder and belongs to the user now.
                        away.remove(id);
                        observed.sizes.remove(&file.identity);
                    }
                }
            }
            let folder_deleted = handle.is_none()
                && pair.mode == Mode::Download
                && deleted_folder(&prefix, &history.folders, &local);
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
            let mut leaves = locals.remove(prefix.as_path()).unwrap_or_default();
            if !removed.is_empty() {
                let mut names = BTreeMap::<_, usize>::new();
                for entry in &children {
                    *names.entry(entry.name.as_str()).or_default() += 1;
                }
                let files = leaves
                    .iter()
                    .filter(|item| matches!(item.kind, Kind::File(_)))
                    .filter(|item| names.get(item.name.as_str()) == Some(&1))
                    .filter(|item| saved.names.reverse(&item.name).is_none());
                let occupied: BTreeSet<_> = files.map(|item| item.name.as_str()).collect();
                children.retain(|entry| match entry.kind {
                    Kind::File(Some(version))
                        if remembered(entry.id, version)
                            && !saved.files.contains_key(&entry.id) =>
                    {
                        let occupied = occupied.contains(entry.name.as_str());
                        if !occupied && only.is_none() {
                            restorable.push(PlanItem {
                                path: prefix.join(&entry.name),
                                remote: Some(entry.id),
                                action: Action::ReviewMissing(Side::Local),
                            });
                        }
                        occupied
                    }
                    _ => true,
                });
            }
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
            if pair.mode == Mode::Download {
                let mut known = BTreeMap::<_, Vec<_>>::new();
                for (&id, file) in &saved.files {
                    known.entry(file.identity).or_default().push((id, file));
                }
                for item in &mut observations {
                    let Some(files) = item.identity.and_then(|id| known.get(&id)) else {
                        continue;
                    };
                    if saved.is_at_home(item) {
                        continue;
                    }
                    let unsure = files.iter().any(|(id, file)| observed.unsure(*id, file));
                    if file.is_none()
                        && unsure
                        && let Some(inode) = item.identity
                        && let Some(&stamp) = stamps.get(&inode)
                    {
                        unread.push_back(Unread {
                            path: prefix.join(&item.name),
                            inode,
                            stamp,
                        });
                        checking = true;
                        (item.kind, item.identity) = (Kind::Unread, None);
                    } else if !files.iter().any(|(id, file)| observed.holds(*id, file)) {
                        item.identity = None;
                    }
                }
            }
            let room = room(&pair.local, &prefix);
            let mut plan = saved
                .plan_without(
                    &namesakes,
                    &generation,
                    &Observation::Complete(generation.clone(), observations),
                    &Observation::Complete(generation.clone(), children),
                    room,
                )
                .map_err(|_| incomplete())?;
            owners.extend(displaced(catalog, &plan.changes));
            for change in &mut plan.changes {
                let record = change
                    .remote
                    .and_then(|id| Some((id, *saved.files.get(&id)?, saved.names.get(id)?)));
                if let Some(id) = change.remote
                    && removed.contains_key(&id)
                    && !restoring.contains(&id)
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
                if let Some(id) = change.remote
                    && pair.mode == Mode::Download
                {
                    let restoring = restoring.contains(&id);
                    let last = record.map(|(_, file, _)| file);
                    // The user moved this file, so a survey offers nothing in another folder.
                    let moved = away.contains_key(&id) && !catalog.lists(installed[&id].parent, id);
                    let installed = installed.get(&id).map(|known| known.file);
                    let last = last.or(installed.filter(|_| !restoring));
                    let gone = record.is_none_or(|(.., mapping)| {
                        !local.contains_key(&prefix.join(&mapping.local))
                    });
                    if file.is_none()
                        && match change.action {
                            Action::Blocked(Blocked::Occupied) => true,
                            Action::Conflict
                            | Action::Download
                            | Action::ReviewMissing(Side::Local) => gone,
                            _ => false,
                        }
                        && let Some(last) = last.filter(|last| observed.unsure(id, last))
                        && let Some(path) = places.get(&last.identity)
                        && let Some(&stamp) = stamps.get(&last.identity)
                    {
                        let next = Unread {
                            path: (*path).clone(),
                            inode: last.identity,
                            stamp,
                        };
                        if !unread.contains(&next) {
                            unread.push_back(next);
                        }
                        change.action = Action::Checking;
                    }
                    let deleted_before = record.is_some() || removed.contains_key(&id);
                    if change.action == Action::Conflict
                        && catalog.version(id).is_none()
                        && deleted_before
                        && gone
                        && (record.is_some() || !local.contains_key(&path))
                    {
                        unchecked.insert(id);
                    }
                    if restoring && change.action == Action::Matched {
                        returned.push(id);
                    }
                    let elsewhere = record.is_none() && (moved || moves.staying.contains(&id));
                    if elsewhere && change.action == Action::Download && !restoring {
                        change.action = Action::Conflict;
                    }
                    let downloadable = matches!(
                        change.action,
                        Action::Download | Action::ReviewMissing(Side::Local)
                    );
                    if downloadable
                        && !restoring
                        && let Some(version) = catalog.version(id)
                    {
                        let last = record.map(|(_, file, _)| file).or(installed);
                        let known = removed.contains_key(&id) || installed.is_some();
                        let same =
                            known && last.is_some_and(|file| file.content.version == version);
                        let unwanted = folder_deleted
                            || match history.cancelled.get(&id) {
                                Some(Cancellation::Cancelled) => true,
                                Some(Cancellation::RolledBack) => gone,
                                None => false,
                            };
                        let stays = same || (unwanted && !history.pending.contains(&id));
                        if stays && gone && last.is_some_and(|file| observed.holds(id, &file)) {
                            change.action = Action::Conflict;
                        } else if stays {
                            restorable.push(PlanItem {
                                path: path.clone(),
                                remote: Some(id),
                                action: if gone {
                                    Action::ReviewMissing(Side::Local)
                                } else {
                                    Action::CancelledUpdate
                                },
                            });
                        }
                    }
                }
                if change.action != Action::Matched {
                    if let Some((id, file, mapping)) = record
                        && pair.mode == Mode::Download
                    {
                        let place = Tracked {
                            directory: directory.clone(),
                            identity: key.clone(),
                            subfolder: subfolder.clone(),
                            mapping: mapping.clone(),
                            file,
                            here: Some(prefix.join(&mapping.local))
                                .filter(|path| local.contains_key(path)),
                        };
                        tracked.insert(id, place);
                    }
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
        arrived.sort_by_key(|(at, _)| *at);
        restorable.sort_by(|a, b| (&a.path, a.remote).cmp(&(&b.path, b.remote)));
        files.sort_unstable();
        let unreadable = unread.iter();
        let unreadable =
            unreadable.filter(|file| observed.contents.get(&file.inode) == Some(&None));
        let unreadable = unreadable.map(|file| file.path.clone()).collect();
        let known = history.known.keys().copied();
        let forgotten = known.filter(|inode| !observed.contains(*inode)).collect();
        let (baseline, plan, leaves, dir, identity, subfolder) = selected.ok_or_else(incomplete)?;
        let poll = Poll {
            items,
            restorable,
            files,
            restoring,
            returned,
            checking,
            arrived: arrived.into_iter().map(|(_, next)| next).collect(),
            moves,
            tracked,
            away,
            unreadable,
            unchecked,
            owners,
            shared: Shared::new(),
            dir,
            identity,
            baseline,
            plan,
            local: leaves,
            remote,
            mode: pair.mode,
            subfolder,
            observed,
            scope,
            unread,
            forgotten,
        };
        let checked = inspect()?.1;
        let poll = if let Some(worker) = background {
            match worker.read(
                &pair.local,
                checked,
                &filters,
                limit,
                staging,
                Some((local, poll)),
            )? {
                Some(enumeration::Complete::Checked(checked)) => *checked,
                Some(enumeration::Complete::Read(_)) => return Err(incomplete()),
                None => return Ok(None),
            }
        } else {
            if scan(&checked, only, &filters, limit, staging, None, || false)? != local {
                return Err(incomplete());
            }
            poll
        };
        Ok(Some(poll))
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
            limit: crate::folders::Limits::SHIPPED.synced,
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
