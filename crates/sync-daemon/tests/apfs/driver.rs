use super::{busy, events, images, scenario};
use nix::unistd::geteuid;
use serde_json::Value;
use std::fs::File;
use std::io::{self, Read, Seek};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::{env, fs};

fn hosted() -> io::Result<PathBuf> {
    if geteuid().is_root()
        || env::var("GITHUB_ACTIONS").as_deref() != Ok("true")
        || env::var("RUNNER_ENVIRONMENT").as_deref() != Ok("github-hosted")
        || env::var("RUNNER_OS").as_deref() != Ok("macOS")
    {
        return Err(io::Error::other("Requires a standard hosted macOS runner"));
    }
    let temp = env::var_os("RUNNER_TEMP").ok_or_else(|| io::Error::other("Missing runner temp"))?;
    Path::new(&temp).canonicalize()
}

pub(super) fn run() -> io::Result<()> {
    let temp = hosted()?;
    if let Some(case) = env::var_os("APFS_CASE") {
        let root = env::current_dir()?;
        let meta = root.metadata()?;
        if root.parent() != Some(&temp)
            || !root
                .file_name()
                .is_some_and(|s| s.as_encoded_bytes().starts_with(b"apfs-"))
            || meta.uid() != geteuid().as_raw()
            || meta.mode() & 0o777 != 0o700
        {
            return Err(io::Error::other("Expected private APFS scratch"));
        }
        return match case.to_str() {
            Some(name @ ("overwrite" | "nested" | "candidate")) => {
                std::panic::set_hook(Box::new(|info| {
                    if let Some(at) = info.location() {
                        eprintln!("APFS assertion_line={}", at.line());
                    }
                    let message = info.payload_as_str().unwrap_or_default();
                    for reason in [
                        "no-clobber: replacement bytes changed",
                        "Music plan crossed a nested volume",
                    ] {
                        if message.contains(reason) {
                            eprintln!("APFS rejected={reason}");
                        }
                    }
                }));
                scenario(name).inspect_err(|e| eprintln!("APFS scenario_error={:?}", e.kind()))
            }
            _ => Err(io::Error::other("Unexpected APFS case")),
        };
    }
    let test = env::current_exe()?;
    digest("sync-daemon", Path::new(env!("CARGO_BIN_EXE_sync-daemon")))?;
    digest("apfs", &test)?;
    exercise(&temp, &test, "overwrite")?;
    nested_control(&temp)?;
    exercise(&temp, &test, "candidate")?;
    File::create_new(temp.join("apfs-complete"))?;
    Ok(())
}

fn digest(name: &str, path: &Path) -> io::Result<()> {
    let output = Command::new("/usr/bin/shasum")
        .args(["-a", "256"])
        .stdin(File::open(path)?)
        .output()?;
    let text = String::from_utf8_lossy(&output.stdout);
    let hash = text.split_whitespace().next().unwrap_or_default();
    if !output.status.success() || hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Err(io::Error::other("Missing artifact digest"));
    }
    eprintln!("APFS binary={name} sha256={hash}");
    Ok(())
}

fn nested_control(temp: &Path) -> io::Result<()> {
    let copy = tempfile::tempdir_in(temp)?;
    let mut archive = tempfile::tempfile_in(temp)?;
    let status = Command::new("git")
        .current_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/../.."))
        .args(["archive", "HEAD"])
        .stdout(archive.try_clone()?)
        .status()?;
    if !status.success() {
        return Err(io::Error::other("Could not archive tested commit"));
    }
    archive.rewind()?;
    if !Command::new("/usr/bin/tar")
        .current_dir(copy.path())
        .args(["-xf", "-"])
        .stdin(archive)
        .status()?
        .success()
    {
        return Err(io::Error::other("Could not unpack nested control"));
    }
    let source = copy.path().join("crates/sync-core/src/folders/local.rs");
    let original = fs::read_to_string(&source)?;
    let guard = "if opened.dev() != dir.metadata()?.dev() {\n                return Err(io::Error::other(\"Select nested volumes separately.\"));\n            }";
    if original.matches(guard).count() != 1 {
        return Err(io::Error::other("Expected exactly one nested volume guard"));
    }
    fs::write(source, original.replace(guard, ""))?;
    eprintln!("APFS control=nested removed=device-check-only");
    let build = Command::new(env!("CARGO"))
        .current_dir(copy.path())
        .env("CARGO_TARGET_DIR", copy.path().join("target"))
        .args([
            "test",
            "--frozen",
            "--quiet",
            "-p",
            "sync-daemon",
            "--features",
            "fixture",
            "--test",
            "apfs",
            "--no-run",
            "--message-format=json-render-diagnostics",
        ])
        .stderr(Stdio::inherit())
        .output()?;
    if !build.status.success() {
        return Err(io::Error::other("Nested volume control build failed"));
    }
    for line in build
        .stdout
        .split(|&b| b == b'\n')
        .filter(|s| !s.is_empty())
    {
        let row: Value = serde_json::from_slice(line)?;
        if row["reason"] == "compiler-artifact"
            && row["target"]["name"] == "apfs"
            && let Some(exe) = row["executable"].as_str()
        {
            return exercise(temp, Path::new(exe), "nested");
        }
    }
    Err(io::Error::other("Missing nested volume control executable"))
}

