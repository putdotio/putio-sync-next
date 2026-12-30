mod addition;
mod catalog;
mod config;
mod door;
mod left;
mod local;
mod moves;
mod plan;
mod seen;
mod size;
mod tally;

pub use addition::{Amount, Forbidden, Skipped, Totals, forbidden, named, place, refused_pair};
pub(crate) use addition::{
    about, folder_name, forbid, free, known, nearest, pair_name, with_pair, without_pair,
};
use addition::{check_drive, unusable};
pub(crate) use catalog::{Age, Shared};
pub use catalog::{Catalog, Entry, FileId, listed_name};
pub(crate) use config::{Accounts, accounts};
pub use config::{Filters, Mode, Pair, Settings};
pub use door::{before_open, is_waiting, poll_returned, returned};
pub(crate) use left::Left;
use local::Location;
#[cfg(test)]
pub(crate) use local::{BORN, READS, REUSED};
pub(crate) use local::{
    Outcome, Root, Staging, Stamp, Volume, capture, create_folders, descendant, destination_parent,
    directory_key, first_missing, open_folder, read_existing, receipt, volume,
};
pub use local::{
    RECONNECT, access, before_read, closed_folder, destination_was_missing, root_was_missing,
};
pub(crate) use moves::{Installed, Move, Moves};
pub use moves::{Kept, Reason, Taken, Twin};
pub(crate) use plan::{
    Cancellation, OriginalSurvey, PairHistory, Poll, Request, Subfolder, Successor,
};
pub use plan::{PlanItem, SurveyScan};
pub(crate) use seen::{Reading, Seen};
use serde::{Deserialize, Serialize};
pub use size::{Budget, Excess, Limit, Limits, grouped, local_excess};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
pub use tally::Tally;
pub(crate) use tally::tally;

const RESTORE_ACCESS: &str = "Restore write access to the folder and repeat the interrupted command. For operation commit or operation rollback, use the same request ID.";
const REPLACED_PARENT: &str = "A shared parent folder changed. Restore the original folder or remove the pair before using this location.";

#[derive(Debug)]
pub(crate) struct WriteDenied(io::Error);

impl std::fmt::Display for WriteDenied {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(RESTORE_ACCESS)
    }
}

impl std::error::Error for WriteDenied {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.0)
    }
}

pub(crate) fn write_error(errno: rustix::io::Errno) -> io::Error {
    let error = io::Error::from(errno);
    match error.kind() {
        io::ErrorKind::PermissionDenied | io::ErrorKind::ReadOnlyFilesystem => {
            io::Error::new(error.kind(), WriteDenied(error))
        }
        _ => error,
    }
}

/// Like [`refused`], for the folder that Sync could not open or change.
fn advice(error: &io::Error, folder: &Path) -> Option<String> {
    let writes = std::iter::successors(
        error.get_ref().map(|cause| cause as &dyn std::error::Error),
        |cause| cause.source(),
    )
    .any(|cause| cause.is::<WriteDenied>());
    refused(error, folder.display(), writes)
}

