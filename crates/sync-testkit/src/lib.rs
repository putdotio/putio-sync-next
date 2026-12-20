//! Isolated environments and scenarios for Sync tests.
#![cfg(any(target_os = "macos", target_os = "linux"))]

pub mod api;
pub mod runner;
pub mod scratch;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub mod ubuntu;

use std::io;
use std::path::Path;
use std::time::{Duration, Instant};
use std::{fs, thread};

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
    if gate.try_exists()? && fs::read_to_string(&gate)? == phase {
        fs::write(root.join("paused"), phase)?;
        let deadline = Instant::now() + Duration::from_secs(2);
        while gate.try_exists()? {
            if Instant::now() >= deadline {
                return Err(io::Error::other("Save barrier timeout."));
            }
            thread::sleep(Duration::from_millis(5));
        }
    }
    Ok(())
}
