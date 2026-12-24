use std::io;
use std::ops::ControlFlow;
use std::path::Path;
use std::time::{Duration, SystemTime};
use sync_client::{Command, Operation, Outcome, Step};
use sync_core::folders::{Catalog, Entry, FileId};
use sync_core::profile::{Boundary, Goal, Outcome as State, Profile, Source};

pub(super) mod upload;

fn client(root: &Path) -> io::Result<sync_testkit::api::Client> {
    sync_testkit::api::Client::new(
        &std::fs::read_to_string(root.join("endpoint"))?,
        std::fs::read_to_string(root.join("credential"))?,
    )
}

fn range_download(
    root: &Path,
    limits: &sync_core::profile::Deadlines,
    remote: u64,
    files: &RangeFiles,
    offset: u64,
    stage: &mut (impl io::Read + io::Write),
    control: impl FnMut() -> bool,
) -> io::Result<()> {
    use sync_testkit::api::{MUSIC_RANGE, RANGE};
    let invalid = || io::Error::from(io::ErrorKind::InvalidData);
    let route = match remote {
        2 => RANGE,
        4 => MUSIC_RANGE,
        _ => return Err(invalid()),
    };
    let expected = files.get(&remote).ok_or_else(invalid)?;
    if offset > 8 {
        return Err(invalid());
    }
    let mut prefix = [0; 8];
    let start = usize::try_from(offset).map_err(|_| invalid())?;
    stage.read_exact(&mut prefix[..start])?;
    if prefix[..start] != expected[..start] || stage.read(&mut [0])? != 0 {
        return Err(invalid());
    }
    if start == expected.len() {
        return Ok(());
    }
    let now = sync_testkit::clock(root)?;
    if limits
        .api(now)?
        .max(limits.media(now)?)
        .is_some_and(|after| now < after)
    {
        return Err(io::ErrorKind::WouldBlock.into());
    }
    let mut headers = format!("Range: bytes={offset}-\r\n");
    if root.join("drop-range-reply").try_exists()? {
        headers.push_str("X-Fixture-Drop-Reply: 1\r\n");
    } else if root.join("truncate-range").try_exists()? {
        headers.push_str("X-Fixture-Truncate-Range: 1\r\n");
    }
    let (head, bytes) = client(root)?
        .range(route, &headers, control, |reply| {
            let head = putio_sdk::Response {
                status: reply.status,
                headers: reply
                    .headers
                    .lines()
                    .skip(1)
                    .filter_map(|line| line.split_once(':'))
                    .map(|(name, value)| (name.to_owned(), value.trim().to_owned()))
                    .collect(),
                body: Vec::new(),
            };
            let now = sync_testkit::clock(root).map_err(io::Error::other)?;
            if let Some(limit) = head.rate_limit(now) {
                limits
                    .record_api(limit.retry_at, now)
                    .map_err(io::Error::other)?;
                sync_testkit::save_barrier(root, "RangeQuota").map_err(io::Error::other)?;
            }
            Ok(head)
        })
        .map_err(sync_core::profile::Retry::stream_error)?;
    if head.status == 429 {
        return Err(io::ErrorKind::WouldBlock.into());
    }
    let mut body = head.download_body(offset, 8).map_err(|_| invalid())?;
    let suffix = body.chunk(&bytes).map_err(|_| invalid())?;
    if !expected[start..].starts_with(suffix) {
        return Err(invalid());
    }
    if suffix.len() < expected.len() - start
        && head
            .headers
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case("Content-Length"))
    {
        stage.write_all(suffix)?;
        return Err(sync_core::profile::Retry::stream_error(
            io::ErrorKind::UnexpectedEof.into(),
        ));
    }
    body.finish().map_err(|_| invalid())?;
    if start == 0 && root.join("interrupt-range").try_exists()? {
        stage.write_all(&suffix[..3])?;
        return Err(io::Error::other("Fixture interrupted range"));
    }
    stage.write_all(suffix)
}

pub(super) fn barrier(root: &Path, phase: Boundary) -> io::Result<()> {
    sync_testkit::save_barrier(root, &format!("{phase:?}"))
}

