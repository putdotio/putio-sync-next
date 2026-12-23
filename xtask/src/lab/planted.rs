//! Known bugs that the lab must catch. Each one changes a scratch copy of the sources.

use super::{HUNT_SEED, target, tear};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::time::Instant;
use std::{env, fs, thread};

const CATALOG: &str = "crates/sync-daemon/src/service/auth/catalog.rs";
const SERVICE: &str = "crates/sync-daemon/src/service.rs";
const PAGES: &str = "crates/sync-daemon/src/service/folders.rs";
const FOLDERS: &str = "crates/sync-core/src/folders/mod.rs";
const PLAN: &str = "crates/sync-core/src/folders/plan.rs";
const LOCAL: &str = "crates/sync-core/src/folders/local.rs";
const PLANNER: &str = "crates/sync-core/src/planner.rs";
const PROFILE: &str = "crates/sync-core/src/profile.rs";
const JOURNAL: &str = "crates/sync-core/src/profile/journal.rs";
const REMOVALS: &str = "crates/sync-core/src/profile/operation/removals.rs";
const SUCCESSORS: &str = "crates/sync-core/src/profile/journal/successors.rs";
const MEDIA: &str = "crates/sync-daemon/src/service/auth/media.rs";
const DOWNLOADS: &str = "crates/sync-daemon/src/service/downloads.rs";
const PREVIOUS: &str = "crates/sync-core/src/profile/operation/previous.rs";
const LISTING: &str = "crates/putio-sdk/src/files.rs";

/// The check that must fail, and no other.
enum Catch {
    /// A test, as its file and its name.
    Test(&'static str, &'static str),
    /// A unit test of sync-core, as its path.
    Core(&'static str),
    /// The hunt, by any of these checks.
    Hunt(&'static [&'static str]),
}

struct Bug {
    /// The promise it breaks, in the words of the user.
    breaks: &'static str,
    name: &'static str,
    file: &'static str,
    /// Text that appears once in the file, and its replacement.
    from: &'static str,
    to: &'static str,
    catch: Catch,
}

const READS: &str = "existing_files_are_read_once_while_commands_still_answer";
const FILES: &str = "local files are never lost";
const PLACE: &str = "nothing is written outside the folder or to another drive";
const REMOTE: &str = "download-only never changes put.io";
const DELETION: &str = "a failed listing never counts as a deletion";
const STOP: &str = "Stop holds across a restart";
const STOPS: &str = "Stop ends every transfer";
const WAIT: &str = "downloads continue by themselves after a problem";
const REVIEW: &str = "a preview shows what will happen";
const ONCE: &str = "an existing file is read once";

