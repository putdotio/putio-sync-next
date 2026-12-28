//! Answers `Add`, `Remove` and `Review`. The preview that they make is applied like every other one.

use super::catalog::{lost, oversized};
use super::{Auth, Owner, Scope, changed, signed_out};
use crate::service::folders::{addition, path, refusal};
use putio_sdk::FileId;
use std::io;
use std::path::Path;
use sync_client::{Answer, Changed, Refusal, Removal, Review};
use sync_core::folders::{
    Limit, Mode, Pair, access, grouped, is_waiting, named, place, refused_pair,
};
use sync_core::profile::{Profile, Waiting};

/// Say which folder pair a refusal is about, if it is known.
fn of_pair(name: Option<String>, reason: Refusal) -> Refusal {
    match name {
        Some(name) => Refusal::Pair {
            name,
            reason: Box::new(reason),
        },
        None => reason,
    }
}

fn warnings(limit: Limit, items: usize, folders: usize, here: usize) -> Vec<String> {
    let mut warnings = Vec::new();
    for (place, count, most, unit) in [
        ("On put.io", items, limit.items, "items"),
        ("Here", here, limit.items, "items"),
        ("On put.io", folders, limit.folders, "folders"),
    ] {
        if count >= (most * 4).div_ceil(5) {
            warnings.push(format!(
                "{place}: {} {unit}. The limit for add is {}.",
                grouped(count),
                grouped(most)
            ));
        }
    }
    warnings
}

impl Owner {
    pub(super) async fn add(
        &mut self,
        profile: &mut Profile,
        account: u64,
        remote: u64,
        local: &Path,
    ) -> io::Result<Answer> {
        // A client asks again while the folder waits, so nothing is listed before that.
        let opens = place(local).and_then(|local| match access(&local) {
            Err(error) if is_waiting(&error) => Err(error),
            _ => Ok(()),
        });
        if let Err(error) = opens {
            return refusal(error).map(Answer::Refused);
        }
        if self.account().ok_or_else(signed_out)? != account {
            return Err(changed());
        }
        let id = FileId::new(remote);
        if let Some(pair) = profile.paired_remote(account, id)? {
            profile.refresh()?;
            return Ok(Answer::Refused(Refusal::RemoteOverlap { pair }));
        }
        let roots = sync_core::folders::ReviewRoots {
            trees: vec![id],
            synced: Vec::new(),
        };
        if let Some((_, refusal)) = self.lists(profile, account, roots).await? {
            return Ok(Answer::Refused(refusal));
        }
        let catalog = self.listing.catalog().ok_or_else(signed_out)?;
        match profile.add(catalog, remote, local) {
            Ok(added) => {
                let mut added = addition(catalog, added);
                if let Ok(Some((items, folders))) =
                    super::super::LISTING.try_with(|count| count.get())
                {
                    let proposal = profile.proposal(&added.token).ok_or_else(changed)?;
                    let here = proposal
                        .preview
                        .observations
                        .iter()
                        .filter(|item| item.remote_id.is_none())
                        .count();
                    let auth = self.auth.as_ref().ok_or_else(signed_out)?;
                    added.warnings = warnings(auth.transport.limits.new, items, folders, here);
                }
                Ok(Answer::Add(added))
            }
            Err(error) => {
                let name = refused_pair(&error).map(str::to_owned);
                let reason = refusal(error)?;
                Ok(Answer::Refused(match reason {
                    Refusal::Waiting { .. } => of_pair(name, reason),
                    other => other,
                }))
            }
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
            Ok((proposal, pair)) => {
                let account = proposal.preview.account();
                let token = proposal.token.clone();
                Ok(Answer::Remove(self.removal(token, account, name, pair)))
            }
            Err(error) => refusal(error).map(Answer::Refused),
        }
    }

    fn removal(&self, token: String, account: u64, name: String, pair: Pair) -> Removal {
        let catalog = self.listing.catalog();
        Removal {
            token,
            account,
            user: self.auth.as_ref().and_then(Auth::user),
            remote_path: catalog
                .filter(|catalog| Some(catalog.account()) == self.account())
                .and_then(|catalog| path(catalog, pair.remote)),
            name,
            local: pair.local,
            remote: pair.remote,
        }
    }

    /// Preview the folder changes in the settings file.
    pub(super) async fn edits(&mut self, profile: &mut Profile) -> io::Result<Answer> {
        let text = match crate::service::settings::retry(profile, Profile::waiting).await? {
            Waiting::Nothing => return Ok(Answer::Unchanged),
            Waiting::Missing => return Ok(Answer::Missing),
            Waiting::Folders(text) => text,
        };
        self.sign_in().await?;
        let account = self.account().ok_or_else(signed_out)?;
        let refused = |error: io::Error| {
            let name = refused_pair(&error).map(str::to_owned);
            Ok(Answer::Refused(of_pair(name, refusal(error)?)))
        };
        let roots = match profile.reviewed_roots(account, &text) {
            Ok(roots) => roots,
            Err(error) => return refused(error),
        };
        let listed = self.lists(profile, account, roots).await;
        let listed = listed.map_err(|error| {
            let name = lost(&error).and_then(|id| profile.pair_of(account, &text, id).ok()?);
            match name {
                Some(name) => named(&name, &error),
                None => error,
            }
        });
        if let Some((id, reason)) = listed? {
            let name = profile.pair_of(account, &text, id)?;
            return Ok(Answer::Refused(of_pair(name, reason)));
        }
        let catalog = self.listing.catalog().ok_or_else(signed_out)?;
        match profile.review(catalog, text) {
            Ok(review) => {
                let token = review.token;
                let old = |name, pair| self.removal(token.clone(), account, name, pair);
                let changed = review.pairs.into_iter().map(|pair| Changed {
                    two_way: pair.added.pair.mode == Mode::TwoWay,
                    paused: pair.paused,
                    before: pair.was.map(|was| old(pair.added.name.clone(), was)),
                    again: pair.again,
                    now: addition(catalog, pair.added),
                });
                let removed = review.removed.into_iter();
                Ok(Answer::Review(Review {
                    changed: changed.collect(),
                    removed: removed.map(|(name, pair)| old(name, pair)).collect(),
                    rules: review.rules,
                    token: token.clone(),
                }))
            }
            Err(error) => refused(error),
        }
    }

    /// Get the listing for a preview of these folders, or the one that is too large.
    async fn lists(
        &mut self,
        profile: &mut Profile,
        account: u64,
        roots: sync_core::folders::ReviewRoots,
    ) -> io::Result<Option<(FileId, Refusal)>> {
        match self.review(profile, account, roots).await {
            Ok(catalog) => self.install(profile, Ok(catalog)).map(|()| None),
            Err(error) => match oversized(&error) {
                None => Err(self.failed(profile, error)),
                found => Ok(found),
            },
        }
    }

    /// List these folders in full, and the place of every folder that is paired already.
    async fn review(
        &mut self,
        profile: &Profile,
        account: u64,
        roots: sync_core::folders::ReviewRoots,
    ) -> io::Result<sync_core::folders::Catalog> {
        if self.account().ok_or_else(signed_out)? != account {
            return Err(changed());
        }
        let existing = profile.remote_roots(account)?;
        let sync_core::folders::ReviewRoots { trees, synced } = roots;
        self.scan(account, &trees, Scope::Review { existing, synced })
            .await
    }
}