pub(super) fn source(root: &Path) -> io::Result<Source> {
    let files = sync_testkit::replica(root)?;
    let mut entries = vec![Entry {
        id: FileId::new(1),
        parent: FileId::ROOT,
        name: "Films".into(),
        directory: true,
        version: None,
    }];
    let mut complete = vec![FileId::new(1)];
    if files.iter().any(|(_, name, _)| name.starts_with("Music/")) {
        let music = FileId::new(3);
        entries.push(Entry {
            id: music,
            parent: FileId::ROOT,
            name: "Music".into(),
            directory: true,
            version: None,
        });
        complete.push(music);
    }
    if files.iter().any(|(_, name, _)| name.starts_with("Extras/")) {
        entries.push(Entry {
            id: FileId::new(5),
            parent: FileId::new(1),
            name: "Extras".into(),
            directory: true,
            version: None,
        });
    }
    entries.extend(files.iter().map(|(id, path, _)| {
        let (parent, name) = match path.split_once('/') {
            Some(("Extras", leaf)) => (5, leaf),
            Some(("Music", leaf)) => (3, leaf),
            _ => (1, path.as_str()),
        };
        Entry {
            id: FileId::new(*id),
            parent: FileId::new(parent),
            name: name.into(),
            directory: false,
            version: None,
        }
    }));
    let catalog = Catalog::new(7, entries)?.with_complete_trees(&complete)?;
    Source::new(
        catalog,
        files.into_iter().map(|(id, _, data)| (id, data)).collect(),
    )
}

type RangeFiles = std::collections::BTreeMap<u64, [u8; 8]>;

fn range_bytes(root: &Path, resume: Option<u64>) -> io::Result<RangeFiles> {
    let mut files = sync_testkit::replica(root)?;
    if let Some(remote) = resume {
        files.retain(|(id, _, _)| *id == remote);
    }
    if !matches!(files.as_slice(), [(2 | 4, _, _)] | [(2, _, _), (4, _, _)]) {
        return Err(io::ErrorKind::InvalidData.into());
    }
    files
        .into_iter()
        .map(|(id, _, bytes)| {
            Ok((
                id,
                bytes.try_into().map_err(|_| io::ErrorKind::InvalidData)?,
            ))
        })
        .collect()
}

