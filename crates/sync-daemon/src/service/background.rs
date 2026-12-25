//! How the CLI and the login service run the daemon: without a terminal, and only while the user
//! has not stopped Sync.

use super::{Network, USAGE, open};
use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::exit;
use std::time::Duration;
use sync_client::{LOG, OWNED, REFUSED, SOCKET, STOPPED, UNUSED, check_profile};
use sync_core::profile::{refusal, save_stop, saved_stop};

pub(super) const ENDS: &str = "Sync is stopped by the user. The service ends.";
const LONGEST: u64 = 1024 * 1024;

pub(super) fn run(root: &Path, flag: &OsStr, network: Network) -> io::Result<()> {
    if flag != "--background" {
        check_profile(root)?;
    }
    let result = match flag.to_str() {
        Some("--background") => {
            // Leave the terminal of the client. The login service already gives a session.
            let _ = rustix::process::setsid();
            let mut log = match check_profile(root).and_then(|()| Log::open(root)) {
                Ok(log) => log,
                Err(error) => return refused(error),
            };
            log.trim();
            // The other files of a damaged profile must not bring a stopped service back.
            match stopped(root) {
                Ok(true) => {
                    eprintln!("{ENDS}");
                    Ok(())
                }
                Ok(false) => open(root, network, false, Some(log)),
                Err(error) => Err(error),
            }
        }
        Some("--is-stopped") => saved_stop(root).map(|stopped| {
            if stopped {
                exit(STOPPED);
            }
        }),
        Some("--set-stopped") => save_stop(root, true),
        Some("--clear-stopped") => save_stop(root, false),
        _ => return Err(io::Error::other(USAGE)),
    };
    match result {
        Err(error) if error.kind() == io::ErrorKind::ResourceBusy => {
            eprintln!("{error}");
            exit(OWNED)
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound && flag != "--background" => {
            exit(UNUSED)
        }
        Err(error) => {
            eprintln!("{}", refusal(&error).unwrap_or_else(|| error.to_string()));
            exit(1)
        }
        Ok(()) => Ok(()),
    }
}

/// End without a failure when only a change of the profile helps, because a login service starts
/// the daemon again after each failure.
pub(super) fn refused(error: io::Error) -> io::Result<()> {
    let why = refusal(&error).ok_or(error)?;
    eprintln!("{REFUSED}{why}");
    Ok(())
}

/// Whether the user stopped Sync. A command that reads or saves the stop owns the profile for a
/// moment. Outlast it, unless a service already answers.
fn stopped(root: &Path) -> io::Result<bool> {
    for _ in 0..20 {
        match saved_stop(root) {
            Err(error) if error.kind() == io::ErrorKind::ResourceBusy => {
                if UnixStream::connect(root.join(SOCKET)).is_ok() {
                    return Err(error);
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            result => return Ok(result.unwrap_or(false)),
        }
    }
    Ok(false)
}

/// The private log file of the profile. It takes the place of the standard output and errors.
pub(super) struct Log {
    path: PathBuf,
    file: File,
}

impl Log {
    fn open(root: &Path) -> io::Result<Self> {
        let path = root.join(LOG);
        let file = Self::redirect(&path)?;
        Ok(Self { path, file })
    }

    fn redirect(path: &Path) -> io::Result<File> {
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits().cast_signed())
            .mode(0o600)
            .open(path)?;
        rustix::stdio::dup2_stdout(&file)?;
        rustix::stdio::dup2_stderr(&file)?;
        Ok(file)
    }

    /// Keep one full older file next to the current one.
    pub(super) fn trim(&mut self) {
        let full = |file: &File| file.metadata().is_ok_and(|meta| meta.len() > LONGEST);
        if full(&self.file)
            && fs::rename(&self.path, self.path.with_extension("old.log")).is_ok()
            && let Ok(file) = Self::redirect(&self.path)
        {
            self.file = file;
        }
    }
}
