use std::io;
use std::os::unix::fs::FileTypeExt;
use std::os::unix::net::UnixListener;
use std::path::Path;
use std::{env, fs};
use sync_client::{Command, Responder, SOCKET, Snapshot, check_profile, request, respond};
use sync_core::folders::Catalog;
use sync_core::profile::upload::InFlight;
use sync_core::profile::{Profile, SavePhase};

mod auth;
mod folders;
#[cfg(feature = "fixture")]
mod recovery;
#[cfg(test)]
mod tests;

pub fn run() -> io::Result<()> {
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
    let profile = Profile::open_with(root, |phase| recovery::barrier(root, phase))?;
    #[cfg(not(feature = "fixture"))]
    let profile = Profile::open(root)?;
    #[cfg(feature = "fixture")]
    let catalog = {
        sync_testkit::connect_fixture(root)?;
        Some(folders::fixture()?)
    };
    #[cfg(not(feature = "fixture"))]
    let catalog = None;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let owner = runtime.block_on(auth::Owner::open(root, headless, catalog, &profile))?;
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
    #[cfg(all(feature = "fixture", drop_persistence))]
    let mut volatile = None;
    let listener = {
        listener.set_nonblocking(true)?;
        let _guard = runtime.enter();
        tokio::net::UnixListener::from_std(listener)?
    };
    let mut wakeups = auth::Wakeups::new(&listener);
    loop {
        let stream = {
            let delay = owner
                .next_upload(&mut profile, root, &runtime, &mut wakeups)
                .unwrap_or_else(|error| {
                    eprintln!("Cannot schedule uploads: {}", error.kind());
                    Some(std::time::Duration::from_secs(30))
                });
            let accepted = if let Some(delay) = delay {
                #[cfg(feature = "fixture")]
                sync_testkit::save_barrier(root, "UploadTimer")?;
                let delay = delay.min(std::time::Duration::from_secs(60));
                let Ok(result) = runtime
                    .block_on(async { tokio::time::timeout(delay, listener.accept()).await })
                else {
                    continue;
                };
                result?
            } else {
                runtime.block_on(listener.accept())?
            };
            let stream = accepted.0.into_std()?;
            stream.set_nonblocking(false)?;
            stream
        };
        let result = respond(stream, |command| {
            #[cfg(all(feature = "fixture", drop_persistence))]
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
            #[cfg(feature = "fixture")]
            let command = owner
                .manual_upload(&mut profile, root, command, &runtime, &listener)
                .map_err(|error| error.to_string())?;
            runtime
                .block_on(owner.dispatch(&mut profile, root, command))
                .map_err(|error| error.to_string())
        });
        if let Err(error) = result {
            eprintln!("Service connection closed: {}", error.kind());
        }
    }
}

struct UploadIo<'a> {
    runtime: &'a tokio::runtime::Runtime,
    listener: Option<&'a tokio::net::UnixListener>,
    catalog: &'a Catalog,
}

impl UploadIo<'_> {
    fn wait<T>(&self, mut control: InFlight<'_>, pending: impl Future<Output = T>) -> T {
        use std::future::poll_fn;
        use std::ops::ControlFlow;
        use std::task::Poll;

        self.runtime.block_on(async {
            let Some(listener) = self.listener else {
                return pending.await;
            };
            let mut pending = std::pin::pin!(pending);
            loop {
                let accepted = poll_fn(|cx| {
                    if let Poll::Ready(result) = pending.as_mut().poll(cx) {
                        return Poll::Ready(ControlFlow::Break(result));
                    }
                    listener.poll_accept(cx).map(ControlFlow::Continue)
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
                let result = accepted.into_std().and_then(|stream| {
                    stream.set_nonblocking(false)?;
                    let (command, response) = request(stream)?;
                    let result = self.control(&mut control, command);
                    response.reply(result.map_err(|error| error.to_string()))
                });
                if let Err(error) = result {
                    eprintln!("Service connection closed: {}", error.kind());
                }
            }
        })
    }

    fn control(&self, control: &mut InFlight<'_>, command: Command) -> io::Result<Snapshot> {
        #[cfg(feature = "fixture")]
        use sync_client::Step;
        let (operation, warning) = match command {
            #[cfg(feature = "fixture")]
            Command::Operation {
                account,
                request,
                step: step @ (Step::Cancel | Step::Inspect),
            } => {
                folders::check_account(self.catalog, account)?;
                if step == Step::Cancel {
                    control.cancel(account, &request)?;
                }
                let (op, warning) = control.profile().inspect_operation(account, &request)?;
                (Some(recovery::view(op)), warning.map(str::to_owned))
            }
            Command::Snapshot | Command::Stop => {
                if matches!(command, Command::Stop) {
                    control.stop()?;
                }
                #[cfg(feature = "fixture")]
                let operation = control
                    .profile()
                    .latest(self.catalog.account())?
                    .map(recovery::view);
                #[cfg(not(feature = "fixture"))]
                let operation = None;
                (operation, None)
            }
            _ => return Err(io::Error::other("Upload in progress. Try again shortly.")),
        };
        let profile = control.profile();
        let (revision, download_limit_kib) = profile.current()?;
        let (cursor, stopped) = profile.runtime()?;
        Ok(Snapshot {
            cursor,
            stopped,
            revision,
            download_limit_kib,
            warning,
            operation,
            account: (!cfg!(feature = "fixture")).then(|| self.catalog.account()),
            link: None,
            folders: Some(folders::view(profile, self.catalog, None, None, None)?),
        })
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
            plan = Some(folders::plan(profile, catalog, name)?);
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
            preview = Some(folders::preview(catalog, proposal));
            warning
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
