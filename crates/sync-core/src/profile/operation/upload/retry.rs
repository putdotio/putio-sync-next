use super::*;
use crate::profile::Operation;
use putio_sdk::Cause;
use std::cell::Cell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

const LIMIT: u8 = 3;

struct RetryFailure {
    request: io::Error,
    journal: io::Error,
}

impl std::fmt::Display for RetryFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Upload failed ({:?}). Could not record retry state ({:?}). Inspect the upload.",
            self.request.kind(),
            self.journal.kind()
        )
    }
}

impl std::fmt::Debug for RetryFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(self, f)
    }
}

impl std::error::Error for RetryFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.request)
    }
}

fn record_failure(
    error: io::Error,
    record: impl FnOnce(&io::Error) -> io::Result<()>,
) -> io::Error {
    match record(&error) {
        Ok(()) => error,
        Err(journal) => io::Error::new(
            error.kind(),
            RetryFailure {
                request: error,
                journal,
            },
        ),
    }
}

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
    Cancelled {
        after: Option<SystemTime>,
    },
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

    fn cancelled(self) -> Self {
        match self {
            Self::Waiting { after, .. } => Self::Cancelled { after: Some(after) },
            Self::Ready | Self::Exhausted => Self::Cancelled { after: None },
            other => other,
        }
    }

    fn due(self, now: SystemTime, explicit: bool) -> io::Result<u8> {
        match self {
            Self::Ready => Ok(0),
            Self::Waiting { failures, after } if now >= after => Ok(failures),
            Self::Waiting { .. } => Err(io::ErrorKind::WouldBlock.into()),
            Self::Cancelled { .. } if !explicit => Err(io::ErrorKind::Interrupted.into()),
            Self::Cancelled { after: Some(after) } if now < after => {
                Err(io::ErrorKind::WouldBlock.into())
            }
            Self::Cancelled { .. } => Ok(LIMIT),
            Self::Exhausted | Self::Inspect if explicit => Ok(LIMIT),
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
                    | Io::NetworkUnreachable | Io::HostUnreachable | Io::UnexpectedEof
                    | Io::BrokenPipe | Io::ConnectionRefused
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
    pub fn upload_cleanup_pending(&self) -> bool {
        self.upload.as_ref().is_some_and(Progress::needs_cleanup)
    }

    pub(in crate::profile) fn upload_deadline(
        &self,
        api: Option<SystemTime>,
    ) -> Option<SystemTime> {
        let progress = self.upload.as_ref()?;
        if progress.needs_cleanup() {
            return Some(SystemTime::UNIX_EPOCH);
        }
        let after = match self.upload_schedule()? {
            Schedule::Waiting { after, .. } => after,
            Schedule::Ready if progress.bounds().0 > 0 => SystemTime::UNIX_EPOCH,
            _ => return None,
        };
        Some(after.max(api.unwrap_or(after)))
    }

    pub fn upload_schedule(&self) -> Option<Schedule> {
        self.upload
            .as_ref()
            .filter(|p| p.phase() == Phase::Bound)
            .map(|p| p.0.schedule)
    }
}

impl Progress {
    pub(in crate::profile::operation) fn cancel_retries(&mut self) {
        if self.0.schedule != Schedule::Exhausted {
            self.0.schedule = self.0.schedule.cancelled();
        }
    }
}

pub struct Worker<'a, Clock> {
    profile: &'a mut Profile,
    now: Clock,
    inspected: bool,
    managed_location: bool,
    cancel: Option<&'a AtomicBool>,
}

pub struct InFlight<'a> {
    profile: &'a mut Profile,
    account: u64,
    request: &'a str,
    cancelled: &'a Cell<bool>,
}

impl InFlight<'_> {
    pub fn profile(&self) -> &Profile {
        self.profile
    }

    pub fn stop(&mut self) -> io::Result<()> {
        self.profile.discard_previews();
        self.profile.stop(true)
    }

    pub fn cancel(&mut self, account: u64, request: &str) -> io::Result<()> {
        if (account, request) != (self.account, self.request) {
            return Err(invalid());
        }
        let mut op = self.profile.operation(account, request)?;
        let progress = op
            .upload
            .as_mut()
            .filter(|p| p.phase() == Phase::Bound)
            .ok_or_else(invalid)?;
        progress.0.schedule = progress.0.schedule.cancelled();
        self.profile.journal.save(&op, |_| Ok(()))?;
        self.cancelled.set(true);
        Ok(())
    }
}

impl Profile {
    /// Return continuations, retries and local cleanup in deadline order.
    pub fn upload_wakeups(&self, account: u64) -> io::Result<Vec<(String, SystemTime)>> {
        if self.runtime()?.1 {
            return Ok(Vec::new());
        }
        let mut waiting = self
            .journal
            .waiting_uploads(account, self.deadlines().api()?)?;
        waiting.sort_by_key(|(_, after)| *after);
        Ok(waiting)
    }

    pub fn upload_worker(
        &mut self,
        now: impl Fn() -> SystemTime,
    ) -> Worker<'_, impl Fn() -> SystemTime> {
        Worker {
            profile: self,
            now,
            inspected: false,
            managed_location: false,
            cancel: None,
        }
    }
}

impl<'a, Clock: Fn() -> SystemTime> Worker<'a, Clock> {
    /// Persist the obligation to remove the private location with a file receipt.
    pub fn with_location_cleanup(mut self) -> Self {
        self.managed_location = true;
        self
    }

    /// Stop future requests at the next effect boundary. Never discard a reply.
    pub fn cancellable(mut self, flag: &'a AtomicBool) -> Self {
        self.cancel = Some(flag);
        self
    }

