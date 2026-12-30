//! How the CLI and the login service run the daemon: without a terminal, and only while the user
//! has not stopped Sync.

use super::{Mode, Network, USAGE, open};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, Write};
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::exit;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use sync_client::{
    LOG, LaunchGuardFile, OWNED, REFUSED, SOCKET, STOPPED, UNUSED, check_profile,
    clear_launch_file, clear_stale_launch_file, launch_file,
};
use sync_core::profile::{
    MarkStop, ProfilePin, check_pin, lasting, mark_stop, refusal, save_stop, save_stop_pinned,
    saved_stop, saved_stop_pinned, verify_stop,
};

pub(super) const ENDS: &str = "Sync is stopped by the user. The service ends.";

// A dying process can lose its executable path before releasing owner.lock.
// Subscribe before checking the audit token so PID reuse cannot redirect the wait.
#[cfg(target_os = "macos")]
fn watch_exit(peer: i32) -> io::Result<impl FnOnce() -> io::Result<()>> {
    use rustix::event::kqueue::{Event, EventFilter, EventFlags, ProcessEvents, kevent, kqueue};
    let queue = kqueue()?;
    let pid = rustix::process::Pid::from_raw(peer).ok_or(io::ErrorKind::InvalidInput)?;
    let change = Event::new(
        EventFilter::Proc {
            pid,
            flags: ProcessEvents::EXIT,
        },
        EventFlags::ADD | EventFlags::ONESHOT,
        std::ptr::null_mut(),
    );
    // SAFETY: a process filter references no file descriptors or user data.
    unsafe { kevent(&queue, &[change], &mut [] as &mut [Event], None)? };
    Ok(move || {
        let mut events = [change];
        // SAFETY: the private queue contains only the process filter above.
        let count = unsafe { kevent(&queue, &[], &mut events, Some(Duration::from_secs(30)))? };
        if count == 0 {
            return Err(io::ErrorKind::TimedOut.into());
        }
        if events[0].flags().contains(EventFlags::ERROR)
            || !matches!(events[0].filter(), EventFilter::Proc { pid: id, flags }
                if id == pid && flags.contains(ProcessEvents::EXIT))
        {
            return Err(io::Error::other(
                "Sync could not confirm the service exited.",
            ));
        }
        Ok(())
    })
}

fn mark_expected() -> io::Result<MarkStop> {
    let fail = || io::Error::other("Sync could not verify the service owner.");
    let number = |name: &str| -> io::Result<u64> {
        std::env::var(name)
            .ok()
            .and_then(|text| text.parse().ok())
            .ok_or_else(fail)
    };
    let peer = i32::try_from(number("SYNC_MARK_PEER_PID")?).map_err(|_| fail())?;
    let peer_start = std::env::var("SYNC_MARK_PEER_START")
        .ok()
        .and_then(|text| text.parse().ok());
    #[cfg(target_os = "macos")]
    let token = {
        let text = std::env::var("SYNC_MARK_PEER_TOKEN").map_err(|_| fail())?;
        let values: Vec<u32> = text
            .split(',')
            .map(|value| value.parse().map_err(|_| fail()))
            .collect::<io::Result<_>>()?;
        let token: [u32; 8] = values.try_into().map_err(|_| fail())?;
        token
    };
    Ok(MarkStop {
        peer,
        peer_start,
        #[cfg(target_os = "macos")]
        token,
        profile_dev: number("SYNC_MARK_PROFILE_DEV")?,
        profile_ino: number("SYNC_MARK_PROFILE_INO")?,
        lock_dev: number("SYNC_MARK_LOCK_DEV")?,
        lock_ino: number("SYNC_MARK_LOCK_INO")?,
    })
}
fn state_pin() -> io::Result<Option<ProfilePin>> {
    let fail = || io::Error::other("Sync could not verify the profile.");
    let names = [
        "SYNC_MARK_PROFILE_DEV",
        "SYNC_MARK_PROFILE_INO",
        "SYNC_MARK_LOCK_DEV",
        "SYNC_MARK_LOCK_INO",
    ];
    let mut values = [None; 4];
    let mut any = false;
    for (slot, name) in values.iter_mut().zip(names) {
        match std::env::var(name) {
            Ok(text) => {
                any = true;
                *slot = Some(text.parse::<u64>().map_err(|_| fail())?);
            }
            Err(std::env::VarError::NotPresent) => (),
            Err(_) => return Err(fail()),
        }
    }
    if !any {
        return Ok(None);
    }
    let [profile_dev, profile_ino, lock_dev, lock_ino] = [
        values[0].ok_or_else(fail)?,
        values[1].ok_or_else(fail)?,
        values[2].ok_or_else(fail)?,
        values[3].ok_or_else(fail)?,
    ];
    Ok(Some(ProfilePin {
        profile_dev,
        profile_ino,
        lock_dev,
        lock_ino,
    }))
}

