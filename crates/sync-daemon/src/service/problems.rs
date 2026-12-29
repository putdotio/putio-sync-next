//! The list of what holds files back, and the state of each folder pair. The warning line and the
//! counts of a status come from the same list.

use super::auth::{Owner, TooLarge};
use super::downloads::{Backoff, Downloads, Pair};
use super::folders::{PAGE, page};
use std::collections::BTreeMap;
use std::io;
use std::path::Path;
use std::time::{Duration, Instant, SystemTime};
use sync_client::{Command, Files, Mode, Problem, Reason, Snapshot, State};
use sync_core::filenames::same_text;
use sync_core::folders::{self, Excess, Kept, RECONNECT, Reason as Cause, Taken, Twin};
use sync_core::profile::{EditedVersion, Profile};

const ASKED: &str = "put.io asked for a pause of";
const LOOKING: &str = "Looking for changes on put.io.";

pub(super) fn problem(reason: Reason, text: String) -> Problem {
    Problem {
        pair: None,
        path: None,
        remote: None,
        reason,
        files: 0,
        text,
        again: None,
    }
}

pub(super) fn read_only(kind: io::ErrorKind) -> bool {
    use io::ErrorKind::{PermissionDenied, ReadOnlyFilesystem};
    matches!(kind, PermissionDenied | ReadOnlyFilesystem)
}

/// The paired folder is not where it was, or another folder has its place.
pub(super) fn missing_folder(local: &Path) -> String {
    let local = local.display();
    format!(
        "Sync cannot find the folder that it knows at {local}. Reconnect its drive, or put the original folder back."
    )
}

/// Why Sync cannot use a paired folder that is there. `None` when access is not the reason.
pub(super) fn denied(local: &Path) -> Option<(Reason, String)> {
    let error = folders::access(local).err()?;
    if folders::is_waiting(&error) {
        return Some((Reason::Unreadable, error.to_string()));
    }
    let shown = local.display();
    read_only(error.kind()).then(|| match std::fs::read_dir(local) {
        Err(_) => (
            Reason::Unreadable,
            folders::refused(&error, &shown, false)
                .unwrap_or_else(|| format!("Sync cannot open {shown}. Restore access to it.")),
        ),
        Ok(_) => (
            Reason::ReadOnly,
            folders::refused(&error, &shown, true).unwrap_or_else(|| {
                format!("Sync cannot write to {shown}. Restore write access to it.")
            }),
        ),
    })
}

const STAYS: &str = "Files that are here stay, but no new files arrive.";

/// A synced folder grew above its limit on put.io. Files here count too, also those that put.io no
/// longer has, so the user moves things out on both sides.
pub(super) fn large_on_putio(name: &str, found: &TooLarge) -> String {
    let (path, excess, new) = match found {
        TooLarge::Folder {
            path, excess, new, ..
        } => (path, excess, new),
        TooLarge::Above { path, excess } => {
            return format!(
                "The put.io folder {} has {excess} directly in it, so Sync cannot find this folder there. {STAYS} On put.io, move some of these items into another folder. Then Sync continues by itself.",
                path.display()
            );
        }
    };
    let what = match excess {
        Excess::Items(_) | Excess::Paths(_) => "items",
        Excess::Folders(_) => "folders",
    };
    let step = if path.parent().is_some() {
        format!(
            "Move {what} out of it, on put.io and here. Then Sync continues by itself. To sync what you moved, add the new folder. It must fit the limits of \"putio-sync add\"."
        )
    } else {
        // Nothing is outside of the whole account.
        let (items, folders) = (folders::grouped(new.items), folders::grouped(new.folders));
        format!(
            "You can sync its folders one by one, but files directly in / then stop syncing. First divide any folder with more than {items} items on either side or {folders} folders on put.io. Divide it the same way on put.io and here to avoid downloading files again. Then run \"putio-sync remove {name}\" and add each folder at the place that it has here. Files that you deleted here can come back."
        )
    };
    format!(
        "The put.io folder {} has {excess}, so Sync stopped it. {STAYS} {step}",
        path.display()
    )
}

/// The same for the local folder.
pub(super) fn large_here(local: &Path, excess: Excess) -> String {
    let local = local.display();
    format!(
        "There are {excess} in {local}, your own files included, so Sync stopped this folder. {STAYS} Move files that are not on put.io out of it. Then Sync continues by itself."
    )
}

