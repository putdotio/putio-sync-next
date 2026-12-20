use super::{Auth, Scope, signed_out};
use crate::service::handle;
use putio_sdk::FileId;
use std::io::{self, IsTerminal};
use std::path::Path;
use std::time::Instant;
use sync_client::{Command, DeviceLink, Snapshot};
use sync_core::folders::{Catalog, Entry};
use sync_core::profile::Profile;

pub(in crate::service) struct Owner {
    auth: Option<Auth>,
    catalog: Option<Catalog>,
}

impl Owner {
    #[cfg(test)]
    pub(super) fn test(auth: Auth) -> Self {
        Self {
            auth: Some(auth),
            catalog: None,
        }
    }

    pub(in crate::service) async fn open(
        root: &Path,
        profile: &mut Profile,
        headless: bool,
        fixture: Option<Catalog>,
    ) -> io::Result<Self> {
        if fixture.is_some() {
            if headless {
                return Err(io::Error::other("Fixtures cannot accept a credential."));
            }
            return Ok(Self {
                auth: None,
                catalog: fixture,
            });
        }
        let auth = if headless {
            if io::stdin().is_terminal() {
                return Err(io::Error::other("Pipe one API token to standard input."));
            }
            Auth::headless(io::stdin().lock()).await?
        } else {
            Auth::desktop(root)?
        };
        let mut owner = Self {
            auth: Some(auth),
            catalog: None,
        };
        if headless {
            owner.resume(profile).await?;
        }
        Ok(owner)
    }

    async fn resume(&mut self, profile: &mut Profile) -> io::Result<()> {
        let Some(account) = self.auth.as_ref().and_then(Auth::account) else {
            return Ok(());
        };
        let roots = profile.remote_roots(account, None)?;
        if roots.is_empty() {
            self.catalog = Some(Catalog::new(account, [])?);
            return Ok(());
        }
        self.refresh(profile, account, &roots, Scope::Status).await
    }

    async fn refresh(
        &mut self,
        profile: &mut Profile,
        account: u64,
        roots: &[FileId],
        scope: Scope,
    ) -> io::Result<()> {
        let auth = self.auth.as_mut().ok_or_else(signed_out)?;
        if auth.account() != Some(account) {
            return Err(super::changed());
        }
        self.catalog = None;
        let files = match auth.catalog(account, roots, scope).await {
            Ok(files) => files,
            Err(error) => {
                profile.discard_previews();
                return Err(error);
            }
        };
        let entries = files
            .into_iter()
            .map(|file| {
                Ok(Entry {
                    id: file.id,
                    parent: file
                        .parent
                        .ok_or_else(|| io::Error::other("Missing remote parent."))?,
                    name: file.name,
                    directory: file.folder,
                })
            })
            .collect::<io::Result<Vec<_>>>()?;
        self.catalog = Some(Catalog::new(account, entries)?);
        Ok(())
    }

    pub(in crate::service) async fn dispatch(
        &mut self,
        profile: &mut Profile,
        root: &Path,
        command: Command,
    ) -> io::Result<Snapshot> {
        let Some(auth) = self.auth.as_mut() else {
            return handle(profile, root, self.catalog.as_ref(), command);
        };
        let mut link = None;
        let now = Instant::now();
        let active = || auth.account().ok_or_else(signed_out);
        let mut refresh = None;
        let command = match &command {
            Command::Login => {
                let attempt = auth.begin(now).await?;
                link = Some(DeviceLink {
                    ticket: attempt.ticket,
                    code: attempt.code,
                });
                Command::Snapshot
            }
            Command::Check { ticket } => {
                auth.poll(ticket, now).await?;
                self.resume(profile).await?;
                Command::Snapshot
            }
            Command::Restore => {
                auth.restore(now).await?;
                self.resume(profile).await?;
                Command::Snapshot
            }
            Command::Logout => {
                self.catalog = None;
                profile.discard_previews();
                auth.logout()?;
                Command::Snapshot
            }
            Command::Snapshot | Command::SetLimit { .. } => command,
            Command::Preview { account, .. }
            | Command::Browse { account, .. }
            | Command::Pause { account, .. }
                if *account != active()? =>
            {
                return Err(super::changed());
            }
            Command::Preview {
                account, config, ..
            } => {
                refresh = Some((
                    *account,
                    profile.remote_roots(*account, Some(config))?,
                    Scope::Review {
                        existing: profile.remote_roots(*account, None)?,
                    },
                ));
                command
            }
            Command::Apply { token } => {
                let account = active()?;
                refresh = Some((
                    account,
                    profile.proposed_roots(account, token)?,
                    Scope::Review {
                        existing: profile.remote_roots(account, None)?,
                    },
                ));
                command
            }
            Command::Folders | Command::Browse { .. } | Command::Pause { .. } => {
                let account = active()?;
                let scope = match &command {
                    Command::Folders => Scope::Browse(FileId::ROOT),
                    Command::Browse { parent, .. } => Scope::Browse(FileId::new(*parent)),
                    _ => Scope::Status,
                };
                refresh = Some((account, profile.remote_roots(account, None)?, scope));
                command
            }
        };
        if let Some((account, roots, scope)) = refresh {
            self.refresh(profile, account, &roots, scope).await?;
        }
        let mut snapshot = handle(profile, root, self.catalog.as_ref(), command)?;
        snapshot.link = link;
        snapshot.account = self.auth.as_ref().and_then(Auth::account);
        Ok(snapshot)
    }
}
