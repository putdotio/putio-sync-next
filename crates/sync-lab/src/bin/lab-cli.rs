//! The shipped command line client, built next to the lab daemon.
//! `lab-cli other-version PROFILE VERSION` plays a running service of another version.
//! With `silent` as the version it records requests and never replies.
//! `24` answers the v24 protocol: it rejects v25, saves Stop for a v24 End and exits.
//! `24-refuse` rejects End and stays; `24-unsaved` replies stopped without saving Stop.
//! `vanish` leaves a listener whose peer process is already gone.
//! `SYNC_LAB_PATIENCE` is the time in seconds that the client waits for an answer.

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn stopped_snapshot() -> sync_client::Snapshot {
    sync_client::Snapshot {
        cursor: 0,
        stopped: true,
        operation: None,
        account: None,
        user: None,
        link: None,
        revision: 0,
        download_limit_kib: 0,
        warning: None,
        notice: None,
        problems: 0,
        folders: None,
        answer: None,
    }
}

#[cfg(target_os = "macos")]
fn lock_claim(profile: &std::path::Path) -> std::io::Result<std::fs::File> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;
    let path = profile.join("owner.claim");
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&path)?;
    let lock = libc::flock {
        l_start: 0,
        l_len: 0,
        l_pid: 0,
        l_type: libc::F_WRLCK as libc::c_short,
        l_whence: libc::SEEK_SET as libc::c_short,
    };
    // SAFETY: the descriptor is open and lock is a valid flock value.
    if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETLK, &lock) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(file)
}

