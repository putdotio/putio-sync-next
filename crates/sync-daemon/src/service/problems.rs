//! The list of what holds files back, and the state of each folder pair. The warning line and the
//! counts of a status come from the same list.

use super::auth::Owner;
use super::downloads::{Backoff, Downloads, Pair};
use super::folders::{PAGE, page};
use std::borrow::Cow;
use std::io;
use std::time::{Instant, SystemTime};
use sync_client::{Command, Files, Mode, Problem, Reason, Snapshot, State};
use sync_core::filenames::same_text;
use sync_core::folders::{Kept, Reason as Cause};
use sync_core::profile::Profile;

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

/// A problem of a whole folder pair.
pub(super) fn trouble(action: &str, reason: Reason, error: &io::Error) -> Problem {
    let text = format!("Cannot {action}: {error}");
    eprintln!("{text}");
    problem(reason, text)
}

fn clock(at: Instant) -> SystemTime {
    SystemTime::now() + at.saturating_duration_since(Instant::now())
}

/// Why the last survey left something alone, and what the user can do.
pub(super) fn explain(kept: &Kept) -> Problem {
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
                    "An item here has the name of the folder {path}. Rename that item here or on put.io."
                )
            } else {
                format!(
                    "Sync cannot move {path} to {listed}, because an item here has the name of that folder, perhaps with other capital letters. Rename that item here or on put.io."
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
            format!(
                "Sync cannot move {path} to {listed}, because the file has a second name (hard link) on this drive."
            ),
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
                    "This computer cannot use the name {path} or such a long path. Change it on put.io."
                )
            } else {
                format!(
                    "Sync cannot move {path} to {listed}, because this computer cannot use that name or such a long path. Change it on put.io."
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
                "Sync did not download {path}. Another item here has that name, or you changed or moved the file. To get the file from put.io, rename or move your copy."
            ),
        ),
        Cause::FolderName => (
            Reason::FolderName,
            format!(
                "The folder {listed} cannot have that name here, or another item has it. Rename the folder on put.io."
            ),
        ),
        Cause::SamePath => (
            Reason::SamePath,
            format!("put.io has several items with the path {path}. Rename all but one on put.io."),
        ),
        Cause::Unlisted => (
            Reason::NoChecksum,
            format!(
                "put.io has no checksum yet for {path}. Sync downloads it once put.io has one."
            ),
        ),
    };
    Problem {
        path: Some(kept.path.clone()),
        remote: kept.remote,
        files: kept.files,
        ..problem(reason, text)
    }
}

