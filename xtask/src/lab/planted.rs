//! Known bugs that the lab must catch. Each one changes a scratch copy of the sources.

mod affected;

use super::{HUNT_SEED, STEP, part, target, tear};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::time::Instant;
use std::{env, fs};

const FOLDER: &str = "crates/putio-sync/src/folder.rs";
const ADDITION: &str = "crates/sync-core/src/folders/addition.rs";
const FIND: &str = "crates/sync-daemon/src/service/auth/find.rs";
const ADDING: &str = "crates/sync-daemon/src/service/auth/adding.rs";
const CATALOG: &str = "crates/sync-daemon/src/service/auth/catalog.rs";
const SERVICE: &str = "crates/sync-daemon/src/service.rs";
const AUTH: &str = "crates/sync-daemon/src/service/auth/mod.rs";
const DISPATCH: &str = "crates/sync-daemon/src/service/auth/dispatch.rs";
const EVENTS: &str = "crates/sync-daemon/src/service/auth/events.rs";
const REACH: &str = "crates/putio-sync/src/service.rs";
const HOLD: &str = "crates/putio-sync/src/hold.rs";
const VAULT: &str = "crates/sync-daemon/src/service/auth/vault.rs";
const CLIENT: &str = "crates/putio-sdk/src/client.rs";
const SIGN_IN: &str = "crates/sync-daemon/src/service/auth/state.rs";
const PAGES: &str = "crates/sync-daemon/src/service/folders.rs";
const FOLDERS: &str = "crates/sync-core/src/folders/mod.rs";
const PLAN: &str = "crates/sync-core/src/folders/plan.rs";
const FILENAMES: &str = "crates/sync-core/src/filenames.rs";
const NAMES: &str = "crates/sync-core/src/folders/catalog.rs";
const LOCAL: &str = "crates/sync-core/src/folders/local.rs";
const DOOR: &str = "crates/sync-core/src/folders/door.rs";
const LEFT: &str = "crates/sync-core/src/folders/left.rs";
const PLANNER: &str = "crates/sync-core/src/planner.rs";
const PROFILE: &str = "crates/sync-core/src/profile.rs";
const EDITS: &str = "crates/sync-core/src/profile/edits.rs";
const REVIEW_FILE: &str = "crates/sync-core/src/profile/review.rs";
#[cfg(target_os = "linux")]
const STAGE: &str = "crates/sync-core/src/profile/operation/stage.rs";
const JOURNAL: &str = "crates/sync-core/src/profile/journal.rs";
const OPERATION: &str = "crates/sync-core/src/profile/operation.rs";
const ACCESS_FILE: &str = "crates/sync-core/src/profile/operation/access.rs";
const REMOVALS: &str = "crates/sync-core/src/profile/operation/removals.rs";
const SUCCESSORS: &str = "crates/sync-core/src/profile/journal/successors.rs";
const MEDIA: &str = "crates/sync-daemon/src/service/auth/media.rs";
const DOWNLOADS: &str = "crates/sync-daemon/src/service/downloads.rs";
const MOVES: &str = "crates/sync-core/src/profile/operation/moves.rs";
const TALLY: &str = "crates/sync-core/src/folders/tally.rs";
const PROBLEMS: &str = "crates/sync-daemon/src/service/problems.rs";
const PREVIOUS: &str = "crates/sync-core/src/profile/operation/previous.rs";
const LISTING: &str = "crates/putio-sdk/src/files.rs";
const SHORT: &str = "crates/putio-sync/src/short.rs";
const SCREENS: &str = "crates/putio-sync/src/status.rs";

