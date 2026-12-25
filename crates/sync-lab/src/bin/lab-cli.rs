//! The shipped command line client, built next to the lab daemon.
//! `lab-cli other-version PROFILE VERSION` plays a running service of another version.
//! `SYNC_LAB_PATIENCE` is the time in seconds that the client waits for an answer.
//! `lab-cli autostart install | remove | state` calls what the client uses for the start at login.

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn other_version(profile: &std::path::Path, version: &str) -> std::io::Result<()> {
    use std::fs::{self, File};
    use std::io::{BufRead, BufReader, Write};
    let lock = File::options()
        .write(true)
        .open(profile.join("owner.lock"))?;
    lock.lock()?;
    let socket = profile.join(sync_client::SOCKET);
    let _ = fs::remove_file(&socket);
    for stream in std::os::unix::net::UnixListener::bind(socket)?.incoming() {
        let mut stream = stream?;
        BufReader::new(&stream).read_line(&mut String::new())?;
        writeln!(stream, "[{version},{{\"Err\":\"Restart the service.\"}}]")?;
    }
    Ok(())
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn autostart(action: &str) -> Result<(), putio_sync::failure::Failure> {
    use putio_sync::{failure::Failure, service::Service};
    let usage = || Failure::Usage("Use install, remove or state.".into());
    let service = Service::new(None)?;
    let login = service.autostart()?.ok_or_else(usage)?;
    match action {
        "install" => {
            if let Some(hint) = service.install()?.hint() {
                println!("{hint}");
            }
        }
        "remove" => login.remove()?,
        "state" => println!("{:?}", login.state()),
        _ => return Err(usage()),
    }
    Ok(())
}

fn main() -> std::process::ExitCode {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        let patience = std::env::var("SYNC_LAB_PATIENCE").ok();
        if let Some(seconds) = patience.and_then(|text| text.parse().ok()) {
            let _ = sync_client::PATIENCE.set(std::time::Duration::from_secs(seconds));
        }
        let _ = putio_sync::autostart::LABEL.set(sync_lab::installed::LABEL);
        let args: Vec<_> = std::env::args().skip(1).collect();
        match args.as_slice() {
            [command, profile, version] if command == "other-version" => {
                other_version(profile.as_ref(), version).expect("another version");
                std::process::ExitCode::SUCCESS
            }
            [command, action] if command == "autostart" => match autostart(action) {
                Ok(()) => std::process::ExitCode::SUCCESS,
                Err(failure) => {
                    eprintln!("{}", failure.text());
                    failure.code().into()
                }
            },
            _ => putio_sync::run(),
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    std::process::ExitCode::FAILURE
}
