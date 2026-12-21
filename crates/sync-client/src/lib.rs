#![cfg(any(target_os = "macos", target_os = "linux"))]

use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
use nix::unistd::geteuid;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::fs;
use std::io::{self, Read, Write};
use std::os::fd::AsFd;
use std::os::unix::{fs::MetadataExt, net::UnixStream};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub const SOCKET: &str = "owner.sock";
const VERSION: u16 = 6;
const MAX_FRAME: u64 = 2 * 1024 * 1024;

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
    Apply {
        token: String,
    },
    Pause {
        account: u64,
        revision: u64,
        name: String,
        paused: bool,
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
    pub link: Option<DeviceLink>,
    pub revision: u64,
    pub download_limit_kib: u32,
    pub warning: Option<String>,
    pub folders: Option<Folders>,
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
    pub items: Vec<PlanItem>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct PlanItem {
    pub path: PathBuf,
    pub remote: Option<u64>,
    pub action: Action,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub enum Action {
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
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct Preview {
    pub token: String,
    pub exclude: Vec<String>,
    pub pairs: Vec<Pair>,
    pub removed: Vec<String>,
    pub observations: Vec<Observation>,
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

pub fn check_profile(profile: &Path) -> io::Result<()> {
    let meta = fs::symlink_metadata(profile)?;
    if !meta.is_dir() || meta.uid() != geteuid().as_raw() || meta.mode() & 0o077 != 0 {
        return Err(io::Error::other("Use a private profile directory (0700)."));
    }
    Ok(())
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

fn send(stream: &mut UnixStream, message: impl Serialize) -> io::Result<()> {
    let mut frame = serde_json::to_vec(&(VERSION, message))?;
    frame.push(b'\n');
    if frame.len() as u64 > MAX_FRAME {
        return Err(io::Error::other("Service message exceeds the size limit."));
    }
    stream.write_all(&frame)
}

fn receive<T: DeserializeOwned>(mut stream: &UnixStream, timeout: Duration) -> io::Result<T> {
    let mut bytes = Vec::new();
    let deadline = Instant::now() + timeout;
    let mut fds = [PollFd::new(stream.as_fd(), PollFlags::POLLIN)];
    let mut buf = [0; 8192];
    while (bytes.len() as u64) < MAX_FRAME {
        let left = deadline.saturating_duration_since(Instant::now());
        let remaining = PollTimeout::try_from(left).map_err(io::Error::other)?;
        if left.is_zero() || poll(&mut fds, remaining)? == 0 {
            return Err(io::ErrorKind::TimedOut.into());
        }
        let n = stream.read(&mut buf)?;
        if n == 0 {
            return Err(io::Error::other("Incomplete service message."));
        }
        if let Some(end) = buf[..n].iter().position(|&b| b == b'\n') {
            bytes.extend_from_slice(&buf[..=end]);
            break;
        }
        bytes.extend_from_slice(&buf[..n]);
    }
    if bytes.last() != Some(&b'\n') || bytes.len() as u64 > MAX_FRAME {
        return Err(io::Error::other("Service message exceeds the size limit."));
    }
    let (version, message): (u16, T) = serde_json::from_slice(&bytes)?;
    if version != VERSION {
        return Err(io::Error::other("Incompatible service version."));
    }
    Ok(message)
}

pub fn call(profile: &Path, command: Command) -> io::Result<Snapshot> {
    check_profile(profile)?;
    let mut stream = UnixStream::connect(profile.join(SOCKET))?;
    check_peer(&stream)?;
    send(&mut stream, command)?;
    receive::<Reply>(&stream, Duration::from_secs(60))?.map_err(io::Error::other)
}

pub struct Responder(UnixStream);

impl Responder {
    pub fn reply(mut self, reply: Reply) -> io::Result<()> {
        send(&mut self.0, reply)
    }
}

pub fn request(stream: UnixStream) -> io::Result<(Command, Responder)> {
    check_peer(&stream)?;
    let command = receive(&stream, Duration::from_secs(1))?;
    Ok((command, Responder(stream)))
}

pub fn respond(stream: UnixStream, handle: impl FnOnce(Command) -> Reply) -> io::Result<()> {
    let (command, response) = request(stream)?;
    response.reply(handle(command))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuse_version_mismatch_before_dispatch() -> io::Result<()> {
        let (mut caller, server) = UnixStream::pair()?;
        caller.write_all(b"[1,\"Snapshot\"]\n")?;
        assert!(respond(server, |_| panic!("dispatched")).is_err());
        Ok(())
    }

    #[test]
    fn folder_commands_cross_the_old_frame_boundary_but_stay_bounded() -> io::Result<()> {
        let (mut caller, server) = UnixStream::pair()?;
        check_peer(&caller)?;
        check_peer(&server)?;
        let text = "#".repeat(8192);
        let reader =
            std::thread::spawn(move || receive::<Command>(&server, Duration::from_secs(3)));
        send(
            &mut caller,
            Command::Preview {
                account: 7,
                revision: 1,
                config: text.clone(),
            },
        )?;
        let Command::Preview { config, .. } = reader.join().expect("reader")? else {
            panic!("expected preview");
        };
        assert_eq!(text, config);
        assert!(
            send(&mut caller, "x".repeat(MAX_FRAME as usize))
                .unwrap_err()
                .to_string()
                .contains("size limit")
        );
        Ok(())
    }
}
