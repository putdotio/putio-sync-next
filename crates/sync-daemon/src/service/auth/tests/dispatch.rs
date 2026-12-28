use super::*;
use crate::service::auth::Owner;
use crate::service::downloads::Noise;
use crate::timeline::{FullReason, Point, capture_values};
use std::fs;
use sync_client::{Command, Snapshot};
use sync_core::profile::{Boundary, Profile};

fn owner(api: &Server, vault: &Memory) -> Owner {
    Owner::new(api.auth(vault))
}

#[test]
fn queued_download_waits_for_a_fresh_listing() -> io::Result<()> {
    exercise_queue(Queue::Failure { late: false })
}

#[test]
fn a_worker_finishing_after_a_failed_comparison_stays_private() -> io::Result<()> {
    exercise_queue(Queue::Failure { late: true })
}

#[test]
fn a_message_before_settlement_keeps_the_stage_private() -> io::Result<()> {
    exercise_queue(Queue::Hint { during: false })
}

#[test]
fn a_message_during_comparison_leaves_a_start_before_the_next_check() -> io::Result<()> {
    exercise_queue(Queue::Hint { during: true })
}

#[test]
fn unrelated_messages_leave_both_pairs_a_turn_to_publish() -> io::Result<()> {
    exercise_queue(Queue::Pairs(Noise::Sibling))
}

#[test]
fn notification_window_ancestor_move_blocks_worker_and_resume() -> io::Result<()> {
    exercise_queue(Queue::Pairs(Noise::Move))
}

#[test]
fn notification_window_outside_ids_allow_both_pairs_to_finish() -> io::Result<()> {
    exercise_queue(Queue::Pairs(Noise::Outside))
}

#[test]
fn last_notification_before_create_keeps_the_stage_private() -> io::Result<()> {
    exercise_queue(Queue::Commit(false, Boundary::BeforeInstall))
}

#[test]
fn last_notification_before_backup_leaves_the_original_in_place() -> io::Result<()> {
    exercise_queue(Queue::Commit(true, Boundary::BeforeBackup))
}

#[test]
fn last_notification_after_backup_returns_the_original() -> io::Result<()> {
    exercise_queue(Queue::Commit(true, Boundary::BeforeInstall))
}

#[test]
fn failed_orphan_cleanup_keeps_workers_until_stop() -> io::Result<()> {
    exercise_queue(Queue::End(Command::Stop))
}

#[test]
fn failed_orphan_cleanup_keeps_workers_until_logout() -> io::Result<()> {
    exercise_queue(Queue::End(Command::Logout))
}

#[derive(Clone, Copy)]
enum Batch {
    Root(&'static [&'static str]),
    RootOnly,
    RootAndGrandchild,
    WrongRootParent,
    RootAbsent,
    RootSeparate,
    RootStale,
    RootMixed,
    RootDelete,
    RootMoveOutside,
    AccountRoot,
    CreateFirst,
    UpdateFirst,
    Separate,
    Absent,
    UnknownParent,
    Third,
    Together,
    Pending,
    Conflicting,
    Mixed,
    IdFirst,
    ParentFirst,
    Move,
    ChangedTree,
    MissingFolder,
}

#[test]
fn full_listing_keeps_both_unplaced_reasons() -> io::Result<()> {
    exercise_queue(Queue::Batch(Batch::Mixed))?;
    exercise_queue(Queue::Batch(Batch::IdFirst))?;
    exercise_queue(Queue::Batch(Batch::ParentFirst))
}

#[test]
fn full_listing_identifies_a_known_folder_move() -> io::Result<()> {
    exercise_queue(Queue::Batch(Batch::Move))
}

#[test]
fn full_listing_distinguishes_a_changed_tree_from_a_missing_folder() -> io::Result<()> {
    exercise_queue(Queue::Batch(Batch::ChangedTree))?;
    exercise_queue(Queue::Batch(Batch::MissingFolder))
}

#[test]
fn batch_create_then_update() -> io::Result<()> {
    exercise_queue(Queue::Batch(Batch::CreateFirst))
}

#[test]
fn batch_update_then_create() -> io::Result<()> {
    exercise_queue(Queue::Batch(Batch::UpdateFirst))
}

#[test]
fn batch_with_a_separate_unplaced_id_checks_every_folder() -> io::Result<()> {
    exercise_queue(Queue::Batch(Batch::Separate))
}

#[test]
fn batch_missing_from_the_named_parent_finds_the_file_elsewhere() -> io::Result<()> {
    exercise_queue(Queue::Batch(Batch::Absent))
}

#[test]
fn batch_with_an_unknown_parent_checks_every_folder() -> io::Result<()> {
    exercise_queue(Queue::Batch(Batch::UnknownParent))
}

#[test]
fn batch_cannot_ignore_an_unknown_parent_when_another_is_known() -> io::Result<()> {
    exercise_queue(Queue::Batch(Batch::Conflicting))
}

#[test]
fn batch_with_a_third_placeable_item_still_lists_only_its_parent() -> io::Result<()> {
    exercise_queue(Queue::Batch(Batch::Third))
}

#[test]
fn batch_requires_both_new_files_in_the_listing() -> io::Result<()> {
    exercise_queue(Queue::Batch(Batch::Together))
}

#[test]
fn batch_keeps_the_first_confirmation_until_both_batches_are_checked() -> io::Result<()> {
    exercise_queue(Queue::Batch(Batch::Pending))
}

