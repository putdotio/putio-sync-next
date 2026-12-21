use nix::libc;
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, ExitStatus};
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

pub(super) fn group(command: &mut Command, seconds: u64) -> io::Result<ExitStatus> {
    let child = command.process_group(0).spawn()?;
    wait(child, seconds, true)
}

pub(super) fn nested(command: &mut Command, seconds: u64) -> io::Result<ExitStatus> {
    wait(command.spawn()?, seconds, false)
}

fn wait(mut child: Child, seconds: u64, leader: bool) -> io::Result<ExitStatus> {
    let result = Watch::new(child.id().into(), libc::EVFILT_PROC, libc::NOTE_EXIT)
        .and_then(|watch| watch.wait(Duration::from_secs(seconds)));
    if let Err(error) = result {
        if error.raw_os_error() == Some(libc::ESRCH) {
            return child.wait();
        }
        if leader {
            use nix::sys::signal::{Signal, killpg};
            use nix::unistd::Pid;
            // SAFETY: process_group(0) made this unreaped child the leader of its own group.
            let pid = Pid::from_raw(child.id().try_into().map_err(io::Error::other)?);
            match killpg(pid, Signal::SIGKILL) {
                Ok(()) | Err(nix::errno::Errno::ESRCH) => (),
                Err(e) => return Err(e.into()),
            }
        } else {
            child.kill()?;
        }
        child.wait()?;
        return Err(error);
    }
    child.wait()
}

#[test]
fn timeout_closes_descendant_pipe() -> io::Result<()> {
    use std::io::Read;
    use std::os::unix::net::UnixStream;
    use std::process::Stdio;
    if std::env::var_os("APFS_PIPE_CONTROL").is_some() {
        let mut descendant = Command::new("/bin/cat").spawn()?;
        eprintln!("ready");
        return descendant.wait().map(drop);
    }
    let (mut reader, writer) = UnixStream::pair()?;
    reader.set_read_timeout(Some(Duration::from_secs(5)))?;
    let child = Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            "events::timeout_closes_descendant_pipe",
            "--nocapture",
        ])
        .env_clear()
        .env("APFS_PIPE_CONTROL", "1")
        .process_group(0)
        .stdin(OwnedFd::from(writer.try_clone()?))
        .stderr(OwnedFd::from(writer))
        .stdout(Stdio::null())
        .spawn()?;
    let mut ready = [0; 6];
    let started = reader.read_exact(&mut ready);
    let result = wait(child, 0, true);
    started?;
    assert_eq!(&ready, b"ready\n");
    assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
    assert_eq!(reader.read(&mut ready)?, 0);
    Ok(())
}

#[repr(C)]
struct SocketInfo {
    file: [u32; 6],
    stat: libc::vinfo_stat,
    socket: u64,
    pcb: u64,
    kind: i32,
    protocol: i32,
    family: i32,
    options: i16,
    remaining: [u8; 1024],
}

fn accepting(pid: i32, fd: i32) -> io::Result<bool> {
    const PROC_PIDFDSOCKETINFO: i32 = 3;
    let mut info = std::mem::MaybeUninit::<SocketInfo>::zeroed();
    // SAFETY: the buffer covers socket_fdinfo; only its initialized prefix is read.
    let size = unsafe {
        libc::proc_pidfdinfo(
            pid,
            fd,
            PROC_PIDFDSOCKETINFO,
            info.as_mut_ptr().cast(),
            size_of::<SocketInfo>()
                .try_into()
                .map_err(io::Error::other)?,
        )
    };
    if usize::try_from(size).unwrap_or_default() < std::mem::offset_of!(SocketInfo, remaining) {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: all fields are integers; proc_pidfdinfo filled the prefix and the rest was zeroed.
    let info = unsafe { info.assume_init() };
    Ok(info.family == libc::AF_UNIX
        && info.kind == libc::SOCK_STREAM
        && i32::from(info.options) & libc::SO_ACCEPTCONN != 0)
}

fn listener_ready(pid: i32) -> io::Result<bool> {
    let mut fds = [libc::proc_fdinfo {
        proc_fd: 0,
        proc_fdtype: 0,
    }; 128];
    // SAFETY: proc_pidinfo receives the writable byte length of the descriptor array.
    let bytes = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDLISTFDS,
            0,
            fds.as_mut_ptr().cast(),
            size_of_val(&fds).try_into().map_err(io::Error::other)?,
        )
    };
    if bytes <= 0 {
        return Err(io::Error::last_os_error());
    }
    let count = usize::try_from(bytes).map_err(io::Error::other)? / size_of::<libc::proc_fdinfo>();
    listed_listener(pid, &fds[..count])
}