/// What put.io asked for when it refused more requests.
pub(super) fn asked(wait: Duration) -> String {
    let minutes = wait.as_secs().div_ceil(60).max(1);
    format!("{ASKED} {minutes} min.")
}

/// A problem of a whole folder pair.
pub(super) fn trouble(action: &str, reason: Reason, error: &io::Error) -> Problem {
    let text = format!("Cannot {action}: {error}");
    eprintln!("{text}");
    problem(reason, text)
}

fn clock(at: Instant) -> SystemTime {
    SystemTime::now() + at.saturating_duration_since(Instant::now())
}

/// Why a file waits when put.io has other items with its path.
fn same_path(listed: &Path, others: &[Twin]) -> String {
    let path = listed.display();
    let folders = others.iter().filter(|other| other.folder).count();
    let files = 1 + others.len() - folders;
    let own = path.to_string();
    let named = |other: &&Twin| !same_text(&own, &other.listed.to_string_lossy());
    let items = if let Some(other) = others.iter().find(named) {
        let kind = if other.folder { "folder" } else { "file" };
        let more = match others.len() - 1 {
            0 => String::new(),
            more => format!(" (and {more} more)"),
        };
        let other = other.listed.display();
        format!("The file {path} and the {kind} {other}{more} on put.io need the same name here")
    } else {
        let files_text = if files == 1 {
            "a file"
        } else {
            "several files"
        };
        let folders_text = match folders {
            0 => "",
            1 => " and a folder",
            _ => " and several folders",
        };
        format!("put.io has {files_text}{folders_text} with the path {path}")
    };
    let folder = if folders == 1 {
        "the folder"
    } else {
        "the folders"
    };
    let rename = match (files, folders) {
        (_, 0) => "all but one".to_owned(),
        (1, _) => folder.to_owned(),
        _ => format!("{folder} and all but one of the files"),
    };
    format!(
        "{items}, and Sync cannot tell which one replaces the file here. On put.io, rename {rename}."
    )
}

fn folder_name(listed: &Path, taken: &Taken) -> String {
    let path = listed.display();
    let why = match taken {
        Taken::Never => String::new(),
        Taken::Here => ", because another file or folder here has it or had it".into(),
        Taken::By(other)
            if other.folder && same_text(&path.to_string(), &other.listed.to_string_lossy()) =>
        {
            return format!(
                "put.io has several folders with the path {path}. On put.io, rename all but one."
            );
        }
        Taken::By(other) => {
            let kind = if other.folder { "folder" } else { "file" };
            format!(
                ", because the {kind} {} on put.io has it",
                other.listed.display()
            )
        }
    };
    format!("The folder {path} cannot have that name here{why}. On put.io, rename the folder.")
}