/// The check that must fail, and no other.
enum Catch {
    /// A test, as its file and its name.
    Test(&'static str, &'static str),
    /// A unit test of sync-core, as its path.
    Core(&'static str),
    /// A unit test of sync-daemon, as its path.
    Daemon(&'static str),
    /// The hunt, by any of these checks.
    Hunt(&'static [&'static str]),
    /// The same for the hunt while the daemon downloads.
    Downloads(&'static [&'static str]),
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
const QUEUED: &str =
    "service::downloads::a_failed_listing_blocks_an_already_queued_survey_and_its_wakeup";
const RELIST: &str = "service::auth::tests::dispatch::an_unsuccessful_listing_ends_the_move_sweep";
const FILES: &str = "local files are never lost";
const ARRIVED: &str = "a file that arrived never leaves its place";
const PLACE: &str = "nothing is written outside the folder or to another drive";
const REMOTE: &str = "download-only never changes put.io";
const DELETION: &str = "a failed listing never counts as a deletion";
const STOP: &str = "Stop holds across a restart";
const STOPS: &str = "Stop ends every transfer";
const WAIT: &str = "downloads continue by themselves after a problem";
const ENDLESS: &str = "a file that put.io refuses is not requested without end";
const REVIEW: &str = "a preview shows what will happen";
const LOGIN: &str = "Sync starts at login as the user was told";
const SIGNS: &str = "downloads continue by themselves after a restart";
const ENDS: &str = "only the user signs in after a sign-out or a refusal";
const LEAVES: &str = "a sign-out removes the saved sign-in without starting Sync";
const FIRST: &str = "a command never waits for an automatic sign-in";
const ONCE: &str = "an existing file is read once";
const DONE: &str = "a skipped or missing file never counts as done";
const ALONE: &str = "an unusable item holds back only itself";
const GROWS: &str = "a large folder says that it stopped, and loses nothing";
const EDITED: &str = "an edit of the settings never stops downloads or changes a folder";
const SEPARATE: &str = "two pairs never work in one folder";
const APPLIED: &str = "apply does only what it showed";
const NOTICED: &str = "a change on put.io arrives within seconds";
const CALM: &str = "messages about changes never cause requests without end";
const APART: &str = "one folder with a problem never stops the others";
const TRUTH: &str = "status says what is wrong and what Sync waits for";
const ACCESS: &str =
    "a downloaded file has the access of any new file there, and only once it is whole";

#[rustfmt::skip]
const BUGS: &[Bug] = &[
    Bug {
        breaks: WAIT,
        name: "during shutdown a finished move loses its record",
        file: SERVICE,
        from: "profile.drain_move(LAST_MOVE)",
        to: "profile.drain_move(Duration::ZERO)",
        catch: Catch::Test(
            "move_wait",
            "ending_the_service_during_a_move_leaves_nothing_unresolved",
        ),
    },
    Bug {
        breaks: WAIT,
        name: "during shutdown a download continues while a move waits",
        file: SERVICE,
        from: "fetches.cancel_all();",
        to: "let _ = fetches;",
        catch: Catch::Test("move_wait", "ending_with_a_missing_reply_stays_stopped_and_warns"),
    },
    Bug {
        breaks: FILES,
        name: "a failed listing keeps a move confirmation",
        file: DOWNLOADS,
        from: "profile.end_move_sweep(account, name);",
        to: "",
        catch: Catch::Daemon(RELIST),
    },
    Bug {
        breaks: FILES,
        name: "an interrupted listing keeps a move confirmation",
        file: DOWNLOADS,
        from: "if !pair.fresh()\n            && let Some((account, _))",
        to: "if pair.checks.failures > 0 && let Some((account, _))",
        catch: Catch::Daemon(RELIST),
    },
    Bug {
        breaks: "a successful listing keeps the current batch of move checks",
        name: "a successful listing discards a move confirmation",
        file: DOWNLOADS,
        from: "if !pair.fresh()\n            && let Some((account, _))",
        to: "if let Some((account, _))",
        catch: Catch::Daemon(RELIST),
    },
    Bug {
        breaks: FILES,
        name: "a pending message lets the worker publish before the check",
        file: DOWNLOADS,
        from: "!pair.current_plan() || pair.affected(worker.file, self.hints.as_ref())",
        to: "!pair.current_plan()",
        catch: Catch::Daemon("service::auth::tests::dispatch::a_message_before_settlement_keeps_the_stage_private"),
    },
    Bug {
        breaks: FILES,
        name: "a pending message lets a completed stage publish during cooldown",
        file: DOWNLOADS,
        from: "pair.affected(op.mapping.id, self.hints.as_ref())",
        to: "false",
        catch: Catch::Daemon("service::auth::tests::dispatch::a_message_before_settlement_keeps_the_stage_private"),
    },
    Bug {
        breaks: WAIT,
        name: "a pending message takes the start after a long comparison",
        file: DOWNLOADS,
        from: "if !scheduled\n            && std::mem::take(&mut self.surveyed)",
        to: "if check.is_none()\n            && std::mem::take(&mut self.surveyed)",
        catch: Catch::Daemon("service::auth::tests::dispatch::a_message_during_comparison_leaves_a_start_before_the_next_check"),
    },
    Bug {
        breaks: WAIT,
        name: "a pending message blocks unrelated resumes in both pairs",
        file: DOWNLOADS,
        from: "pair.affected(op.mapping.id, self.hints.as_ref())",
        to: "pair.hint.at().is_some()",
        catch: Catch::Daemon("service::auth::tests::dispatch::unrelated_messages_leave_both_pairs_a_turn_to_publish"),
    },
    Bug {
        breaks: FILES,
        name: "a pending message about a second move is lost during cooldown",
        file: EVENTS,
        from: "self.files.extend(files);",
        to: "if now >= self.calm { self.files.extend(files); }",
        catch: Catch::Daemon("service::auth::tests::dispatch::a_message_during_comparison_leaves_a_start_before_the_next_check"),
    },
    Bug {
        breaks: WAIT,
        name: "a pending message blocks an unrelated worker",
        file: DOWNLOADS,
        from: "pair.affected(worker.file, self.hints.as_ref())",
        to: "pair.hint.at().is_some()",
        catch: Catch::Daemon("service::auth::tests::dispatch::a_message_during_comparison_leaves_a_start_before_the_next_check"),
    },
    Bug {
        breaks: WAIT,
        name: "a long comparison loses every start to the next listing",
        file: DOWNLOADS,
        from: "if crossed {",
        to: "if false {",
        catch: Catch::Daemon("service::auth::tests::dispatch::queued_download_waits_for_a_fresh_listing"),
    },
    Bug {
        breaks: FILES,
        name: "a finished download appears after a failed comparison",
        file: DOWNLOADS,
        from: "!pair.current_plan() || pair.affected(worker.file, self.hints.as_ref())",
        to: "!pair.fresh() || pair.affected(worker.file, self.hints.as_ref())",
        catch: Catch::Daemon("service::auth::tests::dispatch::a_worker_finishing_after_a_failed_comparison_stays_private"),
    },
    Bug {
        breaks: "a returning folder waits for changes to listed items",
        name: "a returning folder follows a move already reversed",
        file: MOVES,
        from: "!pending(next.id) && !next.over.is_some_and(pending)",
        to: "!next.over.is_some_and(pending)",
        catch: Catch::Test("events", "returning::a_returning_folder_waits_for_the_reversal_already_announced"),
    },
    Bug {
        breaks: "a returning folder preserves unfinished downloads",
        name: "a returning folder drops a stage missing from the listing",
        file: REMOVALS,
        from: "pending_change(op.mapping.id) || pending_change(op.directory.parent)",
        to: "pending_change(op.directory.parent)",
        catch: Catch::Test("events", "returning::a_stage_survives_a_move_out_of_the_pair_and_back_before_retry"),
    },
    Bug {
        breaks: WAIT,
        name: "a returning folder waits for every busy file",
        file: DOWNLOADS,
        from: "self.affected(self.settings.remote, hints)",
        to: "(self.hint.affects(|_| true) || hints.is_some_and(|queue| queue.affects(|_| true)))",
        catch: Catch::Test("events", "returning::updates_during_each_listing_let_another_file_in_the_returning_pair_arrive"),
    },
    Bug {
        breaks: "a returning folder confirms a removal with a fresh listing",
        name: "a returning folder records a removal before the reversal",
        file: "crates/sync-core/src/profile/operation/restore.rs",
        from: "let pending = listing.pending;",
        to: "let pending = |_: u64| false;",
        catch: Catch::Test("events", "returning::a_returning_folder_waits_for_the_reversal_already_announced"),
    },
    Bug {
        breaks: "a returning folder preserves unfinished downloads",
        name: "a returning folder forgets the missing grandparent",
        file: DOWNLOADS,
        from: "!source.catalog.holds(file)",
        to: "false",
        catch: Catch::Test("events", "returning::a_stage_survives_when_only_its_missing_grandparent_announces_its_return"),
    },
    Bug {
        breaks: "moving a folder shares one comparison across files",
        name: "the move plan is discarded after each reply",
        file: MOVES,
        from: "plan.waiting = None;",
        to: "plan.waiting = Some(worker.attempt.clone());",
        catch: Catch::Core("profile::operation::removals::reserved::scheduled_moves_share_comparisons_even_with_unrelated_files"),
    },
    Bug {
        breaks: "moves follow the current listing",
        name: "the move plan survives a new listing",
        file: MOVES,
        from: "plan.listing.as_ptr() != Arc::as_ptr(catalog)",
        to: "false",
        catch: Catch::Core("profile::operation::removals::reserved::stop_and_relisting_each_require_a_new_comparison_between_moves"),
    },
    Bug {
        breaks: FILES,
        name: "the move plan ignores a new folded name",
        file: MOVES,
        from: "if crate::filenames::key(local) == folded {",
        to: "if local == target && crate::filenames::key(local) == folded {",
        catch: Catch::Core("profile::operation::removals::reserved::a_folded_name_blocks_a_cached_file"),
    },
    Bug {
        breaks: FILES,
        name: "the move plan accepts a differently capitalized path",
        file: MOVES,
        from: "if entry?.file_name().to_bytes() == name.as_bytes() {",
        to: "if entry?.file_name().to_bytes().eq_ignore_ascii_case(name.as_bytes()) {",
        catch: Catch::Core("profile::operation::moves::a_cached_path_requires_the_listed_spelling_of_every_component"),
    },
    Bug {
        breaks: WAIT,
        name: "the move plan keeps one more file than the batch limit",
        file: MOVES,
        from: "ready.take(MOVES - 1).take_while(reusable)",
        to: "ready.take(MOVES).take_while(reusable)",
        catch: Catch::Core("profile::operation::removals::reserved::a_folder_rename_reuses_only_sixteen_moves"),
    },
    Bug {
        breaks: "a returning folder waits for changes to listed items",
        name: "a returning folder ignores a reversal at rename",
        file: MOVES,
        from: "if !current(file) {",
        to: "if false {",
        catch: Catch::Core("profile::operation::removals::tests::moved::a_reversal_at_the_rename_leaves_the_file_and_moves_its_sibling"),
    },
    Bug {
        breaks: "a returning folder confirms a removal with a fresh listing",
        name: "a returning folder ignores a change during removal",
        file: "crates/sync-core/src/profile/operation/restore.rs",
        from: "if ids.len() == count && ids.iter().copied().any(pending) {",
        to: "if false {",
        catch: Catch::Core("profile::operation::removals::tests::moved::a_hint_during_removal_confirmation_keeps_the_receipt"),
    },
    Bug {
        breaks: "a returning folder waits for changes to listed items",
        name: "a returning folder replaces an ID during a reversal",
        file: REMOVALS,
        from: "if ids.iter().copied().any(pending) {",
        to: "if false {",
        catch: Catch::Core("profile::operation::removals::tests::renewed::a_hint_at_recording_keeps_the_previous_id_until_refresh"),
    },
    Bug {
        breaks: DELETION,
        name: "a queued survey runs after a failed listing",
        file: DOWNLOADS,
        from: "pair.next_survey(hints).is_some_and",
        to: "pair.survey.is_some_and",
        catch: Catch::Daemon(QUEUED),
    },
    Bug {
        breaks: "a failed listing sleeps until retry",
        name: "a queued survey wakes the daemon during listing backoff",
        file: DOWNLOADS,
        from: "pair.next_survey(self.hints.as_ref()),",
        to: "pair.survey,",
        catch: Catch::Daemon(QUEUED),
    },
    Bug {
        breaks: DELETION,
        name: "a free slot starts a stale download",
        file: DOWNLOADS,
        from: "!self.next.is_empty() && self.current_plan()",
        to: "!self.next.is_empty()",
        catch: Catch::Daemon(QUEUED),
    },
    Bug {
        breaks: FILES,
        name: "a finished download appears after a failed listing",
        file: DOWNLOADS,
        from: "!pair.current_plan() || pair.affected(worker.file, self.hints.as_ref())",
        to: "false",
        catch: Catch::Test("downloads", "a_finished_download_waits_for_a_fresh_listing_and_comparison"),
    },
    Bug {
        breaks: REVIEW,
        name: "add progress reaches a terminal with --yes",
        file: FOLDER,
        from: "if !yes && io::stderr().is_terminal()",
        to: "if io::stderr().is_terminal()",
        catch: Catch::Test("commands", "add_with_yes_keeps_progress_off_the_terminal"),
    },
    Bug {
        breaks: REVIEW,
        name: "add progress repeats a count instead of a heartbeat",
        file: SERVICE,
        from: "Some(items) if last != Some(items)",
        to: "Some(items) if true || last != Some(items)",
        catch: Catch::Test("commands", "add_reports_a_count_once_during_a_wait_and_stop_cancels_it"),
    },
    Bug {
        breaks: REVIEW,
        name: "add progress warns one item too late",
        file: ADDING,
        from: "count >= (most * 4).div_ceil(5)",
        to: "count > (most * 4).div_ceil(5)",
        catch: Catch::Test("commands", "add_names_each_limit_at_four_fifths_before_the_question"),
    },
    Bug {
        breaks: ACCESS,
        name: "a downloaded file stays private",
        file: OPERATION,
        from: "                    self.give_access(&op, &scratch, &poll.dir, file)?;\n",
        to: "",
        catch: Catch::Test("access", "a_download_has_the_access_of_any_new_file_in_its_folder"),
    },
    Bug {
        breaks: ACCESS,
        name: "a part of a file has the access of a whole one",
        file: OPERATION,
        from: "            Mode::RUSR | Mode::WUSR,\n",
        to: "            Mode::RUSR | Mode::WUSR | Mode::RGRP,\n",
        catch: Catch::Test("access", "a_kill_around_the_change_of_access_changes_nothing"),
    },
    Bug {
        breaks: ACCESS,
        name: "a new version loses the access of the old one",
        file: ACCESS_FILE,
        from: "(old.mode() & 0o777, old.gid())",
        to: "(0o600, old.gid())",
        catch: Catch::Test("access", "a_new_version_keeps_the_access_of_the_old_file"),
    },
    #[cfg(target_os = "linux")]
    Bug {
        breaks: ACCESS,
        name: "an ACL that cannot be copied counts as none",
        file: ACCESS_FILE,
        from: "if copied == Ok(false) {",
        to: "if copied != Ok(true) {",
        catch: Catch::Test("access", "a_download_stays_private_when_its_acl_cannot_be_copied"),
    },
    Bug {
        breaks: APPLIED,
        name: "a file that arrives ends every preview",
        file: PROFILE,
        from: "self.forgive_arrivals(&proposal.preview, &mut current)?;",
        to: "",
        catch: Catch::Test("commands", "apply_works_while_files_arrive"),
    },
    Bug {
        breaks: APPLIED,
        name: "an edit of an arrived file keeps the preview",
        file: REVIEW_FILE,
        from: "found.is_ok_and(|found| found == Some(*file))",
        to: "found.is_ok()",
        catch: Catch::Core("profile::operation::removals::tests::renamed::only_arrivals_of_sync_keep_a_preview"),
    },
    Bug {
        breaks: APPLIED,
        name: "an arrived file in the way keeps the preview",
        file: REVIEW_FILE,
        from: "other.is_none_or(|other| other == id)",
        to: "true",
        catch: Catch::Core("profile::operation::removals::tests::renamed::only_arrivals_of_sync_keep_a_preview"),
    },
    #[cfg(target_os = "linux")]
    Bug {
        breaks: APPLIED,
        name: "a copy of a pair on another drive is accepted",
        file: REVIEW_FILE,
        from: "let checked = self.check_copy(account, &preview.settings.pairs[name].local);",
        to: "let checked = Ok::<(), io::Error>(());",
        catch: Catch::Test("add", "a_pair_on_another_drive_can_change_and_a_copy_of_it_is_refused"),
    },
    #[cfg(target_os = "linux")]
    Bug {
        breaks: APPLIED,
        name: "a pair on another drive counts as a copy",
        file: STAGE,
        from: "&& !self.bindings.owns(account, &dir, &File::open(&self.root)?)",
        to: "",
        catch: Catch::Test("add", "a_pair_on_another_drive_can_change_and_a_copy_of_it_is_refused"),
    },
    #[cfg(target_os = "linux")]
    Bug {
        breaks: APPLIED,
        name: "a changed pair needs its old folder",
        file: FOLDERS,
        from: "if file && !next.is_some_and(|next| next.is_same(pair)) {",
        to: "if false && !next.is_some_and(|next| next.is_same(pair)) {",
        catch: Catch::Test("add", "a_pair_on_another_drive_can_change_and_a_copy_of_it_is_refused"),
    },
    Bug {
        breaks: SEPARATE,
        name: "a folder inside the one of a missing pair is accepted",
        file: LOCAL,
        from: "|| self.parents.contains(&other.id)",
        to: "",
        catch: Catch::Test("add", "two_pairs_never_work_in_one_folder_after_the_drive_comes_back_elsewhere"),
    },
    Bug {
        breaks: SEPARATE,
        name: "another way to the place of a missing folder is accepted",
        file: LOCAL,
        from: "*id == nearest && super::nested(",
        to: "false && *id == nearest && super::nested(",
        catch: Catch::Core("folders::local::a_missing_folder_overlaps_by_the_place_that_it_would_get"),
    },
    Bug {
        breaks: SEPARATE,
        name: "a sibling can download under a replaced parent",
        file: LOCAL,
        from: "if old != now && self.parents.contains(now) {",
        to: "if false && old != now && self.parents.contains(now) {",
        catch: Catch::Test("add", "add_waits_for_a_replaced_parent"),
    },
    Bug {
        breaks: SEPARATE,
        name: "a folder that does not open counts as missing",
        file: LOCAL,
        from: "root_was_missing(error) || other() == Some(true)",
        to: "root_was_missing(error) || other() != Some(true)",
        catch: Catch::Test("add", "a_folder_that_sync_cannot_open_is_not_missing"),
    },
    #[cfg(target_os = "linux")]
    Bug {
        breaks: SEPARATE,
        name: "a device number counts as the ID of a drive",
        file: LOCAL,
        from: "self.volume().filter(|id| *id > u64::from(u32::MAX))",
        to: "self.volume()",
        catch: Catch::Core("folders::local::a_drive_without_an_id_of_its_own_never_counts_as_away"),
    },
    Bug {
        breaks: APPLIED,
        name: "the place of a removed missing folder stays taken",
        file: FOLDERS,
        from: "Err(error) if root_was_missing(&error) => (),",
        to: "Err(error) if false && root_was_missing(&error) => (),",
        catch: Catch::Test("add", "a_missing_drive_stops_only_its_own_pair"),
    },
    Bug {
        breaks: SEPARATE,
        name: "a missing folder whose parent does not open yet overlaps nothing",
        file: LOCAL,
        from: "Err(error) if super::is_waiting(&error) => Err(error),",
        to: "Err(error) if false && super::is_waiting(&error) => Err(error),",
        catch: Catch::Test("door", "a_missing_folder_that_does_not_open_yet_still_blocks"),
    },
    Bug {
        breaks: SEPARATE,
        name: "an existing parent can be a returned pair",
        file: LOCAL,
        from: "if known.iter().any(|root| root.id == id) {",
        to: "if false && known.iter().any(|root| root.id == id) {",
        catch: Catch::Core("folders::local::a_pair_returns_when_mkdir_finds_an_existing_folder"),
    },
    Bug {
        breaks: SEPARATE,
        name: "the nearest existing parent hides a returned pair",
        file: LOCAL,
        from: "|| known.iter().any(|root| parents.contains(&root.id))",
        to: "",
        catch: Catch::Core("folders::local::a_pair_returns_before_the_parent_search"),
    },
    Bug {
        breaks: SEPARATE,
        name: "a new folder keeps the identity of a missing one",
        file: LOCAL,
        from: "Ok(known.any(|root| root.id == id || root.parents.contains(&id)))",
        to: "Ok(known.any(|root| root.id == id && root.parents.contains(&id)))",
        catch: Catch::Core("folders::local::a_new_folder_never_gets_the_identity_of_a_missing_pair"),
    },
    Bug {
        breaks: APPLIED,
        name: "folders preview needs an unchanged missing pair",
        file: FOLDERS,
        from: "(file || unreviewed) && known.is_away",
        to: "(file || (change == Change::Add && unreviewed)) && known.is_away",
        catch: Catch::Test("commands", "folders_preview_keeps_an_unchanged_missing_pair"),
    },
    Bug {
        breaks: APPLIED,
        name: "a missing drive blocks the changes of every folder",
        file: FOLDERS,
        from: "if (file || unreviewed) && known.is_away(&pair.local, &error) =>",
        to: "if false && known.is_away(&pair.local, &error) =>",
        catch: Catch::Test("add", "a_missing_drive_stops_only_its_own_pair"),
    },
    Bug {
        breaks: APPLIED,
        name: "an edit right before the save is lost",
        file: PROFILE,
        from: "if self.config()? != text {",
        to: "if false {",
        catch: Catch::Core("profile::operation::removals::tests::renamed::an_edit_right_before_the_save_ends_it"),
    },
    Bug {
        breaks: APPLIED,
        name: "two new folders each count the whole drive",
        file: REVIEW_FILE,
        from: "added.fits = empty || needed[&added.drive] <= added.free;",
        to: "let _ = (empty, &added.fits, &needed);",
        catch: Catch::Core("profile::operation::removals::tests::renamed::new_folders_on_one_drive_share_its_space"),
    },
    Bug {
        breaks: APPLIED,
        name: "a pair without downloads does not fit",
        file: REVIEW_FILE,
        from: "let empty = added.totals.download.bytes == 0;",
        to: "let empty = false;",
        catch: Catch::Core("profile::operation::removals::tests::renamed::a_pair_without_downloads_fits_beside_a_folder_that_is_too_large"),
    },
    #[cfg(target_os = "linux")]
    Bug {
        breaks: APPLIED,
        name: "folders on two drives share one space",
        file: PROFILE,
        from: "drive: nearest.metadata()?.dev(),",
        to: "drive: 0,",
        catch: Catch::Core("profile::operation::removals::tests::renamed::folders_on_two_drives_each_have_their_own_space"),
    },
    #[cfg(target_os = "linux")]
    Bug {
        breaks: EDITED,
        name: "an edit that Sync cannot read for a moment is forgotten",
        file: EDITS,
        from: "Some((error.to_string(), Instant::now() + AGAIN))",
        to: "None",
        catch: Catch::Test("edits", "an_edit_that_sync_cannot_read_for_a_moment_is_tried_again"),
    },
    Bug {
        breaks: EDITED,
        name: "a retry of the settings never ends",
        file: EDITS,
        from: "self.edits.failed = match &edit {",
        to: "let _ = match &edit {",
        catch: Catch::Core("profile::edits::tests::a_retry_ends_when_nothing_waits"),
    },
    Bug {
        breaks: APPLIED,
        name: "a failed save shows the error of the system",
        file: PROFILE,
        from: "saved.map_err(|error| unwritten(SAVE, &self.root, error))",
        to: "saved",
        catch: Catch::Test("commands", "a_change_that_sync_cannot_save_says_what_helps"),
    },
    Bug {
        breaks: APPLIED,
        name: "an expired preview asks to start Sync",
        file: DISPATCH,
        from: "            profile.check_preview(token)?;\n",
        to: "            let _ = token;\n",
        catch: Catch::Test("edits", "an_expired_preview_says_so_while_sync_is_stopped"),
    },
    Bug {
        breaks: APPLIED,
        name: "a new name starts a paused folder pair",
        file: FOLDERS,
        from: ".map_or(name, |(key, _)| key)",
        to: ".map_or(name, |_| name)",
        catch: Catch::Core("profile::operation::removals::tests::renamed::only_a_new_name_for_the_same_folders_keeps_the_pause"),
    },
    Bug {
        breaks: APPLIED,
        name: "a preview hides that deleted files download again",
        file: JOURNAL,
        from: "Some(Committed(_) | Recovered(_) | Removed(_))",
        to: "Some(Committed(_) | Recovered(_))",
        catch: Catch::Core("profile::operation::removals::tests::renamed::a_crash_leaves_the_old_settings_or_the_new_ones"),
    },
    Bug {
        breaks: APPLIED,
        name: "a settings file that came back is written over",
        file: REVIEW_FILE,
        from: "RenameFlags::NOREPLACE",
        to: "RenameFlags::empty()",
        catch: Catch::Test("commands", "apply_names_what_it_cannot_use_and_writes_a_missing_file_back"),
    },
    Bug {
        breaks: EDITED,
        name: "an excluded file downloads to its end",
        file: REMOVALS,
        from: "(!current || excluded)",
        to: "!current",
        catch: Catch::Test("edits", "a_pattern_stops_its_running_download_until_it_is_gone"),
    },
    Bug {
        breaks: EDITED,
        name: "an edit that Sync cannot save is forgotten",
        file: EDITS,
        from: "self.edits.failed = Some((text.clone(), Instant::now() + AGAIN));",
        to: "",
        catch: Catch::Test("edits", "an_edit_that_sync_cannot_save_is_named_and_tried_again"),
    },
    Bug {
        breaks: EDITED,
        name: "an edit that Sync cannot save is written every second",
        file: EDITS,
        from: "(text.clone(), Instant::now() + AGAIN)",
        to: "(text.clone(), Instant::now())",
        catch: Catch::Test("edits", "an_edit_that_sync_cannot_save_is_named_and_tried_again"),
    },
    Bug {
        breaks: EDITED,
        name: "a restart deletes the only copy of an edit",
        file: PROFILE,
        from: "text == profile.active\n                    || files.config().is_ok_and(|config| config == text)",
        to: "profile.unchanged(&profile.active)\n                    || files.config().is_ok_and(|config| config == text)",
        catch: Catch::Core("profile::tests::a_restart_keeps_the_only_copy_of_an_edit"),
    },
    Bug {
        breaks: EDITED,
        name: "a restart deletes an edit that only removed lines",
        file: PROFILE,
        from: "text == *next",
        to: "next.starts_with(&text)",
        catch: Catch::Core("profile::tests::a_restart_keeps_an_edit_that_only_removed_lines"),
    },
    Bug {
        breaks: EDITED,
        name: "a restart deletes a prefix edit after another save",
        file: PROFILE,
        from: "text == *next",
        to: "next.starts_with(&text) && !profile.unchanged(next)",
        catch: Catch::Core("profile::tests::a_restart_keeps_a_prefix_after_a_third_edit"),
    },
    Bug {
        breaks: EDITED,
        name: "a restart deletes a prefix edit after restoring the original",
        file: PROFILE,
        from: "text == *next",
        to: "next.starts_with(&text) && profile.unchanged(&profile.active)",
        catch: Catch::Core("profile::tests::a_restart_keeps_a_prefix_after_restoring_the_original"),
    },
    Bug {
        breaks: EDITED,
        name: "a command replaces a pending edit while staging",
        file: PROFILE,
        from: "CWD, pending, RenameFlags::NOREPLACE",
        to: "CWD, pending, RenameFlags::empty()",
        catch: Catch::Core("profile::tests::staging_never_replaces_an_existing_pending_edit"),
    },
    Bug {
        breaks: WAIT,
        name: "a cancellation interrupted by a crash never ends",
        file: REMOVALS,
        from: "unfit.cancelling.push(op);",
        to: "",
        catch: Catch::Core(
            "profile::operation::removals::tests::renewed::a_crash_while_cancelling_a_started_download_still_cancels_it",
        ),
    },
    Bug {
        breaks: WAIT,
        name: "an interrupted cancellation blocks unrelated downloads",
        file: REMOVALS,
        from: "if !scheduled && !cleanup.is_empty() {",
        to: "if !cleanup.is_empty() {",
        catch: Catch::Test("downloads", "an_interrupted_cancellation_checks_only_its_stage_while_other_files_arrive"),
    },
    Bug {
        breaks: WAIT,
        name: "an interrupted cancellation lets the same file download under a new ID",
        file: REMOVALS,
        from: " || op.holds_cancelled_name(id, catalog)",
        to: "",
        catch: Catch::Core(
            "profile::operation::removals::tests::renewed::an_interrupted_cancellation_holds_its_successor_until_the_stage_is_checked",
        ),
    },
    Bug {
        breaks: WAIT,
        name: "a cancellation check counts as a running download during a move",
        file: DOWNLOADS,
        from: "transfer: (!cancelling).then(",
        to: "transfer: (!cancelling || missing == 0).then(",
        catch: Catch::Test("downloads", "an_interrupted_cancellation_checks_only_its_stage_while_other_files_arrive"),
    },
    Bug {
        breaks: EDITED,
        name: "Sync looks at the settings only between two downloads",
        file: SERVICE,
        from: "let _ = profile.watch();",
        to: "",
        catch: Catch::Test("edits", "an_edit_applies_while_many_small_files_arrive"),
    },
    Bug {
        breaks: EDITED,
        name: "a client that asks often takes a half-saved file",
        file: SERVICE,
        from: "            profile.unused()\n        }\n",
        to: "            profile.refresh().err().map(|err| err.to_string())\n        }\n",
        catch: Catch::Test("edits", "a_client_that_asks_often_takes_no_half_saved_file"),
    },
    Bug {
        breaks: EDITED,
        name: "a list goes on after an edit of the settings",
        file: DISPATCH,
        from: "                | Command::More { .. }\n                | Command::Retry { .. }",
        to: "                | Command::Retry { .. }",
        catch: Catch::Test("browse", "a_list_expires_when_settings_change_or_the_next_scan_fails"),
    },
    Bug {
        breaks: EDITED,
        name: "a scan uses an edit that waits",
        file: PROFILE,
        from: "let settings = parse(&self.active)?",
        to: "let settings = parse(&self.config()?)?",
        catch: Catch::Test("edits", "an_edit_never_stops_downloads_and_says_what_waits"),
    },
    Bug {
        breaks: EDITED,
        name: "an edit that waits stops downloads",
        file: PROFILE,
        from: "let settings = Self::saved_settings(&self.active, account)?;\n        let pairs",
        to: "if self.unused().is_some() { return Err(io::Error::other(STALE)); }\n        let settings = Self::saved_settings(&self.active, account)?;\n        let pairs",
        catch: Catch::Test("edits", "a_restart_goes_on_with_the_last_settings"),
    },
    Bug {
        breaks: EDITED,
        name: "a half-saved file can remove a folder",
        file: EDITS,
        from: "if places(&accounts) != places(&previous) {",
        to: "if false && places(&accounts) != places(&previous) {",
        catch: Catch::Test("edits", "a_half_saved_file_changes_no_folder_and_the_next_look_repairs_the_rest"),
    },
    Bug {
        breaks: EDITED,
        name: "one look is enough to take an edit",
        file: EDITS,
        from: "self.failed = None;\n            return false;",
        to: "self.failed = None;",
        catch: Catch::Test("edits", "a_half_saved_file_changes_no_folder_and_the_next_look_repairs_the_rest"),
    },
    Bug {
        breaks: EDITED,
        name: "Sync never looks at the settings by itself",
        file: EDITS,
        from: "if self.edits.settled() {",
        to: "if false && self.edits.settled() {",
        catch: Catch::Test("edits", "a_harmless_edit_applies_without_a_command"),
    },
    Bug {
        breaks: EDITED,
        name: "an edit from the time without Sync comes too late",
        file: SERVICE,
        from: "let _ = profile.refresh();\n    loop {",
        to: "loop {",
        catch: Catch::Test("edits", "a_restart_goes_on_with_the_last_settings"),
    },
    Bug {
        breaks: EDITED,
        name: "a kept edit beside the settings stops the start",
        file: PROFILE,
        from: "} else if profile.revision == 0 {",
        to: "} else if true {",
        catch: Catch::Test("edits", "a_kept_edit_beside_the_settings_never_stops_downloads"),
    },
    Bug {
        breaks: EDITED,
        name: "a command writes over an edit of the same moment",
        file: PROFILE,
        from: "if displaced != self.active {",
        to: "if false && displaced != self.active {",
        catch: Catch::Core("profile::tests::editor_and_process_exit_at_each_save_boundary"),
    },
    Bug {
        breaks: EDITED,
        name: "a restart deletes an editor save identical to the command",
        file: PROFILE,
        from: "Some(*inode) == staged_inode",
        to: "Some(*inode) == staged_inode || staged_inode.is_some()",
        catch: Catch::Core("profile::tests::an_exit_at_exchange_keeps_an_identical_edit_after_a_third_edit"),
    },
    Bug {
        breaks: EDITED,
        name: "a new pattern hides the old file of an update",
        file: EDITS,
        from: "true => self.return_changed(&text),",
        to: "true => Ok(()),",
        catch: Catch::Core("profile::operation::removals::tests::a_new_pattern_returns_the_old_file_of_an_interrupted_update"),
    },
    Bug {
        breaks: EDITED,
        name: "a look costs work without an edit",
        file: EDITS,
        from: "!std::mem::replace(&mut self.read, true)",
        to: "true",
        catch: Catch::Test("edits", "an_idle_sync_writes_nothing"),
    },
    Bug {
        breaks: "a problem says what helps",
        name: "a deleted put.io folder is only a failed check",
        file: DOWNLOADS,
        from: "if is_gone(&error) {",
        to: "if false && is_gone(&error) {",
        catch: Catch::Test("short", "a_put_io_folder_that_is_gone_says_which_one_and_what_helps"),
    },
    Bug {
        breaks: "a problem says what helps",
        name: "a folder that returned stays gone",
        file: DISPATCH,
        from: "known.follow(&catalog, remote);",
        to: "",
        catch: Catch::Test("short", "a_folder_that_returns_is_never_called_gone"),
    },
    Bug {
        breaks: "a problem says what helps",
        name: "a deleted put.io folder is a failed request",
        file: CLIENT,
        from: "Some(\"FileNotFound\" | \"NotFound\") =>",
        to: "Some(\"FileNotFound\") =>",
        catch: Catch::Test("short", "a_deleted_folder_does_not_stop_the_others"),
    },
    Bug {
        breaks: "a problem says what helps",
        name: "a web page can say that a put.io folder is gone",
        file: CATALOG,
        from: "== (Some(404), Some(ApiCode::FileNotFound)) =>",
        to: "== (Some(404), error.code) =>",
        catch: Catch::Test("short", "only_put_io_can_say_that_a_folder_is_gone"),
    },
    Bug {
        breaks: "a problem says what helps",
        name: "a failed command hides every folder",
        file: DISPATCH,
        from: "Listing::Verified(known) if Some(known.account()) == account => known,",
        to: "Listing::Verified(known) if false && Some(known.account()) == account => known,",
        catch: Catch::Test("short", "a_failed_command_keeps_the_folders"),
    },
    Bug {
        breaks: "a folder command needs only the name of the folder",
        name: "a short command sends an old revision",
        file: SHORT,
        from: "return Ok((account, seen.revision));",
        to: "return Ok((account, 1));",
        catch: Catch::Test("short", "a_folder_name_is_enough_for_every_folder_command"),
    },
    Bug {
        breaks: "the list of problems is complete",
        name: "a list that another client ended is not read again",
        file: SHORT,
        from: "Err(_) if tries < TRIES => continue 'list,",
        to: "Err(_) if tries < TRIES => return Ok(items),",
        catch: Catch::Test("screens", "a_list_that_another_client_ends_is_read_again_in_full"),
    },
    Bug {
        breaks: "a name cannot change the terminal",
        name: "JSON prints hidden characters as they are",
        file: SCREENS,
        from: "match hidden(c) && c != '\\n' {",
        to: "match false && hidden(c) {",
        catch: Catch::Test("screens", "a_name_cannot_forge_a_line_and_json_keeps_it_exactly"),
    },
    Bug {
        breaks: ALONE,
        name: "an odd folder takes the name of a normal folder",
        file: NAMES,
        from: "if !directory || safe == name {",
        to: "if !directory || !safe.is_empty() {",
        catch: Catch::Test("downloads", "an_odd_name_never_stops_the_item_that_has_the_name"),
    },
    Bug {
        breaks: ALONE,
        name: "a file takes the name of a folder",
        file: FILENAMES,
        from: "names.sort_by_key(|(id, _)| !first(*id));",
        to: "let _ = first;",
        catch: Catch::Test("downloads", "an_odd_name_never_stops_the_item_that_has_the_name"),
    },
    Bug {
        breaks: ALONE,
        name: "a file stops the folder with the same name",
        file: PLANNER,
        from: "|| !folders.contains_key(item.name.as_str()))",
        to: "|| !item.name.is_empty())",
        catch: Catch::Test("downloads", "an_odd_name_never_stops_the_item_that_has_the_name"),
    },
    Bug {
        breaks: PLACE,
        name: "a name on put.io can hold a path",
        file: NAMES,
        from: "c == '/' || c.is_control()",
        to: "c.is_control()",
        catch: Catch::Test("downloads", "odd_names_download_and_unusable_places_hold_back_only_themselves"),
    },
    Bug {
        breaks: ALONE,
        name: "a very deep folder stops its folder pair",
        file: PLAN,
        from: "local::LEVELS.. => 0,",
        to: "local::LEVELS.. => 1024,",
        catch: Catch::Test("downloads", "odd_names_download_and_unusable_places_hold_back_only_themselves"),
    },
    Bug {
        breaks: FILES,
        name: "a file that moved to an unusable place counts as deleted",
        file: NAMES,
        from: "let node = catalog.directory(parent)?;",
        to: "let Some(node) = catalog.directory(parent).ok().filter(|node| node.depth < 64) else { continue };",
        catch: Catch::Test("downloads", "a_synced_file_follows_odd_names_and_stays_without_a_usable_place"),
    },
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
        catch: Catch::Hunt(&["problem-is-refused", "refusal-has-a-reason"]),
    },
    Bug {
        breaks: PLACE,
        name: "a Sync folder inside another one is accepted",
        file: LOCAL,
        from: "if nested(&sub, &path)? {",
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
        breaks: "Stop distinguishes the refusing service from its replacement",
        name: "a refused Stop accepts a different peer",
        file: REACH,
        from: "sync_client::process(&self.profile).is_ok_and(|current| current == pid)",
        to: "sync_client::process(&self.profile).is_ok_and(|current| current > 1)",
        catch: Catch::Test("lifecycle", "a_running_reply_to_stop_only_ends_the_same_service"),
    },
    Bug {
        breaks: STOPS,
        name: "an unsaved stop is acknowledged",
        file: JOURNAL,
        from: "if stopped(db)? != requested {",
        to: "if stopped(db)? != requested && !requested {",
        catch: Catch::Test("lifecycle", "an_unsaved_stop_ends_the_service_without_promising_a_restart_will_hold"),
    },
    Bug {
        breaks: "a service starts while a command reads the saved stop",
        name: "a starting service gives up on a briefly owned profile",
        file: "crates/sync-daemon/src/service/background.rs",
        from: "for _ in 0..20 {",
        to: "for _ in 0..0 {",
        catch: Catch::Test("lifecycle", "a_service_outlasts_a_command_that_reads_the_stop"),
    },
    Bug {
        breaks: STOPS,
        name: "Stop ends an older service before saving Stop",
        file: JOURNAL,
        from: "        pause()?;\n        lock.require_named(root)?;\n        lock.file.set_len(33)?;\n        lock.file.sync_all()?;",
        to: "        pause()?;\n        lock.require_named(root)?;",
        catch: Catch::Test("lifecycle", "an_older_service_ends_through_the_older_kernel_path"),
    },
    Bug {
        breaks: STOPS,
        name: "Stop marks a substituted owner lock",
        file: JOURNAL,
        from: "fn verify_owner(\n    root: &Path,\n    file: &File,\n    meta: &std::fs::Metadata,\n    expected: super::MarkStop,\n) -> io::Result<()> {\n    let _ = (root, meta);\n    match file.try_lock() {\n        Err(std::fs::TryLockError::WouldBlock) => (),\n        Ok(()) => {\n            let _ = file.unlock();\n            return Err(unverified());\n        }\n        Err(std::fs::TryLockError::Error(error)) => return Err(error),\n    }\n    #[cfg(target_os = \"linux\")]\n    {\n        check_peer(expected.peer, expected.peer_start, meta)?;\n    }\n    #[cfg(target_os = \"macos\")]\n    {\n        check_claim(root, expected)?;\n    }\n    #[cfg(not(any(target_os = \"linux\", target_os = \"macos\")))]\n    {\n        let _ = (root, expected.peer, expected.peer_start);\n    }\n    Ok(())\n}",
        to: "fn verify_owner(\n    root: &Path,\n    file: &File,\n    meta: &std::fs::Metadata,\n    expected: super::MarkStop,\n) -> io::Result<()> {\n    let _ = (root, file, meta, expected);\n    Ok(())\n}",
        catch: Catch::Test("lifecycle", "an_older_service_is_not_signaled_when_the_owner_lock_was_replaced"),
    },
    Bug {
        breaks: STOPS,
        name: "Stop accepts a peer that only opened the lock",
        file: JOURNAL,
        from: "        if fdinfo_owns(&info, pid) {",
        to: "        if true {",
        catch: Catch::Test("lifecycle", "stop_does_not_mark_another_owners_lock_for_a_replacement_peer"),
    },
    Bug {
        breaks: STOPS,
        name: "Stop gives up on Linux kernels without SO_PEERPIDFD",
        file: "crates/sync-client/src/lib.rs",
        from: "        if fd.is_none() && !NO_PIDFD_OPEN.get().copied().unwrap_or(false) {",
        to: "        if fd.is_none() {\n            return Err(io::Error::from_raw_os_error(nix::libc::ENOSYS));\n        }\n        if false {",
        catch: Catch::Test("lifecycle", "an_older_service_ends_through_the_older_kernel_path"),
    },
    Bug {
        breaks: STOPS,
        name: "Stop gives up on Linux kernels without pidfd_open",
        file: "crates/sync-client/src/lib.rs",
        from: "                let file = std::fs::OpenOptions::new()\n                    .read(true)\n                    .custom_flags(nix::libc::O_DIRECTORY | nix::libc::O_CLOEXEC)\n                    .open(format!(\"/proc/{id}\"))\n                    .map_err(|error| {\n                        if error.kind() == io::ErrorKind::NotFound {\n                            io::Error::new(\n                                io::ErrorKind::NotFound,\n                                \"The service ended before Sync could hold it.\",\n                            )\n                        } else {\n                            error\n                        }\n                    })?;\n                // SAFETY: into_raw_fd gives ownership to the OwnedFd.\n                Ok(unsafe { OwnedFd::from_raw_fd(file.into_raw_fd()) })",
        to: "                let _ = id;\n                return Err(io::Error::from_raw_os_error(nix::libc::ENOSYS));",
        catch: Catch::Test("lifecycle", "an_older_service_ends_through_the_older_kernel_path"),
    },
    Bug {
        breaks: STOPS,
        name: "Stop ignores a Linux kernel without pidfd_send_signal",
        file: "crates/sync-client/src/lib.rs",
        from: "        if NO_PIDFD_SIGNAL.get().copied().unwrap_or(false) {\n            return Err(missing_pidfd_signal());\n        }",
        to: "        let _ = NO_PIDFD_SIGNAL.get();",
        catch: Catch::Test("lifecycle", "a_kernel_without_pidfd_send_signal_refuses_to_end_a_service"),
    },
    Bug {
        breaks: STOPS,
        name: "a v24 End is sent to a replacement peer",
        file: "crates/sync-client/src/lib.rs",
        from: "        if !pin.same_peer(&stream) {",
        to: "        if !pin.same_peer(&stream) && false {",
        catch: Catch::Test("lifecycle", "a_v24_service_is_not_ended_through_a_replacement_peer"),
    },
    Bug {
        breaks: STOPS,
        name: "a cooperative v24 End trusts an unsaved Stop",
        file: REACH,
        from: "                Saved::Stopped(notice) => return Ok(notice),\n                Saved::Busy if Instant::now() < deadline => thread::sleep(POLL),",
        to: "                Saved::Stopped(notice) => return Ok(notice),\n                Saved::Allowed => return Ok(None),\n                Saved::Busy if Instant::now() < deadline => thread::sleep(POLL),",
        catch: Catch::Test("lifecycle", "a_v24_service_that_does_not_save_stop_is_not_trusted"),
    },
    Bug {
        breaks: STOPS,
        name: "the handover clears a concurrent Stop",
        file: REACH,
        from: "        let deadline = Instant::now() + DEADLINE;\n        while matches!(\n            self.saved_pinned(\"--is-stopped\", pin.as_ref())?,\n            Saved::Busy\n        ) {\n            if Instant::now() > deadline {\n                return Err(slow());\n            }\n            thread::sleep(POLL);\n        }\n        if let Some(pin) = pin {",
        to: "        let deadline = Instant::now() + DEADLINE;\n        while matches!(\n            self.saved_pinned(\"--is-stopped\", pin.as_ref())?,\n            Saved::Busy\n        ) {\n            if Instant::now() > deadline {\n                return Err(slow());\n            }\n            thread::sleep(POLL);\n        }\n        self.saved(\"--clear-stopped\")?;\n        if let Some(pin) = pin {",
        catch: Catch::Test("autostart", "a_stop_during_the_handover_is_not_cleared"),
    },
    Bug {
        breaks: STOPS,
        name: "the handover leaves Stop saved when it is interrupted",
        file: REACH,
        from: "        let deadline = Instant::now() + DEADLINE;\n        while matches!(\n            self.saved_pinned(\"--is-stopped\", pin.as_ref())?,\n            Saved::Busy\n        ) {",
        to: "        let deadline = Instant::now() + DEADLINE;\n        while matches!(\n            self.saved_pinned(\"--set-stopped\", pin.as_ref())?,\n            Saved::Busy\n        ) {\n            if Instant::now() > deadline {\n                return Err(slow());\n            }\n            thread::sleep(POLL);\n        }\n        while matches!(\n            self.saved_pinned(\"--is-stopped\", pin.as_ref())?,\n            Saved::Busy\n        ) {",
        catch: Catch::Test("autostart", "an_interrupted_handover_saves_no_stop"),
    },
    Bug {
        breaks: STOPS,
        name: "a replacement owner is marked after the old service ends",
        file: JOURNAL,
        from: "                        Err(std::fs::TryLockError::WouldBlock) => return Err(replaced()),",
        to: "                        Err(std::fs::TryLockError::WouldBlock) => {\n                            lock.file.set_len(33)?;\n                            lock.file.sync_all()?;\n                            return Ok(());\n                        }",
        catch: Catch::Test("lifecycle", "a_replacement_owner_is_not_marked_after_the_old_service_ends"),
    },
    Bug {
        breaks: STOPS,
        name: "Stop reports a replacement after the old owner exits",
        file: JOURNAL,
        from: "                if !peer_alive(expected) {\n                    // The old owner could have exited after try_lock returned\n                    // WouldBlock. Only a held lock after that can be a replacement.\n                    match lock.file.try_lock() {\n                        Ok(()) => break,\n                        Err(std::fs::TryLockError::WouldBlock) => return Err(replaced()),\n                        Err(std::fs::TryLockError::Error(error)) => return Err(error),\n                    }\n                }",
        to: "                if !peer_alive(expected) {\n                    return Err(replaced());\n                }",
        catch: Catch::Core("profile::journal::tests::mark_stop_marks_when_the_old_owner_exits_before_the_contention_check"),
    },
    Bug {
        breaks: LOGIN,
        name: "the handover ignores a changed profile before the login manager",
        file: REACH,
        from: "    fn pin_matches(&self, pin: &StopPin) -> Result<(), Failure> {\n        let changed = || {\n            Failure::Failed(\n                \"The profile moved or changed while Sync was finishing. The other profile was left alone. Run \\\"putio-sync status\\\", then try again.\".into(),\n            )\n        };\n        let directory = fs::symlink_metadata(&self.profile).map_err(|_| changed())?;\n        if !directory.is_dir()\n            || (directory.dev(), directory.ino()) != (pin.profile_dev, pin.profile_ino)\n        {\n            return Err(changed());\n        }\n        let lock = fs::symlink_metadata(self.profile.join(\"owner.lock\")).map_err(|_| changed())?;\n        if !lock.is_file() || (lock.dev(), lock.ino()) != (pin.lock_dev, pin.lock_ino) {\n            return Err(changed());\n        }\n        Ok(())\n    }\n\n    fn pin_env(command: &mut Process, pin: &StopPin) {\n        command.env(\"SYNC_MARK_PROFILE_DEV\", pin.profile_dev.to_string());\n        command.env(\"SYNC_MARK_PROFILE_INO\", pin.profile_ino.to_string());\n        command.env(\"SYNC_MARK_LOCK_DEV\", pin.lock_dev.to_string());\n        command.env(\"SYNC_MARK_LOCK_INO\", pin.lock_ino.to_string());\n    }\n\n    fn saved_pinned(&self, flag: &str, pin: Option<&StopPin>) -> Result<Saved, Failure> {\n        if let Some(pin) = pin {\n            self.pin_matches(pin)?;\n        } else if !self.profile.is_dir() {\n            return Ok(Saved::Unused);\n        }\n        let mut command = self.command(flag)?;\n        if let Some(pin) = pin {\n            Self::pin_env(&mut command, pin);\n        }\n",
        to: "    fn pin_matches(&self, _pin: &StopPin) -> Result<(), Failure> {\n        Ok(())\n    }\n\n    fn pin_env(command: &mut Process, pin: &StopPin) {\n        command.env(\"SYNC_MARK_PROFILE_DEV\", pin.profile_dev.to_string());\n        command.env(\"SYNC_MARK_PROFILE_INO\", pin.profile_ino.to_string());\n        command.env(\"SYNC_MARK_LOCK_DEV\", pin.lock_dev.to_string());\n        command.env(\"SYNC_MARK_LOCK_INO\", pin.lock_ino.to_string());\n    }\n\n    fn saved_pinned(&self, flag: &str, pin: Option<&StopPin>) -> Result<Saved, Failure> {\n        let _ = pin;\n        if !self.profile.is_dir() {\n            return Ok(Saved::Unused);\n        }\n        let mut command = self.command(flag)?;\n",
        catch: Catch::Test("autostart", "a_handover_stops_when_the_profile_changes_during_the_stopped_check"),
    },
    Bug {
        breaks: LOGIN,
        name: "the login manager starts a replacement profile",
        file: REACH,
        from: "match login.launch(handover, pin.map(StopPin::launch_pin)) {",
        to: "match login.launch(handover, None) {",
        catch: Catch::Test("autostart", "the_login_manager_cannot_start_a_replacement_profile"),
    },
    Bug {
        breaks: LOGIN,
        name: "a profile swap leaves a new login service enabled",
        file: REACH,
        from: "self.pin_matches(&expected).map_err(rollback)?;\n        let result = self.transfer(login, permissions, runs, expected);",
        to: "self.pin_matches(&expected)?;\n        let result = self.transfer(login, permissions, runs, expected);",
        catch: Catch::Test("autostart", "a_profile_swap_at_enable_rolls_back_only_a_new_login_service"),
    },
    Bug {
        breaks: LOGIN,
        name: "a failed handover forgets its pin during recovery",
        file: REACH,
        from: "let result = self.transfer(login, permissions, runs, expected);",
        to: "let result = self.transfer(login, permissions, runs, expected);\n        if result.is_err() { let _ = self.join_alone(permissions, None); }",
        catch: Catch::Test("autostart", "a_failed_handover_keeps_its_pin_before_recovery_side_effects"),
    },
    Bug {
        breaks: LOGIN,
        name: "a launch consumes the handover guard",
        file: "crates/sync-client/src/lib.rs",
        from: "    pub fn launch_file(profile: &Path) -> io::Result<Option<LaunchGuardFile>> {\n        let path = launch_path(profile)?;\n        read_guard(&path)\n    }",
        to: "    pub fn launch_file(profile: &Path) -> io::Result<Option<LaunchGuardFile>> {\n        let path = launch_path(profile)?;\n        let guard = read_guard(&path)?;\n        if guard.is_some() {\n            let _ = fs::remove_file(&path);\n        }\n        Ok(guard)\n    }",
        catch: Catch::Test("autostart", "an_unpinned_background_daemon_does_not_consume_the_handover_guard"),
    },
    Bug {
        breaks: LOGIN,
        name: "a failed handover removes another profile's promise",
        file: REACH,
        from: "        promise.remove();\n        match result {",
        to: "        let _ = fs::remove_file(self.profile.join(PROMISE));\n        match result {",
        catch: Catch::Test("autostart", "a_replacement_promise_sentinel_survives_a_failed_handover"),
    },
    Bug {
        breaks: LOGIN,
        name: "a pinned open writes after the replacement appears",
        file: JOURNAL,
        from: "            observe(Boundary::SchemaCommitted)?;\n            if let Some(pin) = pin {\n                check_pinned(root, pin)?;\n            }\n            owner.write_all(id.as_bytes())?;",
        to: "            observe(Boundary::SchemaCommitted)?;\n            owner.write_all(id.as_bytes())?;",
        catch: Catch::Core("profile::journal::tests::a_pinned_open_checks_again_after_the_schema_boundary"),
    },
    Bug {
        breaks: STOPS,
        name: "a pinned saved stop trusts another database",
        file: JOURNAL,
        from: "    if pending || pin.is_some() {\n        check_identity(&db, root, owner)?;",
        to: "    if pending {\n        check_identity(&db, root, owner)?;",
        catch: Catch::Core("profile::journal::tests::a_pinned_saved_stop_requires_the_database_identity"),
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
        from: "if current != proposal.preview {\n",
        to: "if current.settings != proposal.preview.settings {\n",
        catch: Catch::Hunt(&["problem-is-refused"]),
    },
    Bug {
        breaks: REVIEW,
        name: "a preview hides put.io files",
        file: FOLDERS,
        from: "                if !item.hidden {",
        to: "                if !item.hidden && item.node.directory {",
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
        from: "if current != proposal.preview {\n",
        to: "if current.observations.len() != proposal.preview.observations.len() {\n",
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
        breaks: WAIT,
        name: "a wait from put.io has no upper bound",
        file: JOURNAL,
        from: "|latest| until.min(latest)",
        to: "|_| until",
        catch: Catch::Test("downloads", "a_pause_of_a_year_becomes_one_hour_also_when_an_older_build_saved_it"),
    },
    Bug {
        breaks: WAIT,
        name: "a wait that is too long stays saved when the profile opens",
        file: JOURNAL,
        from: "Deadlines::read(&tx, scope, SystemTime::now()).map_err(unreadable)?;",
        to: "let _ = scope;",
        catch: Catch::Core("profile::journal::tests::opening_a_profile_starts_the_last_hour_of_both_saved_waits"),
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
        breaks: "no file arrives after a sign-out",
        name: "a download that ended around a sign-out is still published",
        file: DOWNLOADS,
        from: "if self.current.map(|(current, _)| current) != account {",
        to: "if self.ended.is_empty() && self.workers.is_empty() && self.current.map(|(current, _)| current) != account {",
        catch: Catch::Test("downloads", "a_file_that_finished_around_a_sign_out_arrives_after_the_next_sign_in"),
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
        breaks: "a folder limit applies to downloads already running",
        name: "a running download ignores a new folder limit",
        file: DOWNLOADS,
        from: "pair.pace.set(limit.unwrap_or(FULL));",
        to: "let _ = limit;",
        catch: Catch::Test("progress", "changing_a_folder_limit_keeps_the_active_download"),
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
        breaks: DONE,
        name: "a file that waits for its new version counts as here",
        file: TALLY,
        from: "                    missing.insert(id, item.path.clone());",
        to: "",
        catch: Catch::Test("status", "the_numbers_add_up_through_a_whole_run"),
    },
    Bug {
        breaks: DONE,
        name: "a folder pair with problems looks up to date",
        file: PROBLEMS,
        from: "} else if shown.problems > 0 || downloads.held > 0 {",
        to: "} else if false {",
        catch: Catch::Test("status", "one_cause_is_one_problem_with_the_number_of_its_files"),
    },
    Bug {
        breaks: ARRIVED,
        name: "a restart takes a new version out of the folder",
        file: REMOVALS,
        from: "            Ok(dir) if self.record_arrived(&op, &dir)? => return Ok(()),\n            Ok(dir) => self.put_back(&op, &dir, leaving)?,\n",
        to: "            Ok(dir) => self.put_back(&op, &dir, true)?,\n",
        catch: Catch::Test("downloads", "a_file_in_its_place_never_leaves_it_after_a_kill"),
    },
    Bug {
        breaks: FILES,
        name: "a restart takes a file of the user for the downloaded one",
        file: REMOVALS,
        from: "if self.settings_receipt(dir, &op.mapping.local)? != Some(file)\n",
        to: "if self.settings_receipt(dir, &op.mapping.local)?.is_none()\n",
        catch: Catch::Core("profile::operation::removals::tests::an_interrupted_update_never_hides_a_file_or_blocks_the_next_one"),
    },
    Bug {
        breaks: FILES,
        name: "a retained edit disappears after the pair leaves",
        file: PREVIOUS,
        from: "version.pair = None;",
        to: "return None;",
        catch: Catch::Core("profile::operation::previous::tests::retained_after_both_versions_changed_and_the_pair_left"),
    },
    Bug {
        breaks: FILES,
        name: "a retained edit of the staged copy is invisible",
        file: PREVIOUS,
        from: "[(op.backup(), false), (op.stage(), true)]",
        to: "[(op.backup(), false)]",
        catch: Catch::Core("profile::operation::previous::tests::retained_after_a_late_edit_of_either_private_file"),
    },
    Bug {
        breaks: FILES,
        name: "a retained edit of the same size waits for expiry",
        file: PREVIOUS,
        from: "read_copy(&folder, &name, Purpose::Verify(before))",
        to: "Ok(Found::Kept)",
        catch: Catch::Core("profile::operation::previous::tests::retained_same_size_edit_after_recovery_is_visible_before_expiry"),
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
        breaks: FILES,
        name: "another file with the same inode counts as the moved file",
        file: PLAN,
        from: "self.content(file) == Some(Some(file.content))",
        to: "self.content(file).is_some()",
        catch: Catch::Core("profile::operation::removals::tests::moved::only_the_saved_bytes_at_the_listed_place_move_a_record"),
    },
    Bug {
        breaks: FILES,
        name: "an old file stays in private storage after an interrupted update",
        file: REMOVALS,
        from: "move_exclusive(scratch, &op.backup(), dir, &op.mapping.local)?;\n        self.seen.moved(dir, &op.mapping.local)",
        to: "Ok(())",
        catch: Catch::Test("crash", "killed_updates_keep_every_file_and_finish"),
    },
    #[cfg(target_os = "linux")]
    Bug {
        breaks: SIGNS,
        name: "login shows a code whose sign-in it cannot save",
        file: "crates/sync-daemon/src/service/auth/dispatch.rs",
        from: "auth.prepare()?;",
        to: "",
        catch: Catch::Test("sign_in", "a_closed_keyring_fails_the_sign_in_before_the_code"),
    },
    Bug {
        breaks: SIGNS,
        name: "a pair stops after the undo of an interrupted update",
        file: DOWNLOADS,
        from: "        if std::mem::take(&mut self.undoing) {",
        to: "        if false && self.undoing {",
        catch: Catch::Test("downloads", "an_interrupted_update_ends_after_a_restart_and_the_other_files_follow"),
    },
    Bug {
        breaks: FILES,
        name: "a cached digest lets an edited file move",
        file: "crates/sync-core/src/profile/reads.rs",
        from: ".map_or(Check::Reading, |(_, check)| check.clone());",
        to: ".map_or(Check::Confirmed, |(_, check)| check.clone());",
        catch: Catch::Core("profile::operation::fetch::tests::an_automatic_rename_leaves_an_edit_hidden_by_a_cached_digest_in_place"),
    },
    Bug {
        breaks: FILES,
        name: "a failed move keeps its failure between sweeps",
        file: "crates/sync-core/src/profile/reads.rs",
        from: "folder.moves.clear();",
        to: "folder.moves.retain(|_, (_, check)| matches!(check, Check::Deferred(Some(Reason::Failed(_)))));",
        catch: Catch::Core("profile::operation::removals::tests::moved::a_failed_move_checks_the_file_again_before_retrying"),
    },
    Bug {
        breaks: FILES,
        name: "a plan confirms a move for a later survey",
        file: "crates/sync-core/src/profile.rs",
        from: "self.schedule_reads(catalog, name, poll, reads::Purpose::Poll)",
        to: "self.schedule_reads(catalog, name, poll, reads::Purpose::Sweep)",
        catch: Catch::Core("profile::operation::removals::tests::moved::a_plan_cannot_confirm_a_later_move"),
    },
    Bug {
        breaks: FILES,
        name: "a blocked survey starts a move check",
        file: "crates/sync-core/src/profile/operation/removals.rs",
        from: "Purpose::Poll",
        to: "Purpose::Sweep",
        catch: Catch::Core("profile::operation::removals::tests::moved::a_blocked_survey_cannot_confirm_a_later_move"),
    },
    Bug {
        breaks: FILES,
        name: "a retry keeps a confirmed move",
        file: "crates/sync-core/src/profile/operation/removals.rs",
        from: "self.running.forget_all_attempts();\n        self.reads.end_sweep(account, pair);",
        to: "self.running.forget_all_attempts();",
        catch: Catch::Core("profile::operation::removals::tests::moved::retry_discards_a_confirmed_move"),
    },
    Bug {
        breaks: FILES,
        name: "a removed folder keeps its checks between sweeps",
        file: "crates/sync-core/src/profile/reads.rs",
        from: "folder.moves.clear();",
        to: "folder.moves.retain(|_, (_, check)| matches!(check, Check::Deferred(Some(Reason::FolderRemoved))));",
        catch: Catch::Core("profile::operation::removals::tests::moved::a_removed_folder_and_the_names_behind_it_need_fresh_checks"),
    },
    Bug {
        breaks: FILES,
        name: "a manual request leaves a move confirmed",
        file: "crates/sync-core/src/profile/operation.rs",
        from: "self.reads.end_sweep(op.directory.account, pair);",
        to: "",
        catch: Catch::Core("profile::operation::removals::tests::moved::manual_work_ends_a_sweep_before_the_next_survey"),
    },
    Bug {
        breaks: FILES,
        name: "an ordinary read releases a name in a move chain",
        file: "crates/sync-core/src/folders/moves.rs",
        from: "names.extend(waiting.iter().map(|&id| (id, Name::Free)));",
        to: "",
        catch: Catch::Core("profile::operation::removals::tests::moved::an_ordinary_read_reserves_every_name_in_its_chain"),
    },
    Bug {
        breaks: DONE,
        name: "a conflict counts as here",
        file: TALLY,
        from: "        None => Reason::Conflict,",
        to: "        None => return Here,",
        catch: Catch::Test("status", "an_item_with_the_name_of_a_new_file_can_make_room"),
    },
    Bug {
        breaks: DONE,
        name: "a file that no download is offered for waits without a reason",
        file: TALLY,
        from: "false => stand(scan, catalog, item, id),",
        to: "false => Stand::Waits,",
        catch: Catch::Test("status", "a_moved_file_with_a_new_version_is_a_problem_until_the_user_acts"),
    },
    Bug {
        breaks: FILES,
        name: "a pending move releases the name of a dependent file",
        file: "crates/sync-core/src/profile.rs",
        from: "poll.moves.ready.clear();\n                poll.checking = true;",
        to: "poll.checking = true;",
        catch: Catch::Core("profile::operation::removals::tests::moved::a_pending_move_reserves_every_name_in_its_chain"),
    },
    Bug {
        breaks: FILES,
        name: "each batch rereads every failed move",
        file: "crates/sync-core/src/profile/operation/removals.rs",
        from: "is_ok_and(|s| s.again || s.checking)",
        to: "is_ok_and(|s| s.checking)",
        catch: Catch::Core("profile::operation::removals::tests::moved::failed_moves_wait_while_the_other_batches_finish"),
    },
    Bug {
        breaks: FILES,
        name: "a later batch releases a name behind a failed move",
        file: "crates/sync-core/src/folders/moves.rs",
        from: "if !waits && matches!(reason, Reason::FolderRemoved | Reason::NameTaken)",
        to: "if matches!(reason, Reason::FolderRemoved | Reason::NameTaken)",
        catch: Catch::Core("profile::operation::removals::tests::moved::a_later_batch_waits_for_the_name_of_a_failed_move"),
    },
    Bug {
        breaks: FILES,
        name: "a move replaces a file that just got the new name",
        file: MOVES,
        from: "renameat_with(from, name, to, target, RenameFlags::NOREPLACE)",
        to: "renameat_with(from, name, to, target, RenameFlags::empty())",
        catch: Catch::Core("profile::operation::removals::tests::moved::a_change_just_before_the_move_wins"),
    },
    Bug {
        breaks: "a new version replaces the old file",
        name: "a file that was overwritten on put.io becomes a conflict",
        file: SUCCESSORS,
        from: "partition(|(id, _)| catalog.contains(**id))",
        to: "partition(|_| true)",
        catch: Catch::Test("downloads", "a_new_version_replaces_the_old_file_and_returns_a_deleted_one"),
    },
    #[cfg(target_os = "linux")]
    Bug {
        breaks: SIGNS,
        name: "a drive that got another device number counts as another drive",
        file: LOCAL,
        from: "volume: linux::volume_id(file)?,",
        to: "volume: meta.dev(),",
        catch: Catch::Core("folders::local::linux::a_volume_has_the_id_of_its_file_system_and_not_its_device_number"),
    },
    #[cfg(target_os = "linux")]
    Bug {
        breaks: "a profile from an earlier test build is named as one",
        name: "a profile that saved a device number looks damaged",
        file: JOURNAL,
        from: "saved.starts_with(br#\"{\"device\":\"#)",
        to: "saved.is_empty()",
        catch: Catch::Core("profile::journal::tests::a_profile_that_saved_a_device_number_is_called_an_earlier_one"),
    },
    Bug {
        breaks: DONE,
        name: "a new folder with a used inode counts as the deleted one",
        file: LOCAL,
        from: "born.is_some_and(|born| born > file.changed)",
        to: "born.is_some_and(|born| born < 0)",
        catch: Catch::Core("profile::operation::removals::tests::moved::a_new_version_arrives_in_a_younger_folder_and_the_moved_copy_stays"),
    },
    Bug {
        breaks: DONE,
        name: "a moved file without a new version counts as deleted",
        file: PLAN,
        from: "&& version.is_some_and(|version| version != file.content.version)",
        to: "&& version.is_some()",
        catch: Catch::Core("profile::operation::removals::tests::moved::a_moved_file_without_a_new_version_never_counts_as_deleted"),
    },
    Bug {
        breaks: DONE,
        name: "a folder without a birth time counts as a new one",
        file: LOCAL,
        from: "born.is_some_and(|born| born > file.changed)",
        to: "born.is_none_or(|born| born > file.changed)",
        catch: Catch::Core("profile::operation::removals::tests::moved::a_new_version_waits_unless_the_folder_is_surely_younger"),
    },
    Bug {
        breaks: SIGNS,
        name: "a restart waits for a client to sign in",
        file: SERVICE,
        from: "if inbox.is_idle() && owner.begin_sign_in(&profile, Instant::now()) {",
        to: "if false && owner.begin_sign_in(&profile, Instant::now()) {",
        catch: Catch::Test("sign_in", "a_restart_continues_downloads_without_a_client"),
    },
    Bug {
        breaks: SIGNS,
        name: "a failed sign-in is never tried again",
        file: SIGN_IN,
        from: "Self::Waiting(wait) => Some(wait.until.saturating_duration_since(now)),",
        to: "Self::Waiting(_) => None,",
        catch: Catch::Test("sign_in", "a_daemon_that_starts_offline_signs_in_once_put_io_answers"),
    },
    Bug {
        breaks: SIGNS,
        name: "a missing credential store ends the daemon",
        file: AUTH,
        from: "let vault = ProfileVault::new(root);",
        to: "vault::OsVault::open(root).map_err(storage)?; let vault = ProfileVault::new(root);",
        catch: Catch::Test("sign_in", "a_closed_store_delays_the_sign_in_and_never_ends_the_daemon"),
    },
    Bug {
        breaks: ENDS,
        name: "a refused credential is tried again",
        file: SIGN_IN,
        from: "if refused(error) {",
        to: "if false && refused(error) {",
        catch: Catch::Test("sign_in", "a_refused_sign_in_ends_the_tries_and_asks_for_a_new_one"),
    },
    Bug {
        breaks: ENDS,
        name: "a sign-out keeps the token and the tries",
        file: AUTH,
        from: "self.piped = None;\n        self.state = State::Out(rest.clone());",
        to: "",
        catch: Catch::Test("sign_in", "a_sign_out_ends_the_tries"),
    },
    Bug {
        breaks: "the status says why Sync is signed out",
        name: "a revoked sign-in leaves no reason",
        file: AUTH,
        from: "self.state = State::Refused(error.to_string());",
        to: "self.state = State::Out(None);",
        catch: Catch::Test("sign_in", "a_sign_in_revoked_while_running_stays_visible"),
    },
    Bug {
        breaks: FIRST,
        name: "a command waits for a running sign-in",
        file: SERVICE,
        from: "true,\n        owner.sign_in(),",
        to: "false,\n        owner.sign_in(),",
        catch: Catch::Test("sign_in", "a_command_goes_before_a_running_try"),
    },
    Bug {
        breaks: FIRST,
        name: "a command waits for the next automatic sign-in",
        file: DISPATCH,
        from: "            self.sign_in().await?;\n        }\n        let (command, answer) = match command {",
        to: "            let _ = self.sign_in();\n        }\n        let (command, answer) = match command {",
        catch: Catch::Test("sign_in", "commands_work_at_once_during_a_wait"),
    },
    Bug {
        breaks: STOP,
        name: "a stopped service signs in",
        file: DISPATCH,
        from: "Ok((_, stopped)) => (!stopped).then_some(wait),",
        to: "Ok(_) => Some(wait),",
        catch: Catch::Test("sign_in", "a_stop_before_the_restart_still_holds"),
    },
    Bug {
        breaks: SIGNS,
        name: "a start without a sign-in keeps Sync stopped",
        file: DISPATCH,
        from: "let _ = self.verify_folders(profile).await;",
        to: "self.verify_folders(profile).await?;",
        catch: Catch::Test("sign_in", "a_start_without_a_sign_in_still_ends_the_stop"),
    },
    Bug {
        breaks: LEAVES,
        name: "a headless sign-out leaves the saved credential",
        file: AUTH,
        from: "VaultAccess::Desktop(vault) | VaultAccess::LogoutOnly(vault) => remove(vault.as_ref()),",
        to: "VaultAccess::Desktop(vault) => remove(vault.as_ref()), VaultAccess::LogoutOnly(_) => Ok(()),",
        catch: Catch::Test("lifecycle", "headless_logout_clears_only_the_selected_profile"),
    },
    Bug {
        breaks: LEAVES,
        name: "a sign-out without a profile does nothing",
        file: REACH,
        from: "            if self.ask(Command::Logout)?.is_some() {",
        to: "            if matches!(self.saved(\"--is-stopped\")?, Saved::Unused) || self.ask(Command::Logout)?.is_some() {",
        catch: Catch::Test("lifecycle", "a_sign_out_without_a_profile_removes_the_saved_sign_in"),
    },
    Bug {
        breaks: LEAVES,
        name: "a sign-out outlives its client",
        file: SERVICE,
        from: "let _guard = matches!(command, Command::Logout).then(background::end_with_client);",
        to: "let _guard = false.then(background::end_with_client);",
        catch: Catch::Test("lifecycle", "a_sign_out_that_the_user_leaves_does_not_hold_the_profile"),
    },
    Bug {
        breaks: LEAVES,
        name: "a sign-out only reads the token",
        file: VAULT,
        from: "let removed = self.0.delete_credential().map_err(Failure::from);",
        to: "let removed = self.0.get_password().map(drop).map_err(Failure::from);",
        catch: Catch::Test("lifecycle", "a_sign_out_without_a_service_sends_nothing_and_resumes_nothing"),
    },
    Bug {
        breaks: ENDS,
        name: "a restart undoes a sign-out with a closed store",
        file: VAULT,
        from: "let marked = mark::set(&self.profile, false);\n        self.entry()?.remove()?;\n        marked?;",
        to: "self.entry()?.remove()?;\n        mark::set(&self.profile, false)?;",
        catch: Catch::Test("sign_in", "a_sign_out_with_a_closed_store_holds_and_ends_at_a_later_start"),
    },
    Bug {
        breaks: WAIT,
        name: "a failed read of the database counts as a stop",
        file: DOWNLOADS,
        from: "let stopped = profile.runtime()?.1;",
        to: "let stopped = profile.runtime().map_or(true, |(_, stopped)| stopped);",
        catch: Catch::Test("locked", "downloads_continue_by_themselves_after_another_program_locked_the_database"),
    },
    Bug {
        breaks: STOP,
        name: "downloads ignore a stop saved during a database lock",
        file: DOWNLOADS,
        from: "let stopped = profile.runtime()?.1;",
        to: "let stopped = profile.runtime()?.1 && false;",
        catch: Catch::Test("locked", "a_stop_that_was_saved_while_the_database_was_locked_holds"),
    },
    Bug {
        breaks: APART,
        name: "every 403 signs the user out",
        file: AUTH,
        from: "(error.kind == ErrorKind::Auth && error.status != Some(403))",
        to: "error.kind == ErrorKind::Auth",
        catch: Catch::Test("truth", "a_folder_that_put_io_refuses_stops_only_itself"),
    },
    Bug {
        breaks: APART,
        name: "one refused folder fails the whole list",
        file: CATALOG,
        from: "&& !matches!(error.status, None | Some(404))",
        to: "&& false",
        catch: Catch::Test("truth", "a_folder_that_put_io_refuses_stops_only_itself"),
    },
    Bug {
        breaks: APPLIED,
        name: "a last known folder takes a new file's name",
        file: NAMES,
        from: "self.last_paths.insert(folder, path.to_owned());",
        to: "self.last_paths.insert(folder, path.to_owned()); if let Some(node) = older.entries.get(&folder) { self.entries.insert(folder, node.clone()); }",
        catch: Catch::Test("add", "a_file_can_take_the_name_of_a_folder_that_moved_away"),
    },
    Bug {
        breaks: TRUTH,
        name: "one failed question loses the known place of a folder",
        file: DISPATCH,
        from: "catalog.keep(known);",
        to: "let _ = known;",
        catch: Catch::Test("truth", "a_failed_lookup_during_a_command_changes_no_other_folder"),
    },
    Bug {
        breaks: TRUTH,
        name: "a status without a list has no folders",
        file: DISPATCH,
        from: "let Some(account) = self.account() else {\n            return Ok(None);",
        to: "let Some(account) = self.account().filter(|_| false) else {\n            return Ok(None);",
        catch: Catch::Test("truth", "a_sign_in_that_the_client_leaves_still_shows_the_folders"),
    },
    Bug {
        breaks: TRUTH,
        name: "a busy status hides a broken config.toml",
        file: SERVICE,
        from: "let before = text.take()",
        to: "let before = text.take().filter(|_| false)",
        catch: Catch::Test("truth", "a_status_during_a_command_says_what_is_wrong_and_what_it_waits_for"),
    },
    Bug {
        breaks: TRUTH,
        name: "a busy status hides the wait for put.io",
        file: SERVICE,
        from: "if let Ok(snapshot) = &mut reply {",
        to: "if let (Ok(snapshot), false) = (&mut reply, true) {",
        catch: Catch::Test("truth", "a_status_during_a_command_says_what_is_wrong_and_what_it_waits_for"),
    },
    Bug {
        breaks: TRUTH,
        name: "a damaged marker does not name its folder",
        file: LOCAL,
        from: "Err(error) if error.kind() == io::ErrorKind::Other =>",
        to: "Err(error) if false && error.kind() == io::ErrorKind::Other =>",
        catch: Catch::Test("truth", "a_damaged_marker_in_a_subfolder_names_that_folder"),
    },
    Bug {
        breaks: SIGNS,
        name: "a 403 from a server in between ends the tries",
        file: AUTH,
        from: "error.code == Some(ApiCode::InvalidToken)",
        to: "error.status == Some(403) || error.code == Some(ApiCode::InvalidToken)",
        catch: Catch::Test("sign_in", "a_refusal_from_a_server_in_between_does_not_end_the_tries"),
    },
    Bug {
        breaks: "a cancelled update waits for restore",
        name: "a cancelled update still says Download while the old file is here",
        file: PLAN,
        from: "Some(Cancellation::Cancelled) => true,",
        to: "Some(Cancellation::Cancelled) => gone,",
        catch: Catch::Core("profile::operation::restore::tests::a_cancelled_update_returns_with_a_restore"),
    },
    Bug {
        breaks: "a cancelled update keeps the previous copy",
        name: "a cancelled update counts as deleted while the old file is here",
        file: TALLY,
        from: ".filter(|id| listed(id) && !cancelled.contains(id))",
        to: ".filter(listed)",
        catch: Catch::Core("profile::operation::restore::tests::a_cancelled_update_returns_with_a_restore"),
    },
    Bug {
        breaks: "a deleted file returns when the user asks for it",
        name: "a restart forgets which files to restore",
        file: JOURNAL,
        from: "        load_restores(&tx, &mut downloads).map_err(unreadable)?;\n",
        to: "        load_restores(&tx, &mut BTreeMap::new()).map_err(unreadable)?;\n",
        catch: Catch::Test("restore", "restored_files_arrive_once_after_a_kill_and_stay_deleted_afterwards"),
    },
    Bug {
        breaks: ENDLESS,
        name: "a refusal uses no attempt",
        file: OPERATION,
        from: "(automatic && refused) || ",
        to: "",
        catch: Catch::Test("downloads", "a_refused_file_waits_after_three_attempts_across_checks_and_restarts"),
    },
    Bug {
        breaks: FILES,
        name: "a look at put.io deletes the local file of a conflict",
        file: REMOVALS,
        from: "            if waiting.contains(&id)\n",
        to: "            if item.action == Action::Conflict { let _ = rustix::fs::unlinkat(&scan.dir, &item.path, AtFlags::empty()); }\n            if waiting.contains(&id)\n",
        catch: Catch::Downloads(&["user-bytes-are-kept"]),
    },
    Bug {
        breaks: "a deleted file stays deleted",
        name: "a deleted version downloads again",
        file: REMOVALS,
        from: "previous if item.action == Action::Download && !restorable.contains(&id) => {",
        to: "_ if item.action == Action::Download && self.journal.download(&key, id)?.is_some() => survey.next.push_back(Next::Download(id)),\n                previous if item.action == Action::Download && !restorable.contains(&id) => {",
        catch: Catch::Downloads(&["only-new-files-transfer", "deleted-files-stay-deleted"]),
    },
    Bug {
        breaks: STOP,
        name: "downloads continue after Stop and a restart",
        file: SERVICE,
        from: "    let mut wakeups = auth::Wakeups::new(&inbox);\n",
        to: "    let mut wakeups = auth::Wakeups::new(&inbox);\n    profile.stop(false)?;\n",
        catch: Catch::Downloads(&["stop-holds", "sync-settles"]),
    },
    Bug {
        breaks: WAIT,
        name: "a file that failed is never tried again",
        file: DOWNLOADS,
        from: "        self.survey = self.survey.into_iter().chain(later.until).min();\n",
        to: "",
        catch: Catch::Downloads(&["sync-settles"]),
    },
    Bug {
        breaks: STOPS,
        name: "a download finishes after Stop",
        file: JOURNAL,
        from: "    pub(super) fn stop(&self, stopped: bool) -> io::Result<()> {\n",
        to: "    pub(super) fn stop(&self, stopped: bool) -> io::Result<()> {\n        if stopped { let db = Arc::clone(&self.db); std::thread::spawn(move || { std::thread::sleep(Duration::from_millis(50)); let _ = db.lock().map(|db| db.execute(\"UPDATE runtime SET stopped=1,cursor=cursor+1\", [])); }); return Ok(()); }\n",
        catch: Catch::Downloads(&["stop-holds"]),
    },
    Bug {
        breaks: FILES,
        name: "publishing deletes a file that the user just saved there",
        file: OPERATION,
        from: "        let mut replaced = None;\n",
        to: "        if matches!(op.change, Change::Create) && matches!(goal, Goal::Verify | Goal::Commit) && let Ok(settings) = Self::saved_settings(&self.active, op.directory.account) && let Ok(dir) = op.destination(&self.root, &self.bindings, &settings) { let _ = unlinkat(&dir, &op.mapping.local, AtFlags::empty()); }\n        let mut replaced = None;\n",
        catch: Catch::Downloads(&["user-bytes-are-kept"]),
    },
    Bug {
        breaks: REVIEW,
        name: "a preview of a new folder pair creates its local folder",
        file: PROFILE,
        from: "        let path = local.to_str().ok_or(io::ErrorKind::InvalidInput)?;\n",
        to: "        fs::create_dir_all(&local)?;\n        let path = local.to_str().ok_or(io::ErrorKind::InvalidInput)?;\n",
        catch: Catch::Test("add", "an_added_folder_arrives_and_a_removed_one_keeps_both_copies"),
    },
    Bug {
        breaks: REVIEW,
        name: "one of two put.io folders with the same name is chosen",
        file: FIND,
        from: "match matching(&files, part)[..] {",
        to: "match matching(&files, part).get(..1).unwrap_or_default() {",
        catch: Catch::Test("find", "a_path_finds_its_folder_with_one_request_for_each_level"),
    },
    Bug {
        breaks: REVIEW,
        name: "a local file in the way counts as a download",
        file: ADDITION,
        from: "Some(_) => Some(Skipped::Conflict),",
        to: "Some(_) => { totals.download.add(size); continue; }",
        catch: Catch::Test("add", "the_totals_count_each_file_once_with_its_reason"),
    },
    Bug {
        breaks: REVIEW,
        name: "a new folder inside another pair is accepted",
        file: LOCAL,
        from: "        parents.push(parent.clone(), &dir);\n        let owner",
        to: "        let owner",
        catch: Catch::Test("add", "a_folder_that_cannot_be_paired_is_refused_and_nothing_changes"),
    },
    Bug {
        breaks: ALONE,
        name: "a folder that is too large pauses the other pairs",
        file: ADDING,
        from: "                found => Ok(found),",
        to: "                found => {\n                    let _ = self.install(profile, Err(error));\n                    Ok(found)\n                }",
        catch: Catch::Test("add", "a_too_large_folder_is_refused_and_the_others_go_on"),
    },
    Bug {
        breaks: REVIEW,
        name: "a removed folder is added under another name and its deleted files return",
        file: PROFILE,
        from: "last = latest.map(|(directory, ..)| directory.pair.clone());",
        to: "last = latest.and(None::<String>);",
        catch: Catch::Test("add", "a_deleted_file_stays_deleted_when_the_folder_would_get_another_name"),
    },
    Bug {
        breaks: ALONE,
        name: "a folder cannot be removed without put.io",
        file: DISPATCH,
        from: "Command::Apply { token } if profile.removes(token) => command,\n",
        to: "",
        catch: Catch::Test("add", "a_folder_can_be_removed_without_put_io"),
    },
    Bug {
        breaks: REVIEW,
        name: "a file that put.io renamed meanwhile counts as skipped",
        file: ADDITION,
        from: "Action::Matched | Action::RenameLocal) => None",
        to: "Action::Matched) => None",
        catch: Catch::Test("add", "a_file_that_put_io_renamed_meanwhile_counts_as_here"),
    },
    Bug {
        breaks: REVIEW,
        name: "files that wait for a name count as a download",
        file: PROFILE,
        from: "self.hold_shared(catalog, &mut poll)?;\n            totals =",
        to: "totals =",
        catch: Catch::Test("add", "files_that_wait_for_a_name_are_not_a_download"),
    },
    Bug {
        breaks: REVIEW,
        name: "a file with a hard link counts as skipped",
        file: ADDITION,
        from: "_ if is_listed(item) && (linked.contains(&item.id) || has_links(item.id)) => None,",
        to: "",
        catch: Catch::Test("add", "a_file_with_a_hard_link_counts_as_here"),
    },
    Bug {
        breaks: ALONE,
        name: "an item that waits for a name does not name the other one",
        file: TALLY,
        from: "*others = items.filter_map(",
        to: "let _: Vec<_> = items.filter_map(",
        catch: Catch::Test("status", "items_with_one_name_here_name_each_other"),
    },
    Bug {
        breaks: ALONE,
        name: "a folder that can never have its name blames another item",
        file: TALLY,
        from: "local_name(name).as_deref() != Some(name)",
        to: "local_name(name).is_none()",
        catch: Catch::Test("status", "an_item_that_is_not_the_cause_is_not_named"),
    },
    Bug {
        breaks: DONE,
        name: "two folders with one name both wait for the folder that Sync made",
        file: PLANNER,
        from: "Kind::Directory && !namesakes.contains(&item.id) {",
        to: "Kind::Directory {",
        catch: Catch::Test("status", "a_folder_that_is_here_stays_with_its_own_namesake"),
    },
    Bug {
        breaks: DONE,
        name: "a folder here goes to the first folder with its name on put.io",
        file: PLAN,
        from: "owner.unwrap_or(first)",
        to: "owner.map_or(first, |_| first)",
        catch: Catch::Test("status", "a_folder_that_gets_the_name_of_another_one_waits"),
    },
    Bug {
        breaks: DONE,
        name: "files move into the folder of another one with its name",
        file: "crates/sync-core/src/folders/moves.rs",
        from: "if !self.namesakes.is_empty() && above",
        to: "if self.namesakes.is_empty() && above",
        catch: Catch::Test("status", "a_folder_that_gets_the_name_of_another_one_waits"),
    },
    Bug {
        breaks: ALONE,
        name: "a folder that waits itself is named as the cause",
        file: PLAN,
        from: "!matches!(change.action, Action::Conflict | Action::Blocked(_))",
        to: "!matches!(change.action, Action::Blocked(_))",
        catch: Catch::Test("status", "a_folder_that_waits_itself_is_not_named_as_the_cause"),
    },
    Bug {
        breaks: REVIEW,
        name: "a new version of a file with a hard link counts as here",
        file: ADDITION,
        from: "_ if is_listed(item) && (linked",
        to: "_ if (linked",
        catch: Catch::Test("add", "a_new_version_of_a_file_with_a_hard_link_does_not_count_as_here"),
    },
    Bug {
        breaks: DONE,
        name: "a deleted file counts as a deleted folder",
        file: JOURNAL,
        from: "path.parent().is_some_and(|path| path.starts_with(folder))",
        to: "path.starts_with(folder)",
        catch: Catch::Test("status", "a_new_folder_with_the_name_of_a_deleted_file_arrives"),
    },
    Bug {
        breaks: DONE,
        name: "a known file hides the new version of another one",
        file: NAMES,
        from: "(true, false) => *other = next,",
        to: "(true, false) => other.1 = None,",
        catch: Catch::Test("status", "a_new_version_beside_a_file_with_the_same_name_arrives"),
    },
    Bug {
        breaks: REVIEW,
        name: "files in a folder that loses its name count as a download",
        file: ADDITION,
        from: "place.is_some_and(|place| places.contains(&place))",
        to: "place.is_none()",
        catch: Catch::Test("add", "a_folder_that_loses_its_name_to_a_renamed_file_is_not_a_download"),
    },
    Bug {
        breaks: REVIEW,
        name: "a new version of a deleted file counts as skipped",
        file: ADDITION,
        from: "Some(Action::ReviewMissing(Side::Local)) => {",
        to: "Some(Action::ReviewMissing(Side::Local)) if item.id == 0 => {",
        catch: Catch::Test("add", "a_new_version_of_a_deleted_file_counts_as_a_download"),
    },
    Bug {
        breaks: REVIEW,
        name: "Enter alone starts a download",
        file: FOLDER,
        from: "\"y\" | \"yes\"",
        to: "\"y\" | \"yes\" | \"\"",
        catch: Catch::Test("commands", "only_a_typed_yes_starts_a_download"),
    },
    Bug {
        breaks: REVIEW,
        name: "add runs without a terminal and without a question",
        file: FOLDER,
        from: "if yes || (io::stdin()",
        to: "if true || (io::stdin()",
        catch: Catch::Test("commands", "only_a_typed_yes_starts_a_download"),
    },
    Bug {
        breaks: REVIEW,
        name: "a put.io name writes its own line in the terminal",
        file: SHORT,
        from: "text.replace('\\n', r\"\\n\")",
        to: "text.to_owned()",
        catch: Catch::Test("commands", "add_says_why_it_refuses_and_no_name_changes_the_terminal"),
    },
    Bug {
        breaks: REVIEW,
        name: "an empty argument means the whole account",
        file: FOLDER,
        from: "if args.iter().all(|arg| !arg",
        to: "if true || args.iter().all(|arg| !arg",
        catch: Catch::Test("commands", "an_empty_argument_never_means_everything"),
    },
    Bug {
        breaks: REVIEW,
        name: "keys from before the question answer it",
        file: FOLDER,
        from: "unsafe { libc::tcflush(0, libc::TCIFLUSH) };",
        to: "",
        catch: Catch::Test("commands", "only_an_answer_to_the_question_counts"),
    },
    Bug {
        breaks: REVIEW,
        name: "an answer without Enter counts",
        file: FOLDER,
        from: "if whole && read.is_ok()",
        to: "if read.is_ok()",
        catch: Catch::Test("commands", "only_an_answer_to_the_question_counts"),
    },
    Bug {
        breaks: REVIEW,
        name: "files in a folder that put.io renamed count as skipped",
        file: ADDITION,
        from: "_ if let Some(file) = moving.get(&item.id)",
        to: "_ if let Some(file) = moving.get(&item.id).filter(|_| false)",
        catch: Catch::Test("add", "files_in_a_folder_that_put_io_renamed_count_as_here"),
    },
    Bug {
        breaks: REVIEW,
        name: "a step obeys every command",
        file: "crates/sync-daemon/src/service.rs",
        from: "let reply = if allowed {",
        to: "let reply = if allowed || true {",
        catch: Catch::Test("commands", "a_step_accepts_only_what_a_stopped_sync_may_do"),
    },
    Bug {
        breaks: REVIEW,
        name: "a stop during the question loses the answer",
        file: "crates/putio-sync/src/folder.rs",
        from: "if step || link.is_step()",
        to: "if step",
        catch: Catch::Test("commands", "a_stop_during_the_question_does_not_lose_the_answer"),
    },
    Bug {
        breaks: REVIEW,
        name: "a removal while stopped takes a folder that the user did not see",
        file: FOLDER,
        from: "if shown(&again) != shown(&removed)",
        to: "if false && shown(&again) != shown(&removed)",
        catch: Catch::Test("commands", "remove_works_while_sync_is_stopped_and_starts_nothing"),
    },
    Bug {
        breaks: "no local file is mixed up with another",
        name: "an ASCII name keeps small letters in its key",
        file: FILENAMES,
        from: "name.to_ascii_uppercase();\n    }\n    folded",
        to: "name.to_ascii_lowercase();\n    }\n    folded",
        catch: Catch::Core("filenames::an_ascii_name_has_the_key_that_the_full_folding_gives_it"),
    },
    Bug {
        breaks: "the timeline explains full scans",
        name: "the timeline loses an overlapping full scan reason",
        file: DOWNLOADS,
        from: "pair.hint.reasons |= reasons;",
        to: "pair.hint.reasons = reasons;",
        catch: Catch::Daemon("service::auth::tests::dispatch::full_listing_keeps_both_unplaced_reasons"),
    },
    Bug {
        breaks: "the timeline explains full scans",
        name: "the timeline reports a missing companion as an unsafe replacement",
        file: DISPATCH,
        from: "Ok(_) => Err(FullReason::MissingCompanion),",
        to: "Ok(_) => Err(FullReason::UnsafeReplacement),",
        catch: Catch::Daemon("service::auth::tests::dispatch::batch_missing_from_the_named_parent_finds_the_file_elsewhere"),
    },
    Bug {
        breaks: "the timeline explains full scans",
        name: "the timeline reports an unplaced parent as an ID alone",
        file: DOWNLOADS,
        from: "Some(_) => FullReason::UnplacedParent,",
        to: "Some(_) => FullReason::UnplacedId,",
        catch: Catch::Test("live", "timeline_distinguishes_background_checks_and_a_recheck_during_download"),
    },
    Bug {
        breaks: NOTICED,
        name: "a new connection checks nothing",
        file: EVENTS,
        from: "everything: true,\n            reasons: reason.bit(),",
        to: "everything: false,\n            reasons: reason.bit(),",
        catch: Catch::Test("events", "a_lost_connection_returns_and_checks_what_it_missed"),
    },
    Bug {
        breaks: NOTICED,
        name: "a silent put.io is never noticed",
        file: EVENTS,
        from: "events.beat * (1 + u32::from(asked))",
        to: "events.beat * 10_000",
        catch: Catch::Test("events", "a_lost_connection_returns_and_checks_what_it_missed"),
    },
    Bug {
        breaks: NOTICED,
        name: "a change in an unknown folder is ignored",
        file: DOWNLOADS,
        from: " || !items.all(&mut placed)",
        to: "",
        catch: Catch::Test("events", "a_message_that_sync_cannot_place_checks_every_folder_and_changes_nothing"),
    },
    Bug {
        breaks: NOTICED,
        name: "a message uses the listing of new settings",
        file: DOWNLOADS,
        from: "owner.fresh = None;",
        to: "",
        catch: Catch::Test("events", "a_message_after_new_settings_never_uses_their_listing"),
    },
    Bug {
        breaks: ENDS,
        name: "a sign-out keeps the connection for changes",
        file: DISPATCH,
        from: "_ => auth.listener = None,",
        to: "_ => (),",
        catch: Catch::Test("events", "stop_and_sign_out_end_the_connection"),
    },
    Bug {
        breaks: GROWS,
        name: "a listing that ends at its limit counts as complete",
        file: CATALOG,
        from: "{\n                    return Err(too_large(&tree, parent, excess));",
        to: "{\n                    if at > 0 {\n                        return Ok(tree.entries);\n                    }\n                    return Err(too_large(&tree, parent, excess));",
        catch: Catch::Test("large", "a_synced_folder_outgrows_the_limit_of_add_and_stops_only_above_its_own"),
    },
    Bug {
        breaks: GROWS,
        name: "a new folder can be as large as a synced one",
        file: CATALOG,
        from: "limits.synced } else { limits.new };",
        to: "limits.synced } else { limits.synced };",
        catch: Catch::Test("large", "a_synced_folder_outgrows_the_limit_of_add_and_stops_only_above_its_own"),
    },
    Bug {
        breaks: GROWS,
        name: "a synced folder has the limit of a new one",
        file: CATALOG,
        from: "let known = synced.contains(&root);",
        to: "let known = false && synced.contains(&root);",
        catch: Catch::Test("large", "a_synced_folder_outgrows_the_limit_of_add_and_stops_only_above_its_own"),
    },
    Bug {
        breaks: GROWS,
        name: "files here have the limit of a new folder",
        file: PROFILE,
        from: "                read,\n                limit: self.limits.synced,",
        to: "                read,\n                limit: self.limits.new,",
        catch: Catch::Test("large", "own_files_can_fill_a_folder_and_leave_it_again"),
    },
    Bug {
        breaks: GROWS,
        name: "a folder stops without a word in status",
        file: PROBLEMS,
        from: "shown.too_large = pair.is_too_large() && downloads.running == 0;",
        to: "shown.too_large = false;",
        catch: Catch::Test("large", "a_synced_folder_outgrows_the_limit_of_add_and_stops_only_above_its_own"),
    },
    Bug {
        breaks: GROWS,
        name: "a listing with too many pages counts as an empty folder",
        file: CATALOG,
        from: "if let Some(&at) = expand.get(&parent) {",
        to: "if let Some(&at) = expand.get(&parent).filter(|_| false) {",
        catch: Catch::Test("large", "a_folder_with_more_pages_than_its_limit_never_looks_empty"),
    },
    Bug {
        breaks: GROWS,
        name: "a folder inside a large one is not found",
        file: CATALOG,
        from: "client.files(parent, pages(most)).await",
        to: "client.files(parent, pages(1)).await",
        catch: Catch::Test("large", "a_small_folder_inside_a_very_large_one_can_be_added"),
    },
    Bug {
        breaks: GROWS,
        name: "a pair in a large folder stops the others",
        file: CATALOG,
        from: "if needed.contains(&parent) {",
        to: "if true || needed.contains(&parent) {",
        catch: Catch::Test("large", "a_small_folder_inside_a_very_large_one_can_be_added"),
    },
    Bug {
        breaks: GROWS,
        name: "apply gives a grown folder here the limit of a new one",
        file: FOLDERS,
        from: "let known = bindings.synced(account, &previous, pair, moved)?;",
        to: "let known = false && bindings.synced(account, &previous, pair, moved)?;",
        catch: Catch::Test("large", "apply_keeps_a_grown_folder_and_limits_every_new_one"),
    },
    Bug {
        breaks: GROWS,
        name: "apply counts the files here as synced for another put.io folder",
        file: FOLDERS,
        from: "let known = bindings.synced(account, &previous, pair, moved)?;",
        to: "let known = bindings.synced(account, &previous, pair, moved)? || previous.pairs.values().any(|old| old.local == pair.local);",
        catch: Catch::Test("large", "apply_keeps_a_grown_folder_and_limits_every_new_one"),
    },
    Bug {
        breaks: REVIEW,
        name: "a duplicate pair hits the add limit before the overlap check",
        file: ADDING,
        from: "if let Some(pair) = profile.paired_remote(account, id)? {",
        to: "if let Some(pair) = profile.paired_remote(account, id)?.filter(|_| false) {",
        catch: Catch::Test("large", "an_already_paired_remote_is_refused_before_listing"),
    },
    Bug {
        breaks: GROWS,
        name: "a copied marker preserves the synced limit after a move",
        file: FOLDERS,
        from: "match Root::inspect(&pair.local, profile, Some(root)) {",
        to: "match Root::inspect(&pair.local, profile, Some(root)) {\n                Err(_) if pair.local.join(\".putio-sync-root\").is_file() => Ok(true),",
        catch: Catch::Test("large", "only_the_moved_folder_keeps_its_limit_even_when_the_marker_is_copied"),
    },
    Bug {
        breaks: REVIEW,
        name: "a moved folder that waits gets the new limit",
        file: FOLDERS,
        from: "Err(error) if is_waiting(&error) => Err(named(&name, &error)),",
        to: "Err(error) if is_waiting(&error) => Ok(false),",
        catch: Catch::Test("large", "a_moved_folder_waits_before_listing_in_review"),
    },
    Bug {
        breaks: APPLIED,
        name: "a wait while checking the limit leaves confirmation usable",
        file: PROFILE,
        from: "self.proposals.retain(|p| p.token != token);",
        to: "self.proposals.retain(|_| true);",
        catch: Catch::Test("large", "a_moved_folder_waits_before_listing_at_confirmation"),
    },
    Bug {
        breaks: GROWS,
        name: "a swap gives the local folder another pair's limit",
        file: FOLDERS,
        from: "let known = bindings.synced(account, &previous, pair, moved)?;",
        to: "let known = bindings.synced(account, &previous, pair, moved)? || previous.pairs.values().any(|old| old.remote == pair.remote);",
        catch: Catch::Test("large", "swap_limits_the_local_folder"),
    },
    Bug {
        breaks: GROWS,
        name: "a swap gives the put.io folder another pair's limit",
        file: FOLDERS,
        from: "if bindings.synced(account, previous, pair, moved)? {",
        to: "if bindings.synced(account, previous, pair, moved)? || previous.pairs.values().any(|old| old.remote == pair.remote) {",
        catch: Catch::Test("large", "swap_limits_the_new_remote_folder"),
    },
    Bug {
        breaks: GROWS,
        name: "new folders in one apply share one limit",
        file: CATALOG,
        from: "expand.insert(root, budgets.len());",
        to: "expand.insert(root, if known { budgets.len() } else { 0 });",
        catch: Catch::Test("large", "apply_keeps_a_grown_folder_and_limits_every_new_one"),
    },
    Bug {
        breaks: GROWS,
        name: "apply does not name the folder that is too large",
        file: ADDING,
        from: "Ok(Answer::Refused(of_pair(name, reason)));\n        }\n        let catalog",
        to: "Ok(Answer::Refused(of_pair(name.filter(|_| false), reason)));\n        }\n        let catalog",
        catch: Catch::Test("large", "apply_keeps_a_grown_folder_and_limits_every_new_one"),
    },
    Bug {
        breaks: GROWS,
        name: "a stopped folder looks fine during each check",
        file: DOWNLOADS,
        from: "pair.surveys.end();",
        to: "pair.surveys = Backoff::default();",
        catch: Catch::Test("large", "own_files_can_fill_a_folder_and_leave_it_again"),
    },
    Bug {
        breaks: LOGIN,
        name: "add says that a terminal can close whose logout ends Sync",
        file: FOLDER,
        from: "Some(false) => \" You can close",
        to: "Some(_) => \" You can close",
        catch: Catch::Test("autostart", "only_a_sync_that_outlives_the_logout_says_that_the_terminal_can_close"),
    },
    Bug {
        breaks: LOGIN,
        name: "apply says that a terminal can close whose logout ends Sync",
        file: FOLDER,
        from: "return say(&closing(service, \"Applied.\", None));",
        to: "return say(\"Applied. You can close this terminal.\");",
        catch: Catch::Test("autostart", "apply_promises_only_what_the_system_does_at_a_logout"),
    },
    Bug {
        breaks: "one folder that does not open never stops the others",
        name: "an open has no limit",
        file: DOOR,
        from: "const LIMIT: Duration = Duration::from_secs(1);",
        to: "const LIMIT: Duration = Duration::from_secs(60);",
        catch: Catch::Test("door", "many_waiting_folders_pause_only_their_own_pairs"),
    },
    Bug {
        breaks: "one folder that does not open never stops the others",
        name: "a slow folder has no time while another one waits",
        file: DOOR,
        from: "others_wait && !state.slow.contains(path)",
        to: "others_wait",
        catch: Catch::Test("door", "a_slow_folder_goes_on_while_another_one_waits"),
    },
    Bug {
        breaks: LOGIN,
        name: "a start at login that the user turned off comes back",
        file: REACH,
        from: "login.filter(|login| !login.exists())?",
        to: "login?",
        catch: Catch::Test("autostart", "a_start_at_login_that_the_user_ended_stays_off"),
    },
    Bug {
        breaks: LOGIN,
        name: "a start at login that autostart off ended comes back",
        file: REACH,
        from: "self.profile.join(TURNED_OFF).try_exists().unwrap_or(true)",
        to: "false && self.profile.join(TURNED_OFF).try_exists().unwrap_or(true)",
        catch: Catch::Test("autostart", "a_start_at_login_that_was_turned_off_stays_off"),
    },
    Bug {
        breaks: LOGIN,
        name: "autostart on starts a stopped Sync",
        file: REACH,
        from: "let running = self.ask(Command::Snapshot)?.is_some();",
        to: "self.start()?;\n        let running = true;",
        catch: Catch::Test("autostart", "turning_it_on_never_starts_a_sync_that_does_not_run"),
    },
    Bug {
        breaks: LOGIN,
        name: "autostart off ends the service before it saves the choice",
        file: REACH,
        from: "saved.map_err(|error| self.unusable(&reason(&error)))?;\n        promise.remove();",
        to: "login.remove()?;\n        saved.map_err(|error| self.unusable(&reason(&error)))?;\n        promise.remove();",
        catch: Catch::Test("autostart", "a_choice_that_sync_cannot_save_changes_nothing"),
    },
    Bug {
        breaks: LOGIN,
        name: "autostart on keeps a service that systemd does not start",
        file: REACH,
        from: "let failure = rollback(failure);",
        to: "let failure = failure;",
        catch: Catch::Test("autostart", "autostart_on_leaves_no_service_that_systemd_does_not_start"),
    },
    Bug {
        breaks: LOGIN,
        name: "a Sync with a piped token goes to systemd",
        file: "crates/putio-sync/src/autostart.rs",
        from: ".any(|arg| arg == b\"--token-stdin\")",
        to: ".any(|arg| arg == b\"--never\")",
        catch: Catch::Test("autostart", "a_sync_with_a_piped_token_is_never_handed_over"),
    },
    Bug {
        breaks: LOGIN,
        name: "a signal ends the handover halfway",
        file: HOLD,
        from: "libc::pthread_sigmask(libc::SIG_BLOCK, &signals(), &mut earlier)",
        to: "libc::pthread_sigmask(libc::SIG_UNBLOCK, &signals(), &mut earlier)",
        catch: Catch::Test("autostart", "a_signal_never_ends_the_handover_halfway"),
    },
    Bug {
        breaks: LOGIN,
        name: "start leaves a killed handover as it is",
        file: REACH,
        from: "self.profile.join(PROMISE).is_file()",
        to: "false && self.profile.join(PROMISE).is_file()",
        catch: Catch::Test("autostart", "start_completes_a_handover_that_was_killed"),
    },
    Bug {
        breaks: LOGIN,
        name: "a service that add starts ignores every polite kill",
        file: REACH,
        from: "libc::sigprocmask(libc::SIG_SETMASK, &none, std::ptr::null_mut());",
        to: "",
        catch: Catch::Test("autostart", "a_service_that_starts_while_signals_wait_still_obeys_them"),
    },
    Bug {
        breaks: LOGIN,
        name: "add hands Sync over to a systemd that cannot reach the keyring",
        file: "crates/putio-sync/src/autostart.rs",
        from: "(!same).then_some(",
        to: "(!same && false).then_some(",
        catch: Catch::Test("autostart", "only_a_sync_on_the_bus_of_systemd_is_handed_over"),
    },
    Bug {
        breaks: NOTICED,
        name: "status hides the loss of change notifications",
        file: EVENTS,
        from: "self.lock().connected == Some(false)",
        to: "false",
        catch: Catch::Test("events", "status_explains_scheduled_checks_until_messages_return"),
    },
    Bug {
        breaks: NOTICED,
        name: "a moved child counts against its former pair",
        file: CATALOG,
        from: "pair != FileId::ROOT && !tree.above(root).any(|file| file.id == pair)",
        to: "pair != FileId::ROOT && false",
        catch: Catch::Test("events", "an_oversized_child_outside_the_pair_requires_a_full_check"),
    },
    Bug {
        breaks: NOTICED,
        name: "a missing child looks like a missing pair",
        file: DISPATCH,
        from: "lost(&error).is_some_and(|id| id != pair)",
        to: "false",
        catch: Catch::Test("events", "a_missing_child_requires_a_full_check_without_reporting_the_pair_missing"),
    },
    Bug {
        breaks: NOTICED,
        name: "unknown messages postpone the scheduled check",
        file: DOWNLOADS,
        from: "!self.on_long_interval && self.hint.parents.is_none()",
        to: "self.hint.parents.is_none()",
        catch: Catch::Daemon("service::downloads::messages_leave_the_full_check_and_local_retries_on_time"),
    },
    Bug {
        breaks: CALM,
        name: "the notification timer always lists every folder",
        file: DOWNLOADS,
        from: "now + schedule.every * 8",
        to: "now + schedule.every",
        catch: Catch::Test("events", "a_disconnect_restores_frequent_checks_without_a_command"),
    },
    Bug {
        breaks: NOTICED,
        name: "the notification timer overlooks silent changes",
        file: DOWNLOADS,
        from: "now + schedule.every * 8",
        to: "now + schedule.every * 20",
        catch: Catch::Test("events", "a_silent_change_arrives_while_the_connection_stays_open"),
    },
    Bug {
        breaks: NOTICED,
        name: "the notification timer stays slow after a disconnect",
        file: DOWNLOADS,
        from: "self.check = self.check.min(self.local);",
        to: "",
        catch: Catch::Test("events", "a_disconnect_restores_frequent_checks_without_a_command"),
    },
    Bug {
        breaks: FILES,
        name: "a last notification after verification lets a new file appear",
        file: OPERATION,
        from: "if superseded() {\n                                return defer(op);\n                            }\n                            move_exclusive(&scratch, &stage",
        to: "move_exclusive(&scratch, &stage",
        catch: Catch::Daemon("service::auth::tests::dispatch::last_notification_before_create_keeps_the_stage_private"),
    },
    Bug {
        breaks: FILES,
        name: "a last notification before backup still hides the original",
        file: OPERATION,
        from: "let backup = op.backup();\n                                if superseded()",
        to: "let backup = op.backup();\n                                if false",
        catch: Catch::Daemon("service::auth::tests::dispatch::last_notification_before_backup_leaves_the_original_in_place"),
    },
    Bug {
        breaks: FILES,
        name: "a last notification after backup still installs the replacement",
        file: OPERATION,
        from: "if superseded() {\n                                move_exclusive(&scratch, &op.backup()",
        to: "if false {\n                                move_exclusive(&scratch, &op.backup()",
        catch: Catch::Daemon("service::auth::tests::dispatch::last_notification_after_backup_returns_the_original"),
    },
    Bug {
        breaks: FILES,
        name: "a last notification leaves the original in private storage",
        file: OPERATION,
        from: "move_exclusive(&scratch, &op.backup(), &poll.dir, &target)?;\n                                self.seen.moved(&poll.dir, &target)?;",
        to: "",
        catch: Catch::Daemon("service::auth::tests::dispatch::last_notification_after_backup_returns_the_original"),
    },
    Bug {
        breaks: WAIT,
        name: "a last notification holds a same-named sibling",
        file: DOWNLOADS,
        from: "source.catalog.inside(id, file)",
        to: "source.catalog.inside(id, file) || source.catalog.display_path(id).is_some()",
        catch: Catch::Daemon("service::downloads::same_named_folders_do_not_share_notifications"),
    },
    Bug {
        breaks: FILES,
        name: "a pending message about a folder overlooks its descendants",
        file: DOWNLOADS,
        from: " || source.catalog.inside(id, file)",
        to: "",
        catch: Catch::Daemon("service::auth::tests::dispatch::notification_window_ancestor_move_blocks_worker_and_resume"),
    },
    Bug {
        breaks: FILES,
        name: "a pending message stays invisible until the batch closes",
        file: EVENTS,
        from: "[&held.collecting, &held.found]",
        to: "[&held.found]",
        catch: Catch::Daemon("service::auth::tests::dispatch::notification_window_ancestor_move_blocks_worker_and_resume"),
    },
    Bug {
        breaks: WAIT,
        name: "a pending message outside the pairs blocks all downloads",
        file: DOWNLOADS,
        from: "pair.hint.note_files(now, None, named);",
        to: "pair.hint.note_files(now, None, named); pair.hint.note(now, None);",
        catch: Catch::Daemon("service::auth::tests::dispatch::notification_window_outside_ids_allow_both_pairs_to_finish"),
    },
    Bug {
        breaks: GROWS,
        name: "a targeted listing forgets the rest of the pair",
        file: NAMES,
        from: "budget.charge(node.scan_bytes, node.directory)?;",
        to: "let _ = budget;",
        catch: Catch::Test("events", "a_targeted_listing_counts_the_whole_pair_and_only_stops_that_pair"),
    },
    Bug {
        breaks: CALM,
        name: "a subfolder move lists unrelated pairs",
        file: DOWNLOADS,
        from: "*folders = None;",
        to: "return false;",
        catch: Catch::Test("events", "a_subfolder_move_checks_only_its_pair_until_it_crosses_pairs"),
    },
    Bug {
        breaks: CALM,
        name: "a root hint forces a redundant full check",
        file: DOWNLOADS,
        from: "&& source.catalog.can_verify_root(root, parent)",
        to: "&& false",
        catch: Catch::Daemon("service::auth::tests::dispatch::batch_root_and_new_child_in_either_order"),
    },
    Bug {
        breaks: CALM,
        name: "a root hint releases descendants before verification",
        file: DOWNLOADS,
        from: "files.insert(root);",
        to: "",
        catch: Catch::Daemon("service::auth::tests::dispatch::batch_root_and_new_child_in_either_order"),
    },
    Bug {
        breaks: CALM,
        name: "a root hint accepts an unconfirmed new file",
        file: DOWNLOADS,
        from: "confirm.insert(item);",
        to: "",
        catch: Catch::Daemon("service::auth::tests::dispatch::batch_root_needs_a_verified_parent_and_confirmed_children"),
    },
    Bug {
        breaks: CALM,
        name: "a root hint loses a known file after a move",
        file: DOWNLOADS,
        from: "if item != root {",
        to: "if !source.catalog.holds(item) {",
        catch: Catch::Daemon("service::auth::tests::dispatch::batch_root_finds_a_known_file_after_a_stale_parent_hint"),
    },
    Bug {
        breaks: CALM,
        name: "a root hint accepts a different parent",
        file: DOWNLOADS,
        from: "source.catalog.can_verify_root(root, parent)",
        to: "source.catalog.can_verify_root(root, None)",
        catch: Catch::Daemon("service::auth::tests::dispatch::batch_root_needs_a_verified_parent_and_confirmed_children"),
    },
    Bug {
        breaks: CALM,
        name: "a root hint trusts an escaped ancestor",
        file: NAMES,
        from: "&& self.entries[&root].exact_path",
        to: "",
        catch: Catch::Daemon("service::auth::tests::dispatch::batch_root_placement_checks_ancestry_and_split_messages"),
    },
    Bug {
        breaks: CALM,
        name: "a root hint overlooks a replaced ancestor at the same path",
        file: NAMES,
        from: "if self.entries.get(&id) != Some(&node) {",
        to: "if parents.contains(&id) && self.entries.get(&id) != Some(&node) {",
        catch: Catch::Daemon("service::auth::tests::dispatch::batch_root_placement_checks_ancestry_and_split_messages"),
    },
    Bug {
        breaks: CALM,
        name: "a root hint targets just one of several pairs",
        file: DOWNLOADS,
        from: "if self.pairs.len() == 1",
        to: "if !self.pairs.is_empty()",
        catch: Catch::Daemon("service::auth::tests::dispatch::batch_root_placement_checks_ancestry_and_split_messages"),
    },
    Bug {
        breaks: CALM,
        name: "a child after a separate root hint lists the entire pair",
        file: DOWNLOADS,
        from: "!due && !retry",
        to: "false",
        catch: Catch::Test("events", "a_root_update_and_a_child_in_separate_checks_each_find_their_change"),
    },
    Bug {
        breaks: CALM,
        name: "a companion message forces a full check",
        file: DOWNLOADS,
        from: "&& found.names_parent(id)",
        to: "&& found.items.len() == 2 && found.names_parent(id)",
        catch: Catch::Daemon("service::auth::tests::dispatch::batch_with_a_third_placeable_item_still_lists_only_its_parent"),
    },
    Bug {
        breaks: CALM,
        name: "a companion message forgets an earlier batch",
        file: DOWNLOADS,
        from: "pair.hint.confirm.extend(&confirm);",
        to: "pair.hint.confirm.clone_from(&confirm);",
        catch: Catch::Daemon("service::auth::tests::dispatch::batch_keeps_the_first_confirmation_until_both_batches_are_checked"),
    },
    Bug {
        breaks: CALM,
        name: "a companion message confirms only one new file",
        file: DISPATCH,
        from: ".all(|&id| listed.file_parent(id).is_some())",
        to: ".any(|&id| listed.file_parent(id).is_some())",
        catch: Catch::Daemon("service::auth::tests::dispatch::batch_requires_both_new_files_in_the_listing"),
    },
    Bug {
        breaks: CALM,
        name: "a companion message hides a missing file",
        file: DISPATCH,
        from: "if confirmed(&listed)",
        to: "if confirmed(&listed) || true",
        catch: Catch::Daemon("service::auth::tests::dispatch::batch_missing_from_the_named_parent_finds_the_file_elsewhere"),
    },
    Bug {
        breaks: CALM,
        name: "a nested hint lists the whole pair",
        file: DOWNLOADS,
        from: "!due && !retry",
        to: "false",
        catch: Catch::Test("events", "a_file_created_in_a_nested_child_lists_only_that_child"),
    },
    Bug {
        breaks: CALM,
        name: "messages without end check without a pause",
        file: EVENTS,
        from: "self.calm = now + longer.max(took * 10);",
        to: "self.calm = now;",
        catch: Catch::Test("events", "a_storm_of_messages_causes_few_checks_and_status_answers"),
    },
    Bug {
        breaks: CALM,
        name: "slow messages never make checks rare",
        file: EVENTS,
        from: "now >= self.forget",
        to: "now >= self.calm",
        catch: Catch::Test("events", "slow_messages_without_end_make_checks_rare_and_never_late"),
    },
    Bug {
        breaks: CALM,
        name: "a message retries an unavailable local folder too early",
        file: DOWNLOADS,
        from: "else if self.surveys.until.is_none() {",
        to: "else {",
        catch: Catch::Daemon("service::auth::tests::dispatch::queued_download_waits_for_a_fresh_listing"),
    },
    Bug {
        breaks: CALM,
        name: "a message ends the wait of a refused file",
        file: DOWNLOADS,
        from: "if scheduled {",
        to: "if true {",
        catch: Catch::Test("events", "messages_never_end_the_wait_of_a_refused_file"),
    },
    Bug {
        breaks: CALM,
        name: "new connections never wait longer",
        file: EVENTS,
        from: "(1 << (failures - 1).min(16))",
        to: "(1 << (failures - 1).min(0))",
        catch: Catch::Test("events", "a_server_that_drops_every_connection_is_asked_less_and_less"),
    },
    Bug {
        breaks: "a folder that does not open yet keeps everything as it is",
        name: "a folder that opened late counts as missing in the same reply",
        file: PROBLEMS,
        from: "if shown.waiting_for_open {",
        to: "if false {",
        catch: Catch::Daemon("service::downloads::a_folder_returning_before_the_problem_list_keeps_the_open_reason"),
    },
    Bug {
        breaks: "a folder that does not open yet keeps everything as it is",
        name: "a folder that does not open yet counts as missing",
        file: DOOR,
        from: "            return true;",
        to: "            return false;",
        catch: Catch::Test(
            "door",
            "a_wait_at_any_open_never_looks_like_another_folder",
        ),
    },
    Bug {
        breaks: "one folder that does not open never stops the others",
        name: "a removal needs the folder of every pair",
        file: LEFT,
        from: "binding.staging.is_none() && before != Some(&*binding)",
        to: "binding.staging.is_none()",
        catch: Catch::Core("profile::operation::removals::tests::left::a_pair_leaves_while_the_folder_of_another_one_waits"),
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
            Catch::Hunt(_) | Catch::Downloads(_) => {
                self.cargo(&["build", "--bin", "lab-host", "--bin", "lab-daemon"])
            }
            Catch::Test(file, _) => self.cargo(&["test", "--no-run", "--test", file]),
            Catch::Core(_) | Catch::Daemon(_) => self.cargo(&["test", "--no-run", "--lib"]),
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
            Catch::Core(name) | Catch::Daemon(name) => self
                .cargo(&["test", "--frozen", "-p", catch.package(), "--lib"])
                .args(["--", "--exact", name])
                .output(),
            Catch::Hunt(_) | Catch::Downloads(_) => {
                let (test, runs) = catch.hunt();
                let host = self.target.join("debug/lab-host");
                let host = host.to_str().ok_or("Use a UTF-8 target path.")?;
                Command::new("tear")
                    .env(STEP[0], STEP[1])
                    .args(["test", "--host", &format!("'{host}'")])
                    .args(["--test", test, "--runs", runs, "--seed", HUNT_SEED])
                    .arg("--no-shrink")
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
            Self::Daemon(_) => "sync-daemon",
            Self::Test(..) | Self::Hunt(_) | Self::Downloads(_) => "sync-lab",
        }
    }

