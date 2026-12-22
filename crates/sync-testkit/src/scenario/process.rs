use nix::fcntl::{FcntlArg, FdFlag, OFlag, fcntl};
use nix::pty::{Winsize, openpty};
use nix::sys::termios::{Termios, tcgetattr};
use std::fs::File;
use std::io::{self, BufRead, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};
use std::{env, thread};
use sync_testkit::scratch::Scratch;

pub fn home() -> io::Result<Scratch> {
    Scratch::open()
}

pub fn binary(name: &str) -> io::Result<PathBuf> {
    Ok(env::current_exe()?.with_file_name(name))
}

pub fn isolated(root: &Path, program: &Path) -> Command {
    let mut command = Command::new(program);
    command
        .env_clear()
        .current_dir(root)
        .env("HOME", root)
        .env("XDG_CONFIG_HOME", root)
        .env("XDG_DATA_HOME", root)
        .env("XDG_CACHE_HOME", root)
        .env("TMPDIR", root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

pub fn wait(reason: &str, mut ready: impl FnMut() -> io::Result<bool>) -> io::Result<()> {
    until(reason, Duration::from_secs(5), &mut ready)
}

fn until(
    reason: &str,
    timeout: Duration,
    mut ready: impl FnMut() -> io::Result<bool>,
) -> io::Result<()> {
    let deadline = Instant::now() + timeout;
    while !ready()? {
        if Instant::now() > deadline {
            return Err(io::Error::other(format!("Timeout: {reason}")));
        }
        thread::sleep(Duration::from_millis(10));
    }
    Ok(())
}

pub struct Worker {
    child: Child,
    lines: mpsc::Receiver<String>,
}

impl Worker {
    pub fn start(command: &mut Command) -> io::Result<Self> {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let pipe = child
            .stdout
            .take()
            .ok_or_else(|| io::Error::other("Missing worker output."))?;
        let (send, lines) = mpsc::channel();
        thread::spawn(move || {
            for line in io::BufReader::new(pipe).lines().map_while(Result::ok) {
                if send.send(line).is_err() {
                    break;
                }
            }
        });
        Ok(Self { child, lines })
    }

    pub fn next(&self) -> io::Result<String> {
        self.lines
            .recv_timeout(Duration::from_secs(8))
            .map_err(io::Error::other)
    }

    pub fn resume(&mut self) -> io::Result<()> {
        let pipe = self
            .child
            .stdin
            .take()
            .ok_or_else(|| io::Error::other("Missing lease pipe."))?;
        writeln!(&pipe, "run")
    }

    pub fn interrupt(&mut self) -> io::Result<()> {
        self.child.kill()?;
        self.child.wait()?;
        Ok(())
    }

    fn reap(&mut self) -> io::Result<bool> {
        self.child.stdin.take();
        until("worker cleanup", Duration::from_secs(15), || {
            Ok(self.child.try_wait()?.is_some())
        })?;
        if let Some(pipe) = self.child.stderr.take() {
            let mut error = String::new();
            pipe.take(8192).read_to_string(&mut error)?;
            eprint!("{error}");
        }
        Ok(self.child.wait()?.success())
    }

    pub fn finish(mut self) -> io::Result<bool> {
        self.reap()
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        if self.child.stderr.is_some() {
            let _ = self.reap();
        }
    }
}

pub struct Process(pub Child, bool);

impl Process {
    pub fn spawn(command: &mut Command) -> io::Result<Self> {
        Ok(Self(command.spawn()?, false))
    }

    pub fn try_usage(
        &mut self,
    ) -> io::Result<Option<(std::process::ExitStatus, nix::libc::rusage)>> {
        use nix::libc;
        use std::os::unix::process::ExitStatusExt;
        let mut status = 0;
        let mut usage = std::mem::MaybeUninit::uninit();
        // SAFETY: wait4 initializes both outputs only when it returns the requested child PID.
        let pid = unsafe {
            libc::wait4(
                self.0.id() as libc::pid_t,
                &mut status,
                libc::WNOHANG,
                usage.as_mut_ptr(),
            )
        };
        if pid > 0 {
            self.1 = true;
            return Ok(Some((std::process::ExitStatus::from_raw(status), unsafe {
                usage.assume_init()
            })));
        }
        if pid < 0 {
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error);
            }
        }
        Ok(None)
    }

    pub fn kill(&mut self) -> io::Result<()> {
        self.0.kill()?;
        self.0.wait()?;
        Ok(())
    }

    pub fn output(mut self) -> io::Result<Output> {
        wait("child exit", || Ok(self.0.try_wait()?.is_some()))?;
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        if let Some(pipe) = self.0.stdout.take() {
            pipe.take(8192).read_to_end(&mut stdout)?;
        }
        if let Some(pipe) = self.0.stderr.take() {
            pipe.take(8192).read_to_end(&mut stderr)?;
        }
        Ok(Output {
            status: self.0.wait()?,
            stdout,
            stderr,
        })
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        if !self.1 && self.0.try_wait().is_ok_and(|s| s.is_none()) {
            let _ = self.kill();
        }
    }
}

