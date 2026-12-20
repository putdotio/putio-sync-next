#![cfg(any(target_os = "macos", target_os = "linux"))]

use nix::unistd::geteuid;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::{fs::MetadataExt, net::UnixStream};
use std::path::Path;
use std::time::Duration;

pub const SOCKET: &str = "owner.sock";
const VERSION: u16 = 1;

#[derive(Debug, Deserialize, Serialize)]
pub enum Command {
    Snapshot,
    SetLimit { revision: u64, kib: u32 },
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct Snapshot {
    pub revision: u64,
    pub download_limit_kib: u32,
    pub warning: Option<String>,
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
    stream.write_all(&frame)
}

fn receive<T: DeserializeOwned>(stream: &UnixStream) -> io::Result<T> {
    let mut bytes = Vec::new();
    BufReader::new(stream.take(4096)).read_until(b'\n', &mut bytes)?;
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
        caller.write_all(b"[2,\"Snapshot\"]\n")?;
        assert!(respond(server, |_| panic!("dispatched")).is_err());
        Ok(())
    }
}