fn exercise(temp: &Path, test: &Path, case: &str) -> io::Result<()> {
    let root = tempfile::Builder::new()
        .prefix("apfs-")
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(temp)?
        .keep();
    eprintln!("APFS case={case} start");
    let result = images::create(&root).and_then(|()| execute(temp, &root, test, case));
    if let Err(error) = &result {
        eprintln!("APFS case={case} failed: {error}");
    }
    let overwrite = case == "overwrite" && result.is_ok();
    let observation = overwrite.then(|| busy::observe(&root));
    let cleanup = cleanup(&root, observation);
    match &cleanup {
        Ok(()) => eprintln!(
            "APFS case={case} cleanup=passed images=detached profile=released scratch=removed"
        ),
        Err(error) => eprintln!("APFS case={case} cleanup=failed: {error}"),
    }
    result.and(cleanup)
}

fn cleanup(root: &Path, observation: Option<busy::Observation>) -> io::Result<()> {
    images::detach(root).inspect_err(|_| {
        if let Some(observation) = observation {
            observation.after_failure(root);
        }
    })?;
    for profile in ["profile", "retry"] {
        let lock = root.join(profile).join("owner.lock");
        if lock.try_exists()? {
            File::open(lock)?.try_lock()?;
        }
    }
    fs::remove_dir_all(root)
}

fn execute(temp: &Path, root: &Path, test: &Path, case: &str) -> io::Result<()> {
    let mut log = tempfile::tempfile_in(root)?;
    let mut command = Command::new(test);
    command
        .args(["--exact", "drive_replacement_boundary", "--nocapture"])
        .current_dir(root)
        .env_clear()
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .env("HOME", root)
        .env("TMPDIR", root)
        .env("GITHUB_ACTIONS", "true")
        .env("RUNNER_ENVIRONMENT", "github-hosted")
        .env("RUNNER_OS", "macOS")
        .env("RUNNER_TEMP", temp)
        .env("APFS_REVISION", env::var_os("APFS_REVISION").unwrap())
        .env("APFS_CASE", case)
        .stdout(Stdio::null())
        .stderr(log.try_clone()?);
    let status = events::group(&mut command, 180);
    log.rewind()?;
    let mut text = String::new();
    log.read_to_string(&mut text)?;
    for line in text.lines().filter(|s| s.starts_with("APFS ")) {
        eprintln!("{line}");
    }
    let status = status?;
    if !accepted(case, status.code(), &text) {
        return Err(io::Error::other(format!(
            "Unexpected APFS outcome: {status}"
        )));
    }
    eprintln!("APFS case={case} {status} oracle=passed");
    Ok(())
}

fn accepted(case: &str, code: Option<i32>, text: &str) -> bool {
    match (case, code) {
        ("overwrite", Some(101)) => {
            text.contains("APFS probe=same-length-overwrite")
                && text.contains("APFS rejected=no-clobber: replacement bytes changed")
        }
        ("nested", Some(101)) => {
            text.contains("APFS probe=nested-volume")
                && text.contains("APFS rejected=Music plan crossed a nested volume")
        }
        ("candidate", Some(0)) => {
            text.contains("APFS restart before-detach visible_holders=")
                && text.contains("APFS recovery=complete loopback_validations=6")
                && text.contains(super::download::COMPLETE)
                && text.contains(super::download::AUTOMATIC)
                && text.contains(super::download::FIRST)
        }
        _ => false,
    }
}

#[test]
fn controls_require_the_expected_failure_and_candidate_must_finish() {
    for (case, probe, failure) in [
        (
            "overwrite",
            "APFS probe=same-length-overwrite",
            "no-clobber: replacement bytes changed",
        ),
        (
            "nested",
            "APFS probe=nested-volume",
            "Music plan crossed a nested volume",
        ),
    ] {
        let log = format!("{probe}\nAPFS rejected={failure}");
        assert!(accepted(case, Some(101), &log));
        assert!(!accepted(case, Some(0), &log));
        assert!(!accepted(case, Some(101), probe));
        assert!(!accepted(case, Some(101), failure));
        assert!(!accepted("candidate", Some(101), &log));
    }
    assert!(!accepted("candidate", Some(0), ""));
    let complete = "APFS recovery=complete loopback_validations=6";
    let holders = "APFS restart before-detach visible_holders={}";
    let download = super::download::COMPLETE;
    let lines = [
        holders,
        complete,
        download,
        super::download::AUTOMATIC,
        super::download::FIRST,
    ];
    let full = lines.join("\n");
    for line in lines {
        let partial = full.replace(line, "");
        assert!(!accepted("candidate", Some(0), &partial));
    }
    assert!(accepted("candidate", Some(0), &full));
}
