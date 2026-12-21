use super::{Digest, Outcome, Profile, Receipt, RemoteDecision, Sha256, Source, io};
use putio_sdk::{ApiCode, ErrorKind, Upload};
use serde::{Deserialize, Serialize};
use std::ops::Range;

pub const MAX_CHUNK: u64 = 8 * 1024 * 1024;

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

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    source: Receipt,
    location_sha256: [u8; 32],
    lower: u64,
    upper: u64,
    phase: Phase,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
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
        let size = record.source.content.size;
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
        }
        .try_into()
    }

    pub fn source(&self) -> Receipt {
        self.0.source
    }

    pub fn phase(&self) -> Phase {
        self.0.phase
    }

    pub fn bounds(&self) -> (u64, u64) {
        (self.0.lower, self.0.upper)
    }

    fn check(&self, current: Current) -> io::Result<()> {
        if current.stopped {
            return Err(io::Error::other(
                "Sync stopped. Start explicitly to continue.",
            ));
        }
        if self.phase() != Phase::Bound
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
        mut self,
        current: Current,
        chunk: u64,
        head: impl FnOnce() -> io::Result<u64>,
        persist: impl FnOnce(Progress) -> io::Result<()>,
    ) -> io::Result<Option<Patch>> {
        self.check(current)?;
        if !(1..=MAX_CHUNK).contains(&chunk) {
            return Err(invalid());
        }
        if let Some(offset) = session_reply(head())?
            && (self.0.lower..=self.0.upper).contains(&offset)
        {
            let size = self.source().content.size;
            self.0.lower = offset;
            self.0.upper = offset + chunk.min(size - offset);
            if offset == size {
                self.0.phase = Phase::ReceiptUnknown;
            }
        } else {
            self.0.phase = Phase::Review;
        }
        persist(Self(self.0))?;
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
        let full = record.upper == record.source.content.size;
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
    /// The callback creates one session and stores its private location before
    /// returning it. An interruption leaves the original claim for inspection.
    pub fn begin_upload(
        &mut self,
        source: &Source,
        revision: u64,
        pair: &str,
        remote: u64,
        request: &str,
        create_and_store: impl FnOnce(Receipt) -> io::Result<Upload>,
    ) -> io::Result<RemoteDecision> {
        let decision = self.remote_update(source, revision, pair, remote, request)?;
        if let RemoteDecision::SubmitOnce(file) = decision {
            let mut op = self.operation(source.catalog.account(), request)?;
            let session = create_and_store(file)?;
            if session.length() != file.content.size {
                return Err(invalid());
            }
            op.upload = Some(Progress::bind(Current::new(
                file,
                Some(session.location()),
                self.runtime()?.1,
            ))?);
            self.journal.save(&op, |_| Ok(()))?;
            return Ok(RemoteDecision::Inspect);
        }
        Ok(decision)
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
        let mut op = self.operation(source.catalog.account(), request)?;
        let Outcome::Ambiguous(file) = op.outcome else {
            return Err(invalid());
        };
        let progress = op.upload.take().ok_or_else(invalid)?;
        if session.length() != file.content.size {
            return Err(invalid());
        }
        let current = |receipt| -> io::Result<Current> {
            if self
                .deadlines()
                .api()?
                .is_some_and(|at| at > std::time::SystemTime::now())
            {
                return Err(io::ErrorKind::WouldBlock.into());
            }
            Ok(Current::new(
                receipt,
                Some(session.location()),
                self.runtime()?.1,
            ))
        };
        let observed = self.capture_upload(source, request, 0, &mut [])?;
        let patch = progress.resume(
            current(observed)?,
            chunk,
            || head(session),
            |intent| {
                op.upload = Some(intent);
                self.journal.save(&op, |_| Ok(()))
            },
        )?;
        if let Some(patch) = patch {
            let (offset, end) = patch.intent.bounds();
            let mut bytes = vec![0; usize::try_from(end - offset).map_err(|_| invalid())?];
            let observed = self.capture_upload(source, request, offset, &mut bytes)?;
            let progress = patch.send(current(observed)?, |_| send(session, offset, bytes))?;
            op.upload = Some(progress);
            self.journal.save(&op, |_| Ok(()))?;
        }
        Ok(op.upload.as_ref().ok_or_else(invalid)?.phase())
    }
}

#[cfg(test)]
mod tests;
