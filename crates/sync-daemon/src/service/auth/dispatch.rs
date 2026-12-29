use super::catalog::{Gone, OutsidePair, TooLarge, lost};
use super::events::{Hint, Listener};
use super::state::State;
use super::{Auth, Https, ProfileVault, Scope, Vault, read_token, signed_out};
use crate::service::{folders::path, settings};
use crate::timeline::{FullReason, Point};
use putio_sdk::{AccessToken, FileId};
use std::borrow::Cow;
use std::io::{self, IsTerminal};
use std::path::Path;
use std::time::{Duration, Instant};
use sync_client::{Command, DeviceLink, Snapshot};
use sync_core::folders::{Budget, Catalog, Entry, gone};
use sync_core::planner::Version;
use sync_core::profile::Profile;

pub(in crate::service) struct Owner {
    pub(super) auth: Option<Auth>,
    pub(super) listing: Listing,
    /// The folders that the listing has in full, for the first download check after a change.
    pub(in crate::service) fresh: Option<(Vec<FileId>, Instant)>,
}

/// A download check does not list a folder again that was listed this shortly before.
pub(super) const FRESH: Duration = Duration::from_secs(10);

fn warn(snapshot: &mut Snapshot, message: String) {
    let warning = snapshot.warning.get_or_insert_with(|| message.clone());
    if !warning.contains(&message) {
        warning.push('\n');
        warning.push_str(&message);
    }
}

pub(super) fn warn_if_limited(snapshot: &mut Snapshot, ready: io::Result<()>) {
    if let Err(error) = ready {
        warn(snapshot, error.to_string());
    }
}

pub(super) enum Listing {
    Unverified,
    Verified(Catalog),
    Paused(String),
}

impl Listing {
    pub(super) fn catalog(&self) -> Option<&Catalog> {
        match self {
            Self::Verified(catalog) => Some(catalog),
            Self::Unverified | Self::Paused(_) => None,
        }
    }
}

impl Owner {
    #[cfg(feature = "fixture")]
    pub(in crate::service) fn next_download(
        &self,
        profile: &mut Profile,
        root: &Path,
        wakeups: &mut crate::service::recovery::DownloadWakeups,
        control: impl Fn() -> bool,
    ) -> io::Result<Option<std::time::Duration>> {
        if let (None, Some(catalog)) = (&self.auth, self.listing.catalog()) {
            return wakeups.next(profile, root, catalog.account(), control);
        }
        Ok(None)
    }

    pub(in crate::service) fn next_upload(
        &mut self,
        profile: &mut Profile,
        _root: &Path,
        runtime: &tokio::runtime::Runtime,
        wakeups: &mut super::Wakeups,
    ) -> io::Result<Option<std::time::Duration>> {
        let Some(catalog) = self.listing.catalog() else {
            return Ok(None);
        };
        #[cfg(feature = "fixture")]
        if self.auth.is_none() {
            let inbox = wakeups.inbox;
            return wakeups.next(
                profile,
                catalog.account(),
                || sync_testkit::clock(_root),
                |profile, op| {
                    crate::service::recovery::upload::dispatch(
                        profile,
                        _root,
                        op,
                        crate::service::UploadIo {
                            runtime,
                            inbox,
                            catalog,
                            session: None,
                        },
                    )
                },
            );
        }
        let Some(auth) = self.auth.as_mut() else {
            return Ok(None);
        };
        wakeups.drive(profile, catalog, auth, runtime, super::upload::native)
    }

    pub(in crate::service) fn prepare_upload(
        &mut self,
        profile: &mut Profile,
        command: Command,
        runtime: &tokio::runtime::Runtime,
    ) -> io::Result<Command> {
        self.prepare_with(profile, command, runtime, super::upload::open_location)
    }

    pub(super) fn prepare_with<L: std::borrow::Borrow<super::vault::upload::Location>>(
        &mut self,
        profile: &mut Profile,
        command: Command,
        runtime: &tokio::runtime::Runtime,
        open: impl FnOnce(&Path, u64, &str, u64) -> io::Result<L>,
    ) -> io::Result<Command> {
        if let Command::PrepareLocal { .. } = &command
            && let (Some(auth), Some(catalog)) = (&mut self.auth, self.listing.catalog())
            && auth.transport.uploads_allowed()
        {
            auth.begin_upload(profile, catalog, &command, runtime, open)?;
            return Ok(Command::Snapshot);
        }
        Ok(command)
    }

