//! `plan ACCOUNT NAME` polls one configured pair against the last verified baseline.
//! Listing metadata alone cannot prove matching content or prior ownership.
//! Each local scan and the result have separate 128 KiB budgets. Each entry
//! costs its relative path length in bytes plus 96 bytes. The local walk
//! rejects depth 64. New names use a 1024-byte path budget including the
//! separator and terminator, and a 255-byte maximum per component.

use super::{Bindings, Catalog, Filters, Root, Settings, local};
use crate::filenames::Directory;
use crate::planner::{Action, Baseline, Generation, Kind, Local, Observation, Plan, Remote};
use rustix::fs::FileType;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, VecDeque};
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};

#[derive(Debug, Eq, PartialEq)]
pub struct PlanItem {
    pub path: PathBuf,
    pub remote: Option<u64>,
    pub action: Action,
}

#[derive(Debug)]
pub(crate) struct Poll {
    pub items: Vec<PlanItem>,
    pub dir: File,
    pub identity: Vec<u8>,
    pub baseline: Baseline,
    pub plan: Plan,
    pub local: Vec<Local>,
    pub remote: [u8; 32],
}

fn incomplete() -> io::Error {
    io::Error::other("Incomplete or changed folder scan. Run plan again.")
}

fn charge(budget: &mut usize, path: &Path) -> io::Result<()> {
    *budget = budget
        .checked_sub(path.as_os_str().len() + 96)
        .ok_or_else(|| io::Error::other("Select a smaller tree for preview."))?;
    Ok(())
}

fn excluded(filters: &Filters, path: &Path, directory: bool) -> bool {
    if directory {
        filters.excluded_directory(path)
    } else {
        filters.excluded(path)
    }
}

fn scan(dir: &File, filters: &Filters) -> io::Result<BTreeMap<PathBuf, Local>> {
    let mut budget = 128 * 1024;
    let mut entries = BTreeMap::new();
    local::walk(dir, Path::new(""), filters, &mut |path, kind, identity| {
        charge(&mut budget, path)?;
        let kind = if excluded(filters, path, kind == FileType::Directory) {
            Kind::Reserved
        } else {
            match kind {
                FileType::Directory => Kind::Directory,
                FileType::RegularFile => Kind::File(None),
                _ => Kind::Reserved,
            }
        };
        let item = Local {
            name: path
                .file_name()
                .and_then(|s| s.to_str())
                .ok_or_else(incomplete)?
                .into(),
            identity: Some(identity),
            kind,
        };
        if entries.insert(path.to_owned(), item).is_some() {
            return Err(incomplete());
        }
        Ok(())
    })?;
    Ok(entries)
}

impl Bindings {
    pub(crate) fn plan(
        &self,
        profile: &Path,
        catalog: &Catalog,
        settings: &Settings,
        name: &str,
        revision: u64,
        load: impl FnOnce(Directory, &[u8]) -> io::Result<Baseline>,
    ) -> io::Result<Poll> {
        let binding = self
            .0
            .get(&catalog.account)
            .and_then(|m| m.get(name))
            .ok_or_else(incomplete)?;
        let pair = &settings.pairs[name];
        if binding.paused {
            return Err(io::Error::other("Resume this folder pair before planning."));
        }
        if !catalog.complete.contains(&pair.remote) {
            return Err(incomplete());
        }
        let inspect = || Root::inspect(&pair.local, profile, Some(&binding.root));
        settings.poll(catalog, name, revision, inspect, load)
    }
}