/// Why the last survey left something alone, and what the user can do.
pub(super) fn explain(pair: &str, kept: &Kept) -> Problem {
    let (path, listed) = (kept.path.display(), kept.listed.display());
    let (reason, text) = match &kept.reason {
        Cause::Edited => (
            Reason::Edited,
            format!("You changed {path}, so Sync leaves it there. On put.io it is now {listed}."),
        ),
        Cause::NameTaken => (
            Reason::NameTaken,
            format!(
                "Sync cannot move {path} to {listed}, because another item has that name. Rename or move that item."
            ),
        ),
        Cause::FolderTaken => (
            Reason::FolderTaken,
            if kept.path == kept.listed {
                format!(
                    "An item here has the name of the folder {path}. Rename that item here, or the folder on put.io itself."
                )
            } else {
                format!(
                    "Sync cannot move {path} to {listed}, because an item here has the name of that folder, perhaps with other capital letters. Rename that item here, or the folder on put.io itself."
                )
            },
        ),
        Cause::FolderCase => {
            let [here, name] = [&kept.path, &kept.listed]
                .map(|path| path.file_name().unwrap_or_default().to_string_lossy());
            let text = if same_text(&here, &name) {
                format!(
                    "The folder {path} has the same name on put.io, but its accents are stored differently. Rename the folder here to another name, and then to {name}. Until then, its files get no new versions."
                )
            } else {
                format!(
                    "The folder {path} has the name {name} on put.io. Rename it here to {name}. Until then, its files get no new versions."
                )
            };
            (Reason::FolderCase, text)
        }
        Cause::Linked => (
            Reason::Linked,
            if kept.path == kept.listed {
                format!(
                    "{path} has a second name (hard link) on this drive, so Sync cannot check or update it. Delete the other name."
                )
            } else {
                format!(
                    "Sync cannot move {path} to {listed}, because the file has a second name (hard link) on this drive. Delete the other name."
                )
            },
        ),
        Cause::Elsewhere => (
            Reason::MovedHere,
            format!(
                "{path} has another place on put.io now: {listed}. Sync leaves a file that was moved here where it is."
            ),
        ),
        Cause::FolderRemoved => (
            Reason::FolderRemoved,
            format!(
                "{path} is now {listed} on put.io. You removed that folder here, so Sync leaves the file where it is."
            ),
        ),
        Cause::Unusable => (
            Reason::Unusable,
            if kept.path == kept.listed {
                format!(
                    "This computer cannot use the name {path} or such a long path. On put.io, choose another name."
                )
            } else {
                format!(
                    "Sync cannot move {path} to {listed}, because this computer cannot use that name or such a long path. On put.io, choose another name."
                )
            },
        ),
        Cause::Failed(error) => (
            Reason::CannotMove,
            format!("Sync cannot move {path} to {listed}. {error}"),
        ),
        Cause::Conflict => (
            Reason::Conflict,
            format!(
                "Another item here has the name {path}, so Sync did not download the file from put.io. Rename or move that item."
            ),
        ),
        Cause::CancelledUpdate => (
            Reason::CancelledUpdate,
            format!(
                "You cancelled the update to {path}. Sync kept the previous version. To download the update, run \"putio-sync folders restore {pair} {}\".",
                kept.remote.unwrap_or_default()
            ),
        ),
        Cause::Changed => (
            Reason::Edited,
            format!(
                "You changed or replaced {path}, so Sync keeps your version. put.io has a new one. To get it, rename or move your copy."
            ),
        ),
        Cause::OwnVersion => (
            Reason::OwnVersion,
            format!(
                "You changed or replaced {path}, so Sync keeps your version. put.io still has the one from before. To get that one too, rename or move your copy. When \"putio-sync plan {pair}\" lists {path} as deleted, run \"putio-sync folders restore {pair} {}\".",
                kept.remote.unwrap_or_default()
            ),
        ),
        Cause::Moved => (
            Reason::MovedHere,
            format!(
                "You moved a file to {path}, and put.io has a new version of it. Sync does not update a file that was moved here. To get the new version, move yours back to {listed} or delete it."
            ),
        ),
        Cause::MovedFolder => (
            Reason::MovedHere,
            format!(
                "You moved or renamed {path} or a folder above it here, and put.io has a new version of the file. To get it, move the folder back to {}, or create that folder again.",
                kept.listed.parent().unwrap_or(&kept.listed).display()
            ),
        ),
        Cause::Unreadable => (
            Reason::Unreadable,
            format!(
                "Sync cannot read {path}, so it cannot compare the file with put.io. Restore read access to it."
            ),
        ),
        Cause::DeletedUnlisted => (
            Reason::DeletedNoChecksum,
            format!(
                "You deleted {path} here, and put.io has no checksum for it now. Once put.io has one, Sync downloads the file only if it is a new version."
            ),
        ),
        Cause::Unclear => (
            Reason::Unclear,
            format!(
                "Sync cannot tell yet why {path} is not here. It compares the folders again at the next check."
            ),
        ),
        Cause::FolderName(taken) => (Reason::FolderName, folder_name(&kept.listed, taken)),
        Cause::SamePath(others) if !others.is_empty() => {
            (Reason::SamePath, same_path(&kept.listed, others))
        }
        Cause::SamePath(_) => (
            Reason::SamePath,
            format!(
                "Sync cannot tell which file here the {path} on put.io replaces. Rename it on put.io to download it."
            ),
        ),
        Cause::Unlisted => (
            Reason::NoChecksum,
            format!(
                "put.io has no checksum yet for {path}. Sync compares the file once put.io has one."
            ),
        ),
    };
    Problem {
        pair: Some(pair.into()),
        path: Some(kept.path.clone()),
        remote: kept.remote,
        files: kept.files,
        ..problem(reason, text)
    }
}

