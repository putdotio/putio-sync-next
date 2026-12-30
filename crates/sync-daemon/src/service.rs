use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::io;
use std::os::unix::fs::FileTypeExt;
use std::os::unix::net::UnixListener;
use std::path::Path;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::{Duration, Instant, SystemTime};
use std::{env, fs};
#[cfg(feature = "fixture")]
use sync_client::request;
#[cfg(test)]
use sync_client::respond;
use sync_client::{
    Command, LaunchGuardFile, Responder, SOCKET, Snapshot, check_profile, clear_launch_file,
    clear_stale_launch_file, received, wire,
};
use sync_core::folders::Catalog;
use sync_core::profile::upload::InFlight;
use sync_core::profile::{Deadlines, Profile, ProfilePin, SavePhase, check_pin};

const READERS: usize = 32;
const BEAT: Duration = Duration::from_secs(5);

// Only the Add request that owns the listing can send its counts.
tokio::task_local! {
    static LISTING: Cell<Option<(usize, usize)>>;
}

mod auth;
pub use auth::{Events, Network, client, client_for};
mod background;
mod downloads;
pub use downloads::Schedule;
mod folders;
mod pace;
mod problems;
#[cfg(feature = "fixture")]
mod recovery;
mod settings;
#[cfg(test)]
mod tests;

const USAGE: &str = "Use sync-daemon PROFILE [--token-stdin | --background | --is-stopped | --set-stopped | --clear-stopped | --mark-stopped | --verify-owner | --step].";

/// Serve the profile named in the arguments until the process ends or a client ends it.
/// The HTTPS policy overrides conflicting settings on [`Network::client`].
pub fn run(network: Network) -> io::Result<()> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    let [directory, flags @ ..] = args.as_slice() else {
        return Err(io::Error::other(USAGE));
    };
    let root = Path::new(directory);
    match flags {
        [] => open(root, network, Mode::Plain),
        [flag] if flag == "--token-stdin" => open(root, network, Mode::Token),
        [flag] => background::run(root, flag, network),
        _ => Err(io::Error::other(USAGE)),
    }
}

enum Mode {
    Plain,
    /// One API token comes from the standard input.
    Token,
    Background {
        log: background::Log,
        pin: Option<ProfilePin>,
        guard: Option<LaunchGuardFile>,
    },
    /// Change the saved state for a client while Sync is stopped, without a listener and without a
    /// request to put.io.
    Step,
}

fn guard_mismatch(root: &Path, pin: Option<ProfilePin>, guard: Option<LaunchGuardFile>) -> bool {
    let (Some(pin), Some(guard)) = (pin, guard) else {
        return false;
    };
    if check_pin(root, pin).is_ok() {
        return false;
    }
    let _ = clear_launch_file(root, guard);
    true
}

fn open(root: &Path, network: Network, mode: Mode) -> io::Result<()> {
    check_profile(root)?;
    #[cfg(feature = "fixture")]
    if env::var_os("FIXTURE_SUPERVISED").is_some() {
        std::thread::spawn(|| {
            let _ = std::io::Read::read(&mut std::io::stdin(), &mut [0]);
            std::process::exit(0);
        });
    }
    let (background, headless, pin, guard) = match &mode {
        Mode::Background { pin, guard, .. } => (true, false, *pin, *guard),
        Mode::Token => (false, true, None, None),
        _ => (false, false, None, None),
    };
    let ready = match prepare(root, network, headless, pin) {
        Err(error) if background => {
            if guard_mismatch(root, pin, guard) {
                return Ok(());
            }
            return background::refused(root, error);
        }
        ready => ready?,
    };
    let Ready {
        profile,
        owner,
        runtime,
        schedule,
    } = ready;
    if background && profile.runtime()?.1 {
        eprintln!("{}", background::ENDS);
        if let Some(guard) = guard {
            let _ = clear_stale_launch_file(root, guard);
        }
        return Ok(());
    }
    let log = match mode {
        Mode::Step => return step(root, profile, owner, &runtime),
        Mode::Background { log, .. } => Some(log),
        Mode::Plain | Mode::Token => None,
    };
    if let Some(pin) = pin
        && let Err(error) = check_pin(root, pin)
    {
        if guard_mismatch(root, Some(pin), guard) {
            return Ok(());
        }
        return Err(error);
    }
    let listener = match listen(root) {
        Err(error) if log.is_some() => {
            if guard_mismatch(root, pin, guard) {
                return Ok(());
            }
            return background::refused(root, error);
        }
        listener => listener?,
    };
    if let Some(pin) = pin
        && let Err(error) = check_pin(root, pin)
    {
        if guard_mismatch(root, Some(pin), guard) {
            return Ok(());
        }
        return Err(error);
    }
    if let Some(guard) = guard {
        let _ = clear_stale_launch_file(root, guard);
    }
    if log.is_some() {
        eprintln!("Sync starts.");
    }
    serve(root, listener, profile, owner, runtime, schedule, log)
}

struct Ready {
    profile: Profile,
    owner: auth::Owner,
    runtime: tokio::runtime::Runtime,
    schedule: Option<Schedule>,
}

