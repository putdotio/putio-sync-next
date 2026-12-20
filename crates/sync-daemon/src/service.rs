use std::io;
use std::os::unix::fs::FileTypeExt;
use std::os::unix::net::UnixListener;
use std::path::Path;
use std::{env, fs};
use sync_client::{Command, SOCKET, Snapshot, check_profile, respond};
use sync_core::folders::Catalog;
use sync_core::profile::{Profile, SavePhase};

mod auth;
mod folders;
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
    let owner = runtime.block_on(auth::Owner::open(root, headless, catalog))?;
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
        if cancelled {
            runtime.block_on(owner.dispatch(&mut profile, root, Command::Logout))?;
        }
    }
    #[cfg(all(feature = "fixture", drop_persistence))]
    let mut volatile = None;
    for stream in listener.incoming() {
        let result = respond(stream?, |command| {
            #[cfg(all(feature = "fixture", drop_persistence))]
            {
                if let Command::SetLimit { revision, kib } = command {
                    volatile = Some(Snapshot {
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
            runtime
                .block_on(owner.dispatch(&mut profile, root, command))
                .map_err(|error| error.to_string())
        });
        if let Err(error) = result {
            eprintln!("Service connection closed: {}", error.kind());
        }
    }
    Ok(())
}

async fn verify_startup(
    listener: UnixListener,
    pending: Snapshot,
    scan: impl Future<Output = io::Result<()>>,
) -> io::Result<bool> {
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
            return Ok(false);
        };
        let stream = stream?.0.into_std()?;
        stream.set_nonblocking(false)?;
        let mut cancel = false;
        let result = respond(stream, |command| match command {
            Command::Snapshot => Ok(pending.clone()),
            Command::Logout => {
                cancel = true;
                Ok(Snapshot {
                    account: None,
                    warning: None,
                    ..pending.clone()
                })
            }
            _ => Err("Verifying remote folders. Try again shortly.".into()),
        });
        if let Err(error) = result {
            eprintln!("Service connection closed: {}", error.kind());
        }
        if cancel {
            return Ok(true);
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
    let warning = match command {
        Command::Snapshot => profile.refresh().err().map(|err| err.to_string()),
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
    Ok(Snapshot {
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