fn again(reason: Reason, full: SystemTime, comparison: SystemTime) -> Option<SystemTime> {
    use Reason::{CannotMove, DeletedNoChecksum, NoChecksum, Unclear, Unreadable};
    match reason {
        DeletedNoChecksum | NoChecksum => Some(full),
        CannotMove | Unclear | Unreadable => Some(comparison),
        _ => None,
    }
}

fn edited_copy(edited: &EditedVersion) -> Problem {
    let (path, copy) = (edited.path.display(), edited.copy.display());
    let text = if edited.staged {
        format!(
            "A program edited the downloaded version of {path} after an interrupted update, so Sync keeps it as {copy} until you move or delete it."
        )
    } else {
        format!(
            "A program edited the old version of {path} after an update, so Sync keeps it as {copy} until you move or delete it."
        )
    };
    Problem {
        pair: edited.pair.clone(),
        path: Some(edited.path.clone()),
        ..problem(Reason::EditedCopy, text)
    }
}

impl Downloads {
    fn checking_move(&self, profile: &Profile, account: u64, shown: &sync_client::Pair) -> bool {
        profile
            .move_status(account, &shown.name)
            .is_some_and(|status| {
                status.state == sync_core::profile::MoveState::Verifying
                    && self
                        .pair(account, shown)
                        .is_some_and(|pair| pair.surveys.reason.is_none())
            })
    }

    /// The folder pairs that can have problems now. The settings can already have changed since the
    /// last reload.
    fn listed_pairs(&self, snapshot: &Snapshot) -> Vec<(&String, &Pair)> {
        let on = self.current.is_some() && !snapshot.stopped;
        let pairs = self.pairs.iter().filter(|_| on);
        let pairs = pairs.filter(|(name, pair)| {
            snapshot.folders.as_ref().is_none_or(|folders| {
                let mut shown = folders.pairs.iter().filter(|shown| shown.name == **name);
                shown.any(|shown| !shown.paused && pair.is_shown(shown))
            })
        });
        pairs.collect()
    }

