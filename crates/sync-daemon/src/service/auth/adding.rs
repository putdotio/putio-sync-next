//! Answers `Add`, `Remove` and `Review`. The preview that they make is applied like every other one.

use super::catalog::is_too_large;
use super::catalog::lost;
use super::{Auth, Owner, Scope, changed, signed_out};
use crate::service::folders::{addition, path, refusal};
use putio_sdk::FileId;
use std::io;
use std::path::Path;
use sync_client::{Answer, Changed, Refusal, Removal, Removed, Review};
use sync_core::folders::{Catalog, Mode, Pair, place, refused_pair};
use sync_core::profile::{Profile, Waiting};

impl Owner {
    pub(super) async fn add(
        &mut self,
        profile: &mut Profile,
        account: u64,
        remote: u64,
        local: &Path,
    ) -> io::Result<Answer> {
        if let Err(error) = place(local) {
            return refusal(error).map(Answer::Refused);
        }
        let roots = [FileId::new(remote)];
        match self.review(profile, account, &roots).await {
            Err(error) if is_too_large(&error) => {
                return Ok(Answer::Refused(Refusal::TooLarge));
            }
            Ok(catalog) => self.install(profile, Ok(catalog))?,
            Err(error) => return Err(self.failed(profile, error)),
        }
        let catalog = self.listing.catalog().ok_or_else(signed_out)?;
        match profile.add(catalog, remote, local) {
            Ok(added) => Ok(Answer::Add(addition(catalog, added))),
            Err(error) => refusal(error).map(Answer::Refused),
        }
    }

    /// This works without put.io.
    pub(super) fn remove(
        &self,
        profile: &mut Profile,
        account: Option<u64>,
        name: String,
    ) -> io::Result<Answer> {
        let active = self.account();
        if active.is_some() && account.is_some_and(|account| Some(account) != active) {
            return Err(changed());
        }
        match profile.remove(account.or(active), &name) {
            Ok((proposal, pair)) => Ok(Answer::Remove(Removal {
                token: proposal.token.clone(),
                account: proposal.preview.account(),
                user: self.auth.as_ref().and_then(Auth::user),
                remote_path: self
                    .listing
                    .catalog()
                    .filter(|catalog| Some(catalog.account()) == active)
                    .and_then(|catalog| path(catalog, pair.remote)),
                name,
                local: pair.local,
                remote: pair.remote,
            })),
            Err(error) => refusal(error).map(Answer::Refused),
        }
    }

    /// Preview the folder changes in the settings file.
    pub(super) async fn edits(&mut self, profile: &mut Profile) -> io::Result<Answer> {
        let text = match profile.waiting()? {
            Waiting::Nothing => return Ok(Answer::Unchanged),
            Waiting::Missing => return Ok(Answer::Missing),
            Waiting::Folders(text) => text,
        };
        self.sign_in().await?;
        let account = self.account().ok_or_else(signed_out)?;
        let roots = profile.reviewed_roots(account, &text)?;
        match self.review(profile, account, &roots).await {
            Err(error) if is_too_large(&error) => {
                let names = profile.reviewed_names(account, &text, None)?;
                return Ok(Answer::Refused(about(names, Refusal::TooLarge)));
            }
            Err(error) if let Some(id) = lost(&error) => {
                let names = profile.reviewed_names(account, &text, Some(id.get()))?;
                return Err(io::Error::other(format!("{names}: {error}")));
            }
            Ok(catalog) => self.install(profile, Ok(catalog))?,
            Err(error) => return Err(self.failed(profile, error)),
        }
        let catalog = self.listing.catalog().ok_or_else(signed_out)?;
        match profile.review(catalog, text) {
            Ok(review) => Ok(Answer::Review(shown(catalog, review))),
            Err(error) => {
                let name = refused_pair(&error).map(str::to_owned);
                let refusal = refusal(error)?;
                Ok(Answer::Refused(match name {
                    Some(name) => about(name, refusal),
                    None => refusal,
                }))
            }
        }
    }

    /// List these folders in full, and the place of every folder that is paired already.
    async fn review(
        &mut self,
        profile: &Profile,
        account: u64,
        roots: &[FileId],
    ) -> io::Result<sync_core::folders::Catalog> {
        if self.account().ok_or_else(signed_out)? != account {
            return Err(changed());
        }
        let existing = profile.remote_roots(account, None)?;
        self.scan(account, roots, Scope::Review { existing }).await
    }
}

fn about(name: String, reason: Refusal) -> Refusal {
    let reason = Box::new(reason);
    Refusal::Pair { name, reason }
}

fn shown(catalog: &Catalog, review: sync_core::profile::Review) -> Review {
    let before = |name: String, pair: Pair| Removed {
        name,
        remote_path: path(catalog, pair.remote),
        local: pair.local,
        remote: pair.remote,
    };
    let changed = review.pairs.into_iter().map(|pair| Changed {
        two_way: pair.added.pair.mode == Mode::TwoWay,
        paused: pair.paused,
        before: pair.was.map(|was| before(pair.added.name.clone(), was)),
        again: pair.again,
        now: addition(catalog, pair.added),
    });
    let removed = review.removed.into_iter();
    Review {
        token: review.token,
        changed: changed.collect(),
        renamed: review.renamed,
        removed: removed.map(|(name, pair)| before(name, pair)).collect(),
        rules: review.rules,
    }
}
