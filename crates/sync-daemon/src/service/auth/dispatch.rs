use super::{Auth, Https, Scope, read_token, signed_out};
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
    listing: Listing,
}

enum Listing {
    Unverified,
    Verified(Catalog),
    Paused(String),
}

impl Listing {
    fn catalog(&self) -> Option<&Catalog> {
        match self {
            Self::Verified(catalog) => Some(catalog),
            Self::Unverified | Self::Paused(_) => None,
        }
    }
}

impl Owner {
    pub(super) fn new(auth: Auth) -> Self {
        Self {
            auth: Some(auth),
            listing: Listing::Unverified,
        }
    }

    pub(in crate::service) async fn open(
        root: &Path,
        headless: bool,
        fixture: Option<Catalog>,
    ) -> io::Result<Self> {
        if let Some(catalog) = fixture {
            if headless {
                return Err(io::Error::other("Fixtures cannot accept a credential."));
            }
            return Ok(Self {
                auth: None,
                listing: Listing::Verified(catalog),
            });
        }
        if headless {
            if io::stdin().is_terminal() {
                return Err(io::Error::other("Pipe one API token to standard input."));
            }
            return Self::headless(io::stdin().lock(), Https::new()?).await;
        }
        Ok(Self::new(Auth::desktop(root)?))
    }

    pub(super) async fn headless(input: impl io::Read, transport: Https) -> io::Result<Self> {
        let mut auth = Auth::new(transport, None);
        let token = read_token(input)?;
        let validation = auth.authenticate(token, None).await;
        let mut owner = Self::new(auth);
        if let Err(error) = validation {
            owner.listing = Listing::Paused(format!(
                "Token validation failed: {error} Restart the daemon to supply a credential."
            ));
        }
        Ok(owner)
    }

    pub(in crate::service) fn account(&self) -> Option<u64> {
        self.auth.as_ref().and_then(Auth::account)
    }

    pub(in crate::service) async fn resume(&mut self, profile: &mut Profile) -> io::Result<()> {
        let Some(account) = self.account() else {
            return Ok(());
        };
        let result = match profile.remote_roots(account, None) {
            Ok(roots) if roots.is_empty() => Catalog::new(account, []),
            Ok(roots) => self.scan(account, &roots, Scope::Status).await,
            Err(error) => Err(error),
        };
        self.install(profile, result)
    }

    fn install(&mut self, profile: &mut Profile, result: io::Result<Catalog>) -> io::Result<()> {
        match result {
            Ok(catalog) => {
                self.listing = Listing::Verified(catalog);
                Ok(())
            }
            Err(error) => {
                profile.discard_previews();
                self.listing = Listing::Paused(error.to_string());
                Err(error)
            }
        }
    }

    async fn finish_login(&mut self, profile: &mut Profile) -> io::Result<()> {
        match self.resume(profile).await {
            Err(error) if self.account().is_none() => Err(error),
            _ => Ok(()),
        }
    }

    async fn scan(&mut self, account: u64, roots: &[FileId], scope: Scope) -> io::Result<Catalog> {
        let auth = self.auth.as_mut().ok_or_else(signed_out)?;
        let complete = matches!(scope, Scope::Review { .. });
        let files = auth.catalog(account, roots, scope).await?;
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
        let catalog = Catalog::new(account, entries)?;
        if complete {
            catalog.with_complete_trees(roots)
        } else {
            Ok(catalog)
        }
    }

    pub(in crate::service) async fn dispatch(
        &mut self,
        profile: &mut Profile,
        root: &Path,
        command: Command,
    ) -> io::Result<Snapshot> {
        let Some(auth) = self.auth.as_mut() else {
            return handle(profile, root, self.listing.catalog(), command);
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
                self.finish_login(profile).await?;
                Command::Snapshot
            }
            Command::Restore => {
                auth.restore(now).await?;
                self.finish_login(profile).await?;
                Command::Snapshot
            }
            Command::Logout => {
                self.listing = Listing::Unverified;
                profile.discard_previews();
                auth.logout()?;
                Command::Snapshot
            }
            Command::Snapshot | Command::SetLimit { .. } => command,
            Command::Preview { account, .. }
            | Command::Plan { account, .. }
            | Command::Browse { account, .. }
            | Command::Pause { account, .. }
                if *account != active()? =>
            {
                return Err(super::changed());
            }
            Command::Plan { account, name } => {
                refresh = Some((
                    *account,
                    vec![profile.plan_root(*account, name)?],
                    Scope::Review {
                        existing: profile.remote_roots(*account, None)?,
                    },
                ));
                command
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
            let result = self.scan(account, &roots, scope).await;
            self.install(profile, result)?;
        }
        let mut snapshot = handle(profile, root, self.listing.catalog(), command)?;
        if let Listing::Paused(reason) = &self.listing {
            snapshot.warning = Some(match snapshot.warning {
                Some(warning) => format!("{warning}\n{reason}"),
                None => reason.clone(),
            });
        }
        snapshot.link = link;
        snapshot.account = self.account();
        Ok(snapshot)
    }
}
