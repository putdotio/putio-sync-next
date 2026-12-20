use std::io;
use std::path::Path;
use sync_client::{Command, Operation, Outcome, Step};
use sync_core::folders::{Catalog, Entry, FileId};
use sync_core::profile::{Boundary, Goal, Outcome as State, Profile, Source};

pub(super) fn barrier(root: &Path, phase: Boundary) -> io::Result<()> {
    sync_testkit::save_barrier(root, &format!("{phase:?}"))
}

pub(super) fn source(root: &Path) -> io::Result<Source> {
    let files = sync_testkit::replica(root)?;
    let entries = std::iter::once(Entry {
        id: FileId::new(1),
        parent: FileId::ROOT,
        name: "Films".into(),
        directory: true,
    })
    .chain(files.iter().map(|(id, name, _)| Entry {
        id: FileId::new(*id),
        parent: FileId::new(1),
        name: name.clone(),
        directory: false,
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
) -> io::Result<Operation> {
    let observe = |phase| barrier(root, phase);
    let op = match command {
        Command::PrepareLocal {
            account,
            revision,
            name,
            remote,
            request,
        } => {
            super::folders::check_account(catalog, account)?;
            profile.prepare_local(&source(root)?, revision, &name, remote, &request, observe)?
        }
        Command::Operation {
            account,
            request,
            step,
        } => {
            super::folders::check_account(catalog, account)?;
            let read = || source(root);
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
                Step::Inspect => profile.operation(account, &request)?,
                Step::Stage => advance(Goal::Stage)?,
                Step::Verify => advance(Goal::Verify)?,
                Step::Commit => advance(Goal::Commit)?,
                Step::Retry => advance(Goal::Retry)?,
                Step::Cancel => profile.cancel(account, &request, read, observe)?,
                Step::Rollback => profile.rollback(account, &request, observe)?,
            }
        }
        _ => return Err(io::ErrorKind::InvalidInput.into()),
    };
    Ok(view(op))
}

pub(super) fn view(op: sync_core::profile::Operation) -> Operation {
    Operation {
        request: op.id,
        pair: op.directory.pair,
        remote: op.mapping.id,
        local: op.mapping.local,
        retry: op.retry.map(|retry| sync_client::Retry {
            attempts: retry.attempts,
            after: retry.after,
            message: retry.message(),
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
            State::Cancelled => Outcome::Cancelled,
            State::CleanupPending { .. } => Outcome::CleanupPending,
        },
    }
}