fn prepare(
    root: &Path,
    network: Network,
    headless: bool,
    pin: Option<ProfilePin>,
) -> io::Result<Ready> {
    #[cfg(feature = "fixture")]
    let profile = match pin {
        Some(pin) => Profile::open_with_pinned(root, pin, |phase| recovery::barrier(root, phase))
            .inspect_err(|_| eprintln!("Opening fixture profile failed."))?,
        None => Profile::open_with(root, |phase| recovery::barrier(root, phase))
            .inspect_err(|_| eprintln!("Opening fixture profile failed."))?,
    };
    #[cfg(not(feature = "fixture"))]
    let profile = background::outlast(root, std::thread::sleep, || match pin {
        Some(pin) => Profile::open_pinned(root, pin),
        None => Profile::open(root),
    })?;
    if let Some(pin) = pin {
        check_pin(root, pin)?;
    }
    #[cfg(feature = "fixture")]
    let catalog = {
        sync_testkit::connect_fixture(root)
            .inspect_err(|_| eprintln!("Validating fixture connection failed."))?;
        Some(folders::fixture()?)
    };
    #[cfg(not(feature = "fixture"))]
    let catalog = None;
    let profile = profile
        .with_clock(network.clock)
        .with_limits(network.limits);
    let schedule = network.downloads;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()?;
    let owner = auth::Owner::open(root, headless, catalog, &profile, network)?;
    Ok(Ready {
        profile,
        owner,
        runtime,
        schedule,
    })
}