fn range_source(root: &Path, expected: &RangeFiles) -> io::Result<Source> {
    let current = source(root)?.catalog;
    let mut verified = (*current).clone();
    for (&id, bytes) in expected {
        verified.verify_bytes(id, bytes)?;
    }
    if *current != verified {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Source::new(verified, Default::default())
}

#[derive(Default)]
enum Schedule {
    #[default]
    Resume,
    Waiting(SystemTime),
    Idle,
}

#[derive(Default)]
pub(super) struct DownloadWakeups {
    schedule: Schedule,
    retries: std::collections::BTreeSet<String>,
    reconnect: std::collections::BTreeMap<String, SystemTime>,
}

impl DownloadWakeups {
    pub(super) fn retry(&mut self, request: String) {
        self.retries.insert(request);
    }

    fn defer_if_unavailable(
        &mut self,
        profile: &Profile,
        account: u64,
        request: &str,
        root: &Path,
    ) -> io::Result<bool> {
        let Err(error) = profile.check_download_destination(account, request) else {
            return Ok(false);
        };
        eprintln!("Cannot reopen download destination: {}", error.kind());
        self.defer_reconnect(request, root)?;
        Ok(true)
    }

    fn defer_reconnect(&mut self, request: &str, root: &Path) -> io::Result<()> {
        let next = sync_testkit::clock(root)
            .and_then(|now| {
                now.checked_add(Duration::from_secs(30))
                    .ok_or_else(|| io::ErrorKind::InvalidData.into())
            })
            .inspect_err(|_| self.schedule = Schedule::Resume)?;
        self.reconnect.insert(request.to_owned(), next);
        Ok(())
    }

    pub(super) fn next(
        &mut self,
        profile: &mut Profile,
        root: &Path,
        account: u64,
        control: impl Fn() -> bool,
    ) -> io::Result<Option<Duration>> {
        if !root.join("resume-downloads").try_exists()?
            || !root.join("range-download").try_exists()?
        {
            self.schedule = Schedule::Idle;
            self.retries.clear();
            self.reconnect.clear();
            return Ok(None);
        }
        let mut pending = profile.interrupted_streams(account)?;
        self.reconnect.retain(|id, _| pending.contains(id));
        if pending.is_empty() {
            self.schedule = Schedule::Idle;
            self.retries.clear();
            return Ok(None);
        }
        let now = sync_testkit::clock(root)?;
        self.retries.extend(
            self.reconnect
                .iter()
                .filter(|(_, at)| **at <= now)
                .map(|(id, _)| id.clone()),
        );
        let due = matches!(self.schedule, Schedule::Resume)
            || matches!(self.schedule, Schedule::Waiting(at) if at <= now);
        if due || !self.retries.is_empty() {
            pending.retain(|request| due || self.retries.contains(request));
            self.retries.clear();
            self.schedule = Schedule::Idle;
            let mut selected = pending.into_iter();
            while let Some(request) = selected.next() {
                if self.reconnect.get(&request).is_some_and(|at| *at > now) {
                    continue;
                }
                self.reconnect.remove(&request);
                if self.defer_if_unavailable(profile, account, &request, root)? {
                    continue;
                }
                match resume_stream(profile, root, account, &request, &control) {
                    Ok(ControlFlow::Break(())) => {
                        self.retries.insert(request);
                        self.retries.extend(selected);
                        return Ok(Some(Duration::from_millis(10)));
                    }
                    Ok(ControlFlow::Continue(())) => {}
                    Err(error) => {
                        eprintln!("Cannot resume fixture download: {}", error.kind());
                        sync_testkit::save_barrier(root, "ResumeFailed")
                            .inspect_err(|_| self.schedule = Schedule::Resume)?;
                        if sync_core::folders::destination_was_missing(&error) {
                            self.defer_reconnect(&request, root)?;
                        } else {
                            self.defer_if_unavailable(profile, account, &request, root)?;
                        }
                    }
                }
            }
            pending = profile.interrupted_streams(account)?;
            if pending.is_empty() {
                return Ok(None);
            }
        }
        let limits = profile.deadlines();
        let api = limits.api(now)?.filter(|at| *at > now);
        let media = limits.media(now)?.filter(|at| *at > now);
        let mut next = None;
        for request in pending {
            let retry = match profile.operation(account, &request)?.retry {
                None => None,
                Some(retry) => match retry.automatic_after() {
                    Some(at) => Some(at).filter(|at| *at > now),
                    None => continue,
                },
            };
            let media = media.filter(|_| {
                profile
                    .stream_needs_media(account, &request)
                    .unwrap_or(true)
            });
            next = earliest_resume(next, api, retry, media);
        }
        self.schedule = next.map_or(Schedule::Idle, Schedule::Waiting);
        let Some(at) = next
            .into_iter()
            .chain(self.reconnect.values().copied())
            .min()
        else {
            return Ok(None);
        };
        let remaining = at
            .duration_since(sync_testkit::clock(root)?)
            .unwrap_or_default();
        Ok(Some(remaining.max(Duration::from_millis(10))))
    }
}

fn earliest_resume(
    pending: Option<SystemTime>,
    api: Option<SystemTime>,
    retry: Option<SystemTime>,
    media: Option<SystemTime>,
) -> Option<SystemTime> {
    pending.into_iter().chain(api.max(retry).max(media)).min()
}

#[test]
fn each_stream_waits_for_its_last_deadline_before_comparing_folders() {
    let at = |second| Some(SystemTime::UNIX_EPOCH + Duration::from_secs(second));
    let partial = earliest_resume(None, at(120), at(125), at(130));
    assert_eq!(partial, at(130));
    let complete = earliest_resume(None, at(120), at(125), None);
    assert_eq!(complete, at(125));
    assert_eq!(earliest_resume(partial, at(120), at(125), None), complete);
    assert_eq!(
        earliest_resume(complete, at(120), at(125), at(130)),
        complete
    );
    assert_eq!(earliest_resume(None, at(130), at(125), at(120)), at(130));
    assert_eq!(earliest_resume(None, at(120), at(130), at(125)), at(130));
}

fn resume_stream(
    profile: &mut Profile,
    root: &Path,
    account: u64,
    request: &str,
    control: impl Fn() -> bool,
) -> io::Result<ControlFlow<()>> {
    if control() {
        return Ok(ControlFlow::Break(()));
    }
    let now = sync_testkit::clock(root)?;
    let limits = profile.deadlines();
    if limits.api(now)?.is_some_and(|after| now < after)
        || (limits.media(now)?.is_some_and(|after| now < after)
            && profile.stream_needs_media(account, request)?)
    {
        return Ok(ControlFlow::Continue(()));
    }
    let remote = profile.operation(account, request)?.mapping.id;
    let expected = std::cell::OnceCell::new();
    let files = || -> io::Result<_> {
        if let Some(bytes) = expected.get() {
            return Ok(bytes);
        }
        let bytes = range_bytes(root, Some(remote))?;
        Ok(expected.get_or_init(|| bytes))
    };
    let read = || range_source(root, files()?);
    let observe = |phase| barrier(root, phase);
    let mut yielding = false;
    let staged = profile.stage_with(
        account,
        request,
        now,
        read,
        |op, offset, stage| {
            range_download(
                root,
                &limits,
                op.mapping.id,
                files()?,
                offset,
                stage,
                || {
                    yielding = control();
                    yielding
                },
            )
        },
        observe,
    );
    if yielding
        && staged
            .as_ref()
            .is_err_and(|error| error.kind() == io::ErrorKind::Interrupted)
    {
        return Ok(ControlFlow::Break(()));
    }
    staged?;
    if control() {
        return Ok(ControlFlow::Break(()));
    }
    profile.advance(account, request, Goal::Verify, now, read, observe)?;
    if control() {
        return Ok(ControlFlow::Break(()));
    }
    profile.advance(account, request, Goal::Commit, now, read, observe)?;
    Ok(ControlFlow::Continue(()))
}

pub(super) fn dispatch(
    profile: &mut Profile,
    root: &Path,
    catalog: &Catalog,
    command: Command,
) -> io::Result<(Option<Operation>, Option<String>)> {
    let observe = |phase| barrier(root, phase);
    let read = || source(root);
    let op = match command {
        Command::RescanLocal {
            account,
            revision,
            name,
        } => {
            super::folders::check_account(catalog, account)?;
            if root.join("range-download").try_exists()? {
                let limits = profile.deadlines();
                let now = sync_testkit::clock(root)?;
                if limits.api(now)?.is_some_and(|after| now < after) {
                    return Err(io::ErrorKind::WouldBlock.into());
                }
                let expected = range_bytes(root, None)?;
                let scan = sync_core::profile::Rescan {
                    account,
                    revision,
                    pair: &name,
                    now,
                };
                let op = profile.rescan_with(
                    scan,
                    || range_source(root, &expected),
                    |op, offset, stage| {
                        range_download(
                            root,
                            &limits,
                            op.mapping.id,
                            &expected,
                            offset,
                            stage,
                            || false,
                        )
                    },
                    observe,
                )?;
                return Ok((op.map(view), None));
            }
            let operation = profile
                .rescan_local(
                    account,
                    revision,
                    &name,
                    sync_testkit::clock(root)?,
                    read,
                    observe,
                )?
                .map(view);
            return Ok((operation, None));
        }
        Command::PrepareLocal {
            account,
            revision,
            name,
            remote,
            request,
        } => {
            super::folders::check_account(catalog, account)?;
            let source = read()?;
            profile.prepare_local(&source, revision, &name, remote, &request, observe)?
        }
        Command::Operation {
            account,
            request,
            step,
        } => {
            super::folders::check_account(catalog, account)?;
            let mut advance = |goal| {
                profile.advance(
                    account,
                    &request,
                    goal,
                    sync_testkit::clock(root)?,
                    read,
                    observe,
                )
            };
            match step {
                Step::Inspect => {
                    let (op, warning) = profile.inspect_operation(account, &request)?;
                    return Ok((Some(view(op)), warning.map(str::to_owned)));
                }
                Step::Stage => advance(Goal::Stage)?,
                Step::Verify => advance(Goal::Verify)?,
                Step::Commit => advance(Goal::Commit)?,
                Step::Retry => advance(Goal::Retry)?,
                Step::Cancel => {
                    let op = profile.cancel(account, &request, read, observe)?;
                    if op.upload_schedule().is_some() {
                        let (op, warning) = profile.inspect_operation(account, &request)?;
                        return Ok((Some(view(op)), warning.map(str::to_owned)));
                    }
                    op
                }
                Step::Rollback => profile.rollback(account, &request, observe)?,
            }
        }
        _ => return Err(io::ErrorKind::InvalidInput.into()),
    };
    Ok((Some(view(op)), None))
}

pub(super) fn view(op: sync_core::profile::Operation) -> Operation {
    let upload = match op.upload_schedule() {
        Some(sync_core::profile::upload::Schedule::Waiting { failures, after }) => {
            Some(sync_client::Retry {
                attempts: failures,
                after,
                message: "Wait before checking the upload offset again.".into(),
            })
        }
        _ => None,
    };
    Operation {
        local: op.local_path().to_string_lossy().into_owned(),
        request: op.id,
        pair: op.directory.pair,
        remote: op.mapping.id,
        retry: upload.or_else(|| {
            op.retry.map(|retry| sync_client::Retry {
                attempts: retry.attempts,
                after: retry.after,
                message: retry.message(),
            })
        }),
        outcome: match op.outcome {
            State::Intent => Outcome::Intent,
            State::Allocated(_) => Outcome::Allocated,
            State::Staged(_) => Outcome::Staged,
            State::Verified(_) => Outcome::Verified,
            State::Ambiguous(_) => Outcome::Ambiguous,
            State::RollingBack(_) => Outcome::RollingBack,
            State::RolledBack => Outcome::RolledBack,
            State::Committed(_) => Outcome::Committed,
            State::Recovered(_) => Outcome::Recovered,
            State::Removed(_) => Outcome::RemovedLocally,
            State::Cancelled | State::Dropped => Outcome::Cancelled,
            State::CleanupPending { .. } => Outcome::CleanupPending,
        },
    }
}
