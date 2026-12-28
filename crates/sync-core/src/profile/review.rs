//! Everything that `apply` does with the folder changes in `config.toml`.

use super::{Added, Change, Profile, STALE, parse, unwritten, write_new};
use crate::filenames::key;
use crate::folders::{self, Catalog, FileId, Forbidden, Observation, Pair, Preview};
use rustix::fs::{CWD, RenameFlags, renameat_with};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io;
use std::path::Path;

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
    pub removed: Vec<(String, Pair)>,
    /// Limits or exclude patterns change too.
    pub rules: bool,
}

pub struct Reviewed {
    pub added: Added,
    pub was: Option<Pair>,
    pub paused: bool,
    /// Files that were here before download again, also those that the user deleted.
    pub again: bool,
}

impl Profile {
    /// Take harmless edits, and return what waits for the user. The error says why Sync cannot
    /// use the file.
    pub fn waiting(&mut self) -> io::Result<Waiting> {
        let Err(error) = self.refresh() else {
            return Ok(Waiting::Nothing);
        };
        if let Some(read) = self.pending_edit() {
            return Err(io::Error::new(error.kind(), read));
        }
        match folders::forbidden(&error) {
            Some(Forbidden::SettingsChanged) => self.config().map(Waiting::Folders),
            _ if error.kind() == io::ErrorKind::NotFound => Ok(Waiting::Missing),
            _ => Err(error),
        }
    }

    /// Write the last settings back. A file that is there again stays.
    pub fn write_back(&mut self) -> io::Result<()> {
        self.write_missing().map_err(|error| match error.kind() {
            io::ErrorKind::AlreadyExists => io::Error::other(
                "config.toml is there again, so Sync did not write it. Run \"putio-sync apply\" again.",
            ),
            _ => unwritten("write config.toml back", &self.root, error),
        })
    }

    fn write_missing(&self) -> io::Result<()> {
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
    pub fn reviewed_roots(&self, account: u64, text: &str) -> io::Result<folders::ReviewRoots> {
        self.roots(account, text, Change::File)
    }

    /// Take what Sync itself downloaded since a preview out of a later one. Every other difference
    /// stays, also an arrived file that was edited, or that is in the way of the new put.io folder.
    pub(super) fn forgive_arrivals(&self, seen: &Preview, now: &mut Preview) -> io::Result<()> {
        if now.observations == seen.observations {
            return Ok(());
        }
        let mut all = std::mem::take(&mut now.observations);
        for name in &now.reviewed {
            let pair = &now.settings.pairs[name];
            let Some((marker, identity, dir)) = folders::known(&pair.local, &self.root)? else {
                continue;
            };
            let (files, folders) = self.journal.arrived(now.account(), &marker, &identity)?;
            let place = |path: &Path| key(&path.to_string_lossy());
            let items = all.iter().filter(|item| item.pair == *name);
            let listed = items.filter_map(|item| Some((place(&item.path), item.remote_id?)));
            let listed: BTreeMap<_, _> = listed.collect();
            let mut pending = None;
            let mut ours = |item: &Observation| {
                if pending.is_some() {
                    return false;
                }
                let other = listed.get(&place(&item.path));
                if item.directory {
                    return folders.contains(&item.path)
                        && other.is_none_or(|id| now.is_folder(*id));
                }
                let Some((id, file)) = files.get(&item.path) else {
                    return false;
                };
                let above = item.path.parent().unwrap_or(Path::new(""));
                let name = item.path.file_name().and_then(|name| name.to_str());
                let found = folders::descendant(&dir, above)
                    .and_then(|dir| self.settings_receipt(&dir, name.unwrap_or_default()));
                if found.as_ref().is_err_and(super::SettingsRead::needed) {
                    pending = found.err();
                    return false;
                }
                other.is_none_or(|other| other == id)
                    && found.is_ok_and(|found| found == Some(*file))
            };
            all.retain(|item| {
                let new = item.pair == *name && item.remote_id.is_none();
                !(new && seen.observations.binary_search(item).is_err() && ours(item))
            });
            if let Some(error) = pending {
                return Err(error);
            }
        }
        now.observations = all;
        Ok(())
    }

    pub fn paired_remote(&self, account: u64, remote: FileId) -> io::Result<Option<String>> {
        self.pair_of(account, &self.active, remote)
    }

    /// The name of the pair with this put.io folder in a text.
    pub fn pair_of(&self, account: u64, text: &str, remote: FileId) -> io::Result<Option<String>> {
        let settings = parse(text)?.2.remove(&account).unwrap_or_default();
        let mut pairs = settings.pairs.into_iter();
        Ok(pairs
            .find(|(_, pair)| pair.remote == remote.get())
            .map(|(name, _)| name))
    }

    pub fn review(&mut self, catalog: &Catalog, text: String) -> io::Result<Review> {
        let account = catalog.account();
        let (limit, _, mut before) = parse(&self.active)?;
        let next = parse(&text)?.0;
        let preview = self.inspect(catalog, &text, Change::File)?;
        self.clear_left()?;
        for name in &preview.reviewed {
            let checked = self.check_copy(account, &preview.settings.pairs[name].local);
            checked.map_err(|error| folders::named(name, &error))?;
        }
        let proposal = self.propose(self.revision, text, Change::File, preview)?;
        let token = proposal.token.clone();
        let proposal = self.proposal(&token);
        let preview = &proposal.ok_or_else(|| io::Error::other(STALE))?.preview;
        let mut before = before.remove(&account).unwrap_or_default();
        let mut pairs = Vec::new();
        for name in &preview.reviewed {
            let (added, again) = self.measure(catalog, &token, name)?;
            pairs.push(Reviewed {
                added,
                was: before.pairs.get(name).cloned(),
                paused: preview.paused(name),
                again,
            });
        }
        // The files of all these pairs share the space of their drive.
        let mut needed = BTreeMap::<u64, u64>::new();
        for Reviewed { added, .. } in &pairs {
            *needed.entry(added.drive).or_default() += added.totals.download.bytes;
        }
        for Reviewed { added, .. } in &mut pairs {
            let empty = added.totals.download.bytes == 0;
            added.fits = empty || needed[&added.drive] <= added.free;
        }
        let settings = &preview.settings;
        let rules = |pair: &Pair| (pair.download_limit_kib, pair.exclude.clone());
        let mut kept = settings.pairs.iter();
        let edited = kept.any(|(name, pair)| {
            let old = before.pairs.get(name);
            old.is_some_and(|old| rules(old) != rules(pair))
        });
        let removed = preview.removed.iter();
        Ok(Review {
            pairs,
            rules: edited || limit != next || settings.exclude != before.exclude,
            removed: removed
                .filter_map(|name| before.pairs.remove_entry(name))
                .collect(),
            token,
        })
    }
}
