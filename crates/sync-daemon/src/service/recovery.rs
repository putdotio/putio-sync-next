use std::io;
use std::path::Path;
use sync_client::{Command, Operation, Outcome, Step};
use sync_core::folders::{Catalog, Entry, FileId};
use sync_core::profile::{Boundary, Goal, Outcome as State, Profile, Source};

pub(super) mod upload;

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
    }];
    if files.iter().any(|(_, name, _)| name.starts_with("Extras/")) {
        entries.push(Entry {
            id: FileId::new(5),
            parent: FileId::new(1),
            name: "Extras".into(),
            directory: true,
        });
    }
    entries.extend(files.iter().map(|(id, path, _)| {
        let (parent, name) = match path.strip_prefix("Extras/") {
            Some(leaf) => (5, leaf),
            None => (1, path.as_str()),
        };
        Entry {
            id: FileId::new(*id),
            parent: FileId::new(parent),
            name: name.into(),
            directory: false,
        }
    }));
    let catalog = Catalog::new(7, entries)?.with_complete_trees(&[FileId::new(1)])?;
    Source::new(
        catalog,
        files.into_iter().map(|(id, _, data)| (id, data)).collect(),
    )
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
            if upload::enabled(root, remote)? {
                profile.begin_upload(&source, revision, &name, remote, &request, |file| {
                    upload::create(root, file.content.size)
                })?;
                profile.operation(account, &request)?
            } else {
                profile.prepare_local(&source, revision, &name, remote, &request, observe)?
            }
        }
        Command::Operation {
            account,
            request,
            step,
        } => {
            super::folders::check_account(catalog, account)?;
            if step == Step::Retry {
                let pending = profile.operation(account, &request)?;
                if let State::Ambiguous(file) = pending.outcome
                    && upload::enabled(root, pending.mapping.id)?
                {
                    upload::resume(
                        profile,
                        root,
                        &request,
                        file.content.size,
                        upload::Trigger::Manual,
                    )?;
                    let (op, warning) = profile.inspect_operation(account, &request)?;
                    return Ok((Some(view(op)), warning.map(str::to_owned)));
                }
            }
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
            State::Cancelled => Outcome::Cancelled,
            State::CleanupPending { .. } => Outcome::CleanupPending,
        },
    }
}