#[rustfmt::skip]
const BUGS: [Bug; 28] = [
    Bug {
        breaks: FILES,
        name: "a download replaces a local file with the same name",
        file: PLANNER,
        from: "        _ => Action::Conflict,\n    }",
        to: "        _ => Action::Download,\n    }",
        catch: Catch::Hunt(&["download-never-replaces"]),
    },
    Bug {
        breaks: FILES,
        name: "a plan deletes the local file of a conflict",
        file: PLAN,
        from: "        inspect()?;\n        items.sort_by(",
        to: "        inspect()?;\n        for item in &items { if item.action == Action::Conflict { let _ = std::fs::remove_file(pair.local.join(&item.path)); } }\n        items.sort_by(",
        catch: Catch::Hunt(&["local-files-untouched"]),
    },
    Bug {
        breaks: FILES,
        name: "a changed file of the same size counts as synced",
        file: PLANNER,
        from: "if a.version == b {",
        to: "if a.version.size == b.size {",
        catch: Catch::Hunt(&["plan-matches-both-folders"]),
    },
    Bug {
        breaks: PLACE,
        name: "another folder with a copied marker is accepted",
        file: LOCAL,
        from: "if self.id != *current {",
        to: "if self.id != *current && false {",
        catch: Catch::Test("faults", "another_folder_with_a_copied_marker_is_refused"),
    },
    Bug {
        breaks: PLACE,
        name: "a folder with another marker is accepted",
        file: LOCAL,
        from: "self.marker.is_none() || self.marker != current.marker",
        to: "self.marker.is_none() || current.marker.is_none()",
        catch: Catch::Hunt(&["problem-is-refused", "refusal-has-a-reason"]),
    },
    Bug {
        breaks: PLACE,
        name: "a missing marker is accepted",
        file: LOCAL,
        from: "self.marker.is_none() || self.marker != current.marker",
        to: "current.marker.is_some() && self.marker != current.marker",
        catch: Catch::Hunt(&["problem-is-refused"]),
    },
    Bug {
        breaks: PLACE,
        name: "a Sync folder inside another one is accepted",
        file: LOCAL,
        from: "if marker(&sub)?.is_some() {",
        to: "if marker(&sub)?.is_none() && false {",
        catch: Catch::Hunt(&["problem-is-refused"]),
    },
    Bug {
        breaks: REMOTE,
        name: "a download-only folder plans uploads",
        file: PLANNER,
        from: "current.mode == Mode::TwoWay && !counts",
        to: "!counts",
        catch: Catch::Hunt(&["plan-matches-both-folders"]),
    },
    Bug {
        breaks: REMOTE,
        name: "a scan renames a file on put.io",
        file: CATALOG,
        from: "        self.confirm(session)?;\n        Ok(tree.entries)",
        to: "        self.confirm(session)?;\n        if let Some(file) = tree.entries.last() { let _ = self.client.rename(file.id, \"planted\").await; }\n        Ok(tree.entries)",
        catch: Catch::Hunt(&["known-requests"]),
    },
    Bug {
        breaks: DELETION,
        name: "a folder that cannot be listed counts as empty",
        file: CATALOG,
        from: "                            continue;\n                        }\n                        return Err(self.failure(error));",
        to: "                            continue;\n                        }\n                        (parent, Vec::new())",
        catch: Catch::Test("faults", "a_failed_request_never_becomes_a_plan"),
    },
    Bug {
        breaks: DELETION,
        name: "a listing with missing items is accepted",
        file: LISTING,
        from: "if total.is_some_and(|total| total != ids.len() as u64) => {",
        to: "if total.is_some_and(|_| false) => {",
        catch: Catch::Test("faults", "a_failed_request_never_becomes_a_plan"),
    },
    Bug {
        breaks: DELETION,
        name: "the account check after a scan is ignored",
        file: CATALOG,
        from: "        self.confirm(session)?;\n        Ok(tree.entries)",
        to: "        let _ = self.confirm(session);\n        Ok(tree.entries)",
        catch: Catch::Hunt(&["problem-is-refused"]),
    },
    Bug {
        breaks: STOP,
        name: "a restart forgets Stop",
        file: SERVICE,
        from: "    let mut wakeups = auth::Wakeups::new(&inbox);\n",
        to: "    let mut wakeups = auth::Wakeups::new(&inbox);\n    profile.stop(false)?;\n",
        catch: Catch::Test("faults", "stop_and_start_hold_across_a_restart"),
    },
    Bug {
        breaks: REVIEW,
        name: "an old preview is applied",
        file: PROFILE,
        from: "|| self.inspect(catalog, &proposal.text)? != proposal.preview\n",
        to: "|| self.inspect(catalog, &proposal.text)?.settings != proposal.preview.settings\n",
        catch: Catch::Hunt(&["problem-is-refused"]),
    },
    Bug {
        breaks: REVIEW,
        name: "a preview hides put.io files",
        file: FOLDERS,
        from: "observe(path, entry.directory, Some(id));",
        to: "if entry.directory { observe(path, true, Some(id)); }",
        catch: Catch::Hunt(&["preview-shows-both-folders"]),
    },
    Bug {
        breaks: REVIEW,
        name: "a preview shows the wrong mode",
        file: PAGES,
        from: "                    paused: preview.paused(name),",
        to: "                    mode: Mode::Download,\n                    paused: preview.paused(name),",
        catch: Catch::Hunt(&["preview-shows-the-folder-pair"]),
    },
    Bug {
        breaks: REVIEW,
        name: "a page of a preview skips an item",
        file: PAGES,
        from: "    let end = start + count;",
        to: "    let end = start + count;\n    let start = start + usize::from(start > 0);",
        catch: Catch::Test("browse", "a_preview_lists_every_item_across_its_pages"),
    },
    Bug {
        breaks: REVIEW,
        name: "a settings change with the same number of items is missed",
        file: PROFILE,
        from: "|| self.inspect(catalog, &proposal.text)? != proposal.preview\n",
        to: "|| self.inspect(catalog, &proposal.text)?.observations.len() != proposal.preview.observations.len()\n",
        catch: Catch::Hunt(&["problem-is-refused"]),
    },
    Bug {
        breaks: FILES,
        name: "an unread file counts as synced",
        file: PLANNER,
        from: "(Kind::Unread, Kind::File(Some(_))) => Action::Checking,",
        to: "(Kind::Unread, Kind::File(Some(_))) => Action::Matched,",
        catch: Catch::Hunt(&["plan-matches-both-folders"]),
    },
    Bug {
        breaks: FILES,
        name: "an edited file keeps its old result",
        file: PLAN,
        from: "get(&inode).filter(|(at, _)| *at == stamp)",
        to: "get(&inode).filter(|(at, _)| at.size == stamp.size)",
        catch: Catch::Test("reads", READS),
    },
    Bug {
        breaks: ONCE,
        name: "a restart reads every file again",
        file: JOURNAL,
        from: "filter(|scope| !scopes.contains(*scope))",
        to: "filter(|scope| !scopes.contains(*scope) || true)",
        catch: Catch::Test("reads", READS),
    },
    Bug {
        breaks: WAIT,
        name: "a lost network uses up the attempts of a file",
        file: MEDIA,
        from: "if self.shared_wait",
        to: "if false",
        catch: Catch::Test("downloads", "a_lost_network_uses_no_attempts"),
    },
    Bug {
        breaks: STOPS,
        name: "Stop leaves a download running",
        file: DOWNLOADS,
        from: "self.cancel(|_| true);",
        to: "",
        catch: Catch::Test("downloads", "stop_ends_the_running_download_and_start_resumes_it"),
    },
    Bug {
        breaks: WAIT,
        name: "downloads never continue after a drive returns",
        file: DOWNLOADS,
        from: "self.survey = self.surveys.until;",
        to: "",
        catch: Catch::Test("downloads", "a_missing_drive_waits_and_is_never_recreated"),
    },
    Bug {
        breaks: "the status counts each file once",
        name: "a file that starts after a failure still counts as waiting",
        file: DOWNLOADS,
        from: "pair.requested(&next, &key);",
        to: "",
        catch: Catch::Test("progress", "a_file_counts_once_after_its_folder_was_read_only"),
    },
    Bug {
        breaks: FILES,
        name: "an old file stays in private storage after an interrupted update",
        file: REMOVALS,
        from: "move_exclusive(&scratch, &backup, dir, target)?;\n                self.seen.moved(dir, target)?;",
        to: "",
        catch: Catch::Test("crash", "killed_updates_keep_every_file_and_finish"),
    },
    Bug {
        breaks: FILES,
        name: "an old version that a program edited is deleted",
        file: PREVIOUS,
        from: "if reading.receipt() != old {",
        to: "if false {",
        catch: Catch::Core("profile::operation::previous::tests::an_edited_copy_is_kept_and_named"),
    },
    Bug {
        breaks: "a new version replaces the old file",
        name: "a file that was overwritten on put.io becomes a conflict",
        file: SUCCESSORS,
        from: "partition(|(id, _)| catalog.contains(**id))",
        to: "partition(|_| true)",
        catch: Catch::Test("downloads", "a_new_version_replaces_the_old_file_and_returns_a_deleted_one"),
    },
];