    #[cfg(feature = "fixture")]
    pub(in crate::service) fn manual_upload(
        &self,
        profile: &mut Profile,
        root: &Path,
        mut command: Command,
        runtime: &tokio::runtime::Runtime,
        inbox: &crate::service::Inbox,
    ) -> io::Result<Command> {
        use crate::service::{UploadIo, folders, recovery::upload};
        use sync_client::Step;
        let (None, Some(catalog)) = (&self.auth, self.listing.catalog()) else {
            return Ok(command);
        };
        if let Command::PrepareLocal {
            account,
            revision,
            name,
            remote,
            request,
        } = &command
            && upload::enabled(root, *remote)?
            && !profile.runtime()?.1
        {
            folders::check_account(catalog, *account)?;
            let source = crate::service::recovery::source(root)?;
            profile.begin_upload(&source, *revision, name, *remote, request, |target| {
                upload::create(root, runtime, target)
            })?;
            return Ok(Command::Operation {
                account: *account,
                request: request.clone(),
                step: Step::Inspect,
            });
        }
        if let Command::Operation {
            account,
            request,
            step,
        } = &mut command
            && *step == Step::Retry
        {
            folders::check_account(catalog, *account)?;
            let pending = profile.operation(*account, request)?;
            if let sync_core::profile::Outcome::Ambiguous(file) = pending.outcome
                && upload::enabled(root, pending.mapping.id)?
            {
                let io = UploadIo {
                    runtime,
                    inbox: Some(inbox),
                    catalog,
                    session: None,
                };
                upload::resume(
                    profile,
                    root,
                    request,
                    file.content.version.size,
                    upload::Trigger::Client(io),
                )?;
                *step = Step::Inspect;
            }
        }
        Ok(command)
    }

    /// A time that is safe for deciding how old a file is.
    pub(in crate::service) fn trusted_time(&self) -> Option<std::time::SystemTime> {
        self.auth.as_ref()?.transport.trusted_time()
    }

    pub(super) fn new(auth: Auth) -> Self {
        Self {
            auth: Some(auth),
            listing: Listing::Unverified,
            fresh: None,
        }
    }

    pub(in crate::service) fn open(
        root: &Path,
        headless: bool,
        fixture: Option<Catalog>,
        profile: &Profile,
        network: super::Network,
    ) -> io::Result<Self> {
        if let Some(catalog) = fixture {
            if headless {
                return Err(io::Error::other("Fixtures cannot accept a credential."));
            }
            return Ok(Self {
                auth: None,
                listing: Listing::Verified(catalog),
                fresh: None,
            });
        }
        if headless {
            if io::stdin().is_terminal() {
                return Err(io::Error::other("Pipe one API token to standard input."));
            }
            let transport = Https::new(network)?;
            transport.attach(profile.deadlines())?;
            return Self::headless(io::stdin().lock(), transport, ProfileVault::new(root));
        }
        let auth = Auth::desktop(root, network)?;
        auth.transport.attach(profile.deadlines())?;
        Ok(Self::new(auth))
    }

    pub(super) fn headless(
        input: impl io::Read,
        transport: Https,
        vault: impl Vault + 'static,
    ) -> io::Result<Self> {
        Ok(Self::new(Auth::piped(transport, read_token(input)?, vault)))
    }

    /// How long until the next automatic sign-in or the end of an unused link code. `None` while
    /// only the user can continue.
    pub(in crate::service) fn next_sign_in(
        &self,
        profile: &Profile,
        now: Instant,
    ) -> Option<Duration> {
        let auth = self.auth.as_ref()?;
        let wait = auth.state.wait(now)?;
        if auth.state.runs_while_stopped() {
            return Some(wait);
        }
        match profile.runtime() {
            Ok((_, stopped)) => (!stopped).then_some(wait),
            // Nobody knows whether the user stopped Sync, so look again before a try.
            Err(_) => Some(wait.max(Duration::from_secs(30))),
        }
    }

