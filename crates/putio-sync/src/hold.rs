//! Keep Ctrl-C, a closed terminal and a kill out of a change that must not end halfway.

use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::time::Duration;
use std::{mem, ptr, thread};

/// A system that never answers must not hold the client for longer.
const LONGEST: Duration = Duration::from_secs(60);

/// While this lives, the signals wait. The end of it lets them through, so the client then ends as
/// the user wanted.
pub struct Hold {
    earlier: libc::sigset_t,
    again: Sender<()>,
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
        let (again, wait) = mpsc::channel();
        // Signals go to any thread that accepts them. This one starts to after the longest wait.
        thread::spawn(move || {
            loop {
                match wait.recv_timeout(LONGEST) {
                    Ok(()) => (),
                    // SAFETY: the set lives through the call.
                    Err(RecvTimeoutError::Timeout) => unsafe {
                        libc::pthread_sigmask(libc::SIG_UNBLOCK, &signals(), ptr::null_mut());
                    },
                    Err(RecvTimeoutError::Disconnected) => return,
                }
            }
        });
        Self { earlier, again }
    }

    /// Give the next step the full time.
    pub fn renew(&self) {
        let _ = self.again.send(());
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
