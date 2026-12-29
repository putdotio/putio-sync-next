use std::io;
use std::path::PathBuf;
use sync_client::{Folders, Mode, Observation, Pair, Preview};
use sync_core::folders::{self, Catalog};
use sync_core::profile::{Added, Planned, Profile, Proposal};

#[cfg(any(feature = "fixture", test))]
pub(super) fn fixture() -> io::Result<Catalog> {
    use folders::{Entry, FileId};
    let entries = [
        (1, 0, "Films", true),
        (2, 1, "Northbound (2019).mkv", false),
        (3, 0, "Music", true),
        (4, 3, "Static Bloom – Main Theme.flac", false),
        (5, 1, "Extras", true),
        (6, 5, "cache", true),
        (7, 6, "preview.tmp", false),
        (8, 6, "preview.jpg", false),
    ];
    Catalog::new(
        7,
        entries
            .into_iter()
            .map(|(id, parent, name, directory)| Entry {
                id: FileId::new(id),
                parent: FileId::new(parent),
                name: name.into(),
                directory,
                version: None,
            }),
    )?
    .with_complete_trees(&[
        FileId::ROOT,
        FileId::new(1),
        FileId::new(3),
        FileId::new(5),
        FileId::new(6),
    ])
}

pub(super) const PAGE: usize = 128 * 1024;

pub(super) fn page<T>(
    items: &[T],
    after: u64,
    mut budget: usize,
    path: impl Fn(&T) -> usize,
) -> (&[T], Option<u64>) {
    let start = usize::try_from(after).map_or(items.len(), |at| at.min(items.len()));
    let count = items[start..]
        .iter()
        .take_while(|item| match budget.checked_sub(path(item) + 128) {
            Some(left) => {
                budget = left;
                true
            }
            None => false,
        })
        .count()
        .max(1)
        .min(items.len() - start);
    let end = start + count;
    (
        &items[start..end],
        (end < items.len()).then_some(end as u64),
    )
}

pub(super) fn plan(planned: &Planned, after: u64) -> sync_client::Plan {
    use sync_client::{Action, Plan, PlanItem};
    use sync_core::planner::{Action as Core, Side};
    let mut items = Vec::new();
    let (page, next) = page(&planned.items, after, PAGE, |item| {
        item.path.as_os_str().len()
    });
    let first = usize::try_from(after).unwrap_or(usize::MAX);
    for (index, item) in page.iter().enumerate() {
        let action = match item.action {
            Core::CancelledUpdate => Action::CancelledUpdate,
            action if first.saturating_add(index) >= planned.changes => match action {
                Core::Download => Action::DeletedInside,
                _ => Action::Deleted,
            },
            Core::Matched => continue,
            Core::Checking => Action::Checking,
            Core::Unlisted => Action::Unlisted,
            Core::FolderName => Action::FolderName,
            Core::SamePath => Action::SamePath,
            Core::Upload => Action::Upload,
            Core::Download => Action::Download,
            Core::Conflict => Action::Conflict,
            Core::Blocked(_) => Action::Blocked,
            Core::RenameLocal => Action::RenameLocal,
            Core::ReviewMissing(Side::Local) => Action::ReviewMissingLocal,
            Core::ReviewMissing(Side::Remote) => Action::ReviewMissingRemote,
        };
        items.push(PlanItem {
            path: item.path.clone(),
            remote: item.remote,
            action,
        });
    }
    Plan {
        name: planned.name.clone(),
        token: planned.token.clone(),
        total: planned.changes as u64,
        items,
        next,
    }
}

pub(super) fn check_account(catalog: &Catalog, account: u64) -> io::Result<()> {
    if account != catalog.account() {
        return Err(io::Error::other("Account changed. List folders again."));
    }
    Ok(())
}

fn pair(name: &str, spec: &folders::Pair, remote_path: Option<PathBuf>) -> Pair {
    Pair {
        name: name.to_owned(),
        local: spec.local.clone(),
        remote: spec.remote,
        remote_path,
        mode: match spec.mode {
            folders::Mode::Download => Mode::Download,
            folders::Mode::TwoWay => Mode::TwoWay,
        },
        download_limit_kib: spec.download_limit_kib,
        exclude: spec.exclude.clone(),
        paused: false,
        unavailable: None,
        waiting_for_open: false,
        too_large: false,
        state: None,
        files: None,
        problems: 0,
        downloads: None,
    }
}

pub(super) fn preview(catalog: &Catalog, proposal: &Proposal, after: u64) -> Preview {
    let preview = &proposal.preview;
    let (page, next) = page(&preview.observations, after, PAGE, |item| {
        item.path.as_os_str().len() + item.pair.len()
    });
    Preview {
        token: proposal.token.clone(),
        exclude: preview.settings.exclude.clone(),
        pairs: preview
            .settings
            .pairs
            .iter()
            .filter(|(name, _)| preview.reviewed.contains(*name))
            .map(|(name, spec)| {
                let remote = catalog
                    .directories()
                    .find(|(id, _)| *id == spec.remote)
                    .map(|(_, p)| p.to_owned());
                Pair {
                    paused: preview.paused(name),
                    ..pair(name, spec, remote)
                }
            })
            .collect(),
        removed: preview.removed.clone(),
        total: preview.observations.len() as u64,
        next,
        observations: page
            .iter()
            .map(|item| Observation {
                pair: item.pair.clone(),
                remote_id: item.remote_id,
                path: item.path.clone(),
                directory: item.directory,
                excluded: item.excluded,
            })
            .collect(),
    }
}