    /// The problems that concern more than what the last survey left alone, the most urgent first.
    pub(super) fn urgent(&self, profile: &Profile, snapshot: &Snapshot) -> Vec<Problem> {
        let mut found = Vec::new();
        if let Some(folders) = &snapshot.folders
            && snapshot.account == Some(folders.account)
        {
            for shown in &folders.pairs {
                if !snapshot.stopped
                    && let Some(status) = profile.move_status(folders.account, &shown.name)
                    && !self.checking_move(profile, folders.account, shown)
                {
                    let action = match status.state {
                        sync_core::profile::MoveState::MissingReply => "cannot confirm",
                        sync_core::profile::MoveState::Verifying => "cannot verify",
                    };
                    found.push(Problem {
                        pair: Some(shown.name.clone()),
                        files: 1,
                        ..problem(
                            Reason::CannotCompare,
                            format!("Sync {action} the move from {:?} to {:?}. Both names stay reserved.", status.from, status.to),
                        )
                    });
                }
            }
        }
        if self.current.is_none() || snapshot.stopped {
            return found;
        }
        let missing = |pair: &Pair| pair.tally.as_ref().map_or(0, |tally| tally.missing.len());
        let pairs = self.listed_pairs(snapshot);
        let everywhere = |reason, text: &str, again| Problem {
            files: pairs.iter().map(|(_, pair)| missing(pair)).sum::<usize>() as u64,
            again,
            ..problem(reason, text.into())
        };
        let now = SystemTime::now();
        let deadlines = profile.deadlines();
        let limits = [deadlines.api(now), deadlines.media(now)];
        let limit = limits.into_iter().filter_map(|at| at.ok().flatten()).max();
        let limit = limit.filter(|_| !self.pairs.is_empty());
        if let Some(wait) = limit.and_then(|at| at.duration_since(now).ok()) {
            let text = format!("Downloads wait. {}", asked(wait));
            found.push(everywhere(Reason::Limited, &text, limit));
        }
        if self.offline.failures > 0 {
            let (text, again) = (
                "Downloads wait. put.io does not answer.",
                self.offline.until,
            );
            let again = Some(again.map_or(now, clock));
            found.push(everywhere(Reason::Offline, text, again));
        }
        for &(name, pair) in &pairs {
            if snapshot
                .folders
                .as_ref()
                .is_some_and(|f| profile.unresolved_move(f.account, name))
            {
                continue;
            }
            let mut add = |problem: &Problem, files: usize, again| {
                found.push(Problem {
                    pair: Some(name.clone()),
                    files: files as u64,
                    again,
                    ..problem.clone()
                });
            };
            let again = |wait: &Backoff| Some(wait.until.map_or(now, clock));
            let next = Some(clock(pair.next_check(self.quiet)));
            if let Some(reason) = &pair.surveys.reason {
                add(reason, missing(pair), again(&pair.surveys));
            }
            if let Some(reason) = &pair.checks.reason {
                add(reason, 0, next);
            }
            if pair.surveys.reason.is_none() && pair.checks.reason.is_none() {
                let shown = snapshot.folders.iter().flat_map(|folders| &folders.pairs);
                let mut shown = shown.filter(|shown| shown.name == *name);
                let found = shown.find_map(|shown| {
                    let text = shown.unavailable.as_deref()?;
                    if shown.waiting_for_open {
                        return Some((Reason::Unreadable, text.to_owned()));
                    }
                    Some(denied(&shown.local).unwrap_or_else(|| {
                        let text = match text {
                            RECONNECT => missing_folder(&shown.local),
                            text => text.to_owned(),
                        };
                        (Reason::FolderMissing, text)
                    }))
                });
                if let Some((reason, text)) = found {
                    add(&problem(reason, text), missing(pair), next);
                }
            }
            if let Some(reason) = &pair.space.reason {
                add(reason, pair.aside.len(), again(&pair.space));
            }
            let failed = pair.later.iter().filter(|(next, _)| !self.runs(next));
            let failed = failed.filter_map(|(_, wait)| Some((wait.reason.as_ref()?, again(wait))));
            let (denied, failed): (Vec<_>, Vec<_>) =
                failed.partition(|(failed, _)| failed.reason == Reason::ReadOnly);
            if let Some((first, _)) = denied.first() {
                let again = denied.iter().filter_map(|(_, again)| *again).min();
                add(first, denied.len(), again);
            }
            for (failed, again) in failed {
                add(failed, 1, again);
            }
            for held in pair.held.values() {
                add(held, 1, None);
            }
        }
        found
    }