fn vanish(profile: &std::path::Path) -> std::io::Result<()> {
    use std::fs;
    use std::os::fd::AsRawFd;
    use std::process::{Command, Stdio};
    let socket = profile.join(sync_client::SOCKET);
    let _ = fs::remove_file(&socket);
    let listener = std::os::unix::net::UnixListener::bind(&socket)?;
    let fd = listener.as_raw_fd();
    // SAFETY: fd is open. Clearing close-on-exec lets the child keep the listener.
    if unsafe { libc::fcntl(fd, libc::F_SETFD, 0) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Command::new(std::env::current_exe()?)
        .arg("other-version")
        .arg(profile)
        .arg("accept-one")
        .env("SYNC_LAB_LISTENER_FD", fd.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    Ok(())
}

fn accept_one() -> std::io::Result<()> {
    use std::os::fd::FromRawFd;
    use std::time::{Duration, Instant};
    let fd: i32 = std::env::var("SYNC_LAB_LISTENER_FD")
        .map_err(|_| std::io::Error::other("No listener descriptor."))?
        .parse()
        .map_err(|_| std::io::Error::other("No listener descriptor."))?;
    // SAFETY: the parent passed an open listener descriptor through exec.
    let listener = unsafe { std::os::unix::net::UnixListener::from_raw_fd(fd) };
    listener.set_nonblocking(true)?;
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match listener.accept() {
            Ok(_) => return Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                if Instant::now() > deadline {
                    return Ok(());
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(error) => return Err(error),
        }
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn other_version(profile: &std::path::Path, version: &str) -> std::io::Result<()> {
    use std::fs::{self, File};
    use std::io::{BufRead, BufReader, Write};
    if version == "vanish" {
        return vanish(profile);
    }
    if version == "accept-one" {
        return accept_one();
    }
    let lock = File::options()
        .write(true)
        .open(profile.join("owner.lock"))?;
    // An owner marked for Stop rejects the longer lock as an older build does.
    if lock.metadata()?.len() > 32 {
        return Ok(());
    }
    lock.lock()?;
    #[cfg(target_os = "macos")]
    let _claim = if version.parse::<u16>().is_ok_and(|version| version > 24) {
        Some(lock_claim(profile)?)
    } else {
        None
    };
    let v24 = version == "24" || version.starts_with("24-");
    let socket = profile.join(sync_client::SOCKET);
    let _ = fs::remove_file(&socket);
    let mut held = Vec::new();
    for stream in std::os::unix::net::UnixListener::bind(&socket)?.incoming() {
        let mut stream = stream?;
        let mut request = String::new();
        BufReader::new(&stream).read_line(&mut request)?;
        if version == "24-yield" {
            let _ = fs::remove_file(&socket);
            if let Some(marker) = std::env::var_os("SYNC_LAB_YIELD_UNLINKED") {
                fs::write(marker, b"")?;
            }
            let go = std::env::var_os("SYNC_LAB_YIELD_GO")
                .ok_or_else(|| std::io::Error::other("No yield path."))?;
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
            while !std::path::Path::new(&go).exists() {
                if std::time::Instant::now() > deadline {
                    return Err(std::io::Error::other("The replacement did not arrive."));
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            sync_client::wire::send_from(
                &mut stream,
                24,
                Err::<sync_client::Snapshot, String>(
                    "The app and the Sync service have different versions. Restart the service."
                        .into(),
                ),
            )?;
            drop(stream);
            loop {
                std::thread::sleep(std::time::Duration::from_secs(60));
            }
        }
        if version == "silent" {
            std::io::stdout().write_all(request.as_bytes())?;
            held.push(stream);
            continue;
        }
        if !v24 {
            writeln!(stream, "[{version},{{\"Err\":\"Restart the service.\"}}]")?;
            continue;
        }
        let parsed: Result<(u16, serde_json::Value), _> = serde_json::from_str(&request);
        let Ok((request_version, command)) = parsed else {
            sync_client::wire::send_from(
                &mut stream,
                24,
                Err::<sync_client::Snapshot, String>("Restart the service.".into()),
            )?;
            continue;
        };
        if request_version != 24 {
            sync_client::wire::send_from(
                &mut stream,
                24,
                Err::<sync_client::Snapshot, String>(
                    "The app and the Sync service have different versions. Restart the service."
                        .into(),
                ),
            )?;
            continue;
        }
        if command == serde_json::Value::String("End".into()) {
            match version {
                "24-refuse" => {
                    sync_client::wire::send_from(
                        &mut stream,
                        24,
                        Err::<sync_client::Snapshot, String>(
                            "The saved state could not be changed.".into(),
                        ),
                    )?;
                    continue;
                }
                "24-unsaved" => {
                    sync_client::wire::send_from(
                        &mut stream,
                        24,
                        Ok::<sync_client::Snapshot, String>(stopped_snapshot()),
                    )?;
                    return Ok(());
                }
                "24-stay" => {
                    sync_client::wire::send_from(
                        &mut stream,
                        24,
                        Ok::<sync_client::Snapshot, String>(stopped_snapshot()),
                    )?;
                    held.push(stream);
                    std::thread::sleep(std::time::Duration::from_secs(30));
                    return Ok(());
                }
                _ => {
                    // The saved choice must exist before the old service closes its connection.
                    drop(lock);
                    let sibling = std::env::current_exe()?.with_file_name("sync-daemon");
                    let status = std::process::Command::new(sibling)
                        .arg(profile)
                        .arg("--set-stopped")
                        .status()?;
                    if !status.success() {
                        return Err(std::io::Error::other(
                            "The saved state could not be changed.",
                        ));
                    }
                    sync_client::wire::send_from(
                        &mut stream,
                        24,
                        Ok::<sync_client::Snapshot, String>(stopped_snapshot()),
                    )?;
                    return Ok(());
                }
            }
        }
        sync_client::wire::send_from(
            &mut stream,
            24,
            Ok::<sync_client::Snapshot, String>(stopped_snapshot()),
        )?;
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
        let no_pidfd_open = std::env::var_os("SYNC_LAB_NO_PIDFD_OPEN")
            .is_some_and(|value| value.to_str() != Some("0"));
        if no_pidfd_open
            || std::env::var_os("SYNC_LAB_OLD_KERNEL")
                .is_some_and(|value| value.to_str() != Some("0"))
        {
            let _ = sync_client::OLD_KERNEL.set(true);
        }
        if no_pidfd_open {
            let _ = sync_client::NO_PIDFD_OPEN.set(true);
        }
        if std::env::var_os("SYNC_LAB_NO_PIDFD_SIGNAL")
            .is_some_and(|value| value.to_str() != Some("0"))
        {
            let _ = sync_client::NO_PIDFD_SIGNAL.set(true);
        }
        if std::env::var_os("SYNC_LAB_SIGNAL_FAILURE")
            .is_some_and(|value| value.to_str() != Some("0"))
        {
            let _ = sync_client::SIGNAL_FAILURE.set(true);
        }
        if std::env::var_os("SYNC_LAB_SIGNAL_GONE").is_some_and(|value| value.to_str() != Some("0"))
        {
            let _ = sync_client::SIGNAL_GONE.set(true);
        }
        let _ = putio_sync::autostart::LABEL.set(sync_lab::installed::LABEL);
        let args: Vec<_> = std::env::args().skip(1).collect();
        match args.as_slice() {
            [command, profile, version] if command == "other-version" => {
                other_version(profile.as_ref(), version).expect("another version");
                std::process::ExitCode::SUCCESS
            }
            _ => putio_sync::run(),
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    std::process::ExitCode::FAILURE
}