    /// The hunt is one check, whatever it has to find.
    fn check(&self) -> &'static str {
        match self {
            Self::Test(_, name) | Self::Core(name) | Self::Daemon(name) => name,
            Self::Hunt(_) => "hunt",
            Self::Downloads(_) => "hunt downloads",
        }
    }

    /// The generated test, and how often it runs. A run with downloads takes longer.
    fn hunt(&self) -> (&'static str, &'static str) {
        match self {
            Self::Downloads(_) => (super::DOWNLOADS, "60"),
            _ => (super::PLANS, "300"),
        }
    }

    /// Whether the output shows that this check failed. A failure elsewhere proves nothing.
    fn failed_in(&self, text: &str) -> bool {
        match self {
            Self::Test(_, name) | Self::Core(name) | Self::Daemon(name) => {
                text.contains(&format!("test {name} ... FAILED"))
            }
            Self::Hunt(checks) | Self::Downloads(checks) => text.lines().any(|line| {
                let failure = line.trim().strip_prefix("failed: assert:");
                let end = |c: char| c == '@' || c == ' ';
                let check = failure.and_then(|failure| failure.split(end).next());
                check.is_some_and(|check| checks.contains(&check))
            }),
        }
    }

    fn passed_in(&self, text: &str) -> bool {
        match self {
            Self::Test(_, name) | Self::Core(name) | Self::Daemon(name) => {
                text.contains(&format!("test {name} ... ok"))
            }
            Self::Hunt(_) | Self::Downloads(_) => {
                let (_, runs) = self.hunt();
                text.contains(&format!("{runs}/{runs} passed"))
            }
        }
    }

    fn name(&self) -> String {
        match self {
            Self::Test(_, name) | Self::Core(name) | Self::Daemon(name) => (*name).into(),
            Self::Hunt(checks) | Self::Downloads(checks) => checks.join(" or "),
        }
    }
}

