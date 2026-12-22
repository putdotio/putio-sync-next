use std::cell::RefCell;
use std::collections::VecDeque;
use std::io;
use std::os::unix::fs::FileTypeExt;
use std::os::unix::net::UnixListener;
use std::path::Path;
use std::{env, fs};
#[cfg(test)]
use sync_client::respond;
use sync_client::{Command, Responder, SOCKET, Snapshot, check_profile, request};
use sync_core::folders::Catalog;
use sync_core::profile::upload::InFlight;
use sync_core::profile::{Profile, SavePhase};

mod auth;
mod folders;
#[cfg(feature = "fixture")]
mod recovery;
#[cfg(test)]
mod tests;

/// Serve the profile named in the arguments until the process ends.
/// The HTTPS policy overrides conflicting settings on `network`.
pub fn run(network: reqwest::ClientBuilder) -> io::Result<()> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    let (directory, headless) = match args.as_slice() {
        [directory] => (directory, false),
        [directory, flag] if flag == "--token-stdin" => (directory, true),
        _ => return Err(io::Error::other("Use sync-daemon PROFILE [--token-stdin].")),
    };
    let root = Path::new(directory);
    check_profile(root)?;
    #[cfg(feature = "fixture")]
    if env::var_os("FIXTURE_SUPERVISED").is_some() {
        std::thread::spawn(|| {
            let _ = std::io::Read::read(&mut io::stdin(), &mut [0]);
            std::process::exit(0);
        });
    }
    #[cfg(feature = "fixture")]
    let profile = Profile::open_with(root, |phase| recovery::barrier(root, phase))
        .inspect_err(|_| eprintln!("Opening fixture profile failed."))?;
    #[cfg(not(feature = "fixture"))]
    let profile = Profile::open(root)?;
    #[cfg(feature = "fixture")]
    let catalog = {
        sync_testkit::connect_fixture(root)
            .inspect_err(|_| eprintln!("Validating fixture connection failed."))?;
        Some(folders::fixture()?)
    };
    #[cfg(not(feature = "fixture"))]
    let catalog = None;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let owner = runtime.block_on(auth::Owner::open(
        root, headless, catalog, &profile, network,
    ))?;
    serve(root, profile, owner, runtime)
}

fn serve(
    root: &Path,
    mut profile: Profile,
    mut owner: auth::Owner,
    runtime: tokio::runtime::Runtime,
) -> io::Result<()> {
    let socket = root.join(SOCKET);
    match fs::symlink_metadata(&socket) {
        Ok(meta) if meta.file_type().is_socket() => fs::remove_file(&socket)?,
        Ok(_) => return Err(io::Error::other("The service socket path is occupied.")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => (),
        Err(error) => return Err(error),
    }
    let listener = UnixListener::bind(socket)?;
    if let Some(account) = owner.account() {
        let mut pending = handle(&mut profile, root, None, Command::Snapshot)?;
        pending.account = Some(account);
        pending.warning = Some("Verifying remote folders.".into());
        listener.set_nonblocking(true)?;
        let cancelled = runtime.block_on(verify_startup(
            listener.try_clone()?,
            pending,
            owner.resume(&mut profile),
        ))?;
        listener.set_nonblocking(false)?;
        if let Some((command, response)) = cancelled {
            let result = runtime.block_on(owner.dispatch(&mut profile, root, command));
            if let Err(error) = response.reply(result.map_err(|e| e.to_string())) {
                eprintln!("Service connection closed: {}", error.kind());
            }
        }
    }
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
    loop {
        let delay = if inbox.deferred.borrow().is_empty() {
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
                    Some(std::time::Duration::from_secs(30))
                });
            let delay = if inbox.deferred.borrow().is_empty() {
                owner
                    .next_upload(&mut profile, root, &runtime, &mut wakeups)
                    .unwrap_or_else(|error| {
                        eprintln!("Cannot schedule uploads: {}", error.kind());
                        Some(std::time::Duration::from_secs(30))
                    })
            } else {
                None
            };
            #[cfg(feature = "fixture")]
            let delay = delay.into_iter().chain(download).min();
            delay
        } else {
            None
        };
        let incoming = if let Some(pair) = inbox.pop() {
            Ok(pair)
        } else {
            let accepted = if let Some(delay) = delay {
                #[cfg(feature = "fixture")]
                sync_testkit::save_barrier(root, "UploadTimer")?;
                let delay = delay.min(std::time::Duration::from_secs(60));
                let Ok(result) = runtime
                    .block_on(async { tokio::time::timeout(delay, inbox.listener.accept()).await })
                else {
                    continue;
                };
                result?
            } else {
                runtime.block_on(inbox.listener.accept())?
            };
            read_request(accepted.0)
        };
        let mut dispatch = |command| {
            #[cfg(feature = "drop-persistence")]
            {
                if let Command::SetLimit { revision, kib } = command {
                    volatile = Some(Snapshot {
                        cursor: 0,
                        stopped: false,
                        operation: None,
                        account: None,
                        link: None,
                        revision: revision + 1,
                        download_limit_kib: kib,
                        warning: None,
                        folders: None,
                    });
                }
                if let Some(snapshot) = &volatile {
                    return Ok(snapshot.clone());
                }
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
            let result = runtime
                .block_on(owner.dispatch(&mut profile, root, command))
                .map_err(|error| error.to_string());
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
        let result = incoming.and_then(|(command, response)| response.reply(dispatch(command)));
        if let Err(error) = result {
            eprintln!("Service connection closed: {}", error.kind());
        }
    }
}

fn read_request(stream: tokio::net::UnixStream) -> io::Result<(Command, Responder)> {
    let stream = stream.into_std()?;
    stream.set_nonblocking(false)?;
    request(stream)
}

struct Inbox {
    listener: tokio::net::UnixListener,
    deferred: RefCell<VecDeque<(Command, Responder)>>,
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
        }
    }

    fn pop(&self) -> Option<(Command, Responder)> {
        self.deferred.borrow_mut().pop_front()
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
        use std::task::Poll;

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
                    inbox.listener.poll_accept(cx).map(ControlFlow::Continue)
                })
                .await;
                let accepted = match accepted {
                    ControlFlow::Break(result) => return result,
                    ControlFlow::Continue(Ok((stream, _))) => stream,
                    ControlFlow::Continue(Err(error)) => {
                        eprintln!("Cannot accept upload controls: {}", error.kind());
                        return pending.await;
                    }
                };
                let result = read_request(accepted).and_then(|(command, response)| {
                    match self.control(inbox, active, &mut control, &command) {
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
            Command::Stop => {
                control.stop()?;
                inbox.supersede(
                    |command| matches!(command, Command::Start),
                    "Start superseded by Stop.",
                );
                let profile = control.profile();
                let account = self.catalog.account();
                let warning = profile
                    .operation(account, active)
                    .and_then(|op| profile.plan_root(account, &op.directory.pair))
                    .err()
                    .map(|err| err.to_string());
                #[cfg(feature = "fixture")]
                let operation = profile.latest(account)?.map(recovery::view);
                #[cfg(not(feature = "fixture"))]
                let operation = None;
                (operation, warning)
            }
            _ => return Ok(None),
        };
        let profile = control.profile();
        let (revision, download_limit_kib) = profile.current()?;
        let (cursor, stopped) = profile.runtime()?;
        let mut snapshot = Snapshot {
            cursor,
            stopped,
            revision,
            download_limit_kib,
            warning,
            operation,
            account: None,
            link: None,
            folders: Some(folders::view(profile, self.catalog, None, None, None)?),
        };
        if let Some(session) = self.session {
            session(&mut snapshot);
        }
        Ok(Some(snapshot))
    }
}

