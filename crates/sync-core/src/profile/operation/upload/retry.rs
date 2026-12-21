use super::*;
use crate::profile::Operation;
use putio_sdk::Cause;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

const LIMIT: u8 = 3;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum Schedule {
    #[default]
    Ready,
    Waiting {
        failures: u8,
        after: SystemTime,
    },
    Exhausted,
    Cancelled,
    Inspect,
}

impl Schedule {
    pub(super) fn ready(&self) -> bool {
        *self == Self::Ready
    }

    pub(super) fn valid(self, phase: Phase) -> bool {
        self.ready()
            || phase == Phase::Bound
                && match self {
                    Self::Waiting { failures, .. } => (1..=LIMIT).contains(&failures),
                    _ => true,
                }
    }

    fn due(self, now: SystemTime) -> io::Result<u8> {
        match self {
            Self::Ready => Ok(0),
            Self::Waiting { failures, after } if now >= after => Ok(failures),
            Self::Waiting { .. } => Err(io::ErrorKind::WouldBlock.into()),
            Self::Cancelled => Err(io::ErrorKind::Interrupted.into()),
            Self::Exhausted | Self::Inspect => Err(invalid()),
        }
    }

    fn reserve(failures: u8, now: SystemTime) -> io::Result<Self> {
        if failures >= LIMIT {
            return Ok(Self::Exhausted);
        }
        let base = 1000_u64 << failures;
        let jitter = getrandom::u64()
            .map_err(|_| io::Error::other("Cannot schedule upload retry."))?
            % (base / 2);
        let after = now
            .checked_add(Duration::from_millis(base + jitter))
            .ok_or_else(invalid)?;
        Ok(Self::Waiting {
            failures: failures + 1,
            after,
        })
    }

    fn failed(
        self,
        error: &io::Error,
        elapsed: Duration,
        limit: Option<SystemTime>,
    ) -> io::Result<Self> {
        let Some(reply) = sdk_error(error) else {
            return Ok(Self::Inspect);
        };
        use io::ErrorKind as Io;
        let transient = match reply.kind {
            ErrorKind::Transport => matches!(&reply.cause, Some(Cause::Transport(e)) if matches!(
                e.kind(), Io::ConnectionAborted | Io::ConnectionReset | Io::TimedOut
                    | Io::NetworkUnreachable | Io::HostUnreachable
            )),
            ErrorKind::Api => matches!(reply.status, Some(408 | 502 | 503 | 504)),
            ErrorKind::RateLimited => reply.rate_limit.is_some(),
            _ => false,
        };
        if !transient {
            return Ok(Self::Inspect);
        }
        let Self::Waiting { failures, after } = self else {
            return Ok(self);
        };
        let after = after.checked_add(elapsed).ok_or_else(invalid)?;
        let minimum = limit.max(reply.rate_limit.map(|rate| rate.retry_at));
        Ok(Self::Waiting {
            failures,
            after: after.max(minimum.unwrap_or(after)),
        })
    }
}

impl Operation {
    pub fn upload_schedule(&self) -> Option<Schedule> {
        self.upload
            .as_ref()
            .filter(|p| p.phase() == Phase::Bound)
            .map(|p| p.0.schedule)
    }
}

impl Progress {
    pub(in crate::profile::operation) fn cancel_retries(&mut self) {
        self.0.schedule = Schedule::Cancelled;
    }
}

pub struct Worker<'a, Clock> {
    profile: &'a mut Profile,
    now: Clock,
    inspected: bool,
    cancel: Option<&'a AtomicBool>,
}

impl Profile {
    pub fn upload_worker(
        &mut self,
        now: impl Fn() -> SystemTime,
    ) -> Worker<'_, impl Fn() -> SystemTime> {
        Worker {
            profile: self,
            now,
            inspected: false,
            cancel: None,
        }
    }
}

impl<'a, Clock: Fn() -> SystemTime> Worker<'a, Clock> {
    /// Stop future requests at the next effect boundary. Never discard a reply.
    pub fn cancellable(mut self, flag: &'a AtomicBool) -> Self {
        self.cancel = Some(flag);
        self
    }

    /// Allow one explicit probe after a non-transient failure.
    pub fn after_inspection(mut self) -> Self {
        self.inspected = true;
        self
    }