const CHILD: &str = r#"{"type":"file_create","value":{"id":5,"parent_id":1}}"#;
const FOLDER: &str = r#"{"type":"file_update","value":{"id":1}}"#;
const NAMED: &str = r#"{"type":"file_update","value":{"id":1,"parent_id":0}}"#;

#[test]
fn batch_root_and_new_child_in_either_order() -> io::Result<()> {
    for messages in [
        &[FOLDER, CHILD],
        &[CHILD, FOLDER],
        &[NAMED, CHILD],
        &[CHILD, NAMED],
    ] {
        exercise_queue(Queue::Batch(Batch::Root(messages)))?;
    }
    Ok(())
}

#[test]
fn batch_root_placement_checks_ancestry_and_split_messages() -> io::Result<()> {
    let api = Server::new([ok(VALIDATE, USER)]);
    let vault = Memory::default();
    vault.saved.replace(Some(format!("7:42:{TOKEN}")));
    let mut user = owner(&api, &vault);
    let dir = tempfile::tempdir()?;
    let root = dir.path().canonicalize()?;
    let mut profile = Profile::open(&root)?;
    let runtime = tokio::runtime::Runtime::new()?;
    runtime.block_on(user.dispatch(&mut profile, &root, Command::Restore))?;
    let listener = tokio::runtime::Builder::new_current_thread().build()?;
    user.listen(Some(Events::SHIPPED), &listener);
    crate::service::downloads::exercise_root_placement(&mut user, CHILD, FOLDER)?;
    api.done();
    Ok(())
}

#[test]
fn batch_root_finds_a_known_file_after_a_stale_parent_hint() -> io::Result<()> {
    exercise_queue(Queue::Batch(Batch::RootStale))
}

#[test]
fn batch_root_checks_known_and_new_files_and_deletions() -> io::Result<()> {
    for batch in [Batch::RootMixed, Batch::RootDelete, Batch::RootMoveOutside] {
        exercise_queue(Queue::Batch(batch))?;
    }
    Ok(())
}

#[test]
fn batch_root_needs_a_verified_parent_and_confirmed_children() -> io::Result<()> {
    for batch in [
        Batch::RootOnly,
        Batch::RootAndGrandchild,
        Batch::WrongRootParent,
        Batch::RootAbsent,
        Batch::RootSeparate,
        Batch::AccountRoot,
    ] {
        exercise_queue(Queue::Batch(batch))?;
    }
    Ok(())
}

impl Batch {
    fn synced_folder(self) -> bool {
        matches!(
            self,
            Self::Root(_)
                | Self::RootOnly
                | Self::RootAndGrandchild
                | Self::WrongRootParent
                | Self::RootAbsent
                | Self::RootSeparate
                | Self::RootStale
                | Self::RootMixed
                | Self::RootDelete
                | Self::RootMoveOutside
        )
    }

