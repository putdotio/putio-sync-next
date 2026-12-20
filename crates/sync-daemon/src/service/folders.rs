use std::io;
use std::path::PathBuf;
use sync_client::{Folders, Mode, Observation, Pair, Preview};
use sync_core::folders::{self, Catalog};
use sync_core::profile::{Profile, Proposal};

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

pub(super) fn plan(
    profile: &Profile,
    catalog: &Catalog,
    name: String,
) -> io::Result<sync_client::Plan> {
    use sync_client::{Action, Plan, PlanItem};
    use sync_core::planner::{Action as Core, Side};
    let mut items = Vec::new();
    for item in profile.plan(catalog, &name)? {
        let action = match item.action {
            Core::Matched => continue,
            Core::Upload => Action::Upload,
            Core::Download => Action::Download,
            Core::Conflict => Action::Conflict,
            Core::Blocked(_) => Action::Blocked,
            Core::RenameLocal => Action::RenameLocal,
            Core::ReviewMissing(Side::Local) => Action::ReviewMissingLocal,
            Core::ReviewMissing(Side::Remote) => Action::ReviewMissingRemote,
        };
        items.push(PlanItem {
            path: item.path,
            remote: item.remote,
            action,
        });
    }
    Ok(Plan { name, items })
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
    }
}

pub(super) fn preview(catalog: &Catalog, proposal: &Proposal) -> Preview {
    let preview = &proposal.preview;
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
        observations: preview
            .observations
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

pub(super) fn view(
    profile: &Profile,
    catalog: &Catalog,
    page: Option<(u64, Option<u64>)>,
    preview: Option<Preview>,
    plan: Option<sync_client::Plan>,
) -> io::Result<Folders> {
    let (settings, statuses) = profile.folders(catalog)?;
    let mut choices = Vec::new();
    let mut next = None;
    if let Some((parent, after)) = page {
        let mut remaining = catalog.choices(parent, after)?;
        choices = remaining
            .by_ref()
            .take(64)
            .map(|(id, path)| (id, path.to_owned()))
            .collect();
        if remaining.next().is_some() {
            next = choices.last().map(|(id, _)| (parent, *id));
        }
    }
    Ok(Folders {
        account: catalog.account(),
        choices,
        next,
        exclude: settings.exclude,
        pairs: statuses
            .into_iter()
            .map(|s| Pair {
                paused: s.paused,
                unavailable: s.unavailable,
                ..pair(&s.name, &s.pair, s.remote_path)
            })
            .collect(),
        preview,
        plan,
    })
}
