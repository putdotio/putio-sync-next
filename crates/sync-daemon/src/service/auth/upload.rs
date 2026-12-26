use super::vault::{Failure, upload::Location};
use super::{Client, Https};
use crate::service::{Inbox, UploadIo};
use putio_sdk::{Append, Transport, Upload, UploadState};
use std::borrow::Borrow;
use std::cell::RefCell;
use std::collections::HashMap;
use std::io;
use std::time::{Duration, Instant, SystemTime};
use sync_core::profile::upload::{Acknowledgment, Completion, MAX_CHUNK, Worker};
use sync_core::profile::{Operation, Outcome, Profile, Source};
use tokio::runtime::Runtime;

impl super::Auth {
    async fn readback(
        &mut self,
        account: u64,
        target: &sync_core::profile::upload::Readback,
        limits: &sync_core::profile::Deadlines,
    ) -> io::Result<Vec<u8>> {
        if !self.allows_upload(account) {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let ready = |auth: &Self| -> io::Result<()> {
            limits.require_running()?;
            auth.ready()?;
            let now = auth.transport.now();
            if limits
                .api(now)?
                .max(limits.media(now)?)
                .is_some_and(|at| at > now)
            {
                return Err(io::ErrorKind::WouldBlock.into());
            }
            Ok(())
        };
        ready(self)?;
        let before = self
            .client
            .file(target.id)
            .await
            .map_err(|e| self.failure(e))?;
        if before.folder
            || before.name != target.name
            || before.parent != Some(target.parent)
            || before.size != target.length
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        ready(self)?;
        let identity = self.client.account().await.map_err(|e| self.failure(e))?;
        if identity.user_id != account {
            return Err(self.refuse(super::changed()));
        }
        ready(self)?;
        let mut bytes = Vec::new();
        self.transport
            .media(limits.clone())
            .stream(&identity, target.id, 0, target.length, &mut bytes)
            .await?;
        if before
            .crc32
            .is_some_and(|crc| crc32fast::hash(&bytes) != crc)
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        limits.require_running()?;
        self.ready()?;
        if self
            .client
            .file(target.id)
            .await
            .map_err(|e| self.failure(e))?
            != before
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(bytes)
    }

    pub(super) fn allows_upload(&self, account: u64) -> bool {
        self.account() == Some(account) && self.transport.uploads_allowed()
    }

    pub(super) fn begin_upload<L: Borrow<Location>>(
        &mut self,
        profile: &mut Profile,
        catalog: &sync_core::folders::Catalog,
        command: &sync_client::Command,
        runtime: &Runtime,
        open: impl FnOnce(&std::path::Path, u64, &str, u64) -> io::Result<L>,
    ) -> io::Result<sync_core::profile::RemoteDecision> {
        let sync_client::Command::PrepareLocal {
            account,
            revision,
            name,
            remote,
            request,
        } = command
        else {
            return Err(io::ErrorKind::InvalidInput.into());
        };
        if *account != catalog.account() || !self.allows_upload(*account) {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        self.ready()?;
        let root = profile.upload_location_root().to_owned();
        let mut bytes = std::collections::BTreeMap::new();
        let target = profile.upload_readback(catalog, *revision, name, *remote, request, |id| {
            runtime.block_on(self.verify())?;
            profile.deadlines().require_running()?;
            self.ready()?;
            runtime
                .block_on(self.client.transfer(id))
                .map_err(|e| self.failure(e))
        })?;
        if let Some(target) = target {
            bytes.insert(
                target.id.get(),
                runtime.block_on(self.readback(*account, &target, &profile.deadlines()))?,
            );
            profile.deadlines().require_running()?;
            self.ready()?;
            let after = target
                .transfer_id()
                .map(|id| {
                    runtime
                        .block_on(self.client.transfer(id))
                        .map_err(|e| self.failure(e))
                })
                .transpose()?;
            profile.deadlines().require_running()?;
            self.ready()?;
            runtime.block_on(self.verify())?;
            if target.missing_receipt() {
                let source = Source::new(catalog.clone(), bytes)?;
                profile.confirm_original(request, &source)?;
                return Ok(sync_core::profile::RemoteDecision::Inspect);
            }
            if let Some(after) = after {
                let source = Source::new(catalog.clone(), bytes)?;
                profile.confirm_transfer(request, target, after, &source)?;
                return Ok(sync_core::profile::RemoteDecision::Inspect);
            }
        }
        let source = Source::new(catalog.clone(), bytes)?;
        profile.begin_upload_with(&source, *revision, name, *remote, request, |length| {
            let slot = open(&root, *account, request, length)?;
            match slot.borrow().load() {
                Err(Failure::Missing) => (),
                Err(error) => return Err(storage(error)),
                Ok(_) => {
                    return Err(io::Error::other(
                        "An upload session is already saved. Check the destination folder. Do not resubmit the upload.",
                    ));
                }
            }
            self.ready()?;
            Ok(move |target: sync_core::profile::upload::Creation<'_>| {
                let session = runtime
                    .block_on(
                        self.client
                            .create_upload(target.name, target.parent, target.length),
                    )
                    .map_err(io::Error::other)?;
                slot.borrow().save(&session).map_err(storage)?;
                Ok(session)
            })
        })
    }
}

pub(super) fn open_location(
    root: &std::path::Path,
    account: u64,
    request: &str,
    length: u64,
) -> io::Result<Location> {
    Location::open(root, account, request, length).map_err(storage)
}

#[derive(Default)]
pub(in crate::service) struct Wakeups<'a> {
    blocked: HashMap<String, (SystemTime, Instant)>,
    pub(super) inbox: Option<&'a Inbox>,
}