    /// End an unused link code, and start the automatic sign-in if its time has come.
    pub(in crate::service) fn begin_sign_in(&mut self, profile: &Profile, now: Instant) -> bool {
        if let Some(auth) = &mut self.auth {
            auth.state.expire(now);
        }
        self.next_sign_in(profile, now) == Some(Duration::ZERO)
            && self.auth.as_mut().is_some_and(|auth| auth.state.begin(now))
    }

    /// Try the saved sign-in, unless only the user can continue.
    pub(in crate::service) async fn sign_in(&mut self) -> io::Result<()> {
        let Some(auth) = &mut self.auth else {
            return Ok(());
        };
        if matches!(auth.state, State::Removing) {
            return auth.finish_logout();
        }
        if !auth.state.hopeful() {
            return Ok(());
        }
        let result = auth.sign_in(Instant::now()).await;
        result.map_err(|error| auth.why().map_or(error, io::Error::other))
    }

    /// Say why nobody is signed in.
    fn explain(&self, snapshot: &mut Snapshot) {
        let Some(auth) = &self.auth else {
            return;
        };
        if snapshot.stopped && auth.state.needs_only_start() {
            warn(snapshot, "Not signed in. Sync signs in after start.".into());
        } else if let Some(reason) = auth.why() {
            warn(snapshot, reason);
        }
    }

    /// Listen for changes on put.io while someone is signed in. `None` ends the connection.
    pub(in crate::service) fn listen(
        &mut self,
        events: Option<super::Events>,
        runtime: &tokio::runtime::Runtime,
    ) {
        let Some(auth) = &mut self.auth else {
            return;
        };
        match (events, &auth.token) {
            (Some(events), Some(token)) if auth.listener.is_none() => {
                let Ok(token) = AccessToken::new(token.expose().to_owned()) else {
                    return;
                };
                let listener = Listener::start(&auth.transport, token, events, runtime);
                auth.listener = Some(listener);
            }
            (Some(_), Some(_)) => (),
            _ => auth.listener = None,
        }
    }

    pub(in crate::service) fn hints(&self) -> Option<&super::Hints> {
        Some(&self.auth.as_ref()?.listener.as_ref()?.hints)
    }

    pub(in crate::service) fn account(&self) -> Option<u64> {
        self.auth.as_ref().and_then(Auth::account)
    }

    pub(in crate::service) fn glance(&self, profile: &Profile) -> io::Result<Snapshot> {
        self.view(profile, None)
    }

    /// The state now, also with what is wrong in the settings file. This reads that file.
    pub(in crate::service) fn peek(&self, profile: &Profile) -> io::Result<Snapshot> {
        self.view(profile, profile.unused())
    }

    fn view(&self, profile: &Profile, warning: Option<String>) -> io::Result<Snapshot> {
        let known = self.known(profile)?;
        let mut snapshot = crate::service::glance(profile, known.as_deref(), None, warning)?;
        if let Listing::Paused(reason) = &self.listing {
            warn(&mut snapshot, reason.clone());
        }
        snapshot.account = self.account();
        snapshot.user = self.auth.as_ref().and_then(Auth::user);
        self.explain(&mut snapshot);
        Ok(snapshot)
    }