impl Settings {
    fn poll(
        &self,
        catalog: &Catalog,
        name: &str,
        revision: u64,
        mut inspect: impl FnMut() -> io::Result<(Root, File)>,
        load: impl FnOnce(Directory, &[u8]) -> io::Result<Baseline>,
    ) -> io::Result<Poll> {
        let pair = &self.pairs[name];
        let filters = Filters::new(&self.exclude, &pair.exclude)?;
        let (root, dir) = inspect()?;
        let identity = root.key()?;
        let marker = root.marker.ok_or_else(incomplete)?;
        let mut baseline = Some(load(
            Directory {
                account: catalog.account,
                pair: name.into(),
                root_marker: marker.clone(),
                parent: pair.remote,
            },
            &identity,
        )?);
        let local = scan(&dir, &filters)?;
        let mut locals = BTreeMap::<_, Vec<_>>::new();
        for (path, item) in &local {
            locals
                .entry(path.parent().ok_or_else(incomplete)?)
                .or_default()
                .push(item.clone());
        }
        let mut remotes = BTreeMap::<_, Vec<_>>::new();
        let base = &catalog.directory(pair.remote)?.path;
        for (&id, node) in &catalog.entries {
            if !node.ancestors.contains(&pair.remote) {
                continue;
            }
            let path = node.path.strip_prefix(base).map_err(io::Error::other)?;
            let parent = *node.ancestors.last().ok_or_else(incomplete)?;
            let kind = if excluded(&filters, path, node.directory) {
                Kind::Reserved
            } else if node.directory {
                Kind::Directory
            } else {
                Kind::File(catalog.verified(id))
            };
            remotes.entry(parent).or_default().push(Remote {
                id,
                name: path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .ok_or_else(incomplete)?
                    .into(),
                kind,
            });
        }
        let mut items = Vec::new();
        let remote = Sha256::digest(serde_json::to_vec(&remotes)?).into();
        let mut top = None;
        let mut budget = 128 * 1024;
        let mut queue = VecDeque::from([(PathBuf::new(), Some(pair.remote))]);
        let epoch = getrandom::u64().map_err(|_| incomplete())?;
        while let Some((prefix, parent)) = queue.pop_front() {
            let directory = Directory {
                account: catalog.account,
                pair: name.into(),
                root_marker: marker.clone(),
                parent: parent.unwrap_or_default(),
            };
            let saved = if prefix.as_os_str().is_empty() {
                baseline.take().ok_or_else(incomplete)?
            } else {
                Baseline::empty(directory.clone())?
            };
            let generation = Generation {
                directory: directory.clone(),
                revision,
                baseline: saved.revision,
                mode: pair.mode,
                local: epoch,
                remote: epoch,
            };
            let children = parent
                .and_then(|id| remotes.remove(&id))
                .unwrap_or_default();
            let mut leaves = locals.remove(prefix.as_path()).unwrap_or_default();
            for item in &mut leaves {
                if let Some(entry) = saved.names.reverse(&item.name)
                    && let Some(old) = saved.files.get(&entry.id)
                    && item.identity == Some(old.identity)
                    && matches!(item.kind, Kind::File(_))
                    && let Some(file) = local::receipt(&dir, &item.name)?
                    && file.identity == old.identity
                {
                    item.kind = Kind::File(Some(file.content));
                }
            }
            let used = pair.local.join(&prefix).as_os_str().len() + 2;
            let plan = saved
                .plan(
                    &generation,
                    &Observation::Complete(generation.clone(), leaves.clone()),
                    &Observation::Complete(generation.clone(), children),
                    1024usize.saturating_sub(used),
                )
                .map_err(|_| incomplete())?;
            for change in &plan.changes {
                let path = prefix.join(&change.local);
                let folder = match change.remote {
                    Some(id) => catalog
                        .entries
                        .get(&id)
                        .is_some_and(|entry| entry.directory),
                    None => local
                        .get(&path)
                        .is_some_and(|item| item.kind == Kind::Directory),
                };
                if excluded(&filters, &path, folder) {
                    continue;
                }
                if folder
                    && matches!(
                        change.action,
                        Action::Matched | Action::Download | Action::Upload
                    )
                {
                    queue.push_back((path.clone(), change.remote));
                }
                if change.action != Action::Matched {
                    charge(&mut budget, &path)?;
                    items.push(PlanItem {
                        path,
                        remote: change.remote,
                        action: change.action,
                    });
                }
            }
            if prefix.as_os_str().is_empty() {
                top = Some((saved, plan, leaves));
            }
        }
        if scan(&inspect()?.1, &filters)? != local {
            return Err(incomplete());
        }
        inspect()?;
        items.sort_by(|a, b| (&a.path, a.remote).cmp(&(&b.path, b.remote)));
        let (baseline, plan, local) = top.ok_or_else(incomplete)?;
        Ok(Poll {
            items,
            dir,
            identity,
            baseline,
            plan,
            local,
            remote,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::folders::{Entry, FileId, Mode, Pair};
    use std::fs;

    #[test]
    fn late_occupant_discards_the_entire_plan_until_a_fresh_scan() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let base = dir.path().canonicalize()?;
        let profile = base.join("profile");
        let library = base.join("library");
        fs::create_dir(&profile)?;
        fs::create_dir(&library)?;
        let (mut root, handle) = Root::inspect(&library, &profile, None)?;
        root.mark(handle)?;
        let catalog = Catalog::new(
            7,
            [(2, "film"), (3, "extras")].map(|(id, name)| Entry {
                id: FileId::new(id),
                parent: FileId::ROOT,
                name: name.into(),
                directory: false,
            }),
        )?
        .with_complete_trees(&[FileId::ROOT])?;
        let pair = Pair {
            local: library.clone(),
            remote: 0,
            mode: Mode::Download,
            download_limit_kib: None,
            exclude: vec![],
        };
        let settings = Settings {
            pairs: BTreeMap::from([("films".into(), pair)]),
            ..Settings::default()
        };
        let inspect = || Root::inspect(&library, &profile, Some(&root));
        let mut opens = 0;
        let empty = |directory, _: &[u8]| Baseline::empty(directory);
        let result = settings.poll(
            &catalog,
            "films",
            1,
            || {
                opens += 1;
                if opens == 2 {
                    fs::write(library.join("film"), b"local edit")?;
                }
                inspect()
            },
            empty,
        );
        assert_eq!(result.unwrap_err().to_string(), incomplete().to_string());
        assert_eq!(fs::read(library.join("film"))?, b"local edit");
        assert!(!library.join("extras").try_exists()?);
        assert_eq!(
            settings.poll(&catalog, "films", 1, inspect, empty)?.items,
            [
                PlanItem {
                    path: "extras".into(),
                    remote: Some(3),
                    action: Action::Download
                },
                PlanItem {
                    path: "film".into(),
                    remote: Some(2),
                    action: Action::Conflict
                },
            ]
        );
        Ok(())
    }
}