fn listen(root: &Path) -> io::Result<UnixListener> {
    let socket = root.join(SOCKET);
    match fs::symlink_metadata(&socket) {
        Ok(meta) if meta.file_type().is_socket() => fs::remove_file(&socket)?,
        Ok(_) => return Err(background::taken(root, SOCKET)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => (),
        Err(error) => return Err(error),
    }
    UnixListener::bind(socket)
}

/// Answer the commands on the standard input until the client closes it.
fn step(
    root: &Path,
    mut profile: Profile,
    mut owner: auth::Owner,
    runtime: &tokio::runtime::Runtime,
) -> io::Result<()> {
    loop {
        let command = match wire::receive(io::stdin()) {
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(()),
            command => command?,
        };
        let allowed = match &command {
            Command::Snapshot | Command::Remove { .. } | Command::Logout => true,
            Command::Apply { token } => profile.removes(token),
            _ => false,
        };
        let _guard = matches!(command, Command::Logout).then(background::end_with_client);
        let reply = if allowed {
            runtime.block_on(owner.dispatch(&mut profile, root, command))
        } else {
            Err(io::Error::other("A stopped Sync cannot do this."))
        };
        wire::send(io::stdout(), reply.map_err(|error| error.to_string()))?;
    }
}

fn serve(
    root: &Path,
    listener: UnixListener,
    mut profile: Profile,
    mut owner: auth::Owner,
    runtime: tokio::runtime::Runtime,
    schedule: Option<Schedule>,
    mut log: Option<background::Log>,
) -> io::Result<()> {
    #[cfg(feature = "drop-persistence")]
    let mut volatile = None;
    #[cfg(feature = "fixture")]
    let controls = listener.try_clone()?;
    let listener = {
        listener.set_nonblocking(true)?;
        let _guard = runtime.enter();
        tokio::net::UnixListener::from_std(listener)?
    };
    let inbox = Inbox::new(listener);
    #[cfg(feature = "fixture")]
    let mut downloads = recovery::DownloadWakeups::default();
    let mut wakeups = auth::Wakeups::new(&inbox);
    let mut fetches = downloads::Downloads::new(schedule);
    let mut failed = downloads::Backoff::default();
    let mut told = String::new();
    // An edit from the time without Sync comes before the first download.
    let _ = profile.refresh();
    loop {
        if let Some(log) = &mut log {
            log.trim();
        }
        if fetches.is_on() {
            // `event` may never look while many small files arrive.
            let _ = profile.watch();
        }
        let check =
            |profile: &Profile, owner: &auth::Owner, fetches: &downloads::Downloads, read| {
                let pending = owner
                    .peek(profile)
                    .map(|mut snapshot| {
                        fetches.show(profile, &mut snapshot);
                        snapshot
                    })
                    .map_err(|error| error.to_string());
                let limits = profile.deadlines();
                let work = settings::check(profile, read);
                runtime.block_on(attend_or_yield(
                    &inbox,
                    None,
                    &pending,
                    &limits,
                    owner.hints(),
                    true,
                    work,
                ))
            };
        if inbox.is_idle()
            && let Some(read) = profile.pending_edit()
            && profile.runtime().is_ok_and(|(_, stopped)| !stopped)
        {
            match check(&profile, &owner, &fetches, read) {
                Ok(Ok(())) => {
                    let _ = profile.refresh();
                }
                Ok(Err(error)) => eprintln!("Cannot check the edited settings: {error}"),
                Err(_) => (),
            }
            continue;
        }
        if inbox.is_idle() && owner.begin_sign_in(&profile, Instant::now()) {
            if let Err(error) = sign_in(&mut owner, &mut profile, &runtime, &inbox) {
                let text = error.to_string();
                if text != told {
                    eprintln!("{text}");
                    told = text;
                }
            }
            continue;
        }
        let delay = if inbox.is_idle() {
            #[cfg(feature = "fixture")]
            let download = owner
                .next_download(&mut profile, root, &mut downloads, || {
                    inbox.download_control(&controls).unwrap_or_else(|error| {
                        eprintln!("Cannot read download control: {}", error.kind());
                        true
                    })
                })
                .unwrap_or_else(|error| {
                    eprintln!("Cannot schedule fixture downloads: {}", error.kind());
                    Some(Duration::from_secs(30))
                });
            let delay = if inbox.is_idle() {
                owner
                    .next_upload(&mut profile, root, &runtime, &mut wakeups)
                    .unwrap_or_else(|error| {
                        eprintln!("Cannot schedule uploads: {}", error.kind());
                        Some(Duration::from_secs(30))
                    })
            } else {
                None
            };
            #[cfg(feature = "fixture")]
            let delay = delay.into_iter().chain(download).min();
            let fetch = if inbox.is_idle() {
                let step = fetches.step(&mut owner, &mut profile, &runtime, &inbox);
                failed.after(step.or_else(|error| {
                    let read = error.downcast::<sync_core::profile::SettingsRead>()?;
                    check(&profile, &owner, &fetches, read).unwrap_or(Ok(()))?;
                    Ok(Some(Duration::ZERO))
                }))
            } else {
                None
            };
            let sign_in = owner.next_sign_in(&profile, Instant::now());
            delay.into_iter().chain(fetch).chain(sign_in).min()
        } else {
            None
        };
        let incoming = if let Some(pair) = inbox.pop() {
            Ok(pair)
        } else {
            #[cfg(feature = "fixture")]
            if delay.is_some() {
                sync_testkit::save_barrier(root, "UploadTimer")?;
            }
            match runtime.block_on(event(
                &inbox,
                &mut fetches,
                &mut profile,
                delay,
                &failed,
                owner.hints(),
            )) {
                Some(incoming) => incoming,
                None => continue,
            }
        };
        if let Ok((Command::End, response)) = incoming {
            end_after_move(&mut profile, &fetches, response);
        }
        if let Ok((
            Command::CancelDownload {
                account,
                revision,
                name,
                token,
            },
            response,
        )) = incoming
        {
            let reply = match glance(&profile, None, None, None) {
                Ok(mut state) => {
                    state.account = owner.account();
                    let scope = (account, revision);
                    match fetches.cancel_download(&mut profile, &state, scope, &name, &token) {
                        Ok(Some(worker)) => {
                            worker.wait_for_cancel(account, response);
                            continue;
                        }
                        Ok(None) => {
                            Ok(fetches.cancel_reply(&profile, state, owner.glance(&profile)))
                        }
                        Err(error) => Err(error),
                    }
                }
                Err(error) => Err(error),
            };
            if let Err(error) = response.reply(reply.map_err(|e| e.to_string())) {
                eprintln!("Service connection closed: {}", error.kind());
            }
            continue;
        }
        let mut dispatch = |command, response: &mut Responder| {
            #[cfg(feature = "drop-persistence")]
            {
                if let Command::SetLimit { revision, kib } = command {
                    volatile = Some(Snapshot {
                        cursor: 0,
                        stopped: false,
                        operation: None,
                        account: None,
                        user: None,
                        link: None,
                        revision: revision + 1,
                        download_limit_kib: kib,
                        warning: None,
                        notice: None,
                        problems: 0,
                        folders: None,
                        answer: None,
                    });
                }
                if let Some(snapshot) = &volatile {
                    return Ok(snapshot.clone());
                }
            }
            if let Some(reply) = fetches.pages(&owner, &mut profile, &command) {
                return reply.map_err(|error| error.to_string());
            }
            let command = owner
                .prepare_upload(&mut profile, command, &runtime)
                .map_err(|error| error.to_string())?;
            #[cfg(feature = "fixture")]
            let command = owner
                .manual_upload(&mut profile, root, command, &runtime, &inbox)
                .map_err(|error| error.to_string())?;
            #[cfg(feature = "fixture")]
            let starting = matches!(command, Command::Start)
                && profile.runtime().map_err(|error| error.to_string())?.1;
            #[cfg(feature = "fixture")]
            let wake = match &command {
                Command::Operation {
                    account,
                    request,
                    step: sync_client::Step::Cancel | sync_client::Step::Rollback,
                } => profile
                    .waiting_download(*account, request)
                    .unwrap_or_else(|error| {
                        eprintln!("Cannot identify waiting download: {}", error.kind());
                        None
                    }),
                Command::Operation {
                    account,
                    request,
                    step: sync_client::Step::Retry,
                } if profile
                    .operation(*account, request)
                    .is_ok_and(|op| op.retry.is_some_and(|r| r.automatic_after().is_none())) =>
                {
                    Some(request.clone())
                }
                _ => None,
            };
            let pending = match &command {
                // These end at once.
                Command::Snapshot | Command::More { .. } => owner.glance(&profile),
                _ => owner.peek(&profile),
            };
            let pending = pending
                .map(|mut snapshot| {
                    fetches.show(&profile, &mut snapshot);
                    let known = "Another command is running. This is the last known state.";
                    tell(&mut snapshot, known);
                    snapshot
                })
                .map_err(|error| error.to_string());
            let planned = match &command {
                Command::Plan { name, .. }
                | Command::RestoreDeleted { name, .. }
                | Command::RestoreFile { name, .. } => Some(name.clone()),
                _ => None,
            };
            let again = match &command {
                Command::Retry { name, .. } => Some((name.clone(), true)),
                Command::RestoreDeleted { name, .. } | Command::RestoreFile { name, .. } => {
                    Some((name.clone(), false))
                }
                _ => None,
            };
            if !fetches.is_on() && matches!(command, Command::Snapshot) {
                // Without downloads, nobody looks for edits.
                let _ = profile.refresh();
            }
            let limits = profile.deadlines();
            let adding = matches!(command, Command::Add { .. });
            let status = matches!(command, Command::Snapshot);
            let hints = owner.hints().cloned();
            let work = owner.dispatch(&mut profile, root, command);
            let attended = attend(
                &inbox,
                Some(response),
                &pending,
                &limits,
                hints.as_ref(),
                work,
            );
            let result = if adding {
                runtime.block_on(LISTING.scope(Cell::new(None), attended))
            } else {
                runtime.block_on(attended)
            }
            .map_err(str::to_owned)
            .and_then(|result| {
                result.map_err(|error| {
                    // Look often from now on, because the user can restore the folder.
                    let lost = planned.filter(|_| auth::is_gone(&error));
                    lost.iter().for_each(|name| fetches.check_now(name));
                    error.to_string()
                })
            });
            match (&result, &again) {
                (Ok(_), Some((name, true))) => fetches.retry(name),
                (Ok(_), Some((name, false))) => fetches.check_now(name),
                _ => (),
            }
            let result = result.map(|mut snapshot| {
                let line = fetches.show(&profile, &mut snapshot);
                snapshot.warning = snapshot.warning.or(line);
                if status {
                    tell_events(&mut snapshot, owner.hints());
                }
                snapshot
            });
            #[cfg(feature = "fixture")]
            if result.as_ref().is_ok_and(|snapshot| !snapshot.stopped) {
                if starting {
                    downloads = recovery::DownloadWakeups::default();
                } else if let Some(request) = wake {
                    downloads.retry(request);
                }
            }
            result
        };
        let result = match incoming {
            Ok((command, mut response)) => {
                let stopping = matches!(command, Command::Stop);
                let reply = dispatch(command, &mut response);
                if stopping && reply.is_err() {
                    end_after_move(&mut profile, &fetches, response);
                }
                response.reply(reply)
            }
            Err(error) => Err(error),
        };
        if let Err(error) = result {
            eprintln!("Service connection closed: {}", error.kind());
        }
    }
}

/// How long an ending service waits for the reply to a submitted move.
const LAST_MOVE: Duration = Duration::from_secs(1);

/// Only this process can record the rename reply. Stop sibling downloads and
/// persist Stop before giving the drive time to answer.
fn end_after_move(profile: &mut Profile, fetches: &downloads::Downloads, response: Responder) -> ! {
    fetches.cancel_all();
    let saved = profile.stop_on_exit();
    if saved.is_ok()
        && let Err(error) = profile.drain_move(LAST_MOVE)
    {
        eprintln!("Cannot record the last move: {error}");
    }
    reply_end(profile, response, saved)
}

/// End current work even when the saved choice cannot be verified. Only
/// acknowledge Stop after the next owner has a durable reason to stay off.
fn reply_end(profile: &Profile, response: Responder, saved: io::Result<()>) -> ! {
    let reply = saved.and_then(|()| {
        let mut snapshot = glance(profile, None, None, None)?;
        snapshot.stopped = true;
        tell_move(&mut snapshot, profile);
        Ok(snapshot)
    });
    response.reply_last(reply.map_err(|error| error.to_string()));
}

/// Sign in without a client, then look at the folder pairs. A command goes before the sign-in.
fn sign_in(
    owner: &mut auth::Owner,
    profile: &mut Profile,
    runtime: &tokio::runtime::Runtime,
    inbox: &Inbox,
) -> io::Result<()> {
    let pending = Ok(owner.peek(profile)?);
    let limits = profile.deadlines();
    match runtime.block_on(attend_or_yield(
        inbox,
        None,
        &pending,
        &limits,
        None,
        true,
        owner.sign_in(),
    )) {
        Ok(result) => result?,
        Err(_) => return Ok(()),
    }
    let mut pending = owner.peek(profile)?;
    pending.notice.clone_from(&pending.warning);
    tell(&mut pending, "Looking for your folders on put.io...");
    let scan = owner.resume(profile);
    match runtime.block_on(attend(inbox, None, &Ok(pending), &limits, None, scan)) {
        Ok(Err(error)) => Err(io::Error::other(format!("Folders paused: {error}"))),
        _ => Ok(()),
    }
}

/// Wait for the next command. `None` when other work is ready.
async fn event(
    inbox: &Inbox,
    fetches: &mut downloads::Downloads,
    profile: &mut Profile,
    delay: Option<Duration>,
    failed: &downloads::Backoff,
    hints: Option<&auth::Hints>,
) -> Option<io::Result<(Command, Responder)>> {
    let delay = delay.map(|delay| delay.min(Duration::from_secs(60)));
    let mut timer = std::pin::pin!(tokio::time::sleep(delay.unwrap_or_default()));
    let mut look = std::pin::pin!(tokio::time::sleep(Duration::ZERO));
    let looks = fetches.is_on();
    std::future::poll_fn(|cx| {
        if let Poll::Ready(incoming) = inbox.poll_request(cx) {
            return Poll::Ready(Some(incoming));
        }
        if fetches.poll_ended(cx).is_ready()
            || (!failed.waits() && hints.is_some_and(|hints| hints.poll(cx).is_ready()))
            || (delay.is_some() && timer.as_mut().poll(cx).is_ready())
        {
            return Poll::Ready(None);
        }
        while looks && look.as_mut().poll(cx).is_ready() {
            let Some(next) = profile.watch() else {
                return Poll::Ready(None);
            };
            look.as_mut().reset(tokio::time::Instant::now() + next);
        }
        Poll::Pending
    })
    .await
}

struct Reader {
    stream: tokio::net::UnixStream,
    frame: Vec<u8>,
    deadline: Pin<Box<tokio::time::Sleep>>,
}

impl Reader {
    fn new(stream: tokio::net::UnixStream) -> Self {
        Self {
            stream,
            frame: Vec::new(),
            deadline: Box::pin(tokio::time::sleep(Duration::from_secs(1))),
        }
    }

    fn poll(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let mut buf = [0; 8192];
        while self.frame.len() <= wire::MAX_FRAME && self.stream.poll_read_ready(cx)?.is_ready() {
            match self.stream.try_read(&mut buf) {
                Ok(0) => return Poll::Ready(Ok(())),
                Ok(count) => {
                    self.frame.extend_from_slice(&buf[..count]);
                    if buf[..count].contains(&b'\n') {
                        return Poll::Ready(Ok(()));
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => (),
                Err(error) => return Poll::Ready(Err(error)),
            }
        }
        if self.frame.len() > wire::MAX_FRAME {
            return Poll::Ready(Ok(()));
        }
        self.deadline
            .as_mut()
            .poll(cx)
            .map(|()| Err(io::ErrorKind::TimedOut.into()))
    }

    fn finish(self) -> io::Result<(Command, Responder)> {
        let stream = self.stream.into_std()?;
        stream.set_nonblocking(false)?;
        received(stream, &self.frame)
    }
}

struct Inbox {
    listener: tokio::net::UnixListener,
    deferred: RefCell<VecDeque<(Command, Responder)>>,
    readers: RefCell<VecDeque<Reader>>,
}

impl Inbox {
    #[cfg(feature = "fixture")]
    fn download_control(&self, listener: &UnixListener) -> io::Result<bool> {
        let queued = self.deferred.borrow().len();
        for _ in queued..16 {
            let stream = match listener.accept() {
                Ok((stream, _)) => stream,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(false),
                Err(error) => return Err(error),
            };
            stream.set_nonblocking(false)?;
            let (command, response) = match request(stream) {
                Ok(pair) => pair,
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                    ) =>
                {
                    return Err(error);
                }
                Err(error) => {
                    eprintln!("Cannot read download control: {}", error.kind());
                    continue;
                }
            };
            let control = matches!(
                command,
                Command::Stop
                    | Command::End
                    | Command::Logout
                    | Command::Operation {
                        step: sync_client::Step::Cancel,
                        ..
                    }
            );
            self.defer(command, response)?;
            if control {
                return Ok(true);
            }
        }
        Ok(true)
    }

    fn new(listener: tokio::net::UnixListener) -> Self {
        Self {
            listener,
            deferred: RefCell::default(),
            readers: RefCell::default(),
        }
    }

    fn poll_request(&self, cx: &mut Context<'_>) -> Poll<io::Result<(Command, Responder)>> {
        let mut readers = self.readers.borrow_mut();
        while readers.len() < READERS
            && let Poll::Ready(accepted) = self.listener.poll_accept(cx)
        {
            match accepted {
                Ok((stream, _)) => readers.push_back(Reader::new(stream)),
                Err(error) => {
                    std::thread::sleep(Duration::from_millis(100));
                    return Poll::Ready(Err(error));
                }
            }
        }
        for index in 0..readers.len() {
            if let Poll::Ready(result) = readers[index].poll(cx) {
                let reader = readers.remove(index);
                return Poll::Ready(
                    result.and_then(|()| reader.ok_or(io::ErrorKind::NotFound)?.finish()),
                );
            }
        }
        Poll::Pending
    }

    fn is_idle(&self) -> bool {
        self.deferred.borrow().is_empty() && self.readers.borrow().is_empty()
    }

    fn pop(&self) -> Option<(Command, Responder)> {
        self.deferred.borrow_mut().pop_front()
    }

    fn next(&self, command: Command, response: Responder) {
        self.deferred.borrow_mut().push_front((command, response));
    }

    fn beat(&self) {
        self.deferred
            .borrow_mut()
            .retain_mut(|(_, response)| response.beat().is_ok());
    }

    fn defer(&self, command: Command, response: Responder) -> io::Result<()> {
        let mut queue = self.deferred.borrow_mut();
        if queue.len() >= 16 {
            return response.reply(Err("Service queue full. Try again shortly.".into()));
        }
        queue.push_back((command, response));
        Ok(())
    }

    fn supersede(&self, matches: impl Fn(&Command) -> bool, reason: &str) {
        let mut queue = self.deferred.borrow_mut();
        while let Some(index) = queue.iter().position(|(command, _)| matches(command))
            && let Some((_, response)) = queue.remove(index)
        {
            if let Err(error) = response.reply(Err(reason.into())) {
                eprintln!("Service connection closed: {}", error.kind());
            }
        }
    }
}

struct UploadIo<'a> {
    runtime: &'a tokio::runtime::Runtime,
    inbox: Option<&'a Inbox>,
    catalog: &'a Catalog,
    session: Option<&'a dyn Fn(&mut Snapshot)>,
}

impl UploadIo<'_> {
    fn wait<T>(
        &self,
        active: &str,
        mut control: InFlight<'_>,
        pending: impl Future<Output = T>,
    ) -> T {
        use std::future::poll_fn;
        use std::ops::ControlFlow;

        self.runtime.block_on(async {
            let Some(inbox) = self.inbox else {
                return pending.await;
            };
            let mut pending = std::pin::pin!(pending);
            loop {
                let accepted = poll_fn(|cx| {
                    if let Poll::Ready(result) = pending.as_mut().poll(cx) {
                        return Poll::Ready(ControlFlow::Break(result));
                    }
                    inbox.poll_request(cx).map(ControlFlow::Continue)
                })
                .await;
                let request = match accepted {
                    ControlFlow::Break(result) => return result,
                    ControlFlow::Continue(request) => request,
                };
                let result = request.and_then(|(command, response)| {
                    match self.control(inbox, active, &mut control, &command) {
                        Err(_) if matches!(command, Command::Stop | Command::End) => {
                            let profile = control.profile();
                            reply_end(profile, response, profile.stop_on_exit())
                        }
                        Ok(None) => inbox.defer(command, response),
                        Ok(Some(snapshot)) => response.reply(Ok(snapshot)),
                        Err(error) => response.reply(Err(error.to_string())),
                    }
                });
                if let Err(error) = result {
                    eprintln!("Service connection closed: {}", error.kind());
                }
                tokio::task::yield_now().await;
            }
        })
    }

    fn control(
        &self,
        inbox: &Inbox,
        active: &str,
        control: &mut InFlight<'_>,
        command: &Command,
    ) -> io::Result<Option<Snapshot>> {
        #[cfg(feature = "fixture")]
        use sync_client::Step;
        let (operation, warning) = match command {
            #[cfg(feature = "fixture")]
            Command::Operation {
                account,
                request,
                step: step @ (Step::Cancel | Step::Inspect),
            } if request == active => {
                folders::check_account(self.catalog, *account)?;
                if *step == Step::Cancel {
                    control.cancel(*account, request)?;
                    inbox.supersede(
                        |command| {
                            matches!(
                                command,
                                Command::Operation { account: user, request: id, step: Step::Retry }
                                    if user == account && id == request
                            )
                        },
                        "Retry superseded by Cancel.",
                    );
                }
                let (op, warning) = control.profile().inspect_operation(*account, request)?;
                (Some(recovery::view(op)), warning.map(str::to_owned))
            }
            Command::End => {
                control.stop()?;
                inbox.supersede(
                    |command| matches!(command, Command::Start),
                    "Start superseded by Stop.",
                );
                return Ok(None);
            }
            Command::Stop => {
                control.stop()?;
                inbox.supersede(
                    |command| matches!(command, Command::Start),
                    "Start superseded by Stop.",
                );
                let profile = control.profile();
                let account = self.catalog.account();
                let lost = profile
                    .operation(account, active)
                    .and_then(|op| profile.plan_root(account, &op.directory.pair))
                    .err();
                let warning = profile
                    .unused()
                    .or_else(|| lost.map(|error| error.to_string()));
                #[cfg(feature = "fixture")]
                let operation = profile.latest(account)?.map(recovery::view);
                #[cfg(not(feature = "fixture"))]
                let operation = None;
                (operation, warning)
            }
            _ => return Ok(None),
        };
        let mut snapshot = glance(control.profile(), Some(self.catalog), operation, warning)?;
        if let Some(session) = self.session {
            session(&mut snapshot);
        }
        // Upload controls reply directly, without passing through Downloads::show.
        tell_move(&mut snapshot, control.profile());
        Ok(Some(snapshot))
    }
}

