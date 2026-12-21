use serde_json::{Value, json};
use std::io;
use std::path::Path;
use std::process::Command;

pub const DISK_MIB: u64 = 2048;
pub const ROOT_REMEDY: &str =
    "Run cargo xtask from the checkout root containing Cargo.toml and xtask/.";
pub const WINDOWS_REMEDY: &str =
    "Shared-state requires Windows clients and IPC. Run it on Linux or macOS.";
const IPC_REMEDY: &str = "Use a TMPDIR on a filesystem that supports Unix socket bind and connect.";
pub(crate) const REQUIRED: [&str; 6] = [
    "pty",
    "loopback",
    "unix_socket",
    "executable",
    "disk",
    "private_profile",
];

pub fn checkout_root() -> bool {
    Path::new("Cargo.toml").is_file()
        && Path::new("xtask/Cargo.toml").is_file()
        && (Path::new(".git").exists() || Path::new(".archive-revision").is_file())
}

pub fn revision() -> io::Result<String> {
    let revision = if Path::new(".git").exists() {
        output(Command::new("git").args(["rev-parse", "HEAD"]))?
    } else {
        std::fs::read_to_string(".archive-revision")?
            .trim()
            .to_owned()
    };
    if revision.len() != 40 || !revision.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(io::Error::other("Invalid source revision."));
    }
    Ok(revision)
}

pub fn require_clean_source() -> io::Result<()> {
    if Path::new(".git").exists()
        && !output(Command::new("git").args(["status", "--porcelain"]))?.is_empty()
    {
        return Err(io::Error::other(
            "Use a clean checkout for portable evidence.",
        ));
    }
    Ok(())
}

pub(crate) fn output(command: &mut Command) -> io::Result<String> {
    let result = command.output()?;
    if !result.status.success() {
        return Err(io::Error::other("Runner prerequisite unavailable."));
    }
    Ok(String::from_utf8(result.stdout)
        .map_err(io::Error::other)?
        .trim()
        .to_owned())
}

pub(crate) fn require_capabilities(platform: &Value, required: Option<&str>) -> io::Result<()> {
    if platform["os"] == "windows" {
        return Err(io::Error::other(WINDOWS_REMEDY));
    }
    if platform["unix_socket"] != true {
        return Err(io::Error::other(IPC_REMEDY));
    }
    if !REQUIRED.iter().all(|key| platform[key] == true)
        || required.is_some_and(|key| !REQUIRED.contains(&key))
    {
        return Err(io::Error::other("Missing required runner capability."));
    }
    Ok(())
}

pub fn doctor(json: bool) -> io::Result<bool> {
    let capabilities = crate::runner::probe()?;
    let result =
        require_capabilities(&capabilities, None).and_then(|()| crate::api::reject_ambient_auth());
    let ready = result.is_ok();
    let status = if ready { "passed" } else { "blocked" };
    let message = result.err().map(|e| e.to_string()).unwrap_or_default();
    if json {
        println!(
            "{}",
            json!({"check":"runner","version":2,"status":status,"capabilities":capabilities,"message":message})
        );
    } else {
        println!("{status}: runner {capabilities} {message}");
    }
    Ok(ready)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_socket_blocks_even_when_every_other_capability_is_available() {
        let mut platform = json!({"os":"linux"});
        for key in REQUIRED {
            platform[key] = json!(true);
        }
        assert!(require_capabilities(&platform, None).is_ok());
        platform["unix_socket"] = json!(false);
        assert_eq!(
            require_capabilities(&platform, None)
                .unwrap_err()
                .to_string(),
            IPC_REMEDY
        );
    }

    #[test]
    fn a_windows_probe_cannot_authorize_the_unix_scenario() {
        let mut platform =
            json!({"os":"windows","filesystem":"NTFS","file_symlink":true,"rename_sharing":true});
        for key in REQUIRED {
            platform[key] = json!(true);
        }
        assert_eq!(
            require_capabilities(&platform, None)
                .unwrap_err()
                .to_string(),
            WINDOWS_REMEDY
        );
    }
}