    /// What the last surveys left alone. It can be long, so a status only counts it.
    fn left<'a>(&'a self, snapshot: &Snapshot) -> impl Iterator<Item = Problem> + use<'a> {
        let pairs = self.listed_pairs(snapshot).into_iter();
        pairs.flat_map(|(_, pair)| {
            let check = pair.next_check(self.quiet);
            let full = clock(pair.next_full(self.quiet));
            let next = clock(pair.next_local().map_or(check, |local| local.min(check)));
            pair.skipped.iter().map(move |skipped| Problem {
                again: again(skipped.reason, full, next),
                ..skipped.clone()
            })
        })
    }

    /// Private copies belong to the signed-in account even after the pair leaves.
    fn edited<'a>(
        &self,
        profile: &'a Profile,
        snapshot: &Snapshot,
    ) -> impl Iterator<Item = EditedVersion> + use<'a> {
        let account = snapshot.account.filter(|_| !snapshot.stopped);
        account
            .into_iter()
            .flat_map(|account| profile.edited_versions(account))
    }

    fn problems(&self, profile: &Profile, snapshot: &Snapshot) -> Vec<Problem> {
        let mut found = self.urgent(profile, snapshot);
        found.extend(self.left(snapshot));
        found.extend(
            self.edited(profile, snapshot)
                .map(|edit| edited_copy(&edit)),
        );
        found
    }

    /// Add what each folder pair does. Return the line for the warning.
    pub(super) fn show(&self, profile: &Profile, snapshot: &mut Snapshot) -> Option<String> {
        let problems = self.urgent(profile, snapshot);
        let copies: Vec<_> = self.edited(profile, snapshot).collect();
        let left = self.listed_pairs(snapshot).into_iter();
        let left: BTreeMap<_, _> = left
            .map(|(name, pair)| (name, pair.skipped.len()))
            .collect();
        let total = problems.len() + left.values().sum::<usize>() + copies.len();
        snapshot.problems = total as u64;
        let limited = problems.iter().any(|one| one.reason == Reason::Limited);
        let notice = snapshot.warning.iter().flat_map(|text| text.lines());
        let notice = notice.filter(|line| !(limited && line.starts_with(ASKED)));
        snapshot.notice =
            Some(notice.collect::<Vec<_>>().join("\n")).filter(|text| !text.is_empty());
        // Start serves the last stopped snapshot while it waits for the listing.
        super::tell_move(snapshot, profile);
        let first = problems.first().cloned();
        let first = first.or_else(|| self.left(snapshot).next());
        let first = first.or_else(|| copies.first().map(edited_copy));
        let stopped = snapshot.stopped;
        let mut looking = false;
        // put.io holds back every download.
        let held = problems.iter().any(|problem| problem.pair.is_none());
        if let Some(folders) = &mut snapshot.folders {
            let loaded = self.current == Some((folders.account, snapshot.revision));
            folders.activity = if loaded && !stopped && snapshot.account == Some(folders.account) {
                self.activity(profile, folders)
            } else {
                Vec::new()
            };
            for shown in &mut folders.pairs {
                let named = |problem: &&Problem| problem.pair.as_ref() == Some(&shown.name);
                let named = problems.iter().filter(named).count();
                let copies = copies
                    .iter()
                    .filter(|edited| edited.pair.as_ref() == Some(&shown.name));
                let left = left.get(&shown.name).copied().unwrap_or(0);
                shown.problems = (named + left + copies.count()) as u64;
                let pair = self.pair(folders.account, shown);
                let pair = pair.filter(|_| !stopped && !shown.paused);
                if let Some(pair) = pair {
                    let downloads = self.progress(&shown.name, pair);
                    shown.too_large = pair.is_too_large() && downloads.running == 0;
                    shown.downloads = Some(downloads).filter(|found| *found != Default::default());
                    shown.files = pair.tally.as_ref().map(|tally| Files {
                        total: tally.total,
                        here: tally.total
                            - tally.checking
                            - tally.blocked
                            - tally.missing.len() as u64,
                        checking: tally.checking,
                        blocked: tally.blocked,
                        deleted: tally.deleted,
                    });
                }
                if shown.mode == Mode::TwoWay {
                    continue;
                }
                shown.state = match pair {
                    _ if stopped => Some(State::Stopped),
                    _ if self.checking_move(profile, folders.account, shown) => {
                        Some(State::Checking)
                    }
                    _ if profile.unresolved_move(folders.account, &shown.name) => {
                        Some(State::Waiting)
                    }
                    _ if shown.paused => Some(State::Paused),
                    _ if shown.unavailable.is_some() => Some(State::Unavailable),
                    Some(pair) if pair.is_gone() => Some(State::Unavailable),
                    Some(_) if shown.too_large => Some(State::Unavailable),
                    Some(pair) => Some(self.state(shown, pair, held, loaded)),
                    None => (self.is_on() && !loaded).then_some(State::Looking),
                };
                looking |= shown.state == Some(State::Looking);
            }
        }
        let first = first.map(|first| {
            let mut line = match &first.pair {
                Some(pair) => format!("{pair}: {}", first.text),
                None => first.text.clone(),
            };
            match total - 1 {
                0 => (),
                1 => line.push_str(" One more problem."),
                more => line.push_str(&format!(" {more} more problems.")),
            }
            line
        });
        first.or_else(|| looking.then(|| LOOKING.into()))
    }

    fn state(&self, shown: &sync_client::Pair, pair: &Pair, held: bool, loaded: bool) -> State {
        let downloads = shown.downloads.unwrap_or_default();
        let checking = shown.files.is_some_and(|files| files.checking > 0);
        if pair.tally.is_some() && downloads.running > 0 {
            State::Downloading
        } else if pair.looks() || !loaded {
            State::Looking
        } else if checking || pair.reading {
            State::Checking
        } else if downloads.waiting > 0 {
            match !held && self.has_slot() && pair.can_start() {
                true => State::Downloading,
                false => State::Waiting,
            }
        } else if shown.problems > 0 || downloads.held > 0 {
            State::UpToDateWithProblems
        } else {
            State::UpToDate
        }
    }

    /// Say that put.io is asked about this folder pair now.
    pub(super) fn show_check(&self, name: &str, snapshot: &mut Snapshot) {
        let pairs = snapshot.folders.iter_mut().flat_map(|all| &mut all.pairs);
        for shown in pairs.filter(|shown| shown.name == name) {
            if !matches!(shown.state, Some(State::Downloading | State::Unavailable)) {
                shown.state = Some(State::Looking);
            }
        }
        snapshot.warning.get_or_insert_with(|| LOOKING.into());
    }

    /// Answer a request for a page of the list. `None` when the command wants something else.
    pub(super) fn pages(
        &mut self,
        owner: &Owner,
        profile: &mut Profile,
        command: &Command,
    ) -> Option<io::Result<Snapshot>> {
        let after = match command {
            Command::Problems { account } if owner.account() == Some(*account) => None,
            Command::More { token, after } => {
                let listed = self.listed.as_ref();
                listed.filter(|(listed, account, _)| {
                    listed == token && owner.account() == Some(*account)
                })?;
                Some(*after)
            }
            _ => return None,
        };
        Some(self.answer(owner, profile, after))
    }

    fn answer(
        &mut self,
        owner: &Owner,
        profile: &mut Profile,
        after: Option<u64>,
    ) -> io::Result<Snapshot> {
        let mut snapshot = owner.peek(profile)?;
        let line = self.show(profile, &mut snapshot);
        snapshot.warning = snapshot.warning.or(line);
        if after.is_none() {
            let account = owner.account().unwrap_or_default();
            let problems = self.problems(profile, &snapshot);
            let token = getrandom::u64().map_err(|_| io::Error::other("Cannot list problems."))?;
            self.listed = Some((format!("problems-{token:016x}"), account, problems));
        }
        let folders = snapshot.folders.as_mut();
        let folders = folders.ok_or_else(|| {
            io::Error::other("Verify the signed-in account and folder listing first.")
        })?;
        folders.problems = self.listed.as_ref().map(|(token, _, problems)| {
            let (items, next) = page(problems, after.unwrap_or(0), PAGE, |problem| {
                let path = problem
                    .path
                    .as_ref()
                    .map_or(0, |path| path.as_os_str().len());
                path + problem.text.len()
            });
            sync_client::Problems {
                token: token.clone(),
                total: problems.len() as u64,
                items: items.to_vec(),
                next,
            }
        });
        Ok(snapshot)
    }
}