    /// Allow one explicit attempt on a held session. Only acknowledged
    /// progress restores the automatic budget. Deadlines still apply.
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
        self.step_with_control(
            source,
            request,
            session,
            chunk,
            |_, upload| head(upload),
            |_, upload, offset, bytes| send(upload, offset, bytes),
        )
    }

    /// Service controls while a request is outstanding. Finish the request and
    /// return its original reply even when Stop or Cancel has been acknowledged.
    pub fn step_with_control(
        self,
        source: &Source,
        request: &str,
        session: &Upload,
        chunk: u64,
        head: impl FnOnce(InFlight<'_>, &Upload) -> io::Result<u64>,
        send: impl FnOnce(InFlight<'_>, &Upload, u64, Vec<u8>) -> io::Result<Acknowledgment>,
    ) -> io::Result<Phase> {
        let profile = self.profile;
        let interrupted = Cell::new(false);
        let mut op = profile.operation(source.catalog.account(), request)?;
        let Outcome::Ambiguous(file) = op.outcome else {
            return Err(invalid());
        };
        let mut progress = op.upload.take().ok_or_else(invalid)?;
        if session.length() != file.content.size || !(1..=MAX_CHUNK).contains(&chunk) {
            return Err(invalid());
        }
        let cancelled =
            || interrupted.get() || self.cancel.is_some_and(|flag| flag.load(Ordering::Acquire));
        let mut save = |profile: &Profile, mut p: Progress, schedule| {
            p.0.schedule = schedule;
            op.upload = Some(p);
            profile.journal.save(&op, |_| Ok(()))
        };
        if cancelled() && progress.phase() == Phase::Bound {
            let schedule = progress.0.schedule.cancelled();
            save(profile, progress, schedule)?;
            return Err(io::ErrorKind::Interrupted.into());
        }
        let failures = progress.0.schedule.due((self.now)(), self.inspected)?;
        progress.0.schedule = Schedule::Ready;
        let current = |profile: &Profile, receipt| -> io::Result<Current> {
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
        progress.check(current(profile, observed)?)?;
        let start = (self.now)();
        let reserved = Schedule::reserve(failures, start)?;
        save(profile, progress.clone(), reserved)?;
        let failed = |profile: &Profile, error: &io::Error| {
            if let Some(rate) = sdk_error(error).and_then(|e| e.rate_limit) {
                profile.deadlines().record_api(rate.retry_at)?;
            }
            let next = reserved.failed(
                error,
                (self.now)().duration_since(start).unwrap_or_default(),
                profile.deadlines().api()?,
            )?;
            Ok::<_, io::Error>(if cancelled() { next.cancelled() } else { next })
        };
        progress.check(current(profile, observed)?)?;
        if cancelled() {
            save(profile, progress, reserved.cancelled())?;
            return Err(io::ErrorKind::Interrupted.into());
        }
        let control = InFlight {
            profile,
            account: source.catalog.account(),
            request,
            cancelled: &interrupted,
        };
        let offset = match session_reply(head(control, session)) {
            Err(error) => {
                return Err(record_failure(error, |error| {
                    save(profile, progress, failed(profile, error)?)
                }));
            }
            Ok(offset) => offset,
        };
        let paused = cancelled() || profile.runtime()?.1;
        let patch = progress.probed(if paused { 0 } else { chunk }, offset, |intent| {
            let schedule = if intent.phase() == Phase::Bound {
                if cancelled() {
                    reserved.cancelled()
                } else {
                    reserved
                }
            } else {
                Schedule::Ready
            };
            save(profile, intent, schedule)
        })?;
        if let Some(patch) = patch {
            if paused {
                return Err(io::ErrorKind::Interrupted.into());
            }
            let (offset, end) = patch.intent.bounds();
            let mut bytes = vec![0; usize::try_from(end - offset).map_err(|_| invalid())?];
            let observed = match profile.capture_upload(source, request, offset, &mut bytes) {
                Ok(observed) => observed,
                Err(error) => {
                    return Err(record_failure(error, |_| {
                        save(profile, patch.intent, Schedule::Inspect)
                    }));
                }
            };
            let intent = patch.intent.clone();
            let checked = current(profile, observed);
            if cancelled() {
                save(profile, intent, reserved.cancelled())?;
                return Err(io::ErrorKind::Interrupted.into());
            }
            let result = patch.send(checked?, |_| {
                let control = InFlight {
                    profile,
                    account: source.catalog.account(),
                    request,
                    cancelled: &interrupted,
                };
                send(control, session, offset, bytes)
            });
            match result {
                Ok(progress) if cancelled() && progress.phase() == Phase::Bound => {
                    save(profile, progress, Schedule::Ready.cancelled())?;
                    return Err(io::ErrorKind::Interrupted.into());
                }
                Ok(mut progress) => {
                    progress.0.cleanup_pending = self.managed_location
                        && matches!(progress.phase(), Phase::Confirmed(Completion::File(_)));
                    save(profile, progress, Schedule::Ready)?;
                }
                Err(error) => {
                    return Err(record_failure(error, |error| {
                        save(profile, intent, failed(profile, error)?)
                    }));
                }
            }
        }
        Ok(op.upload.as_ref().ok_or_else(invalid)?.phase())
    }
}

#[test]
fn retry_record_failure_retains_the_cause_without_printing_private_details() {
    let error = record_failure(
        io::Error::new(io::ErrorKind::TimedOut, "private session"),
        |_| Err(io::Error::new(io::ErrorKind::StorageFull, "private path")),
    );
    assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    assert!(!format!("{error:?} {error}").contains("private"));
    let failure = error.downcast::<RetryFailure>().unwrap();
    assert_eq!(failure.request.to_string(), "private session");
    assert_eq!(failure.journal.kind(), io::ErrorKind::StorageFull);
}
