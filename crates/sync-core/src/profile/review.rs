//! Everything that `apply` does with the folder changes in `config.toml`.

use super::journal::Carry;
use super::{Added, Change, Profile, Proposal, STALE, Totals, parse, write_new};
use crate::folders::{self, Catalog, FileId, Forbidden, Mode, Pair, Preview};
use rustix::fs::{CWD, RenameFlags, renameat_with};
use std::fs::{self, File};
use std::io;

/// What the settings file asks for.
#[derive(Debug, PartialEq, Eq)]
pub enum Waiting {
    Nothing,
    /// The file is gone. Sync still has its last text.
    Missing,
    /// This text has folder changes.
    Folders(String),
}

/// What the folder changes in the settings file would do. Its proposal has the token.
pub struct Review {
    pub token: String,
    /// New pairs, and pairs with another folder or mode.
    pub pairs: Vec<Reviewed>,
    /// The old and the new name.
    pub renamed: Vec<(String, String)>,
    pub removed: Vec<(String, Pair)>,
    /// Limits or exclude patterns change too.
    pub rules: bool,
}

pub struct Reviewed {
    pub added: Added,
    pub was: Option<Pair>,
    pub paused: bool,
    /// Files that the user deleted in the old folder and that download again.
    pub again: u64,
}

impl Profile {
    /// Take harmless edits, and return what waits for the user. The error says why Sync cannot
    /// use the file.
    pub fn waiting(&mut self) -> io::Result<Waiting> {
        let Err(error) = self.refresh() else {
            return Ok(Waiting::Nothing);
        };
        match folders::forbidden(&error) {
            Some(Forbidden::SettingsChanged) => self.config().map(Waiting::Folders),
            _ if error.kind() == io::ErrorKind::NotFound => Ok(Waiting::Missing),
            _ => Err(error),
        }
    }

    /// Write the last settings back. A file that is there again stays.
    pub fn write_back(&mut self) -> io::Result<()> {
        let staged = self.root.join("config.new");
        if staged.try_exists()? {
            fs::remove_file(&staged)?;
        }
        write_new(&staged, &self.active)?;
        let config = self.root.join("config.toml");
        renameat_with(CWD, &staged, CWD, &config, RenameFlags::NOREPLACE)?;
        File::open(&self.root)?.sync_all()
    }

    /// The put.io folders that a review of this text has to list.
    pub fn reviewed_roots(&self, account: u64, text: &str) -> io::Result<Vec<FileId>> {
        self.roots(account, Some(text), Change::File)
    }

    /// The new or changed pairs of this text, or only those with this put.io folder.
    pub fn reviewed_names(
        &self,
        account: u64,
        text: &str,
        remote: Option<u64>,
    ) -> io::Result<String> {
        let before = Self::saved_settings(&self.active, account)?;
        let after = Self::saved_settings(text, account)?;
        let names = folders::ReviewPlan::names(&before, &after);
        let names =
            names.filter(|name| remote.is_none_or(|remote| after.pairs[name].remote == remote));
        Ok(names.collect::<Vec<_>>().join(", "))
    }

    pub fn review(&mut self, catalog: &Catalog, text: String) -> io::Result<Review> {
        let account = catalog.account();
        let before = parse(&self.active)?;
        let after = parse(&text)?;
        let preview = self.inspect(catalog, &text, Change::File)?;
        self.clear_left()?;
        for name in &preview.reviewed {
            let local = &preview.settings.pairs[name].local;
            self.check_copy(account, local)
                .map_err(|error| folders::named(name, &error))?;
        }
        let token = self
            .propose(self.revision, text, Change::File, preview)?
            .token
            .clone();
        let proposal = self.proposal(&token);
        let proposal = proposal.ok_or_else(|| io::Error::other(STALE))?;
        let previous = before.2.get(&account).cloned().unwrap_or_default();
        let preview = &proposal.preview;
        let settings = &preview.settings;
        let pairs = preview.reviewed.iter().map(|name| {
            let gone = preview.renamed.values().any(|old| old == name);
            let was = previous.pairs.get(name).filter(|_| !gone).cloned();
            self.reviewed(catalog, proposal, name, was)
        });
        let pairs = pairs.collect::<io::Result<_>>()?;
        let renamed = preview.renamed.iter();
        let rules = |pair: &Pair| (pair.download_limit_kib, pair.exclude.clone());
        let changed = settings.pairs.iter().any(|(name, pair)| {
            let old = preview.renamed.get(name).unwrap_or(name);
            let old = previous.pairs.get(old);
            old.is_some_and(|old| rules(old) != rules(pair))
        });
        Ok(Review {
            pairs,
            renamed: renamed
                .map(|(new, old)| (old.clone(), new.clone()))
                .collect(),
            removed: preview
                .removed
                .iter()
                .map(|name| (name.clone(), previous.pairs[name].clone()))
                .collect(),
            rules: changed || before.0 != after.0 || settings.exclude != previous.exclude,
            token,
        })
    }