/// Approximate Linux seconds, including the clean test. These estimates only
/// affect placement. A new test needs no timing entry to run.
fn weight(catch: &Catch) -> usize {
    match catch {
        Catch::Hunt(_) => 7,
        Catch::Downloads(_) => 25,
        Catch::Test("door", "a_wait_at_any_open_never_looks_like_another_folder") => 180,
        Catch::Test("door", "many_waiting_folders_pause_only_their_own_pairs") => 160,
        Catch::Test("door", _) => 55,
        Catch::Test(
            _,
            "apply_works_while_files_arrive"
            | "a_put_io_folder_that_is_gone_says_which_one_and_what_helps"
            | "a_service_that_starts_while_signals_wait_still_obeys_them"
            | "add_reports_a_count_once_during_a_wait_and_stop_cancels_it",
        ) => 75,
        Catch::Test("restore" | "live", _) => 70,
        Catch::Test("truth" | "status", _) => 50,
        Catch::Test("events" | "downloads" | "sign_in" | "short" | "edits", _) => 30,
        Catch::Core(_) | Catch::Test("commands", _) => 20,
        _ => 13,
    }
}

/// Keep related tests together so they can reuse builds and clean runs.
fn weighted(mut bugs: Vec<&Bug>) -> Vec<(&Bug, usize)> {
    bugs.sort_by_key(|bug| match bug.catch {
        Catch::Hunt(_) => 0,
        Catch::Downloads(_) => 1,
        _ => 2,
    });
    let mut previous = None;
    bugs.into_iter()
        .map(|bug| {
            let check = bug.catch.check();
            let first = previous.replace(check) != Some(check);
            let hunt = matches!(bug.catch, Catch::Hunt(_) | Catch::Downloads(_));
            (
                bug,
                weight(&bug.catch) + if first && hunt { 100 } else { 0 },
            )
        })
        .collect()
}

