#![cfg(any(target_os = "macos", target_os = "linux", windows))]

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

mod answer;
#[cfg(all(windows, feature = "fixture-pipe"))]
pub mod pipe;
pub mod wire;
pub use answer::{Addition, Amount, Answer, Found, Refusal, Removal, Skipped};
#[cfg(unix)]
pub use unix::{Responder, SOCKET, call, check_profile, received, request, respond};

#[derive(Debug, Deserialize, Serialize)]
pub enum Command {
    Snapshot,
    Stop,
    Start,
    RescanLocal {
        account: u64,
        revision: u64,
        name: String,
    },
    PrepareLocal {
        account: u64,
        revision: u64,
        name: String,
        remote: u64,
        request: String,
    },
    Operation {
        account: u64,
        request: String,
        step: Step,
    },
    Login,
    Check {
        ticket: String,
    },
    Restore,
    Logout,
    SetLimit {
        revision: u64,
        kib: u32,
    },
    Folders,
    Plan {
        account: u64,
        name: String,
    },
    Browse {
        account: u64,
        parent: u64,
        after: Option<u64>,
    },
    Preview {
        account: u64,
        revision: u64,
        config: String,
    },
    /// Find a put.io folder by its path from the root.
    Find {
        path: String,
    },
    /// Preview a new download-only folder pair. A missing local folder is not an error.
    Add {
        account: u64,
        remote: u64,
        local: PathBuf,
    },
    /// Preview the end of a folder pair. This and its `Apply` work without put.io. Without an
    /// account, the name must be the only one.
    Remove {
        account: Option<u64>,
        name: String,
    },
    More {
        token: String,
        after: u64,
    },
    Apply {
        token: String,
    },
    Pause {
        account: u64,
        revision: u64,
        name: String,
        paused: bool,
    },
    /// Try the downloads again that failed too often.
    Retry {
        account: u64,
        name: String,
    },
    /// Download one file again that was deleted on this computer, or all of them in one folder.
    RestoreDeleted {
        account: u64,
        name: String,
        remote: u64,
    },
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub enum Step {
    Inspect,
    Stage,
    Verify,
    Commit,
    Retry,
    Cancel,
    Rollback,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub enum Outcome {
    Intent,
    Allocated,
    Staged,
    Verified,
    Ambiguous,
    RollingBack,
    RolledBack,
    Committed,
    Recovered,
    RemovedLocally,
    Cancelled,
    CleanupPending,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct Operation {
    pub request: String,
    pub pair: String,
    pub remote: u64,
    pub local: String,
    pub outcome: Outcome,
    pub retry: Option<Retry>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct Retry {
    pub attempts: u8,
    pub after: std::time::SystemTime,
    pub message: String,
}

#[derive(Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct DeviceLink {
    pub ticket: String,
    pub code: String,
}

impl std::fmt::Debug for DeviceLink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("DeviceLink [redacted]")
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct Snapshot {
    pub cursor: u64,
    pub stopped: bool,
    pub operation: Option<Operation>,
    pub account: Option<u64>,
    /// The name of the signed-in put.io user, once put.io sent it.
    pub user: Option<String>,
    pub link: Option<DeviceLink>,
    pub revision: u64,
    pub download_limit_kib: u32,
    pub warning: Option<String>,
    pub folders: Option<Folders>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer: Option<Answer>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct Folders {
    pub account: u64,
    pub choices: Vec<(u64, PathBuf)>,
    pub next: Option<(u64, u64)>,
    pub exclude: Vec<String>,
    pub pairs: Vec<Pair>,
    pub preview: Option<Preview>,
    pub plan: Option<Plan>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct Plan {
    pub name: String,
    pub token: String,
    /// How many changes are proposed. Deleted files follow them and do not count.
    pub total: u64,
    pub items: Vec<PlanItem>,
    pub next: Option<u64>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct PlanItem {
    pub path: PathBuf,
    pub remote: Option<u64>,
    pub action: Action,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub enum Action {
    /// The local file may already match. Sync is still reading it.
    Checking,
    /// put.io lists no checksum yet, so Sync cannot check a download.
    Unlisted,
    /// The folder of the file cannot have its put.io name on this computer.
    FolderName,
    /// The user deleted the file on this computer, and put.io still has it.
    Deleted,
    /// A folder with such files below it.
    DeletedInside,
    Download,
    Upload,
    Conflict,
    Blocked,
    RenameLocal,
    ReviewMissingLocal,
    ReviewMissingRemote,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub enum Mode {
    Download,
    TwoWay,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct Pair {
    pub name: String,
    pub local: PathBuf,
    pub remote: u64,
    pub remote_path: Option<PathBuf>,
    pub mode: Mode,
    pub download_limit_kib: Option<u32>,
    pub exclude: Vec<String>,
    pub paused: bool,
    pub unavailable: Option<String>,
    /// `None` when no file has to be downloaded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub downloads: Option<Downloads>,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct Downloads {
    pub running: u64,
    /// Files that start later without the user.
    pub waiting: u64,
    /// Files that failed three times and wait for Retry.
    pub held: u64,
    /// Bytes of the running files that are on this computer.
    pub received: u64,
    /// The full size of the running files.
    pub total: u64,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct Preview {
    pub token: String,
    pub exclude: Vec<String>,
    pub pairs: Vec<Pair>,
    pub removed: Vec<String>,
    pub total: u64,
    pub observations: Vec<Observation>,
    pub next: Option<u64>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct Observation {
    pub pair: String,
    pub remote_id: Option<u64>,
    pub path: PathBuf,
    pub directory: bool,
    pub excluded: bool,
}

pub type Reply = Result<Snapshot, String>;

#[cfg(unix)]
mod unix {
    use super::{Command, Reply, Snapshot, wire};
    use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
    use nix::unistd::geteuid;
    use std::fs;
    use std::io::{self, Read};
    use std::os::fd::AsFd;
    use std::os::unix::{fs::MetadataExt, net::UnixStream};
    use std::path::Path;
    use std::time::{Duration, Instant};
    use wire::send;

    pub const SOCKET: &str = "owner.sock";

    pub fn check_profile(profile: &Path) -> io::Result<()> {
        let meta = fs::symlink_metadata(profile)?;
        let path = profile.display();
        let why = if meta.is_symlink() {
            "It is a link. Use the folder that it names.".into()
        } else if !meta.is_dir() {
            "It is not a folder.".into()
        } else if meta.uid() != geteuid().as_raw() {
            "It belongs to another user.".into()
        } else if meta.mode() & 0o077 != 0 {
            format!("Other users can open it. Try: chmod 700 \"{path}\"")
        } else {
            return Ok(());
        };
        Err(io::Error::other(format!(
            "Sync cannot use the folder \"{path}\". {why}"
        )))
    }

    fn check_peer(stream: &UnixStream) -> io::Result<()> {
        #[cfg(target_os = "macos")]
        let uid = nix::unistd::getpeereid(stream)?.0.as_raw();
        #[cfg(target_os = "linux")]
        let uid =
            nix::sys::socket::getsockopt(stream, nix::sys::socket::sockopt::PeerCredentials)?.uid();
        if uid != geteuid().as_raw() {
            return Err(io::Error::other("Unexpected service user."));
        }
        let timeout = Some(Duration::from_secs(3));
        stream.set_read_timeout(timeout)?;
        stream.set_write_timeout(timeout)
    }

    struct TimedStream<'a> {
        stream: &'a UnixStream,
        deadline: Instant,
        idle: Option<Duration>,
    }

    impl Read for TimedStream<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let mut fds = [PollFd::new(self.stream.as_fd(), PollFlags::POLLIN)];
            let left = self.deadline.saturating_duration_since(Instant::now());
            let remaining = PollTimeout::try_from(left).map_err(io::Error::other)?;
            if left.is_zero() || poll(&mut fds, remaining)? == 0 {
                return Err(io::ErrorKind::TimedOut.into());
            }
            let count = self.stream.read(buf)?;
            if let Some(idle) = self.idle {
                self.deadline = Instant::now() + idle;
            }
            Ok(count)
        }
    }

    pub fn call(profile: &Path, command: Command) -> io::Result<Snapshot> {
        check_profile(profile)?;
        let mut stream = UnixStream::connect(profile.join(SOCKET))?;
        // The service may end at any moment, and each system reports that in its own way.
        let ended = |error: io::Error| match error.raw_os_error() {
            Some(_) => io::Error::new(io::ErrorKind::ConnectionReset, error),
            None => error,
        };
        check_peer(&stream).map_err(ended)?;
        send(&mut stream, command).map_err(ended)?;
        let idle = Duration::from_secs(60);
        wire::receive::<Reply>(TimedStream {
            stream: &stream,
            deadline: Instant::now() + idle,
            idle: Some(idle),
        })?
        .map_err(io::Error::other)
    }

    pub struct Responder(UnixStream);

    impl Responder {
        /// Tell the client that its command is still running.
        pub fn beat(&mut self) -> io::Result<()> {
            io::Write::write_all(&mut self.0, b" ")
        }

        pub fn reply(mut self, reply: Reply) -> io::Result<()> {
            send(&mut self.0, reply)
        }
    }

    pub fn request(stream: UnixStream) -> io::Result<(Command, Responder)> {
        check_peer(&stream)?;
        let command = wire::command(TimedStream {
            stream: &stream,
            deadline: Instant::now() + Duration::from_secs(1),
            idle: None,
        })?;
        accept(stream, command)
    }

    /// Decode a request whose bytes were already read from `stream`.
    pub fn received(stream: UnixStream, frame: &[u8]) -> io::Result<(Command, Responder)> {
        check_peer(&stream)?;
        let command = wire::command(frame)?;
        accept(stream, command)
    }

    fn accept(
        stream: UnixStream,
        command: Result<Command, Reply>,
    ) -> io::Result<(Command, Responder)> {
        let response = Responder(stream);
        match command {
            Ok(command) => Ok((command, response)),
            Err(reply) => {
                response.reply(reply)?;
                Err(io::ErrorKind::Unsupported.into())
            }
        }
    }

    pub fn respond(stream: UnixStream, handle: impl FnOnce(Command) -> Reply) -> io::Result<()> {
        let (command, response) = request(stream)?;
        response.reply(handle(command))
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::io::Write;

        #[test]
        fn refuse_version_mismatch_before_dispatch() -> io::Result<()> {
            let (mut caller, server) = UnixStream::pair()?;
            caller.write_all(b"[1,\"Snapshot\"]\n")?;
            assert!(respond(server, |_| panic!("dispatched")).is_err());
            let mut reply = String::new();
            caller.read_to_string(&mut reply)?;
            assert!(reply.contains("different versions"), "{reply}");
            Ok(())
        }

        #[test]
        fn a_beat_extends_an_idle_wait_but_not_a_deadline() -> io::Result<()> {
            for idle in [Some(Duration::from_millis(500)), None] {
                let (caller, server) = UnixStream::pair()?;
                let worker = std::thread::spawn(move || -> io::Result<()> {
                    let mut response = Responder(server);
                    for _ in 0..8 {
                        std::thread::sleep(Duration::from_millis(100));
                        response.beat()?;
                    }
                    response.reply(Err("done".into()))
                });
                let reply = wire::receive::<Reply>(TimedStream {
                    stream: &caller,
                    deadline: Instant::now() + Duration::from_millis(500),
                    idle,
                });
                assert_eq!(reply.is_ok(), idle.is_some());
                drop(caller);
                let _ = worker.join().expect("worker");
            }
            Ok(())
        }

        #[test]
        fn folder_commands_cross_the_old_frame_boundary_but_stay_bounded() -> io::Result<()> {
            let (mut caller, server) = UnixStream::pair()?;
            check_peer(&caller)?;
            check_peer(&server)?;
            let text = "#".repeat(8192);
            let reader = std::thread::spawn(move || request(server));
            send(
                &mut caller,
                Command::Preview {
                    account: 7,
                    revision: 1,
                    config: text.clone(),
                },
            )?;
            let (Command::Preview { config, .. }, _response) = reader.join().expect("reader")?
            else {
                panic!("expected preview");
            };
            assert_eq!(text, config);
            assert!(
                send(&mut caller, "x".repeat(wire::MAX_FRAME))
                    .unwrap_err()
                    .to_string()
                    .contains("size limit")
            );
            Ok(())
        }
    }
}