impl Bug {
    /// The changed file. Fails when the sources moved on and the bug needs an update.
    fn plant(&self, text: &str) -> Result<String, String> {
        match text.matches(self.from).count() {
            1 => Ok(text.replacen(self.from, self.to, 1)),
            count => Err(format!(
                "Update the planted bug {:?}: its text appears {count} times in {}.",
                self.name, self.file
            )),
        }
    }
}

/// A scratch copy of the checkout with its own build folder.
struct Copy {
    root: PathBuf,
    target: PathBuf,
    /// Keeps a second run away from the same folder.
    _lock: fs::File,
}

impl Copy {
    /// Copy every file that Git tracks or would add. Each one gets a new modification time, or
    /// Cargo would keep the last planted build.
    fn new() -> Result<Self, String> {
        let failed = |error: std::io::Error| error.to_string();
        let checkout = Path::new(env!("CARGO_MANIFEST_DIR")).parent();
        let checkout = checkout.ok_or("Cannot find the checkout.")?;
        let place = target()?.join("lab-planted");
        fs::create_dir_all(&place).map_err(failed)?;
        let lock = fs::File::create(place.join("lock")).map_err(failed)?;
        lock.try_lock()
            .map_err(|_| "Another check is running in this checkout.")?;
        let copy = Self {
            root: place.join("source"),
            target: place.join("target"),
            _lock: lock,
        };
        if copy.root.exists() {
            fs::remove_dir_all(&copy.root).map_err(failed)?;
        }
        let listed = Command::new("git")
            .args([
                "ls-files",
                "-z",
                "--cached",
                "--others",
                "--exclude-standard",
            ])
            .current_dir(checkout)
            .output()
            .map_err(failed)?;
        if !listed.status.success() {
            return Err("Cannot list the files of the checkout.".into());
        }
        let listed = String::from_utf8(listed.stdout).map_err(|error| error.to_string())?;
        for name in listed.split_terminator('\0') {
            let (from, to) = (checkout.join(name), copy.root.join(name));
            if !from.is_file() {
                continue;
            }
            fs::create_dir_all(to.parent().ok_or("Cannot copy the checkout.")?).map_err(failed)?;
            fs::write(to, fs::read(from).map_err(failed)?).map_err(failed)?;
        }
        Ok(copy)
    }

