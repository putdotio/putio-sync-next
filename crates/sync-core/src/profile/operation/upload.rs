use super::{Operation, Outcome, Profile, Receipt, RemoteDecision, Sha256, Source, io};
use putio_sdk::{ApiCode, ErrorKind, Transfer, TransferStatus, Upload};
use serde::{Deserialize, Serialize};
use sha2::Digest as _;
use std::ops::Range;
use std::time::SystemTime;

mod retry;
pub use retry::{InFlight, Schedule, Worker};

pub const MAX_CHUNK: u64 = 8 * 1024 * 1024;

pub struct Readback {
    pub id: putio_sdk::FileId,
    pub parent: putio_sdk::FileId,
    pub name: String,
    pub length: u64,
    evidence: Evidence,
}

enum Evidence {
    Original,
    File,
    Transfer(Transfer),
}

impl Readback {
    pub fn transfer_id(&self) -> Option<u64> {
        match &self.evidence {
            Evidence::Transfer(transfer) => Some(transfer.id),
            _ => None,
        }
    }

    pub fn missing_receipt(&self) -> bool {
        matches!(self.evidence, Evidence::Original)
    }
}

pub struct Creation<'a> {
    pub name: &'a str,
    pub parent: putio_sdk::FileId,
    pub length: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum Completion {
    File(u64),
    Transfer(u64),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum Phase {
    Bound,
    Review,
    ReceiptUnknown,
    Confirmed(Completion),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    source: Receipt,
    location_sha256: [u8; 32],
    lower: u64,
    upper: u64,
    phase: Phase,
    #[serde(default, skip_serializing_if = "Schedule::ready")]
    schedule: Schedule,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    cleanup_pending: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    transfer_failed: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "Record")]
pub struct Progress(Record);

pub struct Current {
    source: Receipt,
    location: Option<[u8; 32]>,
    stopped: bool,
}

pub struct Patch {
    intent: Progress,
}

pub struct Acknowledgment {
    pub offset: u64,
    pub receipt: Option<Completion>,
}

fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "Inspect the upload. Its source, session or progress could not be verified.",
    )
}

fn sdk_error(mut error: &io::Error) -> Option<&putio_sdk::Error> {
    loop {
        let inner = error.get_ref()?;
        if let Some(reply) = inner.downcast_ref::<putio_sdk::Error>() {
            return Some(reply);
        }
        error = inner.downcast_ref::<io::Error>()?;
    }
}

fn session_reply<T>(result: io::Result<T>) -> io::Result<Option<T>> {
    match result {
        Ok(reply) => Ok(Some(reply)),
        Err(error) => match sdk_error(&error) {
            Some(putio_sdk::Error {
                kind: ErrorKind::Api,
                code: Some(ApiCode::UploadMissing),
                status: Some(404 | 410),
                ..
            }) => Ok(None),
            _ => Err(error),
        },
    }
}

impl Current {
    pub fn new(source: Receipt, location: Option<&str>, stopped: bool) -> Self {
        Self {
            source,
            location: location
                .filter(|value| !value.trim().is_empty())
                .map(|value| Sha256::digest(value.as_bytes()).into()),
            stopped,
        }
    }

    fn location(&self) -> io::Result<[u8; 32]> {
        self.location.ok_or_else(invalid)
    }
}

impl TryFrom<Record> for Progress {
    type Error = io::Error;

    fn try_from(record: Record) -> io::Result<Self> {
        let size = record.source.content.version.size;
        let full = record.lower == size;
        let valid_phase = match record.phase {
            Phase::Bound | Phase::Review => !full || size == 0,
            Phase::ReceiptUnknown => full,
            Phase::Confirmed(Completion::File(id) | Completion::Transfer(id)) => {
                full && size > 0 && id > 0 && i64::try_from(id).is_ok()
            }
        };
        if i64::try_from(size).is_err()
            || record.lower > record.upper
            || record.upper > size
            || record.upper - record.lower > MAX_CHUNK
            || !valid_phase
            || !record.schedule.valid(record.phase)
            || (record.transfer_failed
                && !matches!(record.phase, Phase::Confirmed(Completion::Transfer(_))))
            || (record.cleanup_pending
                && !matches!(record.phase, Phase::Confirmed(Completion::File(_))))
        {
            return Err(invalid());
        }
        Ok(Self(record))
    }
}