/// The current or last known path for display.
pub(super) fn path(catalog: &Catalog, id: u64) -> Option<PathBuf> {
    catalog.display_path(id).map(PathBuf::from)
}

pub(super) fn addition(catalog: &Catalog, added: Added) -> sync_client::Addition {
    use folders::Skipped as Core;
    use sync_client::{Amount, Skipped};
    let amount = |amount: folders::Amount| Amount {
        files: amount.files,
        bytes: amount.bytes,
    };
    let reason = |reason| match reason {
        Core::Conflict => Skipped::Conflict,
        Core::Name => Skipped::Name,
        Core::NoChecksum => Skipped::NoChecksum,
        Core::CancelledUpdate => Skipped::CancelledUpdate,
        Core::Deleted => Skipped::Deleted,
        Core::Excluded => Skipped::Excluded,
    };
    let skipped = added.totals.skipped.into_iter();
    sync_client::Addition {
        warnings: Vec::new(),
        fits: added.fits,
        token: added.token,
        name: added.name,
        local: added.pair.local,
        remote: added.pair.remote,
        remote_path: path(catalog, added.pair.remote).unwrap_or_default(),
        create: added.create,
        total: amount(added.totals.total),
        present: amount(added.totals.present),
        download: amount(added.totals.download),
        skipped: skipped.map(|(why, files)| (reason(why), files)).collect(),
        free: added.free,
    }
}

/// The answer for an error that has one. Any other error stays an error.
pub(super) fn refusal(error: io::Error) -> io::Result<sync_client::Refusal> {
    use folders::Forbidden as Core;
    use sync_client::Refusal;
    let Some(reason) = folders::forbidden(&error).cloned() else {
        return Err(error);
    };
    Ok(match reason {
        Core::Path => Refusal::Path,
        Core::WholeDrive => Refusal::WholeDrive,
        Core::Characters => Refusal::Characters,
        Core::NotFolder(path) => Refusal::NotFolder { path },
        Core::NotWritable(path) => Refusal::NotWritable { path },
        Core::Profile => Refusal::Profile,
        Core::LocalOverlap(pair) => Refusal::LocalOverlap { pair },
        Core::RemoteOverlap(pair) => Refusal::RemoteOverlap { pair },
        Core::OtherAccount => Refusal::OtherAccount,
        Core::Waiting(path, advice) => Refusal::Waiting {
            path,
            advice: advice.into(),
        },
        Core::Contents(reason) => Refusal::Contents { reason },
        Core::Drive(format) => Refusal::Drive {
            format: format.into(),
        },
        Core::Link(path) => Refusal::Link { path },
        Core::Copied(path) => Refusal::Copied { path },
        Core::Nested(path) => Refusal::Nested { path },
        Core::OtherPair(pair, reason) => Refusal::OtherPair { pair, reason },
        Core::NameTaken(pair) => Refusal::NameTaken { pair },
        // The daemon alone has this text.
        Core::SettingsChanged => return Err(error),
        Core::NoPair(name, known) => Refusal::NoPair { name, known },
    })
}

pub(super) fn view(
    profile: &Profile,
    catalog: &Catalog,
    page: Option<(u64, Option<u64>)>,
    preview: Option<Preview>,
    plan: Option<sync_client::Plan>,
) -> io::Result<Folders> {
    let (settings, statuses) = profile.folder_status(catalog)?;
    let mut choices = Vec::new();
    let mut next = None;
    if let Some((parent, after)) = page {
        let listed: Vec<_> = catalog.choices(parent, after)?.take(65).collect();
        let (shown, _) = self::page(&listed, 0, 4 * PAGE, |(_, path)| path.as_os_str().len());
        let shown = &shown[..shown.len().min(64)];
        choices = shown
            .iter()
            .map(|&(id, path)| (id, path.to_owned()))
            .collect();
        if shown.len() < listed.len() {
            next = choices.last().map(|(id, _)| (parent, *id));
        }
    }
    Ok(Folders {
        account: catalog.account(),
        activity: Vec::new(),
        choices,
        next,
        exclude: settings.exclude,
        pairs: statuses
            .into_iter()
            .map(|s| Pair {
                paused: s.paused,
                waiting_for_open: s.unavailable.as_ref().is_some_and(folders::is_waiting),
                unavailable: s.unavailable.map(|error| error.to_string()),
                ..pair(&s.name, &s.pair, s.remote_path)
            })
            .collect(),
        preview,
        plan,
        problems: None,
    })
}

#[test]
fn a_page_always_moves_past_a_very_long_path() {
    let items = [200_000, 5, 200_000];
    let (mut after, mut found) = (Some(0), Vec::new());
    while let Some(start) = after {
        let (shown, next) = page(&items, start, PAGE, |size| *size);
        assert!(next.is_none_or(|next| next > start), "a page repeats");
        found.extend_from_slice(shown);
        after = next;
    }
    assert_eq!(found, items);
    assert_eq!(page(&items[..0], 0, PAGE, |size| *size), (&[][..], None));
}
