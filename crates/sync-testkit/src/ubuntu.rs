use std::fs::{self, File};
use std::io::{self, Read};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};
use std::{env, thread};

const TEMPLATE: &str = include_str!("../../../testing/environments/ubuntu.yaml");

pub fn run() -> io::Result<()> {
    crate::api::reject_ambient_auth()?;
    if !crate::runner::checkout_root() {
        return Err(io::Error::other(crate::runner::ROOT_REMEDY));
    }
    crate::runner::require_clean_source()?;
    let temp = env::temp_dir().canonicalize()?;
    let stat = nix::sys::statfs::statfs(&temp)?;
    if temp.starts_with(env::current_dir()?)
        || stat
            .blocks_available()
            .saturating_mul(u64::from(stat.block_size()))
            < 20 * 1024 * 1024 * 1024
    {
        return Err(io::Error::other(
            "Use scratch storage outside the checkout with 20 GiB free.",
        ));
    }
    let mut guardian = Command::new(env::current_exe()?)
        .arg("__ubuntu")
        .process_group(0)
        .stdin(Stdio::piped())
        .spawn()?;
    let lease = guardian.stdin.take();
    let status = guardian.wait()?;
    drop(lease);
    if !status.success() {
        return Err(io::Error::other("Ubuntu replay or cleanup failed."));
    }
    Ok(())
}

struct Lease<'a> {
    root: &'a Path,
    owner: mpsc::Receiver<()>,
}

impl Lease<'_> {
    fn lima(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new("limactl");
        cmd.env_clear()
            .current_dir(self.root)
            .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin:/opt/homebrew/bin")
            .env("HOME", self.root)
            .env("TMPDIR", self.root)
            .env("XDG_CACHE_HOME", self.root.join("cache"))
            .env("LIMA_HOME", self.root.join("l"))
            .arg("--tty=false")
            .args(args)
            .stdin(Stdio::null());
        cmd
    }

    fn step(&self, command: &mut Command, seconds: u64, cleanup: bool) -> io::Result<()> {
        let check_owner = || {
            if cleanup || matches!(self.owner.try_recv(), Err(mpsc::TryRecvError::Empty)) {
                Ok(())
            } else {
                Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "Ubuntu owner disconnected.",
                ))
            }
        };
        check_owner()?;
        let end = Instant::now() + Duration::from_secs(seconds);
        let mut child = command.process_group(0).spawn()?;
        loop {
            if let Some(status) = child.try_wait()? {
                return if status.success() {
                    Ok(())
                } else {
                    Err(io::Error::other(format!("Ubuntu step exited {status}")))
                };
            }
            if Instant::now() >= end {
                crate::scratch::stop_group(&mut child)?;
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "Ubuntu step deadline exceeded.",
                ));
            }
            if let Err(error) = check_owner() {
                crate::scratch::stop_group(&mut child)?;
                return Err(error);
            }
            thread::sleep(Duration::from_millis(100));
        }
    }

    fn exercise(&self) -> io::Result<()> {
        fs::write(self.root.join("ubuntu.yaml"), TEMPLATE)?;
        let archive = self.root.join("source.tar");
        self.step(
            Command::new("git")
                .args(["archive", "--format=tar", "HEAD"])
                .stdout(File::create(&archive)?)
                .stdin(Stdio::null()),
            30,
            false,
        )?;
        self.step(
            &mut self.lima(&["start", "--name=sync", "--timeout=5m", "ubuntu.yaml"]),
            600,
            false,
        )?;
        eprintln!("Ubuntu ready; starting isolated replay.");
        self.step(
            self.lima(&[
                "shell", "--workdir=/home/contributor.guest", "sync", "bash", "-ec",
                "cat > source.tar; mkdir repo; cd repo; tar xf ../source.tar; exec bash testing/environments/ubuntu.sh",
            ])
            .stdin(File::open(archive)?),
            900,
            false,
        )
    }

    fn remove(&self) -> io::Result<()> {
        let instance = self.root.join("l/sync");
        if instance.try_exists()? {
            self.step(&mut self.lima(&["delete", "--force", "sync"]), 60, true)?;
        }
        if instance.try_exists()? {
            return Err(io::Error::other("Ubuntu lease still present."));
        }
        Ok(())
    }
}

pub fn supervise() -> io::Result<()> {
    crate::api::reject_ambient_auth()?;
    let root = tempfile::Builder::new()
        .prefix("vm-")
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()?;
    if root.path().as_os_str().len() > 55 {
        return Err(io::Error::other("Use a shorter TMPDIR for Lima sockets."));
    }
    let (tx, owner) = mpsc::channel();
    thread::spawn(move || {
        let _ = io::stdin().read(&mut [0]);
        let _ = tx.send(());
    });
    let lease = Lease {
        root: root.path(),
        owner,
    };
    let result = lease.exercise();
    if let Err(error) = lease.remove() {
        eprintln!("Inspect retained isolated lease: {}", root.keep().display());
        return Err(error);
    }
    root.close()?;
    eprintln!("Ubuntu lease removed.");
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixStream;

    #[test]
    fn owner_loss_between_steps_allows_only_cleanup() -> io::Result<()> {
        for notify in [true, false] {
            let root = tempfile::tempdir()?;
            let (tx, owner) = mpsc::channel();
            let lease = Lease {
                root: root.path(),
                owner,
            };
            let marker = root.path().join("lease");
            lease.step(Command::new("/bin/mkdir").arg(&marker), 3, false)?;
            if notify {
                tx.send(()).map_err(io::Error::other)?;
            }
            drop(tx);
            let mut next = Command::new(root.path().join("missing"));
            let error = lease.step(&mut next, 3, false).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::Interrupted);
            lease.step(Command::new("/bin/rmdir").arg(&marker), 3, true)?;
            assert!(!marker.try_exists()?);
        }
        Ok(())
    }

    #[test]
    fn interruption_and_deadline_close_the_grandchild_pipe() -> io::Result<()> {
        for reason in [io::ErrorKind::Interrupted, io::ErrorKind::TimedOut] {
            let root = tempfile::tempdir()?;
            let (tx, owner) = mpsc::channel();
            let lease = Lease {
                root: root.path(),
                owner,
            };
            let (mut reader, writer) = UnixStream::pair()?;
            reader.set_read_timeout(Some(Duration::from_secs(3)))?;
            let mut command = Command::new("/bin/sh");
            command
                .args(["-c", "(printf R; exec /bin/sleep 10) & wait"])
                .env_clear()
                .stdout(Stdio::from(OwnedFd::from(writer)));
            let mut unrelated = Command::new("/bin/cat").stdin(Stdio::piped()).spawn()?;
            thread::scope(|scope| -> io::Result<()> {
                let task = scope.spawn(move || {
                    let seconds = if reason == io::ErrorKind::Interrupted {
                        5
                    } else {
                        1
                    };
                    lease.step(&mut command, seconds, false)
                });
                let mut ready = [0];
                reader.read_exact(&mut ready)?;
                assert_eq!(ready, [b'R']);
                if reason == io::ErrorKind::Interrupted {
                    tx.send(()).map_err(io::Error::other)?;
                }
                let result = task.join().expect("step thread");
                assert_eq!(result.unwrap_err().kind(), reason);
                assert_eq!(reader.read(&mut ready)?, 0);
                Ok(())
            })?;
            assert!(unrelated.try_wait()?.is_none());
            assert!(unrelated.wait()?.success());
            root.close()?;
        }
        Ok(())
    }
}
