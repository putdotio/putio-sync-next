//! Answers `Add` and `Remove`. The preview that they make is applied like every other one.

use super::catalog::is_too_large;
use super::{Auth, Owner, Scope, changed, signed_out};
use crate::service::folders::{addition, path, refusal};
use putio_sdk::FileId;
use std::io;
use std::path::Path;
use sync_client::{Answer, Refusal, Removal};
use sync_core::folders::place;
use sync_core::profile::Profile;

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