async fn verify_startup(
    listener: UnixListener,
    pending: Snapshot,
    scan: impl Future<Output = io::Result<()>>,
) -> io::Result<Option<(Command, Responder)>> {
    use std::future::poll_fn;
    use std::task::Poll;

    let listener = tokio::net::UnixListener::from_std(listener)?;
    let mut scan = std::pin::pin!(scan);
    loop {
        let incoming = poll_fn(|cx| {
            if let Poll::Ready(result) = scan.as_mut().poll(cx) {
                if let Err(error) = result {
                    eprintln!("Folders paused: {error}");
                }
                return Poll::Ready(None);
            }
            listener.poll_accept(cx).map(Some)
        })
        .await;
        let Some(stream) = incoming else {
            return Ok(None);
        };
        let stream = stream?.0.into_std()?;
        stream.set_nonblocking(false)?;
        let result = match request(stream) {
            Ok(pair @ (Command::Logout | Command::Stop, _)) => return Ok(Some(pair)),
            Ok((Command::Snapshot, response)) => response.reply(Ok(pending.clone())),
            Ok((_, response)) => {
                response.reply(Err("Verifying remote folders. Try again shortly.".into()))
            }
            Err(error) => Err(error),
        };
        if let Err(error) = result {
            eprintln!("Service connection closed: {}", error.kind());
        }
    }
}

fn handle(
    profile: &mut Profile,
    _root: &Path,
    catalog: Option<&Catalog>,
    command: Command,
) -> io::Result<Snapshot> {
    let save = |_phase: SavePhase| {
        #[cfg(feature = "fixture")]
        sync_testkit::save_barrier(
            _root,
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
    let replica =
        if matches!(command, Command::Plan { .. }) && _root.join("replica.json").try_exists()? {
            Some(recovery::source(_root)?)
        } else {
            None
        };
    #[cfg(feature = "fixture")]
    let mut operation = None;
    #[cfg(not(feature = "fixture"))]
    let operation = None;
    let warning = match command {
        Command::Snapshot | Command::Stop | Command::Start => {
            #[cfg(feature = "fixture")]
            if let Some(catalog) = catalog {
                operation = profile.latest(catalog.account())?.map(recovery::view);
            }
            profile.refresh().err().map(|err| err.to_string())
        }
        #[cfg(feature = "fixture")]
        Command::PrepareLocal { .. } | Command::Operation { .. } | Command::RescanLocal { .. } => {
            let (result, warning) = recovery::dispatch(profile, _root, require()?, command)?;
            operation = result;
            warning
        }
        #[cfg(not(feature = "fixture"))]
        Command::PrepareLocal { .. } | Command::Operation { .. } | Command::RescanLocal { .. } => {
            return Err(io::Error::other(
                "Local recovery requires a verified replica.",
            ));
        }
        Command::Login | Command::Check { .. } | Command::Restore | Command::Logout => {
            return Err(io::Error::other(
                "Sign-in is unavailable in the settings fixture.",
            ));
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
        Command::Apply { token } => {
            profile.apply(require()?, &token, save)?;
            None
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
        Command::SetLimit { revision, kib } => {
            profile.set_limit(revision, kib, save)?;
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
        link: None,
        revision,
        download_limit_kib,
        warning,
        folders: catalog
            .map(|catalog| folders::view(profile, catalog, choices, preview, plan))
            .transpose()?,
    })
}