impl<'a> Wakeups<'a> {
    pub(in crate::service) fn new(inbox: &'a Inbox) -> Self {
        Self {
            inbox: Some(inbox),
            ..Default::default()
        }
    }

    pub(super) fn drive<L: Borrow<Location>>(
        &mut self,
        profile: &mut Profile,
        catalog: &sync_core::folders::Catalog,
        auth: &mut super::Auth,
        runtime: &Runtime,
        open: impl FnOnce(&Profile, &Operation) -> io::Result<L>,
    ) -> io::Result<Option<Duration>> {
        let account = catalog.account();
        if !auth.allows_upload(account) {
            return Ok(None);
        }
        let clock = || auth.transport.now();
        let user = auth.user();
        let inbox = self.inbox;
        self.next(
            profile,
            account,
            || Ok(clock()),
            |profile, op| {
                let source = Source::new(catalog.clone(), Default::default())?;
                let location = open(profile, &op)?;
                dispatch(
                    profile,
                    op,
                    &source,
                    &mut auth.client,
                    UploadIo {
                        runtime,
                        inbox,
                        catalog,
                        session: Some(&|snapshot| {
                            snapshot.account = Some(account);
                            snapshot.user.clone_from(&user);
                            super::dispatch::warn_if_limited(snapshot, auth.transport.ready());
                        }),
                    },
                    clock,
                    location.borrow(),
                )
            },
        )
    }

    pub(super) fn next(
        &mut self,
        profile: &mut Profile,
        account: u64,
        clock: impl Fn() -> io::Result<SystemTime>,
        dispatch: impl FnOnce(&mut Profile, Operation) -> io::Result<()>,
    ) -> io::Result<Option<Duration>> {
        let waiting = profile.upload_wakeups(account)?;
        let now = Instant::now();
        self.blocked.retain(|_, (_, until)| *until > now);
        let mut delay = None;
        for (id, after) in waiting {
            let wait = if let Some((previous, until)) = self.blocked.get(&id)
                && *previous == after
            {
                until.saturating_duration_since(now)
            } else {
                after.duration_since(clock()?).unwrap_or_default()
            };
            if !wait.is_zero() {
                delay = Some(wait.min(delay.unwrap_or(wait)));
                continue;
            }
            let op = profile.operation(account, &id)?;
            if let Err(error) = dispatch(profile, op) {
                eprintln!("Upload retry paused: {}", error.kind());
                self.blocked
                    .insert(id, (after, Instant::now() + Duration::from_secs(30)));
            }
            return Ok(Some(Duration::ZERO));
        }
        Ok(delay)
    }
}

fn storage(error: Failure) -> io::Error {
    match error {
        Failure::Missing => io::Error::other("Missing saved upload location."),
        Failure::Invalid => io::Error::other("Upload location does not match the saved session."),
        Failure::Unreadable => super::storage(Failure::Unavailable),
        _ => super::storage(error),
    }
}

fn dispatch(
    profile: &mut Profile,
    op: Operation,
    source: &Source,
    client: &mut Client<Https>,
    io: UploadIo<'_>,
    clock: impl Fn() -> SystemTime,
    location: &Location,
) -> io::Result<()> {
    let account = source.catalog.account();
    if account != op.directory.account {
        return Err(super::changed());
    }
    if op.upload_cleanup_pending() {
        return profile.retire_upload_location(account, &op.id, |progress| {
            location
                .remove_if(|session| progress.matches_session(session))
                .map_err(storage)
        });
    }
    let session = location.load().map_err(storage)?;
    io.step(
        profile.upload_worker(clock).with_location_cleanup(),
        source,
        &op.id,
        &session,
        MAX_CHUNK,
        client,
    )
}

impl UploadIo<'_> {
    pub(in crate::service) fn step(
        &self,
        worker: Worker<'_, impl Fn() -> SystemTime>,
        source: &Source,
        request: &str,
        session: &Upload,
        chunk: u64,
        client: &mut Client<impl Transport>,
    ) -> io::Result<()> {
        let client = RefCell::new(client);
        worker.step_with_control(
            source,
            request,
            session,
            chunk,
            |control, session| {
                let state = self
                    .wait(request, control, client.borrow_mut().upload_offset(session))
                    .map_err(io::Error::other)?;
                Ok(match state {
                    UploadState::ResumeAt(offset) => offset,
                    UploadState::ReceiptUnknown => session.length(),
                })
            },
            |control, session, offset, bytes| {
                let reply = self
                    .wait(
                        request,
                        control,
                        client.borrow_mut().append(session, offset, bytes),
                    )
                    .map_err(io::Error::other)?;
                let (offset, receipt) = match reply {
                    Append::Continue(offset) => (offset, None),
                    Append::File(id, _) => (session.length(), Some(Completion::File(id.get()))),
                    Append::Transfer(id) => (session.length(), Some(Completion::Transfer(id))),
                };
                Ok(Acknowledgment { offset, receipt })
            },
        )?;
        Ok(())
    }
}

pub(super) fn native(profile: &Profile, op: &Operation) -> io::Result<Location> {
    let Outcome::Ambiguous(file) = op.outcome else {
        return Err(io::ErrorKind::InvalidData.into());
    };
    open_location(
        profile.upload_location_root(),
        op.directory.account,
        &op.id,
        file.content.version.size,
    )
}