impl Progress {
    /// Bind only the fresh SubmitOnce response after saving its location in the vault.
    pub fn bind(current: Current) -> io::Result<Self> {
        Record {
            source: current.source,
            location_sha256: current.location()?,
            lower: 0,
            upper: 0,
            phase: Phase::Bound,
            schedule: Schedule::Ready,
            cleanup_pending: false,
            transfer_failed: false,
        }
        .try_into()
    }

    pub fn source(&self) -> Receipt {
        self.0.source
    }

    pub fn phase(&self) -> Phase {
        self.0.phase
    }

    pub(super) fn transfer_failed(&self) -> bool {
        self.0.transfer_failed
    }

    pub fn bounds(&self) -> (u64, u64) {
        (self.0.lower, self.0.upper)
    }

    pub fn matches_session(&self, session: &Upload) -> bool {
        self.source().content.version.size == session.length()
            && self.0.location_sha256
                == <[u8; 32]>::from(Sha256::digest(session.location().as_bytes()))
    }

    fn needs_cleanup(&self) -> bool {
        self.0.cleanup_pending
    }

    fn check(&self, current: Current) -> io::Result<()> {
        if current.stopped {
            return Err(io::Error::other(
                "Sync stopped. Start explicitly to continue.",
            ));
        }
        if !self.0.schedule.ready()
            || self.phase() != Phase::Bound
            || self.source() != current.source
            || self.0.location_sha256 != current.location()?
        {
            return Err(invalid());
        }
        Ok(())
    }

    /// Use a fresh length-checked HEAD for this session. Persist under the profile
    /// owner's exclusive claim. Reload the journal after any uncertain write.
    pub fn resume(
        self,
        current: Current,
        chunk: u64,
        head: impl FnOnce() -> io::Result<u64>,
        persist: impl FnOnce(Progress) -> io::Result<()>,
    ) -> io::Result<Option<Patch>> {
        self.check(current)?;
        if !(1..=MAX_CHUNK).contains(&chunk) {
            return Err(invalid());
        }
        self.probed(Some(chunk), session_reply(head())?, persist)
    }

    fn probed(
        mut self,
        chunk: Option<u64>,
        offset: Option<u64>,
        persist: impl FnOnce(Progress) -> io::Result<()>,
    ) -> io::Result<Option<Patch>> {
        if let Some(offset) = offset
            && (self.0.lower..=self.0.upper).contains(&offset)
        {
            let size = self.source().content.version.size;
            self.0.lower = offset;
            if let Some(chunk) = chunk {
                self.0.upper = offset + chunk.min(size - offset);
            }
            if offset == size {
                self.0.phase = Phase::ReceiptUnknown;
            }
        } else {
            self.0.phase = Phase::Review;
        }
        persist(Self(self.0))?;
        if chunk.is_none() && self.phase() == Phase::Bound {
            return Err(io::ErrorKind::Interrupted.into());
        }
        Ok((self.phase() == Phase::Bound).then_some(Patch { intent: self }))
    }
}

impl Patch {
    /// Recheck immediately before sending. Save the returned progress. A lost
    /// reply leaves the persisted interval intact for the next HEAD.
    pub fn send(
        self,
        current: Current,
        send: impl FnOnce(Range<u64>) -> io::Result<Acknowledgment>,
    ) -> io::Result<Progress> {
        self.intent.check(current)?;
        let mut record = self.intent.0;
        let full = record.upper == record.source.content.version.size;
        if let Some(reply) = session_reply(send(record.lower..record.upper))?
            && reply.offset == record.upper
            && (full || reply.receipt.is_none())
        {
            record.lower = record.upper;
            if full {
                record.phase = reply
                    .receipt
                    .map_or(Phase::ReceiptUnknown, Phase::Confirmed);
            }
        } else {
            record.phase = Phase::Review;
        }
        record.try_into()
    }
}

impl Profile {
    fn record_transfer_failure(&self, previous: Operation) -> io::Result<()> {
        let mut op = previous.clone();
        let progress = op.upload.as_mut().ok_or_else(invalid)?;
        if progress.transfer_failed() {
            return Ok(());
        }
        progress.0.transfer_failed = true;
        self.journal.save_readback(&previous, &op)
    }