    fn cargo(&self, args: &[&str]) -> Command {
        let mut command = super::super::cargo(args);
        command
            .env("RUSTFLAGS", "")
            .env("CARGO_BUILD_WARNINGS", "allow")
            .env("CARGO_PROFILE_DEV_DEBUG", "0")
            .env("CARGO_TARGET_DIR", &self.target)
            .current_dir(&self.root)
            .stderr(Stdio::piped());
        command
    }

    /// Build only what the check runs.
    fn build(&self, catch: &Catch) -> Result<(), String> {
        let mut command = match catch {
            Catch::Hunt(_) => self.cargo(&["build", "--bin", "lab-host", "--bin", "lab-daemon"]),
            Catch::Test(file, _) => self.cargo(&["test", "--no-run", "--test", file]),
            Catch::Core(_) => self.cargo(&["test", "--no-run", "--lib"]),
        };
        let built = command.args(["--frozen", "-p", catch.package()]).output();
        let built = built.map_err(|error| error.to_string())?;
        if !built.status.success() {
            eprintln!("{}", String::from_utf8_lossy(&built.stderr));
            return Err("it does not build".into());
        }
        Ok(())
    }

    /// Run a check that is built. Returns whether it passed, and what it printed.
    fn run(&self, catch: &Catch) -> Result<(bool, String), String> {
        let output = match catch {
            Catch::Test(file, name) => self
                .cargo(&["test", "--frozen", "-p", catch.package(), "--test", file])
                .args(["--", "--exact", name])
                .output(),
            Catch::Core(name) => self
                .cargo(&["test", "--frozen", "-p", catch.package(), "--lib"])
                .args(["--", "--exact", name])
                .output(),
            Catch::Hunt(_) => {
                let host = self.target.join("debug/lab-host");
                let host = host.to_str().ok_or("Use a UTF-8 target path.")?;
                Command::new("tear")
                    .args(["test", "--host", &format!("'{host}'")])
                    .args(["--runs", "300", "--seed", HUNT_SEED, "--no-shrink"])
                    .output()
            }
        };
        let output = output.map_err(|error| error.to_string())?;
        let text = String::from_utf8_lossy(&output.stdout).into_owned();
        Ok((output.status.success(), text))
    }
}

