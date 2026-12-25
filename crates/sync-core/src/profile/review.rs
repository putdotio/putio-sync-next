//! Everything that `apply` does with the folder changes in `config.toml`.

use super::{Added, Change, Profile, STALE, parse, unwritten, write_new};
use crate::folders::{self, Catalog, FileId, Forbidden, Pair};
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
    pub fn reviewed_roots(&self, account: u64, text: &str) -> io::Result<Vec<FileId>> {
        self.roots(account, Some(text), Change::File)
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
