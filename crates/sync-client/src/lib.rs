#![cfg(any(target_os = "macos", target_os = "linux"))]

use nix::unistd::geteuid;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::{fs::MetadataExt, net::UnixStream};
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const SOCKET: &str = "owner.sock";
const VERSION: u16 = 4;
const MAX_FRAME: u64 = 2 * 1024 * 1024;

#[derive(Debug, Deserialize, Serialize)]
pub enum Command {
    Snapshot,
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

fn receive<T: DeserializeOwned>(stream: &UnixStream) -> io::Result<T> {
    let mut bytes = Vec::new();
    BufReader::new(stream.take(MAX_FRAME)).read_until(b'\n', &mut bytes)?;
    if bytes.last() != Some(&b'\n') {
        return Err(io::Error::other("Incomplete service message."));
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
    stream.set_read_timeout(Some(Duration::from_secs(60)))?;
    receive::<Reply>(&stream)?.map_err(io::Error::other)
}

pub fn respond(mut stream: UnixStream, handle: impl FnOnce(Command) -> Reply) -> io::Result<()> {
    check_peer(&stream)?;
    let command = receive(&stream)?;
    send(&mut stream, handle(command))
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
        let reader = std::thread::spawn(move || receive::<Command>(&server));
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