fn split<'a>(bugs: Vec<&'a Bug>, shard: &str) -> Option<Vec<&'a Bug>> {
    let (index, count) = part(shard)?;
    if count > bugs.len() {
        return None;
    }
    let bugs = weighted(bugs);
    let total: usize = bugs.iter().map(|(_, cost)| cost).sum();
    let mut sum = 0;
    let mut group = 0;
    let mut selected = Vec::new();
    for (i, &(bug, cost)) in bugs.iter().enumerate() {
        // Place the midpoint of this case, leaving at least one case per shard.
        let target = (sum + cost / 2) * count / total;
        if i > 0 && group + 1 < count && (target > group || bugs.len() - i == count - group - 1) {
            group += 1;
        }
        if group == index {
            selected.push(bug);
        }
        sum += cost;
    }
    Some(selected)
}

fn selected(base: Option<&str>) -> Result<Vec<&'static Bug>, String> {
    let mut bugs = match base {
        Some(base) => affected::since(base)?,
        None => BUGS.iter().collect(),
    };
    // These tests replace systemd.
    if !cfg!(target_os = "linux") {
        bugs.retain(|bug| !matches!(bug.catch, Catch::Test("autostart", _)));
    }
    Ok(bugs)
}

fn shards(bugs: Vec<&Bug>) -> Vec<String> {
    let size = bugs.len();
    let seconds: usize = weighted(bugs).iter().map(|(_, cost)| cost).sum();
    // Leave room for startup and compilation in a five-minute PR run.
    let count = seconds.div_ceil(210).min(12).min(size);
    (1..=count).map(|n| format!("{n}/{count}")).collect()
}