#[test]
fn only_a_remote_listing_can_supply_missing_checksums() {
    use Reason::*;
    let local = SystemTime::UNIX_EPOCH + Duration::from_secs(900);
    let full = SystemTime::UNIX_EPOCH + Duration::from_secs(7200);
    for reason in [NoChecksum, DeletedNoChecksum] {
        assert_eq!(again(reason, full, local), Some(full));
    }
    for reason in [CannotMove, Unclear, Unreadable] {
        assert_eq!(again(reason, full, local), Some(local));
    }
    assert_eq!(again(Conflict, full, local), None);
}

#[test]
fn a_folder_with_another_form_of_its_name_says_what_to_do() {
    let text = |path: &str, listed: &str| {
        let folder = Kept {
            path: path.into(),
            listed: listed.into(),
            remote: Some(1),
            files: 0,
            reason: Cause::FolderCase,
        };
        explain("films", &folder).text
    };
    assert_eq!(
        text("TV/Show", "TV/SHOW"),
        "The folder TV/Show has the name SHOW on put.io. Rename it here to SHOW. \
         Until then, its files get no new versions."
    );
    let (here, listed) = ("TV/e\u{301}te\u{301}", "TV/\u{e9}t\u{e9}");
    assert_eq!(
        text(here, listed),
        "The folder TV/e\u{301}te\u{301} has the same name on put.io, but its accents are \
         stored differently. Rename the folder here to another name, and then to \u{e9}t\u{e9}. \
         Until then, its files get no new versions."
    );
}