    /// Run one due HEAD and at most one PATCH. A crash consumes the reserved
    /// attempt. Acknowledged progress resets the budget for the next chunk.
    pub fn step(
        self,
        source: &Source,
        request: &str,
        session: &Upload,
        chunk: u64,
        head: impl FnOnce(&Upload) -> io::Result<u64>,
        send: impl FnOnce(&Upload, u64, Vec<u8>) -> io::Result<Acknowledgment>,
    ) -> io::Result<Phase> {
        let profile = &*self.profile;
        let mut op = profile.operation(source.catalog.account(), request)?;
        let Outcome::Ambiguous(file) = op.outcome else {
            return Err(invalid());
        };
        let mut progress = op.upload.take().ok_or_else(invalid)?;
        if session.length() != file.content.size || !(1..=MAX_CHUNK).contains(&chunk) {
            return Err(invalid());
        }
        let cancelled = || self.cancel.is_some_and(|flag| flag.load(Ordering::Acquire));
        let mut save = |mut p: Progress, schedule| {
            p.0.schedule = schedule;
            op.upload = Some(p);
            profile.journal.save(&op, |_| Ok(()))
        };
        if cancelled() && progress.phase() == Phase::Bound {
            save(progress, Schedule::Cancelled)?;
            return Err(io::ErrorKind::Interrupted.into());
        }
        let failures = match progress.0.schedule {
            Schedule::Inspect if self.inspected => 0,
            schedule => schedule.due((self.now)())?,
        };
        progress.0.schedule = Schedule::Ready;
        let current = |receipt| -> io::Result<Current> {
            if profile
                .deadlines()
                .api()?
                .is_some_and(|at| at > (self.now)())
            {
                return Err(io::ErrorKind::WouldBlock.into());
            }
            Ok(Current::new(
                receipt,
                Some(session.location()),
                profile.runtime()?.1,
            ))
        };
        let observed = profile.capture_upload(source, request, 0, &mut [])?;
        progress.check(current(observed)?)?;
        let start = (self.now)();
        let reserved = Schedule::reserve(failures, start)?;
        save(progress.clone(), reserved)?;
        let failed = |error: &io::Error| {
            if cancelled() {
                return Ok(Schedule::Cancelled);
            }
            reserved.failed(
                error,
                (self.now)().duration_since(start).unwrap_or_default(),
                profile.deadlines().api()?,
            )
        };
        progress.check(current(observed)?)?;
        if cancelled() {
            save(progress, Schedule::Cancelled)?;
            return Err(io::ErrorKind::Interrupted.into());
        }
        let offset = match session_reply(head(session)) {
            Err(error) => {
                save(progress, failed(&error)?)?;
                return Err(error);
            }
            Ok(offset) => offset,
        };
        let patch = progress.probed(chunk, offset, |intent| {
            let schedule = if intent.phase() == Phase::Bound {
                reserved
            } else {
                Schedule::Ready
            };
            save(intent, schedule)
        })?;
        if let Some(patch) = patch {
            let (offset, end) = patch.intent.bounds();
            let mut bytes = vec![0; usize::try_from(end - offset).map_err(|_| invalid())?];
            let observed = match profile.capture_upload(source, request, offset, &mut bytes) {
                Ok(observed) => observed,
                Err(error) => {
                    save(patch.intent, Schedule::Inspect)?;
                    return Err(error);
                }
            };
            let intent = patch.intent.clone();
            let checked = current(observed);
            if cancelled() {
                save(intent, Schedule::Cancelled)?;
                return Err(io::ErrorKind::Interrupted.into());
            }
            let result = patch.send(checked?, |_| send(session, offset, bytes));
            match result {
                Ok(progress) if cancelled() && progress.phase() == Phase::Bound => {
                    save(progress, Schedule::Cancelled)?;
                    return Err(io::ErrorKind::Interrupted.into());
                }
                Ok(progress) => save(progress, Schedule::Ready)?,
                Err(error) => {
                    save(intent, failed(&error)?)?;
                    return Err(error);
                }
            }
        }
        Ok(op.upload.as_ref().ok_or_else(invalid)?.phase())
    }
}
