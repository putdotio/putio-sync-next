//! How the CLI and the login service run the daemon: without a terminal, and only while the user
//! has not stopped Sync.

use super::{Mode, Network, USAGE, open};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::exit;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use sync_client::{LOG, OWNED, REFUSED, SOCKET, STOPPED, UNUSED, check_profile};
use sync_core::profile::{lasting, refusal, save_stop, saved_stop};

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
            let mut log = match prepare(root) {
                Ok(log) => log,
                Err(error) => return refused(root, error),
            };
            log.trim();
            // The other files of a damaged profile must not bring a stopped service back.
            match stopped(root) {
                Ok(true) => {
                    eprintln!("{ENDS}");
                    Ok(())
                }
                Ok(false) => open(root, network, Mode::Background(log)),
                Err(error) => Err(error),
            }
        }
        Some("--is-stopped" | "--set-stopped") => {
            let setting = flag == "--set-stopped";
            let saved = if setting {
                save_stop(root, true)
            } else {
                saved_stop(root)
            };
            saved.map(|saved| {
                match saved.pending_move {
                    Ok(true) => println!("{}", sync_client::MOVE_PENDING),
                    Err(_) => println!("{}", sync_client::MOVE_UNKNOWN),
                    Ok(false) => (),
                }
                if saved.stopped && !setting {
                    exit(STOPPED);
                }
            })
        }
        Some("--step") => {
            // Ctrl-C in the client must not end a change halfway.
            let _ = rustix::process::setsid();
            open(root, network, Mode::Step)
        }
        Some("--clear-stopped") => save_stop(root, false).map(drop),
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
            eprintln!("{}", refusal(root, &error).text);
            exit(1)
        }
        Ok(()) => Ok(()),
    }
}

/// End this process when its client is gone, for example during a password dialog. Only for a
/// sign-out: it saves its mark first, so the next start completes it.
pub(super) fn end_with_client() -> impl Drop {
    struct Done(Arc<AtomicBool>);
    impl Drop for Done {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Relaxed);
        }
    }
    let done = Arc::new(AtomicBool::new(false));
    let seen = Arc::clone(&done);
    std::thread::spawn(move || {
        let input = io::stdin();
        while !seen.load(Ordering::Relaxed) {
            // macOS reports the hang-up only when IN is asked for.
            let mut fds = [PollFd::new(&input, PollFlags::IN)];
            let none = Timespec::default();
            let polled = poll(&mut fds, Some(&none));
            if polled.is_ok() && fds[0].revents().contains(PollFlags::HUP) {
                exit(1);
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    });
    Done(done)
}

/// Check the folder and open its log.
fn prepare(root: &Path) -> io::Result<Log> {
    check_profile(root).map_err(|error| if is_ours(root) { lasting(error) } else { error })?;
    Log::open(root).map_err(|error| place_taken(root, LOG).unwrap_or(error))
}

/// A mount point without its disk can have any owner and permissions.
fn is_ours(root: &Path) -> bool {
    let own = |meta: fs::Metadata| {
        meta.is_dir()
            && meta.uid() == rustix::process::geteuid().as_raw()
            && (meta.mode() & 0o100 == 0 || root.join("owner.lock").exists())
    };
    fs::symlink_metadata(root).is_ok_and(own)
}

/// A folder, a link or a special file has the name of a file of Sync.
fn place_taken(root: &Path, name: &str) -> Option<io::Error> {
    let meta = fs::symlink_metadata(root.join(name)).ok()?;
    (!meta.is_file()).then(|| taken(root, name))
}

pub(super) fn taken(root: &Path, name: &str) -> io::Error {
    let root = root.display();
    lasting(format!(
        "Another file has the name \"{name}\" in \"{root}\". Move it away."
    ))
}

/// Log why the daemon cannot start. A login service starts it again after a failure, so a cause
/// that stays ends without one.
pub(super) fn refused(root: &Path, error: io::Error) -> io::Result<()> {
    if error.kind() == io::ErrorKind::ResourceBusy {
        return Err(error);
    }
    let refusal = refusal(root, &error);
    let text = refusal.text;
    eprintln!("{REFUSED}{text} Then run \"putio-sync start\".");
    if refusal.stays { Ok(()) } else { exit(1) }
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
            result => return Ok(result.is_ok_and(|saved| saved.stopped)),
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