impl Catch {
    fn package(&self) -> &'static str {
        match self {
            Self::Core(_) => "sync-core",
            Self::Test(..) | Self::Hunt(_) => "sync-lab",
        }
    }

    /// The hunt is one check, whatever it has to find.
    fn check(&self) -> &'static str {
        match self {
            Self::Test(_, name) | Self::Core(name) => name,
            Self::Hunt(_) => "hunt",
        }
    }

    /// Whether the output shows that this check failed. A failure elsewhere proves nothing.
    fn failed_in(&self, text: &str) -> bool {
        match self {
            Self::Test(_, name) | Self::Core(name) => {
                text.contains(&format!("test {name} ... FAILED"))
            }
            Self::Hunt(checks) => text.lines().any(|line| {
                let failure = line.trim().strip_prefix("failed: assert:");
                let end = |c: char| c == '@' || c == ' ';
                let check = failure.and_then(|failure| failure.split(end).next());
                check.is_some_and(|check| checks.contains(&check))
            }),
        }
    }

    fn passed_in(&self, text: &str) -> bool {
        match self {
            Self::Test(_, name) | Self::Core(name) => text.contains(&format!("test {name} ... ok")),
            Self::Hunt(_) => text.contains("300/300 passed"),
        }
    }

    fn name(&self) -> String {
        match self {
            Self::Test(_, name) | Self::Core(name) => (*name).into(),
            Self::Hunt(checks) => checks.join(" or "),
        }
    }
}

/// One part of the bugs, as in `2/4`. Bugs with the same kind of check stay together, because
/// each part first runs its checks without a bug.
fn part<'a>(mut bugs: Vec<&'a Bug>, shard: &str) -> Option<Vec<&'a Bug>> {
    let (index, count) = shard.split_once('/')?;
    let (index, count): (usize, usize) = (index.parse().ok()?, count.parse().ok()?);
    if index == 0 || index > count || count > bugs.len() {
        return None;
    }
    bugs.sort_by_key(|bug| !matches!(bug.catch, Catch::Hunt(_)));
    let edge = |part: usize| part * bugs.len() / count;
    Some(bugs[edge(index - 1)..edge(index)].to_vec())
}

/// Every check must pass on the unchanged copy. They run side by side.
fn passes_clean(copy: &Copy, bugs: &[&Bug]) -> Result<bool, String> {
    let mut checks: Vec<&Catch> = Vec::new();
    for bug in bugs {
        if checks.iter().all(|seen| seen.check() != bug.catch.check()) {
            copy.build(&bug.catch)?;
            checks.push(&bug.catch);
        }
    }
    let results: Vec<_> = thread::scope(|scope| {
        let running: Vec<_> = checks
            .iter()
            .map(|catch| scope.spawn(|| copy.run(catch)))
            .collect();
        running.into_iter().map(|check| check.join()).collect()
    });
    let mut clean = true;
    for (catch, result) in checks.iter().zip(results) {
        let (passed, text) = result.map_err(|_| "A check stopped early.")??;
        let name = catch.check();
        if passed && catch.passed_in(&text) {
            println!("passes without a bug: {name}");
        } else {
            println!("{text}\nFAILED without a planted bug: {name}");
            clean = false;
        }
    }
    Ok(clean)
}

