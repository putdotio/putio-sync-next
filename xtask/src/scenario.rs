use std::io;
use std::process::ExitCode;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod local {
    use super::{Run, io};
    use crate::cargo;
    use std::path::Path;
    use std::process::{Command, Stdio};
    use std::{
        env, fs, thread,
        time::{Duration, Instant},
    };
    use sync_testkit::scratch::Scratch;

    const LOST: &str = "lost acknowledged revision 2 after restart: observed revision 1";

    pub fn build(dir: &Path, control: bool) -> io::Result<Command> {
        let mut command = if control {
            cargo(&[
                "rustc",
                "--frozen",
                "-p",
                "sync-daemon",
                "--features",
                "fixture",
            ])
        } else {
            cargo(&[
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
            ])
        };
        command.arg("--target-dir").arg(dir).env("TMPDIR", dir);
        if control {
            command.args(["--", "--cfg", "drop_persistence"]);
        }
        Ok(command)
    }

    fn replay(scratch: &mut Scratch, name: &str, seed: u64, drop_writes: bool) -> io::Result<bool> {
        scratch.build(drop_writes)?;
        let output = Command::new(scratch.path().join("debug/sync-testkit"))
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

    fn interrupt_build(dir: &Path) -> io::Result<()> {
        let scope = dir.join("interruption");
        fs::create_dir(&scope)?;
        let mut child = Command::new(env::current_exe()?)
            .args(["scenario", "shared-state"])
            .env("TMPDIR", &scope)
            .env("CARGO_BUILD_JOBS", "1")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        let deadline = Instant::now() + Duration::from_secs(10);
        let started = loop {
            if child.try_wait()?.is_some() {
                return Err(io::Error::other("Build probe exited early."));
            }
            if fs::read_dir(&scope)?
                .flatten()
                .any(|e| e.path().join("debug/build").is_dir())
            {
                break true;
            }
            if Instant::now() >= deadline {
                break false;
            }
            thread::sleep(Duration::from_millis(10));
        };
        child.kill()?;
        child.wait()?;
        let deadline = Instant::now() + Duration::from_secs(5);
        while fs::read_dir(&scope)?.next().is_some() {
            if Instant::now() >= deadline {
                return Err(io::Error::other("Interrupted build left scratch files."));
            }
            thread::sleep(Duration::from_millis(20));
        }
        if !started {
            return Err(io::Error::other("Build probe did not start."));
        }
        fs::remove_dir(scope)
    }

    pub(super) fn execute(name: &str, seed: u64, mode: Run) -> io::Result<bool> {
        sync_testkit::api::reject_ambient_auth()?;
        let mut scratch = Scratch::open()?;
        if matches!(mode, Run::Verify) {
            interrupt_build(scratch.path())?;
        }
        if !matches!(mode, Run::Control) {
            replay(&mut scratch, name, seed, false)?;
        } else {
            scratch.build(false)?;
        }
        let passed = match mode {
            Run::Scenario => true,
            Run::Control => replay(&mut scratch, name, seed, true)?,
            Run::Verify => !replay(&mut scratch, name, seed, true)?,
        };
        scratch.close()?;
        Ok(passed)
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
pub use local::build;
#[cfg(any(target_os = "macos", target_os = "linux"))]
use local::execute;
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn execute(_: &str, _: u64, _: Run) -> io::Result<bool> {
    Err(io::Error::other("Local scenarios need Linux or macOS."))
}

enum Run {
    Verify,
    Scenario,
    Control,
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