pub fn matrix(base: Option<&str>) -> Result<ExitCode, String> {
    let bugs = selected(base)?;
    let size = bugs.len();
    let mut jobs = Vec::new();
    for shard in shards(bugs.clone()) {
        let cases = split(bugs.clone(), &shard).ok_or("Invalid mutation shard.")?;
        jobs.push(serde_json::json!({"shard": shard, "tear": needs_tear(&cases)}));
    }
    eprintln!(
        "Selected {size} of {} planted bugs. Jobs: {}.",
        BUGS.len(),
        jobs.len()
    );
    println!("{}", serde_json::json!(jobs));
    Ok(ExitCode::SUCCESS)
}

fn needs_tear(bugs: &[&Bug]) -> bool {
    bugs.iter()
        .any(|bug| matches!(bug.catch, Catch::Hunt(_) | Catch::Downloads(_)))
}

fn clean_results(
    first: Result<bool, String>,
    second: Result<bool, String>,
) -> Result<bool, String> {
    match (first, second) {
        (Ok(a), Ok(b)) => Ok(a && b),
        (Err(a), Err(b)) => Err(format!("{a}\n{b}")),
        (Err(error), _) | (_, Err(error)) => Err(error),
    }
}

/// First every check must pass on the unchanged copy. Then each must fail on its bug.
/// `only` picks the bugs with that text in their name, and `shard` one part of those.
pub fn check(only: &str, shard: Option<&str>, base: Option<&str>) -> Result<ExitCode, String> {
    let mut bugs = selected(base)?;
    bugs.retain(|bug| bug.name.contains(only));
    if bugs.is_empty() {
        if base.is_some() {
            if shard.is_some() {
                return Err("The requested shard has no affected bugs.".into());
            }
            println!("No affected planted bugs.");
            return Ok(ExitCode::SUCCESS);
        }
        return Err(format!("No planted bug has {only:?} in its name."));
    }
    let count = bugs.len();
    let bugs = split(bugs, shard.unwrap_or("1/1"))
        .ok_or_else(|| format!("Use --shard 1/N to N/N, with N up to {count}."))?;
    if needs_tear(&bugs) {
        tear()?;
    }
    let copy = Copy::new()?;
    let mut seen = std::collections::HashSet::new();
    let clean: Vec<_> = bugs
        .iter()
        .filter(|b| seen.insert(b.catch.check()))
        .collect();
    // Cargo serializes builds in this target directory. Overlap the waiting
    // tests in two lanes, then join both before changing any source file.
    let run = |lane| -> Result<bool, String> {
        for bug in clean.iter().skip(lane).step_by(2) {
            let name = bug.catch.check();
            copy.build(&bug.catch)?;
            let (passed, text) = copy.run(&bug.catch)?;
            if !passed || !bug.catch.passed_in(&text) {
                println!("{text}");
                println!("FAILED without a planted bug: {name}");
                return Ok(false);
            }
            println!("passes without a bug: {name}");
        }
        Ok(true)
    };
    let (first, second) = std::thread::scope(|scope| {
        let first = scope.spawn(|| run(0));
        let second = run(1);
        (first.join().expect("clean check panicked"), second)
    });
    if !clean_results(first, second)? {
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
        for bug in BUGS {
            let text = fs::read_to_string(checkout.join(bug.file)).unwrap();
            assert_ne!(bug.plant(&text).unwrap(), text);
        }
    }

    #[test]
    fn a_failed_clean_test_cannot_hide_a_blocked_check() {
        let blocked = Err("build failed".to_owned());
        assert_eq!(clean_results(Ok(false), blocked.clone()), blocked);
        assert_eq!(clean_results(blocked.clone(), Ok(false)), blocked);
        assert_eq!(
            clean_results(blocked, Err("cannot run".into())),
            Err("build failed\ncannot run".into())
        );
        assert_eq!(clean_results(Ok(true), Ok(false)), Ok(false));
        assert_eq!(clean_results(Ok(false), Ok(true)), Ok(false));
        assert_eq!(clean_results(Ok(true), Ok(true)), Ok(true));
    }

    #[test]
    fn the_matrix_grows_with_work_and_keeps_every_selected_bug() {
        assert!(shards(Vec::new()).is_empty());
        assert_eq!(shards(vec![&BUGS[0]]), ["1/1"]);
        for size in [2, 17, 49, BUGS.len()] {
            let bugs: Vec<_> = BUGS.iter().take(size).collect();
            let plan = shards(bugs.clone());
            assert!(!plan.is_empty() && plan.len() <= 12);
            let mut names = Vec::new();
            for shard in plan {
                let cases = split(bugs.clone(), &shard).unwrap();
                assert!(!cases.is_empty());
                names.extend(cases.iter().map(|b| b.name));
            }
            names.sort_unstable();
            let mut expected: Vec<_> = bugs.iter().map(|b| b.name).collect();
            expected.sort_unstable();
            assert_eq!(names, expected);
        }
    }

    #[test]
    fn the_shards_cover_every_bug_once() {
        let all = || BUGS.iter().collect::<Vec<_>>();
        for count in 1..=BUGS.len() {
            let mut names: Vec<_> = (1..=count)
                .flat_map(|index| split(all(), &format!("{index}/{count}")).unwrap())
                .map(|bug| bug.name)
                .collect();
            names.sort_unstable();
            let mut expected: Vec<_> = BUGS.iter().map(|bug| bug.name).collect();
            expected.sort_unstable();
            assert_eq!(names, expected);
        }
        assert!(split(all(), "1/1000").is_none());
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
