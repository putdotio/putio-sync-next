use std::io;
use std::os::unix::fs::FileTypeExt;
use std::os::unix::net::UnixListener;
use std::path::Path;
use std::{env, fs};
use sync_client::{Command, SOCKET, Snapshot, check_profile, respond};
use sync_core::profile::Profile;

pub fn run() -> io::Result<()> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    let [directory] = args.as_slice() else {
        return Err(io::Error::other("Supply a profile directory."));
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
    let mut profile = Profile::open(root)?;
    #[cfg(feature = "fixture")]
    sync_testkit::connect_fixture(root)?;
    let socket = root.join(SOCKET);
    match fs::symlink_metadata(&socket) {
        Ok(meta) if meta.file_type().is_socket() => fs::remove_file(&socket)?,
        Ok(_) => return Err(io::Error::other("The service socket path is occupied.")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => (),
        Err(error) => return Err(error),
    }
    let listener = UnixListener::bind(socket)?;
    #[cfg(all(feature = "fixture", drop_persistence))]
    let mut volatile = None;
    for stream in listener.incoming() {
        let result = respond(stream?, |command| {
            #[cfg(all(feature = "fixture", drop_persistence))]
            {
                if let Command::SetLimit { revision, kib } = command {
                    volatile = Some(Snapshot {
                        revision: revision + 1,
                        download_limit_kib: kib,
                        warning: None,
                    });
                }
                if let Some(snapshot) = &volatile {
                    return Ok(snapshot.clone());
                }
            }
            handle(&mut profile, root, command).map_err(|error| error.to_string())
        });
        if let Err(error) = result {
            eprintln!("Service connection closed: {}", error.kind());
        }
    }
    Ok(())
}

fn handle(profile: &mut Profile, _root: &Path, command: Command) -> io::Result<Snapshot> {
    let warning = match command {
        Command::Snapshot => profile.refresh().err().map(|err| err.to_string()),
        Command::SetLimit { revision, kib } => {
            profile.set_limit(revision, kib, |_phase| {
                #[cfg(feature = "fixture")]
                sync_testkit::save_barrier(
                    _root,
                    match _phase {
                        sync_core::profile::SavePhase::Staged => "staged",
                        sync_core::profile::SavePhase::Checked => "checked",
                        sync_core::profile::SavePhase::Exchanged => "exchanged",
                    },
                )?;
                Ok(())
            })?;
            None
        }
    };
    let (revision, download_limit_kib) = profile.current()?;
    Ok(Snapshot {
        revision,
        download_limit_kib,
        warning,
    })
}