    fn full(self) -> &'static [FullReason] {
        use FullReason::*;
        match self {
            Self::Root(_) => &[],
            Self::RootOnly
            | Self::RootAndGrandchild
            | Self::WrongRootParent
            | Self::AccountRoot => &[PairRoot],
            Self::RootAbsent => &[MissingCompanion],
            Self::RootSeparate => &[UnplacedId],
            Self::RootStale | Self::RootMixed | Self::RootDelete => &[MissingCompanion],
            Self::RootMoveOutside => &[UnplacedParent],
            Self::CreateFirst | Self::UpdateFirst | Self::Third => &[],
            Self::Separate => &[UnplacedId],
            Self::UnknownParent | Self::Conflicting => &[UnplacedParent],
            Self::Absent | Self::Together | Self::Pending => &[MissingCompanion],
            Self::Mixed | Self::IdFirst | Self::ParentFirst => &[UnplacedId, UnplacedParent],
            Self::Move => &[FolderMove],
            Self::ChangedTree => &[UnsafeReplacement],
            Self::MissingFolder => &[MissingFolder],
        }
    }

    fn messages(self) -> &'static [&'static str] {
        const CREATE: &str = CHILD;
        const OUTSIDE: &str = r#"{"type":"file_create","value":{"id":5,"parent_id":99}}"#;
        const UPDATE: &str = r#"{"type":"file_update","value":{"id":5}}"#;
        const SECOND: &str = r#"{"type":"file_create","value":{"id":6,"parent_id":1}}"#;
        const UPDATE_SECOND: &str = r#"{"type":"file_update","value":{"id":6}}"#;
        match self {
            Self::Root(messages) => messages,
            Self::RootOnly => &[FOLDER],
            Self::RootAndGrandchild => &[
                FOLDER,
                r#"{"type":"file_create","value":{"id":5,"parent_id":4}}"#,
            ],
            Self::AccountRoot => &[
                r#"{"type":"file_update","value":{"id":0}}"#,
                r#"{"type":"file_create","value":{"id":5,"parent_id":0}}"#,
            ],
            Self::WrongRootParent => &[
                CREATE,
                r#"{"type":"file_update","value":{"id":1,"parent_id":99}}"#,
            ],
            Self::RootAbsent => &[CREATE, SECOND, NAMED],
            Self::RootSeparate => &[CREATE, FOLDER, UPDATE_SECOND],
            Self::RootStale => &[
                FOLDER,
                r#"{"type":"file_update","value":{"id":6,"parent_id":1}}"#,
            ],
            Self::RootMixed => &[CREATE, NAMED, UPDATE_SECOND],
            Self::RootDelete => &[
                NAMED,
                r#"{"type":"file_delete","value":{"id":6,"parent_id":1}}"#,
            ],
            Self::RootMoveOutside => &[
                FOLDER,
                r#"{"type":"file_move","value":{"id":6,"parent_id":99,"old_parent_id":1}}"#,
            ],
            Self::Mixed => &[UPDATE_SECOND, OUTSIDE],
            Self::IdFirst => &[OUTSIDE],
            Self::ParentFirst => &[UPDATE_SECOND],
            Self::Move => &[r#"{"type":"file_move","value":{"id":4,"parent_id":0}}"#],
            Self::UpdateFirst => &[UPDATE, CREATE],
            Self::Separate => &[CREATE, UPDATE_SECOND],
            Self::Third => &[CREATE, UPDATE, SECOND],
            Self::Together => &[CREATE, UPDATE, SECOND, UPDATE_SECOND],
            Self::Pending => &[SECOND, UPDATE_SECOND],
            Self::UnknownParent => &[OUTSIDE, UPDATE],
            Self::Conflicting => &[CREATE, UPDATE, OUTSIDE],
            _ => &[CREATE, UPDATE],
        }
    }

    fn parent(self) -> u64 {
        match self {
            Self::Absent
            | Self::Together
            | Self::Pending
            | Self::RootAbsent
            | Self::RootAndGrandchild => 4,
            _ => 1,
        }
    }

    fn replies(self, account: impl Fn() -> Reply) -> Vec<Reply> {
        let level = |id, parent, name, mut files: Vec<serde_json::Value>, new| {
            if new && self.parent() == id {
                files.push(file(5, id, "new", false));
            }
            if self.second()[usize::from(new)] == Some(id) {
                files.push(file(6, id, "second", false));
            }
            ok(
                &format!("GET /v2/files/list?parent_id={id}&per_page=1000"),
                &json!({"status":"OK","parent":file(id,parent,name,true),"cursor":null,"files":files}).to_string(),
            )
        };
        let full = |new| {
            let mut replies = vec![ok(VALIDATE, USER)];
            if self.synced_folder() {
                replies.push(films(0));
            }
            replies.extend([
                root(),
                level(1, 0, "Films", vec![file(4, 1, "More", true)], new),
                level(4, 1, "More", vec![], new),
            ]);
            replies
        };
        let mut replies = vec![ok(VALIDATE, USER)];
        for _ in 0..2 {
            replies.extend(full(false));
            replies.push(ok(VALIDATE, USER));
        }
        replies.push(account());
        if matches!(self, Self::MissingFolder) {
            replies.extend([
                ok(VALIDATE, USER),
                reply(FILMS, 404, r#"{"error_type":"FileNotFound"}"#),
            ]);
        } else if !matches!(
            self,
            Self::Separate
                | Self::AccountRoot
                | Self::RootOnly
                | Self::RootAndGrandchild
                | Self::WrongRootParent
                | Self::RootSeparate
                | Self::RootMoveOutside
                | Self::UnknownParent
                | Self::Conflicting
                | Self::Mixed
                | Self::Move
                | Self::IdFirst
                | Self::ParentFirst
        ) {
            let children = if matches!(self, Self::ChangedTree) {
                vec![]
            } else {
                vec![file(4, 1, "More", true)]
            };
            replies.extend([
                ok(VALIDATE, USER),
                films(0),
                level(1, 0, "Films", children, true),
                ok(VALIDATE, USER),
            ]);
        }
        if !self.full().is_empty() {
            replies.extend(full(true));
            replies.push(ok(VALIDATE, USER));
        }
        replies.push(account());
        replies
    }

    /// Parent of file 6 before and after the batch.
    fn second(self) -> [Option<u64>; 2] {
        match self {
            Self::RootStale | Self::RootMixed => [Some(1), Some(4)],
            Self::RootDelete | Self::RootMoveOutside => [Some(1), None],
            Self::Third | Self::Together | Self::Pending | Self::RootAbsent => [None, Some(1)],
            _ => [None, None],
        }
    }
}

enum Queue {
    Batch(Batch),
    End(Command),
    Failure { late: bool },
    Hint { during: bool },
    Pairs(Noise),
    Commit(bool, Boundary),
}

fn exercise_queue(order: Queue) -> io::Result<()> {
    use crate::service::{Inbox, downloads};
    use tokio::runtime::Runtime;

    let empty = |id, name| {
        let mut item = file(id, 0, name, false);
        item["size"] = json!(0);
        item["crc32"] = json!("00000000");
        item
    };
    let listing = |first| {
        let files = [empty(2, first), empty(3, "second")];
        ok(
            ROOT,
            &json!({"status":"OK","parent":null,"cursor":null,"files":files}).to_string(),
        )
    };
    let account = || {
        ok(
            "GET /v2/account/info?download_token=1",
            r#"{"status":"OK","info":{"user_id":7,"download_token":"fixture-media"}}"#,
        )
    };
    let mut replies = vec![
        ok(VALIDATE, USER),
        ok(VALIDATE, USER),
        listing("first"),
        ok(VALIDATE, USER),
        ok(VALIDATE, USER),
        listing("first"),
        ok(VALIDATE, USER),
        account(),
    ];
    let listings = if let Queue::Failure { late } = order {
        replies.extend([ok(VALIDATE, USER), reply(ROOT, 400, "cannot list")]);
        3 + usize::from(late)
    } else if let Queue::Hint { during } = order {
        1 + usize::from(during)
    } else {
        0
    };
    for index in 0..listings {
        let moved = matches!(order, Queue::Hint { .. }) && index + 1 == listings;
        let first = if moved { "moved" } else { "first" };
        replies.extend([
            ok(VALIDATE, USER),
            listing(first),
            ok(VALIDATE, USER),
            account(),
        ]);
    }
    if let Queue::Batch(batch) = order {
        replies = batch.replies(account);
    }
    let api = Server::new(replies);
    let vault = Memory::default();
    vault.saved.replace(Some(format!("7:42:{TOKEN}")));
    let mut user = owner(&api, &vault);
    let dir = tempfile::tempdir()?;
    let base = dir.path().canonicalize()?;
    let root = base.join("profile");
    let local = base.join("films");
    fs::create_dir(&root)?;
    fs::create_dir(&local)?;
    let initial = "download_limit_kib = 100\n";
    fs::write(root.join("config.toml"), initial)?;
    let remote = u64::from(matches!(order, Queue::Batch(batch) if batch.synced_folder()));
    let config = format!(
        "{initial}[folders.7.pairs.films]\nlocal = {local:?}\nremote = {remote}\nmode = 'download'\n"
    );
    let mut profile = Profile::open(&root)?;
    let runtime = Runtime::new()?;
    let inbox = {
        let _guard = runtime.enter();
        Inbox::new(tokio::net::UnixListener::bind(base.join("socket"))?)
    };
    runtime.block_on(async {
        user.dispatch(&mut profile, &root, Command::Restore).await?;
        let preview = user
            .dispatch(&mut profile, &root, preview(1, &config))
            .await?;
        user.dispatch(&mut profile, &root, confirmation(preview))
            .await
    })?;
    let listener = tokio::runtime::Builder::new_current_thread().build()?;
    user.listen(Some(Events::SHIPPED), &listener);
    if let Queue::Failure { late } = order {
        downloads::exercise_queued_download(&mut user, &mut profile, &runtime, &inbox, late)?;
    } else if let Queue::End(command) = order {
        downloads::exercise_failed_cleanup(
            &mut user,
            &mut profile,
            &runtime,
            &inbox,
            &root,
            command,
        )?;
    } else {
        let hints = user.hints().unwrap().clone();
        let post = |id, parent| {
            hints.post(events::Found {
                items: [(id, Some(parent))].into(),
                ..Default::default()
            })
        };
        if let Queue::Batch(batch) = order {
            let (result, points) = capture_values(|| {
                downloads::exercise_batch(
                    &mut user,
                    &mut profile,
                    &runtime,
                    &inbox,
                    batch.parent(),
                    batch.second(),
                    |consume| {
                        let first = match batch {
                            Batch::Pending => Some(Batch::CreateFirst),
                            Batch::IdFirst => Some(Batch::Separate),
                            Batch::ParentFirst => Some(Batch::UnknownParent),
                            _ => None,
                        };
                        if let Some(first) = first {
                            hints.post_batch(first.messages());
                            consume();
                        }
                        hints.post_batch(batch.messages());
                    },
                )
            });
            result?;
            if matches!(batch, Batch::Root(_)) {
                let targeted: Vec<_> = points
                    .iter()
                    .filter_map(|&(point, n)| (point == Point::Targeted).then_some(n))
                    .collect();
                assert_eq!(targeted, [1], "{points:?}");
            }
            let full: Vec<_> = points
                .iter()
                .filter(|(point, _)| *point == Point::Full)
                .map(|(_, bits)| FullReason::decode(*bits).collect::<Vec<_>>())
                .collect();
            if batch.full().is_empty() {
                assert!(full.is_empty(), "{points:?}");
            } else {
                assert_eq!(full, [batch.full()], "{points:?}");
            }
        } else if let Queue::Hint { during } = order {
            downloads::exercise_hint(&mut user, &mut profile, &runtime, &inbox, during, || {
                post(2, 0)
            })?;
        } else if let Queue::Commit(replace, at) = order {
            downloads::exercise_commit(
                &mut user,
                &mut profile,
                &runtime,
                &inbox,
                replace,
                at,
                || post(if replace { 2 } else { 0 }, 99),
            )?;
        } else if let Queue::Pairs(noise) = order {
            let _clock = matches!(noise, Noise::Move).then(|| events::before_batch(&hints, 10));
            downloads::exercise_pairs(&mut user, &mut profile, &runtime, &inbox, noise, post)?;
        }
    }
    api.done();
    Ok(())
}

fn preview(revision: u64, config: &str) -> Command {
    Command::Preview {
        account: 7,
        revision,
        config: config.into(),
    }
}

fn confirmation(snapshot: Snapshot) -> Command {
    Command::Apply {
        token: snapshot.folders.unwrap().preview.unwrap().token,
    }
}

pub(super) fn scan() -> [Reply; 6] {
    [
        ok(VALIDATE, USER),
        films(0),
        root(),
        first_page(),
        last_page(),
        ok(VALIDATE, USER),
    ]
}

#[test]
fn switching_accounts_invalidates_previews_and_only_restores_matching_pairs() {
    run(async {
        let api = Server::new(
            [ok(VALIDATE, USER)]
                .into_iter()
                .chain(scan())
                .chain(scan())
                .chain(scan())
                .chain([
                    ok(VALIDATE, OTHER),
                    ok(VALIDATE, USER),
                    ok(VALIDATE, USER),
                    films(0),
                    root(),
                    ok(VALIDATE, USER),
                    ok(VALIDATE, USER),
                    reply(FILMS, 401, TOKEN),
                ]),
        );
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let profile = base.join("profile");
        let path = profile.as_path();
        let local = base.join("Films");
        fs::create_dir(path).unwrap();
        fs::create_dir(&local).unwrap();
        let initial = "download_limit_kib = 1\n";
        let config = format!(
            "{initial}[folders.7.pairs.films]\nlocal = {local:?}\nremote = 1\nmode = 'download'\n"
        );
        let settings = path.join("config.toml");
        fs::write(&settings, initial).unwrap();
        let mut profile = Profile::open(path).unwrap();
        let vault = Memory::default();
        vault.saved.replace(Some(format!("7:42:{TOKEN}")));
        let mut user = owner(&api, &vault);
        user.dispatch(&mut profile, path, Command::Restore)
            .await
            .unwrap();
        let apply = confirmation(
            user.dispatch(&mut profile, path, preview(1, &config))
                .await
                .unwrap(),
        );
        let saved = user.dispatch(&mut profile, path, apply).await.unwrap();
        assert_eq!(saved.folders.unwrap().pairs.len(), 1);
        let stale = confirmation(
            user.dispatch(&mut profile, path, preview(2, &config))
                .await
                .unwrap(),
        );
        let logged_out = user
            .dispatch(&mut profile, path, Command::Logout)
            .await
            .unwrap();
        assert!(logged_out.folders.is_none());
        assert!(
            user.dispatch(&mut profile, path, Command::Folders)
                .await
                .is_err()
        );
        vault.saved.replace(Some(format!("8:52:{TOKEN}")));
        let mut other = owner(&api, &vault);
        let next = other
            .dispatch(&mut profile, path, Command::Restore)
            .await
            .unwrap();
        assert_eq!(next.account, Some(8));
        assert!(next.folders.unwrap().pairs.is_empty());
        assert!(
            other
                .dispatch(&mut profile, path, preview(2, &config))
                .await
                .is_err()
        );
        other
            .dispatch(&mut profile, path, Command::Logout)
            .await
            .unwrap();
        vault.saved.replace(Some(format!("7:42:{TOKEN}")));
        let mut again = owner(&api, &vault);
        let restored = again
            .dispatch(&mut profile, path, Command::Restore)
            .await
            .unwrap();
        let pairs = restored.folders.unwrap().pairs;
        assert_eq!(pairs.len(), 1);
        assert_eq!(pairs[0].local, local);
        assert!(pairs[0].unavailable.is_none());
        assert!(again.dispatch(&mut profile, path, stale).await.is_err());
        assert!(
            again
                .dispatch(&mut profile, path, Command::Folders)
                .await
                .is_err()
        );
        let snapshot = again
            .dispatch(&mut profile, path, Command::Snapshot)
            .await
            .unwrap();
        assert!(snapshot.folders.is_none());
        assert_eq!(snapshot.account, None);
        assert_eq!(snapshot.revision, 2);
        assert_eq!(fs::read_to_string(&settings).unwrap(), config);
        assert!(
            !fs::read_to_string(path.join("sync.db"))
                .unwrap()
                .contains(TOKEN)
        );
        api.done();
    });
}

#[test]
fn incomplete_or_moved_ancestry_cannot_confirm_a_preview() {
    run(async {
        for last in [
            vec![films(9), reply("GET /v2/files/9", 404, "")],
            vec![films(0), root(), first_page(), reply(MORE, 503, "")],
            vec![
                films(0),
                root(),
                first_page(),
                last_page(),
                ok(VALIDATE, OTHER),
            ],
            vec![
                films(0),
                ok(
                    ROOT,
                    &json!({"status":"OK","parent":null,"cursor":null,
                    "files":[file(1,0,"Moved",true)]})
                    .to_string(),
                ),
            ],
        ] {
            let api = Server::new(
                [ok(VALIDATE, USER)]
                    .into_iter()
                    .chain(scan())
                    .chain([ok(VALIDATE, USER)])
                    .chain(last),
            );
            let dir = tempfile::tempdir().unwrap();
            let base = dir.path().canonicalize().unwrap();
            let path = base.join("profile");
            let local = base.join("Films");
            fs::create_dir(&path).unwrap();
            fs::create_dir(&local).unwrap();
            let initial = "download_limit_kib = 1\n";
            let config = format!(
                "{initial}[folders.7.pairs.films]\nlocal = {local:?}\nremote = 1\nmode = 'download'\n"
            );
            let settings = path.join("config.toml");
            fs::write(&settings, initial).unwrap();
            let mut profile = Profile::open(&path).unwrap();
            let mut user = Owner::new(headless(&api).await);
            let apply = confirmation(
                user.dispatch(&mut profile, &path, preview(1, &config))
                    .await
                    .unwrap(),
            );
            assert!(user.dispatch(&mut profile, &path, apply).await.is_err());
            assert_eq!(profile.current().unwrap(), (1, 1));
            assert_eq!(fs::read_to_string(&settings).unwrap(), initial);
            assert_eq!(fs::read_dir(&local).unwrap().count(), 0);
            api.done();
        }
    });
}

#[test]
fn throttled_scan_discards_stale_evidence_until_the_deadline() {
    run(async {
        for logout in [false, true] {
            let tail = if logout {
                vec![ok(VALIDATE, USER)]
            } else {
                vec![ok(VALIDATE, USER), root(), ok(VALIDATE, USER)]
            };
            let api = Server::new(
                [ok(VALIDATE, USER)]
                    .into_iter()
                    .chain(scan())
                    .chain([ok(VALIDATE, USER), limited(ROOT, 429)])
                    .chain(tail),
            );
            let dir = tempfile::tempdir().unwrap();
            let base = dir.path().canonicalize().unwrap();
            let path = base.join("profile");
            let local = base.join("Films");
            fs::create_dir(&path).unwrap();
            fs::create_dir(&local).unwrap();
            let initial = "download_limit_kib = 1\n";
            fs::write(path.join("config.toml"), initial).unwrap();
            let config = format!(
                "{initial}[folders.7.pairs.films]\nlocal = {local:?}\nremote = 1\nmode = 'download'\n"
            );
            let mut profile = Profile::open(&path).unwrap();
            let vault = Memory::default();
            let mut auth = api.auth(&vault);
            auth.authenticate(read_token(TOKEN.as_bytes()).unwrap(), None)
                .await
                .unwrap();
            let mut owner = Owner::new(auth);
            let stale = confirmation(
                owner
                    .dispatch(&mut profile, &path, preview(1, &config))
                    .await
                    .unwrap(),
            );
            assert!(
                owner
                    .dispatch(&mut profile, &path, Command::Folders)
                    .await
                    .is_err()
            );
            let paused = owner
                .dispatch(&mut profile, &path, Command::Snapshot)
                .await
                .unwrap();
            assert_eq!(paused.account, Some(7));
            assert!(paused.folders.is_some());
            assert!(paused.warning.unwrap().contains("asked for a pause"));
            assert!(
                owner
                    .dispatch(&mut profile, &path, stale)
                    .await
                    .unwrap_err()
                    .to_string()
                    .contains("Preview expired")
            );
            api.transport.advance(Duration::from_secs(599));
            for command in [
                Command::Folders,
                preview(1, &config),
                Command::Browse {
                    account: 7,
                    parent: 1,
                    after: None,
                },
            ] {
                assert!(
                    owner
                        .dispatch(&mut profile, &path, command)
                        .await
                        .unwrap_err()
                        .to_string()
                        .contains("asked for a pause")
                );
            }
            let retry = if logout {
                owner
                    .dispatch(&mut profile, &path, Command::Logout)
                    .await
                    .unwrap();
                vault.saved.replace(Some(format!("7:42:{TOKEN}")));
                for command in [Command::Login, Command::Restore] {
                    assert!(
                        owner
                            .dispatch(&mut profile, &path, command)
                            .await
                            .unwrap_err()
                            .to_string()
                            .contains("asked for a pause")
                    );
                }
                Command::Restore
            } else {
                Command::Folders
            };
            api.transport.advance(Duration::from_secs(1));
            let valid = owner.dispatch(&mut profile, &path, retry).await.unwrap();
            assert_eq!(valid.account, Some(7));
            assert!(valid.folders.is_some() && valid.warning.is_none());
            assert_eq!(profile.current().unwrap(), (1, 1));
            assert!(fs::read_dir(local).unwrap().next().is_none());
            api.done();
        }
    });
}

#[test]
fn a_large_directory_crosses_ipc_in_bounded_pages() {
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixListener;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(path.join("config.toml"), "download_limit_kib = 1\n").unwrap();
    let mut profile = Profile::open(path).unwrap();
    let items = (1..=600)
        .map(|id| file(id, 0, &format!("{}-{id}", "a".repeat(3600)), true))
        .collect::<Vec<_>>();
    let body = json!({"status":"OK","cursor":null,"parent":null,"files":items}).to_string();
    assert!(body.len() > 2 * 1024 * 1024);
    let listings = (0..10).flat_map(|_| [ok(VALIDATE, USER), ok(ROOT, &body), ok(VALIDATE, USER)]);
    let api = Server::new([ok(VALIDATE, USER)].into_iter().chain(listings));
    let listener = UnixListener::bind(path.join(sync_client::SOCKET)).unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let mut user = Owner::new(runtime.block_on(headless(&api)));
    let mut ids = Vec::new();
    let mut cmd = Command::Folders;
    loop {
        let page = thread::scope(|scope| {
            let client = scope.spawn(|| sync_client::call(path, cmd));
            let (stream, _) = listener.accept().unwrap();
            sync_client::respond(stream, |command| {
                runtime
                    .block_on(user.dispatch(&mut profile, path, command))
                    .map_err(|e| e.to_string())
            })
            .unwrap();
            client.join().unwrap().unwrap().folders.unwrap()
        });
        assert!(page.choices.len() <= 64);
        ids.extend(page.choices.into_iter().map(|(id, _)| id));
        let Some((parent, after)) = page.next else {
            break;
        };
        cmd = Command::Browse {
            account: page.account,
            parent,
            after: Some(after),
        };
    }
    assert_eq!(ids, (0..=600).collect::<Vec<_>>());
    api.done();
}

#[test]
fn a_removal_names_its_account_and_never_guesses_between_two() {
    use sync_client::{Answer, Refusal};
    use sync_core::folders::{Catalog, Entry};
    run(async {
        let api = Server::new([ok(VALIDATE, USER)]);
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let path = base.join("profile");
        fs::create_dir(&path).unwrap();
        let mut config = String::from("download_limit_kib = 1\n");
        fs::write(path.join("config.toml"), &config).unwrap();
        let mut profile = Profile::open(&path).unwrap();
        for (account, name) in [(8, "both"), (8, "theirs"), (7, "both")] {
            let local = base.join(format!("{account}-{name}"));
            fs::create_dir(&local).unwrap();
            let remote = if name == "both" { 1 } else { 2 };
            config += &format!(
                "[folders.{account}.pairs.{name}]\nlocal = {local:?}\nremote = {remote}\nmode = 'download'\n"
            );
            let entries = [1, 2].map(|id| Entry {
                id: FileId::new(id),
                parent: FileId::ROOT,
                name: format!("Folder {id}"),
                directory: true,
                version: None,
            });
            let roots = [1, 2].map(FileId::new);
            let catalog = Catalog::new(account, entries).unwrap();
            let catalog = catalog.with_complete_trees(&roots).unwrap();
            let revision = profile.current().unwrap().0;
            let preview = profile.preview(&catalog, revision, config.clone()).unwrap();
            let token = preview.token.clone();
            profile.apply(&catalog, &token, |_| Ok(())).unwrap();
        }
        let vault = Memory::default();
        let mut nobody = owner(&api, &vault);
        let mut user = Owner::new(headless(&api).await);
        let remove = |account, name: &str| Command::Remove {
            account,
            name: name.into(),
        };
        let account = |answer: io::Result<Snapshot>| match answer.unwrap().answer {
            Some(Answer::Remove(removal)) => removal.account,
            other => panic!("{other:?}"),
        };
        let ask = nobody.dispatch(&mut profile, &path, remove(None, "both"));
        assert_eq!(
            ask.await.unwrap_err().to_string(),
            "More than one put.io account has a folder named both. Sign in first."
        );
        for (given, name, expected) in [
            (Some(7), "both", 7),
            (Some(8), "both", 8),
            (None, "theirs", 8),
        ] {
            let ask = nobody.dispatch(&mut profile, &path, remove(given, name));
            assert_eq!(account(ask.await), expected);
        }
        let ask = user.dispatch(&mut profile, &path, remove(None, "both"));
        assert_eq!(account(ask.await), 7);
        let ask = user.dispatch(&mut profile, &path, remove(None, "theirs"));
        let (name, known) = ("theirs".into(), vec!["both".into()]);
        assert_eq!(
            ask.await.unwrap().answer,
            Some(Answer::Refused(Refusal::NoPair { name, known }))
        );
        for name in ["both", "theirs"] {
            let ask = user.dispatch(&mut profile, &path, remove(Some(8), name));
            assert_eq!(ask.await.unwrap_err().to_string(), changed().to_string());
        }
        api.done();
    });
}

#[test]
fn a_download_check_reuses_only_a_recent_listing_of_its_own_folder() {
    use crate::service::auth::dispatch::FRESH;
    let info = || {
        let info = json!({"status":"OK","info":{"user_id":7,"download_token":"synthetic"}});
        ok("GET /v2/account/info?download_token=1", &info.to_string())
    };
    run(async {
        let script = [ok(VALIDATE, USER)].into_iter().chain(scan()).chain(scan());
        let script = script.chain([info()]).chain(scan()).chain([info()]);
        let api = Server::new(script.chain(scan()).chain([info()]));
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let (path, local) = (base.join("profile"), base.join("Films"));
        fs::create_dir(&path).unwrap();
        fs::create_dir(&local).unwrap();
        let initial = "download_limit_kib = 1\n";
        fs::write(path.join("config.toml"), initial).unwrap();
        let mut profile = Profile::open(&path).unwrap();
        let mut user = Owner::new(headless(&api).await);
        let config = format!(
            "{initial}[folders.7.pairs.films]\nlocal = {local:?}\nremote = 1\nmode = 'download'\n"
        );
        let preview = user.dispatch(&mut profile, &path, preview(1, &config));
        let apply = confirmation(preview.await.unwrap());
        user.dispatch(&mut profile, &path, apply).await.unwrap();
        // The script has no listing for this check, and one for each of the others.
        user.listing(&mut profile, 1, None, 0).await.unwrap();
        assert!(user.fresh.is_none());
        user.fresh = Some((vec![FileId::new(1)], Instant::now() - FRESH));
        user.listing(&mut profile, 1, None, 0).await.unwrap();
        user.fresh = Some((vec![FileId::new(2)], Instant::now()));
        user.listing(&mut profile, 1, None, 0).await.unwrap();
        api.done();
    });
}

#[test]
fn commands_without_an_account_send_nothing_and_keep_a_pending_login() {
    run(async {
        let named = r#"{"status":"OK","info":{"user_id":7,"username":"seven","download_token":"fixture-media"}}"#;
        let api = Server::new([
            ok(START, CODE),
            ok(CHECK, GRANT),
            ok(VALIDATE, USER),
            ok("GET /v2/account/info?download_token=1", named),
        ]);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().canonicalize().unwrap().join("profile");
        fs::create_dir(&path).unwrap();
        let mut profile = Profile::open(&path).unwrap();
        let (nobody, waiting) = (Memory::default(), Memory::default());
        let mut user = owner(&api, &nobody);
        let restore = user.dispatch(&mut profile, &path, Command::Restore);
        assert!(restore.await.is_err());
        let mut other = owner(&api, &waiting);
        let login = other.dispatch(&mut profile, &path, Command::Login).await;
        let ticket = login.unwrap().link.unwrap().ticket;
        for owner in [&mut user, &mut other] {
            let find = |typed: &str| Command::Find { path: typed.into() };
            let add = Command::Add {
                account: 7,
                remote: 1,
                local: dir.path().canonicalize().unwrap().join("Films"),
            };
            let browse = Command::Browse {
                account: 7,
                parent: 0,
                after: None,
            };
            for command in [find("/Films"), find("/"), add, browse, Command::Folders] {
                let error = owner
                    .dispatch(&mut profile, &path, command)
                    .await
                    .unwrap_err();
                assert_eq!(error.to_string(), signed_out().to_string());
            }
            let name = String::from("films");
            let remove = Command::Remove {
                account: None,
                name: name.clone(),
            };
            let answer = owner
                .dispatch(&mut profile, &path, remove)
                .await
                .unwrap()
                .answer;
            let expected = sync_client::Refusal::NoPair {
                name,
                known: Vec::new(),
            };
            assert_eq!(answer, Some(sync_client::Answer::Refused(expected)));
        }
        let State::Linking(pending, _) = &mut other.auth.as_mut().unwrap().state else {
            panic!("the link is gone");
        };
        pending.next = Instant::now();
        let check = Command::Check { ticket };
        let done = other.dispatch(&mut profile, &path, check).await.unwrap();
        assert_eq!(done.account, Some(7));
        api.done();
    });
}

#[test]
fn an_unsuccessful_listing_ends_the_move_sweep() -> io::Result<()> {
    use crate::service::downloads::Relist;
    use crate::service::{Inbox, downloads};
    use std::os::unix::net::UnixStream;
    use sync_core::folders::{Catalog, Entry};
    use sync_core::profile::Source;
    use tokio::runtime::Runtime;

    let listing = || {
        let mut item = file(2, 0, "new", false);
        item["size"] = json!(3);
        item["crc32"] = json!(format!("{:08x}", crc32fast::hash(b"one")));
        let body = json!({"status":"OK","parent":null,"cursor":null,"files":[item]});
        [
            ok(VALIDATE, USER),
            ok(ROOT, &body.to_string()),
            ok(VALIDATE, USER),
            ok(
                "GET /v2/account/info?download_token=1",
                r#"{"status":"OK","info":{"user_id":7,"download_token":"fixture-media"}}"#,
            ),
        ]
    };
    let runtime = Runtime::new()?;
    for relist in [Relist::Success, Relist::Failure, Relist::Interrupted] {
        let mut failure = reply(ROOT, 400, "cannot list");
        if matches!(relist, Relist::Interrupted) {
            failure.raw.clear();
        }
        let script = [ok(VALIDATE, USER)].into_iter().chain(listing());
        let failed = (!matches!(relist, Relist::Success)).then_some([ok(VALIDATE, USER), failure]);
        let mut api = Server::new(script.chain(failed.into_iter().flatten()).chain(listing()));
        let mut user = Owner::new(runtime.block_on(headless(&api)));
        let dir = tempfile::tempdir()?;
        let base = dir.path().canonicalize()?;
        let root = base.join("profile");
        let local = base.join("films");
        fs::create_dir(&root)?;
        fs::create_dir(&local)?;
        let mut profile = Profile::open(&root)?;
        let entry = Entry {
            id: FileId::new(2),
            parent: FileId::ROOT,
            name: "old".into(),
            directory: false,
            version: None,
        };
        let catalog = Catalog::new(7, [entry])?.with_complete_trees(&[FileId::ROOT])?;
        let source = Source::new(catalog, [(2, b"one".to_vec())].into())?;
        let (revision, limit) = profile.current()?;
        let config = format!(
            "download_limit_kib = {limit}\n[folders.7.pairs.films]\nlocal = {local:?}\nremote = 0\nmode = 'download'\n"
        );
        let token = profile
            .preview(&source.catalog, revision, config)?
            .token
            .clone();
        profile.apply(&source.catalog, &token, |_| Ok(()))?;
        let revision = profile.current()?.0;
        profile.rescan_local(
            7,
            revision,
            "films",
            profile.now(),
            || Ok(source.clone()),
            |_| Ok(()),
        )?;
        user.install(&mut profile, Ok((*source.catalog).clone()))?;
        let socket = base.join("socket");
        let inbox = {
            let _guard = runtime.enter();
            Inbox::new(tokio::net::UnixListener::bind(&socket)?)
        };
        thread::scope(|scope| {
            if matches!(relist, Relist::Interrupted) {
                let stalled = &mut api.stalled;
                scope.spawn(move || {
                    stalled.recv_timeout(HANG).unwrap();
                    let stream = UnixStream::connect(socket).unwrap();
                    sync_client::wire::send(stream, Command::Stop).unwrap();
                });
            }
            downloads::exercise_move(&mut user, &mut profile, &runtime, &inbox, relist)
        })?;
        api.done();
    }
    Ok(())
}