    /// The listing for a status. Without one, the folder pairs still have their names.
    fn known(&self, profile: &Profile) -> io::Result<Option<Cow<'_, Catalog>>> {
        if let Some(catalog) = self.listing.catalog() {
            return Ok(Some(Cow::Borrowed(catalog)));
        }
        let Some(account) = self.account() else {
            return Ok(None);
        };
        let roots = profile.remote_roots(account)?.into_iter();
        let catalog = Catalog::new(account, [])?.with_unknown(roots.map(|id| (id, None)));
        Ok(Some(Cow::Owned(catalog)))
    }

    pub(in crate::service) async fn resume(&mut self, profile: &mut Profile) -> io::Result<()> {
        if profile.runtime()?.1 {
            return Ok(());
        }
        self.verify_folders(profile).await
    }

    async fn verify_folders(&mut self, profile: &mut Profile) -> io::Result<()> {
        self.sign_in().await?;
        let Some(account) = self.account() else {
            return Ok(());
        };
        let result = match profile.remote_roots(account) {
            Ok(roots) if roots.is_empty() => Catalog::new(account, []),
            Ok(roots) => self.scan(account, &roots, Scope::Status).await,
            Err(error) => Err(error),
        };
        self.install(profile, result)
    }

    pub(super) fn install(
        &mut self,
        profile: &mut Profile,
        result: io::Result<Catalog>,
    ) -> io::Result<()> {
        self.fresh = None;
        match result {
            Ok(mut catalog) => {
                if let Listing::Verified(known) = &self.listing {
                    catalog.keep(known);
                }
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

    /// A command could not list its folders. This says nothing about the others, so the last good
    /// list stays, without a folder that put.io no longer has.
    pub(super) fn failed(&mut self, profile: &mut Profile, error: io::Error) -> io::Error {
        let account = self.account();
        let known = match &mut self.listing {
            Listing::Verified(known) if Some(known.account()) == account => known,
            _ => {
                return self
                    .install(profile, Err(error))
                    .err()
                    .unwrap_or_else(signed_out);
            }
        };
        if let Some(id) = lost(&error) {
            known.forget(id.get());
        }
        self.fresh = None;
        profile.discard_previews();
        error
    }

    /// List one put.io folder in full, and get a credential for its downloads.
    pub(in crate::service) async fn listing(
        &mut self,
        profile: &mut Profile,
        remote: u64,
        direct: Option<(&Catalog, &Hint)>,
        mut reasons: u64,
    ) -> io::Result<(Catalog, super::Route)> {
        if self.listing.catalog().is_none() {
            self.verify_folders(profile).await?;
        }
        let account = self.account().ok_or_else(signed_out)?;
        let roots = [FileId::new(remote)];
        let scope = Scope::Review {
            existing: Vec::new(),
            synced: roots.to_vec(),
        };
        let fresh =
            |(listed, at): &(Vec<FileId>, Instant)| listed == &roots && at.elapsed() < FRESH;
        let fresh = self.fresh.take_if(|found| fresh(found)).is_some();
        let known = if let Some((previous, hint)) = direct
            && let Some(parents) = &hint.parents
        {
            let folders: Vec<_> = parents.iter().copied().map(FileId::new).collect();
            let pair = FileId::new(remote);
            Point::Targeted.record(folders.len() as u64);
            let confirmed = |listed: &Catalog| {
                hint.confirm
                    .iter()
                    .all(|&id| listed.file_parent(id).is_some())
            };
            let updated = match self.scan(account, &folders, Scope::Direct { pair }).await {
                Ok(listed) if confirmed(&listed) => previous
                    .replace_children(remote, parents, listed)
                    .ok_or(FullReason::UnsafeReplacement),
                Ok(_) => Err(FullReason::MissingCompanion),
                Err(error) if error.get_ref().is_some_and(|e| e.is::<OutsidePair>()) => {
                    Err(FullReason::OutsidePair)
                }
                Err(error) if lost(&error).is_some_and(|id| id != pair) => {
                    Err(FullReason::MissingFolder)
                }
                Err(error) => return Err(error),
            }
            .inspect_err(|reason| reasons |= reason.bit())
            .ok();
            if let Some(catalog) = &updated {
                let limits = self.auth.as_ref().ok_or_else(signed_out)?.transport.limits;
                if let Err(excess) = catalog.charge_tree(remote, &mut Budget::new(limits.synced)) {
                    return Err(io::Error::other(TooLarge::Folder {
                        id: pair,
                        path: path(catalog, remote).ok_or_else(super::changed)?,
                        excess,
                        new: limits.new,
                    }));
                }
            }
            updated
        } else {
            self.listing
                .catalog()
                .filter(|catalog| fresh && catalog.account() == account)
                .cloned()
        };
        let catalog = match known {
            Some(catalog) => catalog,
            None => {
                Point::Full.record(reasons);
                let catalog = self.scan(account, &roots, scope).await?;
                if let Listing::Verified(known) = &mut self.listing {
                    known.follow(&catalog, remote);
                }
                catalog
            }
        };
        let auth = self.auth.as_mut().ok_or_else(signed_out)?;
        let route = match auth.client.account().await {
            Ok(account) => {
                auth.name(&account);
                super::Route {
                    transport: auth.transport.clone(),
                    account: account.into(),
                }
            }
            Err(error) => return Err(auth.failure(error)),
        };
        Ok((catalog, route))
    }

    async fn finish_login(&mut self, profile: &mut Profile) -> io::Result<()> {
        match self.resume(profile).await {
            Err(error) if self.account().is_none() => Err(error),
            _ => Ok(()),
        }
    }

    pub(super) async fn scan(
        &mut self,
        account: u64,
        roots: &[FileId],
        scope: Scope,
    ) -> io::Result<Catalog> {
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
                    version: file.crc32.map(|crc32| Version {
                        size: file.size,
                        crc32,
                    }),
                })
            })
            .collect::<io::Result<Vec<_>>>()?;
        let catalog = Catalog::new(account, entries)?.with_unknown(auth.unknown.drain(..));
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
        if let Command::Apply { token } | Command::ApplyWithLogin { token } = &command {
            profile.check_preview(token)?;
        }
        if matches!(command, Command::Stop | Command::Start) {
            let stopped = matches!(command, Command::Stop);
            profile.discard_previews();
            // A failure must not keep Sync stopped, or neither the automatic tries nor `restore`
            // and `login` could repair it. The reply names the problem.
            if !stopped {
                let _ = profile.refresh();
                let _ = self.verify_folders(profile).await;
            }
            profile.stop(stopped)?;
        } else if profile.runtime()?.1
            && !matches!(
                command,
                Command::Snapshot
                    | Command::Logout
                    | Command::Operation { .. }
                    | Command::Remove { .. }
            )
            && !matches!(&command, Command::Apply { token } if profile.removes(token))
        {
            return Err(io::Error::other(
                "Sync is stopped. Run \"putio-sync start\".",
            ));
        }
        if matches!(
            command,
            Command::Plan { .. }
                | Command::More { .. }
                | Command::Retry { .. }
                | Command::RestoreDeleted { .. }
                | Command::RestoreFile { .. }
        ) {
            // These go on with the settings in use.
            let _ = profile.refresh();
        }
        if self.auth.is_none() {
            return settings::handle(profile, root, self.listing.catalog(), command).await;
        }
        if matches!(
            command,
            Command::Folders
                | Command::Browse { .. }
                | Command::Preview { .. }
                | Command::Plan { .. }
                | Command::Apply { .. }
                | Command::ApplyWithLogin { .. }
                | Command::Pause { .. }
                | Command::Retry { .. }
                | Command::Find { .. }
                | Command::Add { .. }
        ) && !matches!(&command, Command::Apply { token } if profile.removes(token))
        {
            self.sign_in().await?;
        }
        let (command, answer) = match command {
            Command::Find { path } => (Command::Snapshot, Some(self.find(&path).await?)),
            Command::Add {
                account,
                remote,
                local,
            } => {
                let answer = self.add(profile, account, remote, &local).await?;
                (Command::Snapshot, Some(answer))
            }
            Command::Remove { account, name } => {
                let answer = self.remove(profile, account, name)?;
                (Command::Snapshot, Some(answer))
            }
            Command::Review => (Command::Snapshot, Some(self.edits(profile).await?)),
            Command::WriteBack => {
                profile.write_back()?;
                (Command::Snapshot, None)
            }
            command => (command, None),
        };
        let auth = self.auth.as_mut().ok_or_else(signed_out)?;
        let mut link = None;
        let now = Instant::now();
        let active = || auth.account().ok_or_else(signed_out);
        let mut refresh = None;
        let mut ready = None;
        let command = match &command {
            Command::CancelDownload { .. } => {
                return Err(io::Error::other("Download is no longer scheduled."));
            }
            Command::Login => {
                auth.prepare()?;
                let attempt = auth.begin(Instant::now()).await?;
                link = Some(DeviceLink {
                    ticket: attempt.ticket,
                    code: attempt.code,
                });
                Command::Snapshot
            }
            Command::Check { ticket } => {
                auth.poll(ticket, now).await?;
                self.finish_login(profile).await?;
                if let Some(auth) = &mut self.auth {
                    // A limit on the name request is no problem of this sign-in.
                    ready = Some(auth.ready());
                    auth.learn_name().await;
                }
                Command::Snapshot
            }
            Command::Restore if auth.account().is_some() => Command::Snapshot,
            Command::Restore => {
                let restored = auth.restore(now).await;
                restored.map_err(|error| auth.advise(error))?;
                self.finish_login(profile).await?;
                Command::Snapshot
            }
            Command::Logout => {
                self.listing = Listing::Unverified;
                profile.discard_previews();
                profile.discard_reads();
                auth.logout()?;
                Command::Snapshot
            }
            Command::More { .. } => {
                active()?;
                command
            }
            Command::PrepareLocal { .. }
            | Command::Operation { .. }
            | Command::RescanLocal { .. }
            | Command::Find { .. }
            | Command::Add { .. }
            | Command::Review
            | Command::WriteBack
            | Command::Remove { .. } => {
                return Err(io::Error::other(
                    "This command works only in test builds of Sync.",
                ));
            }
            Command::Preview { account, .. }
            | Command::Plan { account, .. }
            | Command::Problems { account }
            | Command::Browse { account, .. }
            | Command::Pause { account, .. }
            | Command::SetFolderLimit { account, .. }
            | Command::Retry { account, .. }
            | Command::RestoreDeleted { account, .. }
            | Command::RestoreFile { account, .. }
                if *account != active()? =>
            {
                return Err(super::changed());
            }
            Command::Snapshot
            | Command::Problems { .. }
            | Command::SetLimit { .. }
            | Command::SetFolderLimit { .. }
            | Command::Stop
            | Command::End
            | Command::Start
            | Command::Retry { .. } => command,
            Command::Plan { account, name }
            | Command::RestoreDeleted { account, name, .. }
            | Command::RestoreFile { account, name, .. } => {
                let root = profile.plan_root(*account, name)?;
                refresh = Some((
                    *account,
                    vec![root],
                    Scope::Review {
                        existing: profile.remote_roots(*account)?,
                        synced: vec![root],
                    },
                ));
                command
            }
            Command::Preview {
                account, config, ..
            } => {
                let roots = profile.preview_roots(*account, config)?;
                refresh = Some((
                    *account,
                    roots.trees,
                    Scope::Review {
                        existing: profile.remote_roots(*account)?,
                        synced: roots.synced,
                    },
                ));
                command
            }
            Command::Apply { token } if profile.removes(token) => command,
            Command::Apply { token } | Command::ApplyWithLogin { token } => {
                let account = active()?;
                let roots = profile.proposed_roots(account, token)?;
                refresh = Some((
                    account,
                    roots.trees,
                    Scope::Review {
                        existing: profile.remote_roots(account)?,
                        synced: roots.synced,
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
                refresh = Some((account, profile.remote_roots(account)?, scope));
                command
            }
        };
        if let Some((account, roots, scope)) = refresh {
            let catalog = match self.scan(account, &roots, scope).await {
                Ok(catalog) => catalog,
                Err(mut error) => {
                    if let Command::Plan { name, .. }
                    | Command::RestoreDeleted { name, .. }
                    | Command::RestoreFile { name, .. } = &command
                        && let Some(id) = lost(&error)
                    {
                        let known = self.listing.catalog();
                        let path = known.and_then(|known| path(known, id.get()));
                        let text = Some(gone(name, path.as_deref()));
                        error = io::Error::other(Gone { id, text });
                    }
                    return Err(self.failed(profile, error));
                }
            };
            self.install(profile, Ok(catalog))?;
            let applies = matches!(
                command,
                Command::Apply { .. } | Command::ApplyWithLogin { .. }
            );
            self.fresh = applies.then(|| (roots, Instant::now()));
        }
        let status = matches!(
            command,
            Command::Snapshot | Command::Stop | Command::Start | Command::SetFolderLimit { .. }
        );
        let known = match status {
            true => self.known(profile)?,
            false => self.listing.catalog().map(Cow::Borrowed),
        };
        let mut snapshot = settings::handle(profile, root, known.as_deref(), command).await?;
        if let Listing::Paused(reason) = &self.listing {
            snapshot.warning = Some(match snapshot.warning {
                Some(warning) => format!("{warning}\n{reason}"),
                None => reason.clone(),
            });
        }
        if status && let Some(auth) = &self.auth {
            warn_if_limited(&mut snapshot, ready.unwrap_or_else(|| auth.ready()));
        }
        snapshot.answer = answer;
        snapshot.link = link;
        snapshot.account = self.account();
        snapshot.user = self.auth.as_ref().and_then(Auth::user);
        self.explain(&mut snapshot);
        Ok(snapshot)
    }
}