fn tell_move(snapshot: &mut Snapshot, profile: &Profile) {
    if snapshot.stopped && profile.has_unresolved_moves() {
        tell(snapshot, sync_client::MOVE_PENDING);
    }
}

/// Add a line that is about this moment.
fn tell(snapshot: &mut Snapshot, line: &str) {
    for text in [&mut snapshot.warning, &mut snapshot.notice] {
        let before = text.take().map_or(String::new(), |text| text + "\n");
        *text = Some(before + line);
    }
}

fn tell_events(snapshot: &mut Snapshot, hints: Option<&auth::Hints>) {
    if !snapshot.stopped
        && snapshot.account.is_some()
        && hints.is_some_and(auth::Hints::disconnected)
    {
        tell(
            snapshot,
            "Change notifications are unavailable. Sync still checks for changes on a timer.",
        );
    }
}

fn tell_wait(snapshot: &mut Snapshot, limits: &Deadlines) {
    let now = SystemTime::now();
    let limit = limits.api(now).ok().flatten();
    if let Some(wait) = limit.and_then(|at| at.duration_since(now).ok()) {
        let asked = problems::asked(wait);
        tell(snapshot, &format!("Waiting, because {asked}"));
    }
}

async fn attend<T>(
    inbox: &Inbox,
    client: Option<&mut Responder>,
    pending: &sync_client::Reply,
    limits: &Deadlines,
    hints: Option<&auth::Hints>,
    work: impl Future<Output = T>,
) -> Result<T, &'static str> {
    attend_or_yield(inbox, client, pending, limits, hints, false, work).await
}