    fn reviewed(
        &self,
        catalog: &Catalog,
        proposal: &Proposal,
        name: &str,
        was: Option<Pair>,
    ) -> io::Result<Reviewed> {
        let preview = &proposal.preview;
        let pair = preview.settings.pairs[name].clone();
        let (mut totals, mut again) = (Totals::default(), 0);
        if pair.mode == Mode::Download {
            let carry = proposal.carry.iter().find(|carry| carry.to == name);
            let known = |directory: &crate::filenames::Directory| {
                let mut directory = directory.clone();
                if let Some(carry) = carry {
                    directory.pair.clone_from(&carry.from);
                }
                directory
            };
            let mut poll = preview.poll(
                &self.root,
                folders::Request {
                    name,
                    revision: self.revision,
                    file: None,
                    alone: false,
                    read: false,
                    seen: &self.seen,
                    saved: &|scope, inode| self.reads.saved(scope, inode),
                },
                |directory, identity| {
                    let saved = self.journal.baseline(known(&directory), identity)?;
                    Ok(saved.renamed(directory.pair))
                },
                |root, identity| self.history(catalog, &known(root), identity, None, false),
            )?;
            let directory = &mut poll.baseline.directory;
            let new = std::mem::replace(directory, known(directory));
            self.hold_shared(catalog, &mut poll)?;
            poll.baseline.directory = new;
            totals = preview.totals(name, &poll)?;
            let deleted = self.deleted_before(catalog.account(), name, was.as_ref())?;
            let download = poll.items.iter();
            let download = download.filter(|item| item.action == crate::planner::Action::Download);
            again = download
                .filter(|item| item.remote.is_some_and(|id| deleted.contains(&id)))
                .count() as u64;
        }
        Ok(Reviewed {
            added: Added {
                create: preview.creates(name),
                totals,
                free: folders::free(&folders::nearest(&pair.local)?)?,
                token: proposal.token.clone(),
                name: name.to_owned(),
                pair,
            },
            paused: preview.paused(name),
            was,
            again,
        })
    }

    /// Files that the user deleted in the folders that this pair has now.
    fn deleted_before(
        &self,
        account: u64,
        name: &str,
        was: Option<&Pair>,
    ) -> io::Result<std::collections::BTreeSet<u64>> {
        let (Some(was), Some(root)) = (was, self.bindings.root(account, name)) else {
            return Ok(Default::default());
        };
        let Some(root_marker) = root.marker.clone() else {
            return Ok(Default::default());
        };
        let directory = crate::filenames::Directory {
            account,
            pair: name.to_owned(),
            root_marker,
            parent: was.remote,
        };
        let removed = self.journal.removals(&directory, &root.key()?)?;
        Ok(removed.into_keys().collect())
    }

    /// The records that follow their folder to the name of this preview. Files that the user
    /// deleted would come back without them.
    pub(super) fn carries(&self, preview: &Preview) -> io::Result<Vec<Carry>> {
        let account = preview.account();
        let histories = self.journal.histories(account)?;
        let settings = &preview.settings;
        let mut carries = Vec::new();
        for name in settings.pairs.keys() {
            let Some(root) = preview.root(name) else {
                continue;
            };
            let Some(marker) = root.marker.clone() else {
                continue;
            };
            let root = root.key()?;
            let from = match preview.renamed.get(name) {
                Some(old) => old.clone(),
                None if preview.reviewed.contains(name) => {
                    let remote = settings.pairs[name].remote;
                    let known = histories.iter().filter(|(directory, identity, _)| {
                        directory.root_marker == marker
                            && directory.parent == remote
                            && *identity == root
                    });
                    let last = known.max_by_key(|(_, _, revision)| *revision);
                    let Some((directory, ..)) = last.filter(|(old, ..)| old.pair != *name) else {
                        continue;
                    };
                    let old = directory.pair.clone();
                    if settings.pairs.contains_key(&old) {
                        let text = format!("{old} is the name of another folder pair now.");
                        let reason = Forbidden::NameTaken(old);
                        return Err(folders::about(name, reason, io::Error::other(text)));
                    }
                    old
                }
                None => continue,
            };
            carries.push(Carry {
                account,
                from,
                to: name.clone(),
                marker,
                root,
            });
        }
        Ok(carries)
    }
}
