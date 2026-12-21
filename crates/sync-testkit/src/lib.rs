//! Isolated environments and scenarios for Sync tests.
#![cfg(any(target_os = "macos", target_os = "linux", windows))]

pub mod api;
mod capabilities;
#[cfg_attr(windows, path = "runner/windows.rs")]
pub mod runner;
#[cfg(not(windows))]
pub mod scratch;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub mod ubuntu;

use std::io;
use std::path::Path;
use std::time::{Duration, Instant, SystemTime};
use std::{fs, thread};

pub fn fixture_file(path: &Path) -> io::Result<fs::File> {
    let mut options = fs::OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(nix::libc::O_NONBLOCK | nix::libc::O_NOFOLLOW);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = options.read(true).open(path)?;
    let metadata = file.metadata()?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(io::ErrorKind::InvalidData.into());
        }
    }
    if !metadata.is_file() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(file)
}

pub fn clock(root: &Path) -> io::Result<SystemTime> {
    match fs::read_to_string(root.join("clock-ms")) {
        Ok(ms) => SystemTime::UNIX_EPOCH
            .checked_add(Duration::from_millis(ms.parse().map_err(io::Error::other)?))
            .ok_or_else(|| io::ErrorKind::InvalidData.into()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(SystemTime::now()),
        Err(error) => Err(error),
    }
}

pub fn replica(root: &Path) -> io::Result<Vec<(u64, String, Vec<u8>)>> {
    use std::io::Read;
    if root.join("source-timeout").try_exists()? {
        return Err(io::ErrorKind::TimedOut.into());
    }
    let input = fs::File::open(root.join("replica.json"))?;
    let mut bytes = Vec::new();
    input.take(131_073).read_to_end(&mut bytes)?;
    if bytes.len() > 131_072 {
        return Err(io::Error::other("Reduce the synthetic replica to 128 KiB."));
    }
    Ok(serde_json::from_slice(&bytes)?)
}

pub fn connect_fixture(root: &Path) -> io::Result<()> {
    api::reject_ambient_auth()?;
    let endpoint = fs::read_to_string(root.join("endpoint"))?;
    let token = fs::read_to_string(root.join("credential"))?;
    let client = api::Client::new(&endpoint, token)?;
    if root.join("deny-network").try_exists()? {
        return Err(io::Error::other(
            "Fixture tried to dial after invalid input.",
        ));
    }
    let reply = client.request("GET /v2/oauth2/validate", "", &[])?;
    let validation = reply.json()?;
    if reply.status != 200 || validation["result"] != true || validation["user_id"] != 7 {
        return Err(io::Error::other("Fixture authentication failed."));
    }
    Ok(())
}

pub fn save_barrier(root: &Path, phase: &str) -> io::Result<()> {
    let gate = root.join("hold");
    let held = || match fs::read_to_string(&gate) {
        Ok(name) => Ok(name == phase),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    };
    if held()? {
        fs::write(root.join("paused"), phase)?;
        let deadline = Instant::now() + Duration::from_secs(2);
        while held()? {
            if Instant::now() >= deadline {
                return Err(io::Error::other("Save barrier timeout."));
            }
            thread::sleep(Duration::from_millis(5));
        }
    }
    Ok(())
}