fn listed_listener(pid: i32, fds: &[libc::proc_fdinfo]) -> io::Result<bool> {
    for entry in fds {
        if i32::try_from(entry.proc_fdtype) != Ok(libc::PROX_FDTYPE_SOCKET) {
            continue;
        }
        match accepting(pid, entry.proc_fd) {
            Ok(true) => return Ok(true),
            Ok(false) => (),
            Err(error) if error.raw_os_error() == Some(libc::EBADF) => continue,
            Err(error) => return Err(error),
        }
    }
    Ok(false)
}

pub(super) fn on_socket(
    profile: &Path,
    spawn: impl FnOnce() -> io::Result<super::Daemon>,
) -> io::Result<super::Daemon> {
    let socket = profile.join(sync_client::SOCKET);
    let previous = socket.symlink_metadata().ok();
    let directory = File::open(profile)?;
    let watch = Watch::new(
        directory.as_raw_fd().try_into().map_err(io::Error::other)?,
        libc::EVFILT_VNODE,
        libc::NOTE_WRITE,
    )?;
    let daemon = spawn()?;
    let pid = daemon.0.id().try_into().map_err(io::Error::other)?;
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        use std::os::unix::fs::{FileTypeExt, MetadataExt};
        watch.wait(deadline.saturating_duration_since(Instant::now()))?;
        if let Ok(meta) = socket.symlink_metadata()
            && meta.file_type().is_socket()
            && previous.as_ref().is_none_or(|old| old.ino() != meta.ino())
        {
            while !listener_ready(pid)? {
                if Instant::now() >= deadline {
                    return Err(io::ErrorKind::TimedOut.into());
                }
                std::thread::yield_now();
            }
            return Ok(daemon);
        }
    }
}

#[test]
fn bound_socket_is_not_ready_until_listening() -> io::Result<()> {
    use nix::sys::socket::{
        AddressFamily, Backlog, SockFlag, SockType, UnixAddr, bind, listen, socket,
    };
    let dir = tempfile::tempdir()?;
    let path = dir.path().join(sync_client::SOCKET);
    let fd = socket(
        AddressFamily::Unix,
        SockType::Stream,
        SockFlag::empty(),
        None,
    )?;
    bind(fd.as_raw_fd(), &UnixAddr::new(&path)?)?;
    let pid = nix::unistd::getpid().as_raw();
    let stale = socket(
        AddressFamily::Unix,
        SockType::Stream,
        SockFlag::empty(),
        None,
    )?;
    let listed = [stale.as_raw_fd(), fd.as_raw_fd()].map(|proc_fd| libc::proc_fdinfo {
        proc_fd,
        proc_fdtype: libc::PROX_FDTYPE_SOCKET as u32,
    });
    drop(stale);
    assert!(path.exists());
    assert!(!accepting(pid, fd.as_raw_fd())?);
    assert!(!listed_listener(pid, &listed)?);
    listen(&fd, Backlog::MAXCONN)?;
    assert!(accepting(pid, fd.as_raw_fd())?);
    assert!(listed_listener(pid, &listed)?);
    assert!(listener_ready(pid)?);
    Ok(())
}