/// Like [`attend`]. With `yields`, every command that needs the service cancels the work.
async fn attend_or_yield<T>(
    inbox: &Inbox,
    mut client: Option<&mut Responder>,
    pending: &sync_client::Reply,
    limits: &Deadlines,
    hints: Option<&auth::Hints>,
    yields: bool,
    work: impl Future<Output = T>,
) -> Result<T, &'static str> {
    use std::future::poll_fn;

    enum Event<T> {
        Done(T),
        Client(io::Result<(Command, Responder)>),
        Beat,
    }

    let mut work = std::pin::pin!(work);
    let mut beat = tokio::time::interval(BEAT);
    beat.reset();
    beat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut last = None;
    loop {
        let event = poll_fn(|cx| {
            if let Poll::Ready(result) = work.as_mut().poll(cx) {
                return Poll::Ready(Event::Done(result));
            }
            if beat.poll_tick(cx).is_ready() {
                return Poll::Ready(Event::Beat);
            }
            inbox.poll_request(cx).map(Event::Client)
        })
        .await;
        let request = match event {
            Event::Done(result) => return Ok(result),
            Event::Client(request) => request,
            Event::Beat => {
                inbox.beat();
                if let Some(client) = client.as_mut() {
                    let count = LISTING
                        .try_with(Cell::get)
                        .ok()
                        .flatten()
                        .map(|(items, _)| items);
                    let sent = match count {
                        Some(items) if last != Some(items) => {
                            last = Some(items);
                            client.listing(items)
                        }
                        _ => client.beat(),
                    };
                    sent.map_err(|_| "Cancelled because the client left.")?;
                }
                continue;
            }
        };
        let result = request.and_then(|(command, response)| {
            let cancelled = match command {
                Command::Snapshot => {
                    let mut reply = pending.clone();
                    if let Ok(snapshot) = &mut reply {
                        tell_wait(snapshot, limits);
                        tell_events(snapshot, hints);
                    }
                    return response.reply(reply).map(|()| None);
                }
                Command::Stop | Command::End => "Cancelled by stop.",
                Command::Logout => "Cancelled by sign-out.",
                _ => {
                    let deferred = inbox.defer(command, response);
                    return deferred.map(|()| yields.then_some("Cancelled by a command."));
                }
            };
            if matches!(command, Command::Stop | Command::End) {
                inbox.supersede(
                    |command| matches!(command, Command::Start),
                    "Start superseded by Stop.",
                );
            }
            inbox.next(command, response);
            Ok(Some(cancelled))
        });
        match result {
            Ok(Some(cancelled)) => return Err(cancelled),
            Ok(None) => (),
            Err(error) => eprintln!("Service connection closed: {}", error.kind()),
        }
    }
}