pub fn cli(root: &Path, args: &[&str]) -> io::Result<Process> {
    Process::spawn(
        isolated(root, &binary("putio-sync")?)
            .args(["--profile", "."])
            .args(args),
    )
}

pub struct Terminal<'a> {
    pub child: Process,
    master: File,
    original: Termios,
    frames: &'a mut Vec<String>,
}

impl<'a> Terminal<'a> {
    pub fn start(root: &Path, frames: &'a mut Vec<String>) -> io::Result<Self> {
        let size = Winsize {
            ws_row: 24,
            ws_col: 80,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        let pty = openpty(Some(&size), None)?;
        let original = tcgetattr(&pty.master)?;
        fcntl(&pty.master, FcntlArg::F_SETFD(FdFlag::FD_CLOEXEC))?;
        fcntl(&pty.slave, FcntlArg::F_SETFD(FdFlag::FD_CLOEXEC))?;
        fcntl(&pty.master, FcntlArg::F_SETFL(OFlag::O_NONBLOCK))?;
        let child = Process::spawn(
            isolated(root, &binary("putio-sync")?)
                .args(["--profile", ".", "tui"])
                .stdin(pty.slave.try_clone()?)
                .stdout(pty.slave),
        )?;
        Ok(Self {
            child,
            master: File::from(pty.master),
            original,
            frames,
        })
    }

    pub fn resize(&self) -> io::Result<()> {
        let status = Process::spawn(
            Command::new("/bin/stty")
                .args(["rows", "30", "cols", "100"])
                .stdin(self.master.try_clone()?)
                .env_clear(),
        )?
        .output()?;
        if !status.status.success() {
            return Err(io::Error::other("PTY resize failed."));
        }
        Ok(())
    }

    pub fn expect(&mut self, text: &str) -> io::Result<()> {
        let mut seen = Vec::new();
        wait(text, || {
            let mut buf = [0; 2048];
            match self.master.read(&mut buf) {
                Ok(0) => return Err(io::Error::other("TUI detached.")),
                Ok(n) => seen.extend_from_slice(&buf[..n]),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => (),
                Err(e) => return Err(e),
            }
            if seen.len() > 8192 {
                return Err(io::Error::other("PTY output budget exceeded."));
            }
            let rendered = String::from_utf8_lossy(&seen);
            if let Some((_, matched)) = rendered.match_indices(text).next() {
                self.frames.push(matched.to_owned());
                return Ok(true);
            }
            Ok(false)
        })
    }

    pub fn quit(mut self) -> io::Result<()> {
        self.master.write_all(b"q\n")?;
        if !self.child.output()?.status.success() || tcgetattr(&self.master)? != self.original {
            return Err(io::Error::other("TUI quit failed."));
        }
        Ok(())
    }
}
