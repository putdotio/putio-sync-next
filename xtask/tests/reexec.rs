#![cfg(target_os = "linux")]

use std::process::Command;
use std::{env, fs, io};

#[test]
fn running_xtask_can_probe_after_cargo_replaces_its_executable() -> io::Result<()> {
    let dir = env::temp_dir().join(format!("reexec-{}", std::process::id()));
    fs::create_dir(&dir)?;
    let path = dir.join("xtask");
    fs::copy(env!("CARGO_BIN_EXE_xtask"), &path)?;
    let executable = fs::File::open(&path)?;
    let writer = fs::OpenOptions::new().write(true).open(&path)?;
    fs::remove_file(path)?;
    fs::remove_dir(dir)?;
    let probe = || {
        Command::new("/proc/self/fd/0")
            .stdin(executable.try_clone()?)
            .current_dir(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(".."))
            .args([
                "scenario",
                "shared-state",
                "--require",
                "installed_client",
                "--json",
            ])
            .output()
    };
    assert_eq!(
        probe().unwrap_err().kind(),
        io::ErrorKind::ExecutableFileBusy
    );
    drop(writer);
    let output = probe()?;
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("Missing required runner capability"),
        "{output:?}"
    );
    assert_eq!(output.status.code(), Some(3), "{output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(stdout.lines().count(), 1);
    assert!(stdout.contains("\"status\":\"blocked\""), "{stdout}");
    Ok(())
}
