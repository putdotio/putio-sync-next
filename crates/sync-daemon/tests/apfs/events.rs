use nix::libc;
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::Path;
use std::process::{Child, ExitStatus};
use std::time::{Duration, Instant};

struct Watch(OwnedFd);

impl Watch {
    fn new(ident: u64, filter: i16, fflags: u32) -> io::Result<Self> {
        // SAFETY: kqueue returns a new descriptor on success.
        let fd = unsafe { libc::kqueue() };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the new descriptor has no other owner.
        let watch = Self(unsafe { OwnedFd::from_raw_fd(fd) });
        let change = libc::kevent64_s {
            ident,
            filter,
            flags: libc::EV_ADD | libc::EV_CLEAR,
            fflags,
            data: 0,
            udata: 0,
            ext: [0; 2],
        };
        // SAFETY: one initialized change, no output buffer or timeout.
        let result =
            unsafe { libc::kevent64(fd, &change, 1, std::ptr::null_mut(), 0, 0, std::ptr::null()) };
        if result < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(watch)
    }

    fn wait(&self, budget: Duration) -> io::Result<()> {
        let timeout = libc::timespec {
            tv_sec: budget.as_secs().try_into().map_err(io::Error::other)?,
            tv_nsec: budget.subsec_nanos().into(),
        };
        let mut event = std::mem::MaybeUninit::uninit();
        // SAFETY: no input changes, space for one event and a valid timeout.
        match unsafe {
            libc::kevent64(
                self.0.as_raw_fd(),
                std::ptr::null(),
                0,
                event.as_mut_ptr(),
                1,
                0,
                &timeout,
            )
        } {
            1 => Ok(()),
            0 => Err(io::ErrorKind::TimedOut.into()),
            _ => Err(io::Error::last_os_error()),
        }
    }
}

pub(super) fn exit(mut child: Child, seconds: u64) -> io::Result<ExitStatus> {
    let result = Watch::new(child.id().into(), libc::EVFILT_PROC, libc::NOTE_EXIT)
        .and_then(|watch| watch.wait(Duration::from_secs(seconds)));
    if let Err(error) = result {
        if let Some(status) = child.try_wait()? {
            return Ok(status);
        }
        let _ = child.kill();
        child.wait()?;
        return Err(error);
    }
    child.wait()
}

pub(super) fn on_socket<T>(profile: &Path, spawn: impl FnOnce() -> io::Result<T>) -> io::Result<T> {
    let socket = profile.join(sync_client::SOCKET);
    let previous = socket.symlink_metadata().ok();
    let directory = File::open(profile)?;
    let watch = Watch::new(
        directory.as_raw_fd().try_into().map_err(io::Error::other)?,
        libc::EVFILT_VNODE,
        libc::NOTE_WRITE,
    )?;
    let daemon = spawn()?;
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        use std::os::unix::fs::{FileTypeExt, MetadataExt};
        watch.wait(deadline.saturating_duration_since(Instant::now()))?;
        if let Ok(meta) = socket.symlink_metadata()
            && meta.file_type().is_socket()
            && previous.as_ref().is_none_or(|old| old.ino() != meta.ino())
        {
            return Ok(daemon);
        }
    }
}

#[test]
fn observe_socket_creation_and_replacement() -> io::Result<()> {
    use std::os::unix::net::UnixListener;
    let dir = tempfile::tempdir()?;
    let socket = dir.path().join(sync_client::SOCKET);
    drop(on_socket(dir.path(), || UnixListener::bind(&socket))?);
    drop(on_socket(dir.path(), || {
        std::fs::remove_file(&socket)?;
        UnixListener::bind(&socket)
    })?);
    Ok(())
}
