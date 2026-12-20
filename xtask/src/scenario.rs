use crate::cargo;
use std::io;
use std::path::Path;
use std::process::{Command, ExitCode};
use std::{env, fs};

const LOST: &str = "lost acknowledged revision 2 after restart: observed revision 1";

fn build(dir: &Path, args: &[&str]) -> io::Result<()> {
    if !cargo(args).arg("--target-dir").arg(dir).status()?.success() {
        return Err(io::Error::other("Fixture build failed."));
    }
    Ok(())
}

fn replay(dir: &Path, name: &str, seed: u64, drop_writes: bool) -> io::Result<bool> {
    if drop_writes {
        let status = cargo(&[
            "rustc",
            "--frozen",
            "-p",
            "sync-daemon",
            "--features",
            "fixture",
        ])
        .arg("--target-dir")
        .arg(dir)
        .args(["--", "--cfg", "drop_persistence"])
        .status()?;
        if !status.success() {
            return Err(io::Error::other("Control build failed."));
        }
    }
    let output = Command::new(dir.join("debug/sync-testkit"))
        .arg(name)
        .arg(seed.to_string())
        .output()?;
    if output.status.success() {
        eprint!("{}", String::from_utf8_lossy(&output.stdout));
        return Ok(true);
    }
    let error = String::from_utf8_lossy(&output.stderr);
    if drop_writes && error.matches(LOST).count() == 2 {
        eprintln!("Failing control: {LOST} in both runs.");
        return Ok(false);
    }
    eprint!("{error}");
    Err(io::Error::other("Scenario failed."))
}

enum Run {
    Verify,
    Scenario,
    Control,
}

fn execute(name: &str, seed: u64, mode: Run) -> io::Result<bool> {
    if !cfg!(any(target_os = "macos", target_os = "linux")) {
        return Err(io::Error::other("Local scenarios need Linux or macOS."));
    }
    let dir = env::temp_dir().join(format!("sync-fixture-build-{}", std::process::id()));
    fs::create_dir(&dir)?;
    let result = (|| {
        build(
            &dir,
            &[
                "build",
                "--frozen",
                "-p",
                "sync-testkit",
                "-p",
                "putio-sync",
                "-p",
                "sync-daemon",
                "--features",
                "sync-daemon/fixture",
            ],
        )?;
        if !matches!(mode, Run::Control) {
            replay(&dir, name, seed, false)?;
        }
        match mode {
            Run::Scenario => Ok(true),
            Run::Control => replay(&dir, name, seed, true),
            Run::Verify => Ok(!replay(&dir, name, seed, true)?),
        }
    })();
    fs::remove_dir_all(&dir)?;
    result
}

pub fn verify() -> bool {
    execute("shared-state", 42, Run::Verify).unwrap_or_else(|error| {
        eprintln!("{error}");
        false
    })
}

pub fn run(args: &[String]) -> ExitCode {
    let usage = || {
        eprintln!(
            "cargo xtask scenario <shared-state|legacy> [--seed N] [--drop-persistence] [--json]"
        );
        ExitCode::from(2)
    };
    let Some(name @ ("shared-state" | "legacy")) = args.first().map(String::as_str) else {
        return usage();
    };
    let mut seed = 42;
    let mut json = false;
    let mut drop_writes = false;
    let mut flags = args[1..].iter();
    while let Some(flag) = flags.next() {
        match flag.as_str() {
            "--seed" => {
                let Some(value) = flags.next().and_then(|value| value.parse().ok()) else {
                    return usage();
                };
                seed = value;
            }
            "--json" => json = true,
            "--drop-persistence" if name == "shared-state" => drop_writes = true,
            _ => return usage(),
        }
    }
    let mode = if drop_writes {
        Run::Control
    } else {
        Run::Scenario
    };
    let passed = execute(name, seed, mode).unwrap_or_else(|error| {
        eprintln!("{error}");
        false
    });
    let status = if passed { "passed" } else { "failed" };
    if json {
        println!(
            r#"{{"check":"{name}","status":"{status}","seed":{seed},"drop_persistence":{drop_writes}}}"#
        );
    } else {
        println!("{status}: {name} seed {seed}");
    }
    if passed {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}
