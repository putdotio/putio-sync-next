#![cfg(any(target_os = "linux", target_os = "macos"))]

use std::process::{Command, Output};
use std::{env, fs, io};

fn xtask() -> Command {
    Command::new(env!("CARGO_BIN_EXE_xtask"))
}

#[cfg(target_os = "linux")]
#[test]
fn running_xtask_can_probe_after_cargo_replaces_its_executable() -> io::Result<()> {
    let dir = env::temp_dir().join(format!("reexec-{}", std::process::id()));
    fs::create_dir(&dir)?;
    let path = dir.join("xtask");
    fs::copy(env!("CARGO_BIN_EXE_xtask"), &path)?;
    let executable = fs::File::open(&path)?;
    fs::remove_file(path)?;
    fs::remove_dir(dir)?;
    let output = Command::new("/proc/self/fd/0")
        .stdin(executable)
        .current_dir(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(".."))
        .args([
            "scenario",
            "shared-state",
            "--require",
            "installed_client",
            "--json",
        ])
        .output()?;
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("Missing required runner capability"),
        "{output:?}"
    );
    expect(output, 3, "blocked");
    Ok(())
}
fn expect(output: Output, code: i32, status: &str) {
    assert_eq!(output.status.code(), Some(code), "{output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(stdout.lines().count(), 1);
    assert!(
        stdout.contains(&format!("\"status\":\"{status}\"")),
        "{stdout}"
    );
}

#[test]
fn bad_arguments_are_usage_errors_before_any_prerequisite_checks() -> io::Result<()> {
    for args in [
        "replay --json",
        "replay missing --seed 1 --json",
        "scenario shared-state --bundle --json",
        "scenario shared-state --seed invalid --json",
        "scenario shared-state --require --json",
        "scenario shared-state --bundle one --bundle two --json",
    ] {
        let output = xtask()
            .args(args.split_whitespace())
            .env("PUTIO_PASSWORD", "synthetic")
            .output()?;
        expect(output, 2, "usage");
    }
    Ok(())
}

#[test]
fn working_directory_error_names_the_checkout_root() -> io::Result<()> {
    for args in [
        "doctor --json",
        "scenario shared-state --json",
        "replay missing --json",
    ] {
        let output = xtask()
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .args(args.split_whitespace())
            .output()?;
        assert!(
            String::from_utf8_lossy(&output.stdout).contains("checkout root")
                || String::from_utf8_lossy(&output.stderr).contains("checkout root")
        );
        expect(output, 3, "blocked");
    }
    Ok(())
}

#[test]
fn destination_check_precedes_scratch_allocation() -> io::Result<()> {
    let root = env::temp_dir().join(format!("bundle-preflight-{}", std::process::id()));
    fs::create_dir(&root)?;
    let checkout = root.join("checkout");
    fs::create_dir_all(checkout.join("xtask"))?;
    fs::write(checkout.join("Cargo.toml"), "")?;
    fs::write(checkout.join("xtask/Cargo.toml"), "")?;
    fs::write(checkout.join(".archive-revision"), "1".repeat(40))?;
    let existing = root.join("existing.json");
    fs::write(&existing, "first")?;
    for path in [
        &existing,
        &checkout.join("in-tree.json"),
        &root.join("missing/report.json"),
    ] {
        let output = xtask()
            .args(["scenario", "shared-state", "--json", "--bundle"])
            .arg(path)
            .current_dir(&checkout)
            .env("TMPDIR", root.join("missing"))
            .output()?;
        assert!(String::from_utf8_lossy(&output.stderr).contains("Cannot prepare --bundle"));
        expect(output, 3, "blocked");
    }
    assert_eq!(fs::read(existing)?, b"first");
    fs::remove_dir_all(root)
}

#[test]
fn ipc_uses_a_relative_socket_in_a_private_directory() -> io::Result<()> {
    let dir = env::temp_dir().join(format!("ipc-{}-{}", std::process::id(), "x".repeat(110)));
    fs::create_dir(&dir)?;
    let probe = || xtask().current_dir(&dir).arg("__probe_ipc").status();
    let first = probe()?;
    fs::write(dir.join("owner.sock"), b"occupied")?;
    let second = probe()?;
    assert_eq!(fs::read(dir.join("owner.sock"))?, b"occupied");
    fs::remove_dir_all(dir)?;
    assert!(first.success());
    assert!(!second.success());
    Ok(())
}