const LONGEST: u64 = 1024 * 1024;

fn check_launch(
    root: &Path,
    pin: Option<ProfilePin>,
    guard: Option<LaunchGuardFile>,
) -> io::Result<bool> {
    let Some(pin) = pin else {
        return Ok(true);
    };
    match check_pin(root, pin) {
        Ok(()) => Ok(true),
        Err(error) if guard.is_some() => {
            if let Some(guard) = guard {
                let _ = clear_launch_file(root, guard);
            }
            eprintln!("{REFUSED}{}", refusal(root, &error).text);
            Ok(false)
        }
        Err(error) => Err(error),
    }
}

pub(super) fn run(root: &Path, flag: &OsStr, network: Network) -> io::Result<()> {
    let env_pin = match flag.to_str() {
        Some("--background" | "--is-stopped" | "--set-stopped" | "--clear-stopped") => state_pin()?,
        _ => None,
    };
    let background = flag.to_str() == Some("--background");
    let guard = if background && env_pin.is_none() {
        launch_file(root)?
    } else {
        None
    };
    let guard_pin = guard.map(|guard| ProfilePin {
        profile_dev: guard.pin.profile_dev,
        profile_ino: guard.pin.profile_ino,
        lock_dev: guard.pin.lock_dev,
        lock_ino: guard.pin.lock_ino,
    });
    let pin = env_pin.or(guard_pin);
    if flag != "--background"
        && flag != "--mark-stopped"
        && flag != "--verify-owner"
        && pin.is_none()
    {
        check_profile(root)?;
    }
    let result = match flag.to_str() {
        Some("--background") => {
            if !check_launch(root, pin, guard)? {
                return Ok(());
            }
            // Leave the terminal of the client. The login service already gives a session.
            let _ = rustix::process::setsid();
            let mut log = match prepare(root, pin) {
                Ok(log) => log,
                Err(error) => return refused(root, error),
            };
            log.trim();
            // The other files of a damaged profile must not bring a stopped service back.
            match stopped(root, pin, std::thread::sleep) {
                Ok(true) => {
                    eprintln!("{ENDS}");
                    if let Some(guard) = guard {
                        let _ = clear_stale_launch_file(root, guard);
                    }
                    Ok(())
                }
                Ok(false) => {
                    if !check_launch(root, pin, guard)? {
                        return Ok(());
                    }
                    open(root, network, Mode::Background { log, pin, guard })
                }
                Err(error) => Err(error),
            }
        }
        Some("--is-stopped" | "--set-stopped") => {
            let setting = flag == "--set-stopped";
            let saved = match (pin, setting) {
                (Some(pin), true) => save_stop_pinned(root, pin, true),
                (None, true) => save_stop(root, true),
                (Some(pin), false) => saved_stop_pinned(root, pin),
                (None, false) => saved_stop(root),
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
        Some("--clear-stopped") => match pin {
            Some(pin) => save_stop_pinned(root, pin, false),
            None => save_stop(root, false),
        }
        .map(drop),
        Some("--mark-stopped") => {
            let expected = mark_expected()?;
            #[cfg(target_os = "macos")]
            let wait_for_exit = watch_exit(expected.peer).map_err(|error| {
                io::Error::other(format!(
                    "Sync could not watch the service exit, so it was not signaled. Transfers may continue. Find Sync in Activity Monitor and quit it, then run \"putio-sync stop\" again. {error}"
                ))
            })?;
            verify_stop(root, expected)?;
            let mut output = io::stdout();
            output.write_all(b"ready\n")?;
            output.flush()?;
            let mut ack = String::new();
            io::stdin().read_line(&mut ack)?;
            if ack.trim_end() != "go" {
                return Ok(());
            }
            #[cfg(target_os = "macos")]
            wait_for_exit()?;
            mark_stop(root, expected)?;
            output.write_all(b"done\n")?;
            output.flush()?;
            Ok(())
        }
        Some("--verify-owner") => {
            let expected = mark_expected()?;
            verify_stop(root, expected)
        }
        _ => return Err(io::Error::other(USAGE)),
    };
    match result {
        Err(error) if error.kind() == io::ErrorKind::ResourceBusy => {
            eprintln!("{error}");
            exit(OWNED)
        }
        Err(error)
            if error.kind() == io::ErrorKind::NotFound
                && flag != "--background"
                && pin.is_none() =>
        {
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
fn prepare(root: &Path, pin: Option<ProfilePin>) -> io::Result<Log> {
    check_profile(root).map_err(|error| if is_ours(root) { lasting(error) } else { error })?;
    let directory = File::from(rustix::fs::open(
        root,
        rustix::fs::OFlags::DIRECTORY | rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::CLOEXEC,
        rustix::fs::Mode::empty(),
    )?);
    if let Some(pin) = pin {
        let meta = directory.metadata()?;
        check_pin(root, pin)?;
        if (meta.dev(), meta.ino()) != (pin.profile_dev, pin.profile_ino) {
            return Err(io::Error::other(
                "The profile changed before opening the log.",
            ));
        }
    }
    Log::open(directory).map_err(|error| place_taken(root, LOG).unwrap_or(error))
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

/// Whether the user stopped Sync.
fn stopped(root: &Path, pin: Option<ProfilePin>, wait: impl FnMut(Duration)) -> io::Result<bool> {
    let saved = outlast(root, wait, || match pin {
        Some(pin) => saved_stop_pinned(root, pin),
        None => saved_stop(root),
    });
    match saved {
        Err(error) if pin.is_some() || error.kind() == io::ErrorKind::ResourceBusy => Err(error),
        result => Ok(result.is_ok_and(|saved| saved.stopped)),
    }
}

/// Own the profile. A command that reads or saves the stop also owns it for a moment. Outlast it,
/// unless a service already answers.
pub(super) fn outlast<T>(
    root: &Path,
    mut wait: impl FnMut(Duration),
    mut own: impl FnMut() -> io::Result<T>,
) -> io::Result<T> {
    for _ in 0..20 {
        match own() {
            Err(error)
                if error.kind() == io::ErrorKind::ResourceBusy
                    && UnixStream::connect(root.join(SOCKET)).is_err() =>
            {
                wait(Duration::from_millis(50));
            }
            result => return result,
        }
    }
    own()
}

#[test]
fn a_retry_cannot_read_a_replacement_profiles_stop() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().join("profile");
    let other = dir.path().join("other");
    fs::create_dir(&root)?;
    fs::create_dir(&other)?;
    let owner = sync_core::profile::Profile::open(&root)?;
    sync_core::profile::Profile::open(&other)?.stop(true)?;
    let folder = root.metadata()?;
    let lock = root.join("owner.lock").metadata()?;
    let pin = ProfilePin {
        profile_dev: folder.dev(),
        profile_ino: folder.ino(),
        lock_dev: lock.dev(),
        lock_ino: lock.ino(),
    };
    let mut retries = 0;
    let result = stopped(&root, Some(pin), |_| {
        retries += 1;
        fs::rename(&root, dir.path().join("original")).unwrap();
        fs::rename(&other, &root).unwrap();
    });
    drop(owner);
    assert_eq!(retries, 1);
    assert!(result.is_err(), "read the replacement: {result:?}");
    assert!(saved_stop(&root)?.stopped);
    Ok(())
}

/// The private log file of the profile. It takes the place of the standard output and errors.
pub(super) struct Log {
    directory: File,
    file: File,
}

impl Log {
    fn open(directory: File) -> io::Result<Self> {
        let file = Self::redirect(&directory)?;
        Ok(Self { directory, file })
    }

    fn redirect(directory: &File) -> io::Result<File> {
        use rustix::fs::{Mode, OFlags, openat};
        let flags = OFlags::WRONLY
            | OFlags::CREATE
            | OFlags::APPEND
            | OFlags::NOFOLLOW
            | OFlags::NONBLOCK
            | OFlags::CLOEXEC;
        let file = File::from(openat(directory, LOG, flags, Mode::RUSR | Mode::WUSR)?);
        if !file.metadata()?.is_file() {
            return Err(io::Error::other("Sync needs a regular log file."));
        }
        rustix::stdio::dup2_stdout(&file)?;
        rustix::stdio::dup2_stderr(&file)?;
        Ok(file)
    }

    /// Keep one full older file next to the current one.
    pub(super) fn trim(&mut self) {
        let full = |file: &File| file.metadata().is_ok_and(|meta| meta.len() > LONGEST);
        if full(&self.file)
            && rustix::fs::renameat(&self.directory, LOG, &self.directory, "sync.old.log").is_ok()
            && let Ok(file) = Self::redirect(&self.directory)
        {
            self.file = file;
        }
    }
}