/// Whether macOS itself refused. The permissions are not the cause then: macOS gives them another
/// error (`EACCES`). Never on another system.
pub fn is_refused(error: &io::Error) -> bool {
    let mut cause: Option<&(dyn std::error::Error + 'static)> = Some(error);
    let causes = std::iter::from_fn(|| {
        let this = cause?;
        cause = this.source();
        Some(this)
    });
    let refusal = Some(rustix::io::Errno::PERM.raw_os_error());
    let mut numbers = causes.filter_map(|cause| cause.downcast_ref::<io::Error>()?.raw_os_error());
    cfg!(target_os = "macos") && numbers.any(|number| Some(number) == refusal)
}

/// What helps when macOS itself refuses the folder `shown`.
pub fn refused(error: &io::Error, shown: impl std::fmt::Display, writes: bool) -> Option<String> {
    let (action, advice) = if writes {
        ("change", "If it is locked in Finder, unlock it there.")
    } else {
        (
            "open",
            "If \"sync-daemon\" is in System Settings > Privacy & Security > Files & Folders, \
             allow it there.",
        )
    };
    is_refused(error).then(|| format!("macOS does not let Sync {action} {shown}. {advice}"))
}

#[test]
fn only_a_refusal_by_macos_gets_its_own_advice() {
    use rustix::io::Errno;
    let mac = cfg!(target_os = "macos");
    let wrapped = |errno: Errno| forbid(Forbidden::Profile, write_error(errno));
    for (error, expected) in [
        (io::Error::from(Errno::PERM), mac),
        (wrapped(Errno::PERM), mac),
        (io::Error::from(Errno::ACCESS), false),
        (wrapped(Errno::ACCESS), false),
        (wrapped(Errno::ROFS), false),
        (io::ErrorKind::PermissionDenied.into(), false),
    ] {
        assert_eq!(
            refused(&error, "/a", false).is_some(),
            expected,
            "{error:?}"
        );
        assert_eq!(refused(&error, "/a", true).is_some(), expected, "{error:?}");
    }
}

#[test]
fn write_errors_preserve_the_native_reason() {
    use rustix::io::Errno;
    for errno in [Errno::ACCESS, Errno::PERM, Errno::ROFS] {
        let error = write_error(errno);
        assert_eq!(error.kind(), io::Error::from(errno).kind());
        let source = std::error::Error::source(&error)
            .and_then(|source| source.downcast_ref::<io::Error>())
            .unwrap();
        assert_eq!(source.raw_os_error(), Some(errno.raw_os_error()));
    }
    for errno in [Errno::IO, Errno::NOENT] {
        assert_eq!(
            write_error(errno).raw_os_error(),
            Some(errno.raw_os_error())
        );
    }
}

pub(crate) fn nonce() -> io::Result<String> {
    let mut bytes = [0; 16];
    getrandom::fill(&mut bytes).map_err(|_| io::Error::other("Cannot generate a folder ID."))?;
    Ok(format!("{:032x}", u128::from_be_bytes(bytes)))
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct Bindings(BTreeMap<u64, BTreeMap<String, Binding>>);

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
struct Binding {
    #[cfg_attr(target_os = "linux", serde(flatten, with = "local::saved_root"))]
    root: Root,
    paused: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    staging: Option<Staging>,
}

impl Bindings {
    #[cfg(target_os = "linux")]
    pub(crate) fn confirm_serials(&self, sync: impl FnOnce() -> io::Result<()>) -> io::Result<()> {
        let mut pending = self
            .0
            .values()
            .flat_map(|pairs| pairs.values())
            .map(|binding| &binding.root.serial)
            .filter(|serial| serial.get() == local::Serial::Verified)
            .peekable();
        if pending.peek().is_some() {
            sync()?;
            for serial in pending {
                serial.set(local::Serial::Durable);
            }
        }
        Ok(())
    }

    pub(crate) fn root(&self, account: u64, name: &str) -> Option<&Root> {
        Some(&self.0.get(&account)?.get(name)?.root)
    }

    /// The folder of a pair that is not paused.
    pub(crate) fn active(&self, account: u64, name: &str) -> Option<&Root> {
        let binding = self.0.get(&account)?.get(name)?;
        (!binding.paused).then_some(&binding.root)
    }

    /// Open the folder of a pair, as long as it is still the same folder.
    pub(crate) fn open(
        &self,
        profile: &Path,
        settings: &Settings,
        account: u64,
        name: &str,
    ) -> io::Result<(Root, File)> {
        let changed = || io::Error::other("Reconnect the original folder pair before continuing.");
        let pair = settings.pairs.get(name).ok_or_else(changed)?;
        Root::inspect(
            &pair.local,
            profile,
            Some(self.active(account, name).ok_or_else(changed)?),
        )
    }

    /// The identity of every paired folder.
    pub(crate) fn scopes(&self) -> io::Result<BTreeSet<Vec<u8>>> {
        let bindings = self.0.values().flat_map(BTreeMap::values);
        bindings.map(|binding| binding.root.key()).collect()
    }
}

impl Binding {
    fn inspect(&self, local: &Path, profile: &Path) -> io::Result<(Root, File)> {
        let (root, dir) = Root::inspect(local, profile, Some(&self.root))?;
        if let Some(staging) = &self.staging {
            staging.present(&dir, &File::open(profile)?)?;
        }
        Ok((root, dir))
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct Status<E = String> {
    pub name: String,
    pub pair: Pair,
    pub remote_path: Option<PathBuf>,
    pub paused: bool,
    pub unavailable: Option<E>,
}

impl Status<io::Error> {
    pub(crate) fn display(self) -> Status {
        Status {
            name: self.name,
            pair: self.pair,
            remote_path: self.remote_path,
            paused: self.paused,
            unavailable: self.unavailable.map(|error| error.to_string()),
        }
    }
}

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Observation {
    pub pair: String,
    pub remote_id: Option<u64>,
    pub path: PathBuf,
    pub directory: bool,
    pub excluded: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Preview {
    pub settings: Settings,
    pub reviewed: BTreeSet<String>,
    pub removed: Vec<String>,
    pub observations: Vec<Observation>,
    bindings: Bindings,
    catalog: Catalog,
}

/// What a preview accepts beyond a change of one existing pair.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Change {
    Edit,
    /// The local folder of the new pair can be missing.
    Add,
    /// Local only.
    Remove,
    /// Everything that the user wrote in the settings file. A local folder can be missing.
    File,
}

pub(crate) struct ReviewPlan {
    reviewed: BTreeSet<String>,
    rebind: bool,
}

pub struct ReviewRoots {
    pub trees: Vec<FileId>,
    pub synced: Vec<FileId>,
}

impl Bindings {
    fn synced(
        &self,
        account: u64,
        previous: &Settings,
        pair: &Pair,
        moved: impl FnOnce(&Root) -> io::Result<bool>,
    ) -> io::Result<bool> {
        let mut pairs = previous.pairs.iter();
        let Some((name, old)) = pairs.find(|(_, old)| old.remote == pair.remote) else {
            return Ok(false);
        };
        if old.local == pair.local {
            return Ok(true);
        }
        self.root(account, name).map_or(Ok(false), moved)
    }
}

impl ReviewPlan {
    pub(crate) fn remote_trees(
        bindings: &Bindings,
        account: u64,
        profile: &Path,
        previous: &Settings,
        next: &Settings,
        change: Change,
    ) -> io::Result<ReviewRoots> {
        let mut trees = Vec::new();
        let mut synced = Vec::new();
        for name in Self::between(previous, next, change).reviewed {
            let pair = &next.pairs[&name];
            let id = FileId::new(pair.remote);
            trees.push(id);
            let moved = |root: &Root| match Root::inspect(&pair.local, profile, Some(root)) {
                Ok(_) => Ok(true),
                Err(error) if is_waiting(&error) => Err(named(&name, &error)),
                Err(_) => Ok(false),
            };
            if bindings.synced(account, previous, pair, moved)? {
                synced.push(id);
            }
        }
        Ok(ReviewRoots { trees, synced })
    }

    fn between(previous: &Settings, next: &Settings, change: Change) -> Self {
        let file = change == Change::File;
        let full = !file && (next == previous || next.exclude != previous.exclude);
        let mut reviewed = BTreeSet::new();
        let mut rebind = false;
        for (name, pair) in &next.pairs {
            let before = previous.pairs.get(name);
            if full || before.is_none_or(|old| old != pair && !(file && old.is_same(pair))) {
                reviewed.insert(name.clone());
            }
            if before.is_none_or(|old| old.local != pair.local || old.remote != pair.remote) {
                rebind = true;
            }
        }
        Self { reviewed, rebind }
    }
}

/// Name a changed pair of an account that is not signed in.
pub(crate) fn other_account(before: &Accounts, after: &Accounts) -> io::Error {
    let pair =
        |all: &Accounts, id, name: &str| all.get(id).and_then(|s| s.pairs.get(name)).cloned();
    let all = before.iter().chain(after);
    let mut all = all.flat_map(|(id, settings)| settings.pairs.keys().map(move |name| (id, name)));
    let changed = all.find(|(id, name)| pair(before, id, name) != pair(after, id, name));
    let name = changed.map_or(String::new(), |(_, name)| format!("{name}: "));
    io::Error::other(format!(
        "{name}Change folders only for the signed-in account."
    ))
}

fn overlap(name: &str, other: &str, side: &str) -> io::Error {
    let reason = match side {
        "remote" => Forbidden::RemoteOverlap(other.to_owned()),
        _ => Forbidden::LocalOverlap(other.to_owned()),
    };
    let text = format!("{name} overlaps {other}. Choose separate {side} folders.");
    about(name, reason, io::Error::other(text))
}

impl Bindings {
    pub(crate) fn paused(&self, directory: &crate::filenames::Directory) -> bool {
        self.0
            .get(&directory.account)
            .and_then(|pairs| pairs.get(&directory.pair))
            .is_some_and(|binding| binding.paused)
    }

    pub(crate) fn staging(
        &mut self,
        directory: &crate::filenames::Directory,
        root: &File,
        owner: &File,
    ) -> io::Result<Staging> {
        let binding = self
            .0
            .get_mut(&directory.account)
            .and_then(|pairs| pairs.get_mut(&directory.pair))
            .ok_or_else(|| io::Error::other("Verify this folder first."))?;
        let staging = match &binding.staging {
            Some(saved) => saved.next(root, owner)?,
            None => Staging::create(root, owner, &directory.root_marker)?,
        };
        binding.staging = Some(staging.clone());
        Ok(staging)
    }

    pub(crate) fn recovery_root(
        &self,
        profile: &Path,
        settings: &Settings,
        directory: &crate::filenames::Directory,
        identity: &[u8],
    ) -> io::Result<File> {
        if self.paused(directory) {
            return Err(io::Error::other(
                "Resume the folder pair before continuing.",
            ));
        }
        self.recorded_root(profile, settings, directory, identity)
    }

    /// The recorded folder of a pair, even while the pair is paused.
    pub(crate) fn recorded_root(
        &self,
        profile: &Path,
        settings: &Settings,
        directory: &crate::filenames::Directory,
        identity: &[u8],
    ) -> io::Result<File> {
        let changed = || io::Error::other("Reconnect the original folder pair before continuing.");
        let pair = settings.pairs.get(&directory.pair).ok_or_else(changed)?;
        let expected = self.root(directory.account, &directory.pair);
        let expected = expected.ok_or_else(changed)?;
        let (root, dir) = Root::inspect(&pair.local, profile, Some(expected))?;
        if pair.remote != directory.parent
            || root.key()? != identity
            || root.marker.as_ref() != Some(&directory.root_marker)
        {
            return Err(changed());
        }
        Ok(dir)
    }

    pub(crate) fn check(&self, accounts: &Accounts) -> io::Result<()> {
        for (account, settings) in accounts {
            for name in settings.pairs.keys() {
                if self
                    .0
                    .get(account)
                    .and_then(|m| m.get(name))
                    .is_none_or(|b| b.root.marker.is_none())
                {
                    return Err(io::Error::other("Missing verified folder identity."));
                }
            }
        }
        Ok(())
    }

    pub(crate) fn status(
        &self,
        profile: &Path,
        catalog: &Catalog,
        settings: &Settings,
        #[cfg(target_os = "linux")] persist: impl FnOnce() -> io::Result<()>,
    ) -> Vec<Status<io::Error>> {
        #[cfg(target_os = "linux")]
        let mut learned = false;
        let mut roots = BTreeMap::new();
        let mut statuses = Vec::new();
        for (name, pair) in &settings.pairs {
            let binding = self.0.get(&catalog.account).and_then(|m| m.get(name));
            let remote_path = catalog.display_path(pair.remote).map(Path::to_owned);
            let valid = (|| -> io::Result<()> {
                if remote_path.is_none() && catalog.unknown.get(&pair.remote) != Some(&None) {
                    return Err(absent(catalog, name, pair.remote));
                }
                let expected =
                    binding.ok_or_else(|| io::Error::other("Verify this folder first."))?;
                let (root, _dir) = expected.inspect(&pair.local, profile)?;
                #[cfg(target_os = "linux")]
                if expected.root.serial.get() != local::Serial::Durable
                    && root.serial.get() == local::Serial::Verified
                {
                    expected.root.serial.set(local::Serial::Verified);
                    learned = true;
                }
                roots.insert(name.clone(), root);
                Ok(())
            })();
            statuses.push(Status {
                name: name.clone(),
                pair: pair.clone(),
                remote_path,
                paused: binding.is_some_and(|b| b.paused),
                unavailable: valid.err(),
            });
        }
        for status in &mut statuses {
            if let Err(error) = check_overlap(&status.name, settings, &roots, catalog) {
                status.unavailable = Some(error);
            }
        }
        #[cfg(target_os = "linux")]
        if learned && let Err(error) = persist() {
            use std::io::Write;
            let _ = writeln!(
                io::stderr(),
                "Cannot save verified SMB volume serial numbers: {error}"
            );
        }
        statuses
    }

    pub(crate) fn pause(&mut self, account: u64, name: &str, paused: bool) -> io::Result<()> {
        let binding = self
            .0
            .get_mut(&account)
            .and_then(|m| m.get_mut(name))
            .ok_or_else(|| io::Error::other("Choose a configured folder pair."))?;
        binding.paused = paused;
        Ok(())
    }
}

/// put.io no longer has the folder of a pair. Sync knows a folder by its ID, so a folder that was
/// moved or renamed there is not gone, and a new one with the same name does not replace it.
pub fn gone(pair: &str, path: Option<&Path>) -> String {
    let folder = match path {
        Some(path) => format!("folder {} on put.io", path.display()),
        None => format!("put.io folder of {pair}"),
    };
    format!("The {folder} is gone. Restore it there, or run \"putio-sync remove {pair}\".")
}

/// Count one item here. A folder is an item like every other one.
fn charge(budget: &mut Budget, path: &Path) -> io::Result<()> {
    let bytes = path.as_os_str().len();
    budget.charge(bytes, false).map_err(size::too_large)
}

/// Why a listing does not have the put.io folder of a pair.
fn absent(catalog: &Catalog, name: &str, folder: u64) -> io::Error {
    let refused = catalog.unknown.get(&folder).cloned().flatten();
    io::Error::other(refused.unwrap_or_else(|| gone(name, None)))
}

fn nested(a: &Path, b: &Path) -> bool {
    a.starts_with(b) || b.starts_with(a)
}

/// macOS gives two names that differ only in capitals to one new folder.
fn folded(path: &Path) -> PathBuf {
    if cfg!(target_os = "macos") {
        crate::filenames::key(&path.to_string_lossy()).into()
    } else {
        path.to_owned()
    }
}

fn check_overlap(
    name: &str,
    settings: &Settings,
    roots: &BTreeMap<String, Root>,
    catalog: &Catalog,
) -> io::Result<()> {
    let pair = &settings.pairs[name];
    for (other, spec) in &settings.pairs {
        if other == name {
            continue;
        }
        let both = roots.get(name).zip(roots.get(other));
        if nested(&pair.local, &spec.local)
            || both.is_some_and(|(a, b)| {
                a.overlaps(b) || a.overlaps_missing(&pair.local, b, &spec.local)
            })
        {
            return Err(overlap(name, other, "local"));
        }
        if catalog.overlaps(pair.remote, spec.remote) {
            return Err(overlap(name, other, "remote"));
        }
    }
    Ok(())
}

impl Preview {
    pub fn account(&self) -> u64 {
        self.catalog.account
    }

    pub(crate) fn is_folder(&self, id: u64) -> bool {
        self.catalog.is_folder(id)
    }

    pub fn paused(&self, name: &str) -> bool {
        self.bindings
            .0
            .get(&self.catalog.account)
            .and_then(|m| m.get(name))
            .is_some_and(|b| b.paused)
    }

    pub(crate) fn inspect(
        profile: &Path,
        catalog: &Catalog,
        mut current: Accounts,
        mut next: Accounts,
        bindings: &Bindings,
        change: Change,
        limits: Limits,
    ) -> io::Result<Self> {
        let account = catalog.account;
        let previous = current.remove(&account).unwrap_or_default();
        let settings = next.remove(&account).unwrap_or_default();
        if current != next {
            return Err(other_account(&current, &next));
        }
        let plan = ReviewPlan::between(&previous, &settings, change);
        let file = change == Change::File;
        let mut roots = BTreeMap::new();
        let mut handles = BTreeMap::new();
        let mut proposed = bindings.clone();
        let mut saved = BTreeMap::new();
        let old = bindings.0.get(&account);
        let saved_pair = |name: &str| {
            old.and_then(|m| m.get(name))
                .ok_or_else(|| io::Error::other("Missing original folder identity."))
        };
        if plan.rebind {
            for (name, pair) in &previous.pairs {
                let other = |error: io::Error| {
                    if is_waiting(&error) {
                        return named(name, &error);
                    }
                    let why = advice(&error, &pair.local).unwrap_or_else(|| error.to_string());
                    let text = format!("{name}: {why}");
                    forbid(
                        Forbidden::OtherPair(name.clone(), why),
                        io::Error::other(text),
                    )
                };
                // A pair that goes away or gets other folders can have lost the old ones.
                let next = settings.pairs.get(name);
                if file && !next.is_some_and(|next| next.is_same(pair)) {
                    continue;
                }
                // The last known place is not enough for a change.
                if catalog.unknown.contains_key(&pair.remote)
                    || catalog.directory(pair.remote).is_err()
                {
                    return Err(other(absent(catalog, name, pair.remote)));
                }
                let unreviewed = next == Some(pair) && !plan.reviewed.contains(name);
                let known = &saved_pair(name)?.root;
                let root = match Root::inspect(&pair.local, profile, Some(known)) {
                    // Nothing of this pair changes, so its saved identity is compared below.
                    Err(error) if (file || unreviewed) && known.is_away(&pair.local, &error) => {
                        continue;
                    }
                    found => found.map_err(other)?.0,
                };
                roots.insert(name.clone(), root);
            }
        }
        for (name, pair) in &settings.pairs {
            if !plan.reviewed.contains(name) {
                let binding = saved_pair(name)?;
                roots
                    .entry(name.clone())
                    .or_insert_with(|| binding.root.clone());
                saved.insert(name.clone(), binding.clone());
                continue;
            }
            let listed = catalog.directory(pair.remote);
            listed.map_err(|error| if file { named(name, &error) } else { error })?;
            let existing = previous
                .pairs
                .iter()
                .find(|(_, spec)| spec.local == pair.local)
                .map(|(key, _)| saved_pair(key))
                .transpose()?;
            let (root, dir) = match existing {
                Some(binding) => binding
                    .inspect(&pair.local, profile)
                    .map(|(root, dir)| (root, Some(dir))),
                None if matches!(change, Change::Add | Change::File) => {
                    Root::expect(&pair.local, profile)
                }
                None => {
                    Root::inspect(&pair.local, profile, None).map(|(root, dir)| (root, Some(dir)))
                }
            }
            .map_err(|e| named(name, &unusable(&pair.local, e)))?;
            let mut before = previous.pairs.values();
            let downloads = |spec: &Pair| spec.local == pair.local && spec.mode == Mode::Download;
            if pair.mode == Mode::Download && !before.any(downloads) {
                let checked = match &dir {
                    Some(dir) => check_drive(dir),
                    None => check_drive(&nearest(&pair.local)?),
                };
                checked.map_err(|e| named(name, &e))?;
            }
            let mut replaced = false;
            let mut waiting = false;
            for (other, settings) in &current {
                for (key, spec) in &settings.pairs {
                    let saved = bindings.0.get(other).and_then(|m| m.get(key));
                    let location = if spec.local.starts_with(&pair.local)
                        || pair.local.starts_with(&spec.local)
                        || saved.is_some_and(|b| b.root.overlaps(&root))
                    {
                        Location::Overlap
                    } else if existing.is_some() {
                        continue;
                    } else {
                        let known = saved.map(|b| (b, profile));
                        match root.location(&pair.local, &spec.local, known) {
                            Err(error) if is_waiting(&error) => {
                                waiting = true;
                                continue;
                            }
                            result => result?,
                        }
                    };
                    match location {
                        Location::Separate => (),
                        Location::ReplacedParent => replaced = true,
                        Location::Overlap => {
                            let text =
                                format!("{name}: choose a folder separate from other accounts.");
                            let reason = Forbidden::OtherAccount;
                            return Err(about(name, reason, io::Error::other(text)));
                        }
                    }
                }
            }
            if waiting {
                return Err(door::waits(Path::new("A folder for another account")));
            }
            if replaced {
                let reason = Forbidden::Contents(REPLACED_PARENT.into());
                let text = format!("{name}: {REPLACED_PARENT}");
                return Err(about(name, reason, io::Error::other(text)));
            }
            if existing.is_none() {
                for (key, spec) in &previous.pairs {
                    let known = saved_pair(key)?;
                    let retained = settings
                        .pairs
                        .get(key)
                        .is_some_and(|p| p.local == spec.local);
                    let saved = retained.then_some((known, profile));
                    match root.location(&pair.local, &spec.local, saved)? {
                        Location::Separate => continue,
                        Location::ReplacedParent => {
                            let reason = Forbidden::OtherPair(key.clone(), REPLACED_PARENT.into());
                            let text = format!("{key}: {REPLACED_PARENT}");
                            return Err(about(name, reason, io::Error::other(text)));
                        }
                        Location::Overlap if retained => return Err(overlap(name, key, "local")),
                        Location::Overlap => (),
                    }
                    match Root::inspect(&spec.local, profile, Some(&known.root)) {
                        // This pair goes away, and so did its folder.
                        Err(error) if root_was_missing(&error) => (),
                        found => drop(found?),
                    }
                }
            }
            // A new name for the same two folders does not start a paused pair.
            let mut gone = previous.pairs.iter();
            let renamed = |(key, spec): &(&String, &Pair)| {
                !settings.pairs.contains_key(*key)
                    && (&spec.local, spec.remote) == (&pair.local, pair.remote)
            };
            let known = match previous.pairs.contains_key(name) || !file {
                true => name,
                false => gone.find(renamed).map_or(name, |(key, _)| key),
            };
            saved.insert(
                name.clone(),
                Binding {
                    paused: old.and_then(|m| m.get(known)).is_some_and(|b| b.paused),
                    staging: existing.and_then(|b| b.staging.clone()),
                    root: root.clone(),
                },
            );
            roots.insert(name.clone(), root);
            handles.insert(name.clone(), dir);
        }
        let (new, kept): (Vec<_>, Vec<_>) =
            (settings.pairs.keys()).partition(|name| plan.reviewed.contains(*name));
        for name in new.into_iter().chain(kept) {
            check_overlap(name, &settings, &roots, catalog)?;
        }
        let mut observations = Vec::new();
        for (name, dir) in &handles {
            let pair = &settings.pairs[name];
            let filters = Filters::new(&settings.exclude, &pair.exclude)?;
            let mut observe = |path: &Path, directory, remote_id, excluded| {
                observations.push(Observation {
                    pair: name.clone(),
                    remote_id,
                    path: path.to_owned(),
                    directory,
                    excluded,
                });
            };
            let moved = |root: &Root| Ok(root.check(&saved[name].root).is_ok());
            let known = bindings.synced(account, &previous, pair, moved)?;
            let budget = &mut Budget::new(if known { limits.synced } else { limits.new });
            let staging = saved[name].staging.as_ref();
            let mut visit =
                |path: &Path, kind: rustix::fs::FileType, _: &rustix::fs::Stat| -> io::Result<()> {
                    use rustix::fs::FileType;
                    if !matches!(kind, FileType::Directory | FileType::RegularFile)
                        && !filters.excluded(path)
                    {
                        let text =
                            format!("Exclude the link or special file {path:?} before previewing.");
                        let reason = Forbidden::Link(path.to_owned());
                        return Err(about(name, reason, io::Error::other(text)));
                    }
                    charge(budget, path)?;
                    let directory = kind == FileType::Directory;
                    let excluded = if directory {
                        filters.excluded_directory(path)
                    } else {
                        filters.excluded(path)
                    };
                    observe(path, directory, None, excluded);
                    Ok(())
                };
            if let Some(dir) = dir {
                local::walk(dir, Path::new(""), &filters, staging, true, &mut visit)
                    .map_err(|e| named(name, &forbid(Forbidden::Contents(e.to_string()), e)))?;
            }
            for item in catalog.below(pair.remote, pair.remote, true, &filters)? {
                if !item.hidden {
                    observe(item.path, item.node.directory, Some(item.id), item.excluded);
                }
            }
        }
        observations.sort();
        if saved.is_empty() {
            proposed.0.remove(&account);
        } else {
            proposed.0.insert(account, saved);
        }
        let removed = previous
            .pairs
            .into_keys()
            .filter(|name| !settings.pairs.contains_key(name))
            .collect();
        Ok(Self {
            settings,
            reviewed: plan.reviewed,
            removed,
            observations,
            bindings: proposed,
            catalog: catalog.clone(),
        })
    }

    /// The end of one pair. This needs neither put.io nor the drive of the pair.
    pub(crate) fn without(
        mut current: Accounts,
        bindings: &Bindings,
        account: u64,
        name: &str,
    ) -> io::Result<Self> {
        let mut settings = current.remove(&account).unwrap_or_default();
        let mut bindings = bindings.clone();
        settings.pairs.remove(name);
        if let Some(pairs) = bindings.0.get_mut(&account) {
            pairs.remove(name);
        }
        bindings.0.retain(|_, pairs| !pairs.is_empty());
        Ok(Self {
            settings,
            reviewed: BTreeSet::new(),
            removed: vec![name.to_owned()],
            observations: Vec::new(),
            bindings,
            catalog: Catalog::new(account, [])?,
        })
    }

    pub(crate) fn bind(mut self, profile: &Path) -> io::Result<Bindings> {
        let known = self.bindings.0.values().flat_map(BTreeMap::values);
        let mut known: Vec<_> = known.map(|binding| binding.root.clone()).collect();
        if let Some(pairs) = self.bindings.0.get_mut(&self.catalog.account) {
            for (name, binding) in pairs {
                if !self.reviewed.contains(name) {
                    continue;
                }
                let local = &self.settings.pairs[name].local;
                let mut claim = || {
                    if binding.root.is_new() {
                        binding.root = binding.root.create(local, profile, &known)?;
                        known.push(binding.root.clone());
                    }
                    let (current, dir) = Root::inspect(local, profile, None)?;
                    if !binding.root.matches(&current) {
                        return Err(io::Error::other("Folder changed. Preview again."));
                    }
                    binding.root = current;
                    binding.root.mark(dir)
                };
                claim().map_err(|error| {
                    crate::profile::unwritten(crate::profile::SAVE, local, error)
                })?;
            }
        }
        Ok(self.bindings)
    }
}