    /// Without a completion receipt, only the original file can qualify for readback.
    pub fn upload_readback(
        &self,
        catalog: &crate::folders::Catalog,
        revision: u64,
        pair: &str,
        remote: u64,
        request: &str,
        resolve: impl FnOnce(u64) -> io::Result<Transfer>,
    ) -> io::Result<Option<Readback>> {
        let Some(op) = self.journal.get(request)? else {
            return Ok(None);
        };
        let receipt = match op.upload.as_ref().map(Progress::phase) {
            Some(Phase::ReceiptUnknown) if op.content.size > 0 => None,
            Some(Phase::Confirmed(receipt)) => Some(receipt),
            _ => return Ok(None),
        };
        if !matches!(op.outcome, Outcome::Ambiguous(_))
            || op.upload_cleanup_pending()
            || op.directory.account != catalog.account()
            || op.directory.pair != pair
            || op.original_id() != remote
            || revision != self.revision
            || op.revision != revision
            || op.content.size > MAX_CHUNK
        {
            return Ok(None);
        }
        self.running()?;
        let poll = self.poll(catalog, pair)?;
        op.check(&poll)?;
        if poll.mode != crate::folders::Mode::TwoWay
            || poll.baseline.names.get(remote) != Some(&op.mapping)
            || !self.can_reconcile_upload(&op, remote)?
        {
            return Ok(None);
        }
        let (id, evidence) = match receipt {
            None => (remote, Evidence::Original),
            Some(Completion::File(id)) => (id, Evidence::File),
            Some(Completion::Transfer(expected)) => {
                let transfer = resolve(expected)?;
                self.running()?;
                if transfer.id == expected && transfer.status == TransferStatus::Failed {
                    let op = self.operation(catalog.account(), request)?;
                    if op.confirmed_transfer() != Some(expected)
                        || !self.can_reconcile_upload(&op, remote)?
                    {
                        return Ok(None);
                    }
                    self.record_transfer_failure(op)?;
                    return Ok(None);
                }
                let Some(file) = transfer.file else {
                    return Ok(None);
                };
                if transfer.id != expected || transfer.status != TransferStatus::Completed {
                    return Ok(None);
                }
                (file.get(), Evidence::Transfer(transfer))
            }
        };
        if !catalog.unique_file(id, op.directory.parent, &op.mapping.remote, remote)
            || catalog
                .version(id)
                .is_some_and(|content| content != op.content)
            || (id != remote && !self.journal.can_reconcile_upload(&op, id)?)
        {
            return Ok(None);
        }
        Ok(Some(Readback {
            id: putio_sdk::FileId::new(id),
            parent: putio_sdk::FileId::new(op.directory.parent),
            name: op.mapping.remote,
            length: op.content.size,
            evidence,
        }))
    }

    /// Save a file receipt only after rechecking the original ID, ownership and complete bytes.
    pub fn confirm_original(&mut self, request: &str, source: &Source) -> io::Result<()> {
        self.running()?;
        let op = self.operation(source.catalog.account(), request)?;
        let id = op.mapping.id;
        if op.upload.as_ref().map(Progress::phase) != Some(Phase::ReceiptUnknown)
            || op.revision != self.revision
            || !matches!(op.outcome, Outcome::Ambiguous(_))
            || !(1..=MAX_CHUNK).contains(&op.content.size)
        {
            return Err(invalid());
        }
        let poll = self.poll(&source.catalog, &op.directory.pair)?;
        op.check(&poll)?;
        if !self.can_reconcile_upload(&op, id)? {
            return Ok(());
        }
        self.save_file_receipt(op, id, source, &poll)
    }

    /// A transfer must still identify the same completed file after reading its bytes.
    /// Save the file receipt before allowing private cleanup or baseline reconciliation.
    pub fn confirm_transfer(
        &mut self,
        request: &str,
        target: Readback,
        after: Transfer,
        source: &Source,
    ) -> io::Result<()> {
        if target.transfer_id() != Some(after.id) {
            return Ok(());
        }
        self.running()?;
        let op = self.operation(source.catalog.account(), request)?;
        let phase = Phase::Confirmed(Completion::Transfer(after.id));
        if op.upload.as_ref().map(Progress::phase) != Some(phase)
            || op.revision != self.revision
            || !matches!(op.outcome, Outcome::Ambiguous(_))
        {
            return Err(invalid());
        }
        let poll = self.poll(&source.catalog, &op.directory.pair)?;
        op.check(&poll)?;
        let id = target.id.get();
        if !self.can_reconcile_upload(&op, id)? {
            return Ok(());
        }
        if after.status == TransferStatus::Failed {
            return self.record_transfer_failure(op);
        }
        if !matches!(&target.evidence, Evidence::Transfer(before) if before == &after)
            || after.file != Some(target.id)
        {
            return Ok(());
        }
        self.save_file_receipt(op, id, source, &poll)
    }