fn glance(
    profile: &Profile,
    catalog: Option<&Catalog>,
    operation: Option<sync_client::Operation>,
    warning: Option<String>,
) -> io::Result<Snapshot> {
    let (revision, download_limit_kib) = profile.current()?;
    let (cursor, stopped) = profile.runtime()?;
    Ok(Snapshot {
        cursor,
        stopped,
        revision,
        download_limit_kib,
        warning,
        notice: None,
        operation,
        account: None,
        user: None,
        link: None,
        problems: 0,
        folders: catalog
            .map(|catalog| folders::view(profile, catalog, None, None, None))
            .transpose()?,
        answer: None,
    })
}

fn handle(
    profile: &mut Profile,
    root: &Path,
    catalog: Option<&Catalog>,
    command: Command,
) -> io::Result<Snapshot> {
    let save = |_phase: SavePhase| {
        #[cfg(feature = "fixture")]
        sync_testkit::save_barrier(
            root,
            match _phase {
                SavePhase::Staged => "staged",
                SavePhase::Checked => "checked",
                SavePhase::Exchanged => "exchanged",
            },
        )?;
        Ok(())
    };
    let require = || {
        catalog.ok_or_else(|| {
            io::Error::other("Verify the signed-in account and folder listing first.")
        })
    };
    let mut choices = None;
    let mut preview = None;
    let mut plan = None;
    #[cfg(feature = "fixture")]
    let replica = if matches!(
        command,
        Command::Plan { .. } | Command::RestoreDeleted { .. } | Command::RestoreFile { .. }
    ) && root.join("replica.json").try_exists()?
    {
        Some(recovery::source(root)?)
    } else {
        None
    };
    #[cfg(feature = "fixture")]
    let mut operation = None;
    #[cfg(not(feature = "fixture"))]
    let operation = None;
    let warning = match command {
        Command::Snapshot | Command::Stop | Command::Start | Command::End => {
            #[cfg(feature = "fixture")]
            if let Some(catalog) = catalog {
                operation = profile.latest(catalog.account())?.map(recovery::view);
            }
            // Clients ask often, and an editor can save in several steps.
            profile.unused()
        }
        #[cfg(feature = "fixture")]
        Command::PrepareLocal { .. } | Command::Operation { .. } | Command::RescanLocal { .. } => {
            let (result, warning) = recovery::dispatch(profile, root, require()?, command)?;
            operation = result;
            warning
        }
        #[cfg(not(feature = "fixture"))]
        Command::PrepareLocal { .. } | Command::Operation { .. } | Command::RescanLocal { .. } => {
            return Err(io::Error::other(
                "This command works only in test builds of Sync.",
            ));
        }
        Command::Login
        | Command::Check { .. }
        | Command::Restore
        | Command::Logout
        | Command::Find { .. }
        | Command::Add { .. }
        | Command::Review
        | Command::WriteBack
        | Command::Remove { .. } => {
            return Err(io::Error::other(
                "Sign-in is unavailable in the settings fixture.",
            ));
        }
        Command::Problems { .. } => {
            require()?;
            None
        }
        Command::Folders => {
            require()?;
            choices = Some((0, None));
            profile.refresh().err().map(|err| err.to_string())
        }
        Command::Plan { account, name } => {
            let catalog = require()?;
            #[cfg(feature = "fixture")]
            let catalog = replica.as_ref().map_or(catalog, |source| &source.catalog);
            folders::check_account(catalog, account)?;
            plan = Some(folders::plan(profile.plan_pages(catalog, name)?, 0));
            None
        }
        Command::Browse {
            account,
            parent,
            after,
        } => {
            folders::check_account(require()?, account)?;
            choices = Some((parent, after));
            profile.refresh().err().map(|err| err.to_string())
        }
        Command::Preview {
            account,
            revision,
            config,
        } => {
            let catalog = require()?;
            folders::check_account(catalog, account)?;
            let warning = profile.refresh().err().map(|err| err.to_string());
            let proposal = profile.preview(catalog, revision, config)?;
            preview = Some(folders::preview(catalog, proposal, 0));
            warning
        }
        Command::More { token, after } => {
            if let Some(planned) = profile.planned(&token) {
                folders::check_account(require()?, planned.account)?;
                plan = Some(folders::plan(planned, after));
            } else if let Some(proposal) = profile.proposal(&token) {
                let catalog = require()?;
                folders::check_account(catalog, proposal.preview.account())?;
                preview = Some(folders::preview(catalog, proposal, after));
            } else {
                return Err(io::Error::other(
                    "This list expired. Run the command again.",
                ));
            }
            None
        }
        Command::Apply { token } if profile.removes(&token) => {
            profile.apply_removal(&token, save)?;
            None
        }
        Command::Apply { token } => {
            profile.apply(require()?, &token, save)?;
            None
        }
        Command::ApplyWithLogin { token } => {
            if !profile.first_add(&token)? {
                return Err(io::Error::other(sync_client::EXPIRED));
            }
            profile.apply(require()?, &token, save)?;
            let promise = root.join(sync_client::LOGIN_PROMISED);
            let saved = root
                .join(sync_client::LOGIN_OFF)
                .try_exists()
                .and_then(|off| {
                    if off || promise.is_file() {
                        return Ok(());
                    }
                    fs::File::create_new(promise).map(drop)
                });
            saved.err().map(|error| {
                let text = format!("Cannot save the start at login: {error}");
                eprintln!("{text}");
                text
            })
        }
        Command::Pause {
            account,
            revision,
            name,
            paused,
        } => {
            let catalog = require()?;
            folders::check_account(catalog, account)?;
            profile.pause(catalog, revision, &name, paused)?;
            None
        }
        Command::CancelDownload { .. } => {
            return Err(io::Error::other("Download is no longer scheduled."));
        }
        Command::Retry { account, name } => {
            profile.retry_downloads(account, &name)?;
            None
        }
        Command::RestoreFile {
            account,
            name,
            remote,
            token,
        } => {
            let catalog = require()?;
            #[cfg(feature = "fixture")]
            let catalog = replica.as_ref().map_or(catalog, |source| &source.catalog);
            folders::check_account(catalog, account)?;
            // Prepare the acknowledgement before committing the wish. A failed
            // status read afterwards must not hide acceptance or skip the wakeup.
            let reply = glance(profile, Some(catalog), None, None)?;
            profile.restore_file(catalog, &name, remote, &token)?;
            return Ok(reply);
        }
        Command::RestoreDeleted {
            account,
            name,
            remote,
        } => {
            let catalog = require()?;
            #[cfg(feature = "fixture")]
            let catalog = replica.as_ref().map_or(catalog, |source| &source.catalog);
            folders::check_account(catalog, account)?;
            profile.restore(catalog, &name, remote)?;
            None
        }
        Command::SetLimit { revision, kib } => {
            profile.set_limit(revision, kib, save)?;
            None
        }
        Command::SetFolderLimit {
            account,
            revision,
            name,
            kib,
        } => {
            folders::check_account(require()?, account)?;
            profile.set_folder_limit(account, revision, &name, kib, save)?;
            None
        }
    };
    let (revision, download_limit_kib) = profile.current()?;
    let (cursor, stopped) = profile.runtime()?;
    Ok(Snapshot {
        cursor,
        stopped,
        operation,
        account: None,
        user: None,
        link: None,
        revision,
        download_limit_kib,
        warning,
        notice: None,
        problems: 0,
        folders: catalog
            .map(|catalog| folders::view(profile, catalog, choices, preview, plan))
            .transpose()?,
        answer: None,
    })
}