/// First every check must pass on the unchanged copy. Then each must fail on its bug.
/// `only` picks the bugs with that text in their name, and `shard` one part of those.
pub fn check(only: &str, shard: &str) -> Result<ExitCode, String> {
    tear()?;
    let bugs: Vec<_> = BUGS.iter().filter(|bug| bug.name.contains(only)).collect();
    if bugs.is_empty() {
        return Err(format!("No planted bug has {only:?} in its name."));
    }
    let count = bugs.len();
    let bugs = part(bugs, shard)
        .ok_or_else(|| format!("Use --shard 1/N to N/N, with N up to {count}."))?;
    let copy = Copy::new()?;
    if !passes_clean(&copy, &bugs)? {
        return Ok(ExitCode::FAILURE);
    }
    let mut missed = 0;
    for bug in &bugs {
        let start = Instant::now();
        let path = copy.root.join(bug.file);
        let text = fs::read_to_string(&path).map_err(|error| error.to_string())?;
        fs::write(&path, bug.plant(&text)?).map_err(|error| error.to_string())?;
        let result = copy.build(&bug.catch).and_then(|()| copy.run(&bug.catch));
        fs::write(&path, text).map_err(|error| error.to_string())?;
        let (passed, output) =
            result.map_err(|error| format!("Cannot test {:?}: {error}.", bug.name))?;
        let caught = !passed && bug.catch.failed_in(&output);
        missed += usize::from(!caught);
        println!(
            "{} {} ({}), by {}, {} s",
            if caught { "caught" } else { "MISSED" },
            bug.name,
            bug.breaks,
            bug.catch.name(),
            start.elapsed().as_secs()
        );
        if !caught {
            let failures = output.lines().filter(|line| {
                line.contains("failed: ") || line.contains(" ... FAILED") || line.contains("passed")
            });
            failures.for_each(|line| println!("  {}", line.trim()));
        }
    }
    println!(
        "{} of {} planted bugs caught",
        bugs.len() - missed,
        bugs.len()
    );
    Ok(if missed == 0 {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_planted_bug_still_fits_the_sources() {
        let checkout = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
        for bug in &BUGS {
            let text = fs::read_to_string(checkout.join(bug.file)).unwrap();
            assert_ne!(bug.plant(&text).unwrap(), text);
        }
    }

    #[test]
    fn the_shards_cover_every_bug_once() {
        let all = || BUGS.iter().collect::<Vec<_>>();
        for count in 1..=BUGS.len() {
            let mut names: Vec<_> = (1..=count)
                .flat_map(|index| part(all(), &format!("{index}/{count}")).unwrap())
                .map(|bug| bug.name)
                .collect();
            names.sort_unstable();
            let mut expected: Vec<_> = BUGS.iter().map(|bug| bug.name).collect();
            expected.sort_unstable();
            assert_eq!(names, expected);
        }
        for wrong in ["", "1", "0/4", "5/4", "1/0", "1/1000", "a/b"] {
            assert!(part(all(), wrong).is_none(), "{wrong}");
        }
    }

    #[test]
    fn only_the_named_check_counts() {
        let hunt = Catch::Hunt(&["plan-stays-inside"]);
        assert!(hunt.failed_in("  failed: assert:plan-stays-inside (assert)\n"));
        assert!(hunt.failed_in("  failed: assert:plan-stays-inside@/0/3 (assert)\n"));
        assert!(!hunt.failed_in("  failed: assert:plan-stays (assert)\n"));
        assert!(!hunt.failed_in("  failed: assert:problem-is-refused (assert)\n"));
        assert!(!hunt.failed_in("coverage: FAIL planned 10.0% >= 60%\n"));
        let test = Catch::Test("scan", "a_scan_ends");
        assert!(test.failed_in("test a_scan_ends ... FAILED\n"));
        assert!(!test.failed_in("error: could not compile\n"));
        assert!(!test.passed_in("running 0 tests\n"));
    }
}
