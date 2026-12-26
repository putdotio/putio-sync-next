//! Keep Ctrl-C, a closed terminal and a kill out of a change that must not end halfway.

use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::time::Duration;
use std::{mem, ptr, thread};

/// A system that never answers must not hold the client for longer.
const LONGEST: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 60 });

/// While this lives, the signals wait. The end of it lets them through, so the client then ends as
/// the user wanted.
pub struct Hold {
    earlier: libc::sigset_t,
    _alive: Sender<()>,
}

fn signals() -> libc::sigset_t {
    // SAFETY: a set of zeros is valid memory, and these calls only write to it.
    unsafe {
        let mut set = mem::zeroed();
        libc::sigemptyset(&mut set);
        for signal in [libc::SIGINT, libc::SIGHUP, libc::SIGTERM] {
            libc::sigaddset(&mut set, signal);
        }
        set
    }
}

impl Hold {
    pub fn new() -> Self {
        let mut earlier = signals();
        // SAFETY: both sets live through the call.
        unsafe { libc::pthread_sigmask(libc::SIG_BLOCK, &signals(), &mut earlier) };
        let (alive, wait) = mpsc::channel();
        // Signals go to any thread that accepts them. This one starts to after the longest wait.
        thread::spawn(move || {
            if wait.recv_timeout(LONGEST) == Err(RecvTimeoutError::Timeout) {
                // SAFETY: the set lives through the call.
                unsafe { libc::pthread_sigmask(libc::SIG_UNBLOCK, &signals(), ptr::null_mut()) };
                let _ = wait.recv();
            }
        });
        Self {
            earlier,
            _alive: alive,
        }
    }
}

impl Drop for Hold {
    fn drop(&mut self) {
        // SAFETY: the set lives through the call. The change is done, so no text of it applies.
        unsafe {
            libc::signal(libc::SIGINT, libc::SIG_DFL);
            libc::pthread_sigmask(libc::SIG_SETMASK, &self.earlier, ptr::null_mut());
        }
    }
}

/// The test runs itself again in a process where every other thread blocks the signals, so only
/// the end of the limit can let one through.
#[test]
fn a_hold_ends_after_its_limit() -> std::io::Result<()> {
    use std::os::unix::process::{CommandExt, ExitStatusExt};
    if std::env::var_os("HOLD").is_some() {
        let _hold = Hold::new();
        thread::sleep(20 * LONGEST);
        return Ok(());
    }
    let mut again = std::process::Command::new(std::env::current_exe()?);
    again.args(["--exact", "hold::a_hold_ends_after_its_limit"]);
    // SAFETY: the call is safe between fork and exec.
    unsafe {
        again.env("HOLD", "").pre_exec(|| {
            libc::pthread_sigmask(libc::SIG_BLOCK, &signals(), ptr::null_mut());
            Ok(())
        })
    };
    let mut held = again.spawn()?;
    let id = i32::try_from(held.id()).map_err(std::io::Error::other)?;
    let end = loop {
        if let Some(end) = held.try_wait()? {
            break end;
        }
        // SAFETY: kill takes no pointers, and the process belongs to this test.
        unsafe { libc::kill(id, libc::SIGTERM) };
        thread::sleep(LONGEST / 10);
    };
    assert_eq!(end.signal(), Some(libc::SIGTERM));
    Ok(())
}