impl Downloads {
    /// Every problem, the most urgent first.
    fn problems<'a>(&'a self, profile: &'a Profile, snapshot: &Snapshot) -> Vec<Cow<'a, Problem>> {
        let mut found = Vec::new();
        let Some((account, _)) = self.current.filter(|_| !snapshot.stopped) else {
            return found;
        };
        let shown = snapshot.folders.iter().flat_map(|folders| &folders.pairs);
        let shown: Vec<_> = shown.collect();
        let pairs = self.pairs.iter().filter(|(name, _)| {
            let mut shown = shown.iter();
            !shown.any(|shown| shown.name == **name && shown.paused)
        });
        let missing = |pair: &Pair| pair.tally.as_ref().map_or(0, |tally| tally.missing.len());
        let everywhere = |reason, text: &str, again| Problem {
            files: self.pairs.values().map(missing).sum::<usize>() as u64,
            again,
            ..problem(reason, text.into())
        };
        let now = SystemTime::now();
        let limit = profile.deadlines().media(now).ok().flatten();
        let limit = limit.filter(|_| !self.pairs.is_empty());
        if let Some(wait) = limit.and_then(|at| at.duration_since(now).ok()) {
            let minutes = wait.as_secs().div_ceil(60).max(1);
            let text = format!("Downloads wait. put.io asked for a pause of {minutes} min.");
            found.push(Cow::Owned(everywhere(Reason::Limited, &text, limit)));
        }
        if self.offline.failures > 0 {
            let (text, again) = (
                "Downloads wait. put.io does not answer.",
                self.offline.until,
            );
            let again = Some(again.map_or(now, clock));
            found.push(Cow::Owned(everywhere(Reason::Offline, text, again)));
        }
        for (name, pair) in pairs.clone() {
            let mut add = |problem: &Problem, files: usize, again| {
                found.push(Cow::Owned(Problem {
                    pair: Some(name.clone()),
                    files: files as u64,
                    again,
                    ..problem.clone()
                }));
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
                let mut shown = shown.iter().filter(|shown| shown.name == *name);
                if let Some(text) = shown.find_map(|shown| shown.unavailable.clone()) {
                    add(&problem(Reason::FolderMissing, text), missing(pair), next);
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
        for (name, pair) in pairs {
            let next = clock(pair.next_check(self.quiet));
            found.extend(pair.skipped.iter().map(|skipped| {
                let alone = matches!(skipped.reason, Reason::NoChecksum | Reason::CannotMove);
                Cow::Owned(Problem {
                    pair: Some(name.clone()),
                    again: alone.then_some(next),
                    ..skipped.clone()
                })
            }));
        }
        found.extend(profile.edited_versions(account).map(|edited| {
            let (path, copy) = (edited.path.display(), edited.copy.display());
            let text = format!(
                "A program edited the old version of {path} after an update, so Sync keeps it as {copy} until you move or delete it."
            );
            Cow::Owned(Problem {
                pair: Some(edited.pair.clone()),
                path: Some(edited.path.clone()),
                ..problem(Reason::EditedCopy, text)
            })
        }));
        found
    }

    /// Add what each folder pair does. Return the line for the warning.
    pub(super) fn show(&self, profile: &Profile, snapshot: &mut Snapshot) -> Option<String> {
        let problems = self.problems(profile, snapshot);
        snapshot.problems = problems.len() as u64;
        let stopped = snapshot.stopped;
        let mut looking = false;
        // put.io holds back every download.
        let held = problems.iter().any(|problem| problem.pair.is_none());
        if let Some(folders) = &mut snapshot.folders {
            let loaded = self.current == Some((folders.account, snapshot.revision));
            for shown in &mut folders.pairs {
                let named =
                    |problem: &&Cow<'_, Problem>| problem.pair.as_ref() == Some(&shown.name);
                shown.problems = problems.iter().filter(named).count() as u64;
                let pair = self.pair(folders.account, shown);
                let pair = pair.filter(|_| !stopped && !shown.paused);
                if let Some(pair) = pair {
                    let downloads = self.progress(&shown.name, pair);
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
                    _ if shown.paused => Some(State::Paused),
                    _ if shown.unavailable.is_some() => Some(State::Unavailable),
                    Some(pair) => Some(self.state(shown, pair, held)),
                    None => (self.is_on() && !loaded).then_some(State::Looking),
                };
                looking |= shown.state == Some(State::Looking);
            }
        }
        let first = problems.first().map(|first| {
            let mut line = match &first.pair {
                Some(pair) => format!("{pair}: {}", first.text),
                None => first.text.clone(),
            };
            match problems.len() - 1 {
                0 => (),
                1 => line.push_str(" One more problem."),
                more => line.push_str(&format!(" {more} more problems.")),
            }
            line
        });
        first.or_else(|| looking.then(|| LOOKING.into()))
    }

    fn state(&self, shown: &sync_client::Pair, pair: &Pair, held: bool) -> State {
        let downloads = shown.downloads.unwrap_or_default();
        let checking = shown.files.is_some_and(|files| files.checking > 0);
        if pair.tally.is_some() && downloads.running > 0 {
            State::Downloading
        } else if pair.looks() {
            State::Looking
        } else if checking || pair.reading {
            State::Checking
        } else if downloads.waiting > 0 {
            match !held && self.has_slot() && !pair.next.is_empty() {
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
        profile: &Profile,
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
        profile: &Profile,
        after: Option<u64>,
    ) -> io::Result<Snapshot> {
        let mut snapshot = owner.glance(profile)?;
        let line = self.show(profile, &mut snapshot);
        snapshot.warning = snapshot.warning.or(line);
        if after.is_none() {
            let account = owner.account().unwrap_or_default();
            let problems = self.problems(profile, &snapshot);
            let problems = problems.into_iter().map(Cow::into_owned).collect();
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
fn a_folder_with_another_form_of_its_name_says_what_to_do() {
    let text = |path: &str, listed: &str| {
        let folder = Kept {
            path: path.into(),
            listed: listed.into(),
            remote: Some(1),
            files: 0,
            reason: Cause::FolderCase,
        };
        explain(&folder).text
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