    fn save_file_receipt(
        &self,
        previous: Operation,
        id: u64,
        source: &Source,
        poll: &super::Poll,
    ) -> io::Result<()> {
        let mut op = previous.clone();
        let progress = op.upload.as_mut().ok_or_else(invalid)?;
        progress.0.phase = Phase::Confirmed(Completion::File(id));
        progress.0.transfer_failed = false;
        if poll.baseline.names.get(op.mapping.id) != Some(&op.mapping)
            || op.upload_target(source, poll) != Some(id)
        {
            return Ok(());
        }
        op.upload.as_mut().ok_or_else(invalid)?.0.cleanup_pending = true;
        self.journal.save_readback(&previous, &op)
    }

    /// Retire only a durably confirmed file session. The callback must verify
    /// the binding and tolerate absence after an interrupted cleanup.
    pub fn retire_upload_location(
        &mut self,
        account: u64,
        request: &str,
        remove: impl FnOnce(&Progress) -> io::Result<()>,
    ) -> io::Result<()> {
        self.running()?;
        let previous = self.operation(account, request)?;
        let mut op = previous.clone();
        let progress = op
            .upload
            .as_mut()
            .filter(|p| p.needs_cleanup())
            .ok_or_else(invalid)?;
        remove(progress)?;
        progress.0.cleanup_pending = false;
        self.journal.save_readback(&previous, &op)
    }

    pub fn upload_location_root(&self) -> &std::path::Path {
        &self.root
    }

    /// The callback creates one session and stores its private location before
    /// returning it. An interruption leaves the original claim for inspection.
    pub fn begin_upload(
        &mut self,
        source: &Source,
        revision: u64,
        pair: &str,
        remote: u64,
        request: &str,
        create_and_store: impl FnOnce(Creation<'_>) -> io::Result<Upload>,
    ) -> io::Result<RemoteDecision> {
        self.begin_upload_with(source, revision, pair, remote, request, |_| {
            Ok(create_and_store)
        })
    }

    /// Check private storage before reserving a new request. Only the returned
    /// callback may submit an upload, after the journal has saved the claim.
    pub fn begin_upload_with<F>(
        &mut self,
        source: &Source,
        revision: u64,
        pair: &str,
        remote: u64,
        request: &str,
        prepare: impl FnOnce(u64) -> io::Result<F>,
    ) -> io::Result<RemoteDecision>
    where
        F: FnOnce(Creation<'_>) -> io::Result<Upload>,
    {
        let decision = self.reserve_remote(source, revision, pair, remote, request, |file| {
            Ok((file, prepare(file.content.version.size)?))
        })?;
        match decision {
            RemoteDecision::Inspect => Ok(RemoteDecision::Inspect),
            RemoteDecision::Recovered => Ok(RemoteDecision::Recovered),
            RemoteDecision::SubmitOnce((file, create_and_store)) => {
                let mut op = self.operation(source.catalog.account(), request)?;
                let session = create_and_store(Creation {
                    name: &op.mapping.remote,
                    parent: putio_sdk::FileId::new(op.directory.parent),
                    length: file.content.version.size,
                })?;
                if session.length() != file.content.version.size {
                    return Err(invalid());
                }
                op.upload = Some(Progress::bind(Current::new(
                    file,
                    Some(session.location()),
                    self.runtime()?.1,
                ))?);
                self.journal.save(&op, |_| Ok(()))?;
                Ok(RemoteDecision::Inspect)
            }
        }
    }

    /// Probe one bound session and send at most one verified chunk. Preserve the
    /// typed SDK error inside `io::Error` so a missing session stops for review
    /// without acknowledging any bytes. A lost reply requires another probe.
    pub fn resume_upload(
        &mut self,
        source: &Source,
        request: &str,
        session: &Upload,
        chunk: u64,
        head: impl FnOnce(&Upload) -> io::Result<u64>,
        send: impl FnOnce(&Upload, u64, Vec<u8>) -> io::Result<Acknowledgment>,
    ) -> io::Result<Phase> {
        self.upload_worker(SystemTime::now)
            .step(source, request, session, chunk, head, send)
    }
}

#[cfg(test)]
mod tests;
