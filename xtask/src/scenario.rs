use std::io;
use std::process::ExitCode;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod local {
    use super::io;
    use crate::cargo;
    use std::path::Path;
    use std::process::{Command, Stdio};
    use std::{
        env, fs, thread,
        time::{Duration, Instant},
    };
    use sync_testkit::{
        runner::{self, Job},
        scratch::Scratch,
    };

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

    pub(super) fn verify() -> io::Result<bool> {
        sync_testkit::api::reject_ambient_auth()?;
        let mut scratch = Scratch::open()?;
        interrupt_build(scratch.path())?;
        let job = Job {
            seed: 42,
            control: false,
        };
        let candidate = job.execute(&mut scratch, None)?;
        let control = Job {
            control: true,
            ..job
        }
        .execute(&mut scratch, None)?;
        let bundle = scratch.path().join("failure.json");
        runner::save(&bundle, &control)?;
        let replay = Job::replay(&bundle)?;
        scratch.close()?;
        Ok(candidate["status"] == "passed"
            && control["lost_both"] == true
            && replay.control
            && replay.seed == 42)
    }

    pub(super) fn execute(args: &[String], json: bool) -> io::Result<bool> {
        sync_testkit::api::reject_ambient_auth()?;
        let mut flags = args.iter().map(String::as_str);
        let action = flags.next();
        let name = flags.next().ok_or_else(usage)?;
        let replay = action == Some("replay");
        let legacy = !replay && name == "legacy";
        let mut job = if replay {
            Job::replay(Path::new(name))?
        } else if legacy || name == "shared-state" {
            Job {
                seed: 42,
                control: false,
            }
        } else {
            return Err(usage());
        };
        let mut bundle = None;
        let mut required = None;
        while let Some(flag) = flags.next() {
            match flag {
                "--seed" if !replay => {
                    job.seed = flags
                        .next()
                        .and_then(|s| s.parse().ok())
                        .ok_or_else(usage)?
                }
                "--drop-persistence" if !replay && !legacy => job.control = true,
                "--bundle" if !legacy => bundle = Some(Path::new(flags.next().ok_or_else(usage)?)),
                "--require" if !legacy && required.is_none() => {
                    required = Some(flags.next().ok_or_else(usage)?)
                }
                "--json" => (),
                _ => return Err(usage()),
            }
        }
        if replay || bundle.is_some() {
            runner::require_clean_source()?;
        }
        let mut scratch = Scratch::open()?;
        if legacy {
            scratch.build(false)?;
            let output = Command::new(scratch.path().join("debug/sync-testkit"))
                .arg("legacy")
                .arg(job.seed.to_string())
                .output()?;
            scratch.close()?;
            eprint!(
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            let passed = output.status.success();
            let status = if passed { "passed" } else { "failed" };
            if json {
                println!(
                    r#"{{"check":"legacy","status":"{status}","seed":{}}}"#,
                    job.seed
                );
            }
            return Ok(passed);
        }
        let report = job.execute(&mut scratch, required)?;
        scratch.close()?;
        if let Some(path) = bundle {
            runner::save(path, &report)?;
        }
        if json {
            println!("{report}");
        } else {
            println!("{}: shared-state seed {}", report["status"], job.seed);
        }
        Ok(report["status"] == "passed")
    }

    fn usage() -> io::Error {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "Use cargo xtask scenario shared-state [--seed N] [--drop-persistence] or replay FILE [--bundle NEW_FILE] [--json]",
        )
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
pub use local::build;
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub fn verify() -> bool {
    local::verify().unwrap_or_else(|error| {
        eprintln!("{error}");
        false
    })
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub fn verify() -> bool {
    false
}

pub fn run(args: &[String]) -> ExitCode {
    let json = args.iter().any(|s| s == "--json");
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    let result = local::execute(args, json);
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    let result: io::Result<bool> = Err(io::Error::other("Local scenarios need Linux or macOS."));
    match result {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(error) => {
            eprintln!("{error}");
            if json {
                println!(r#"{{"version":1,"check":"runner","status":"blocked"}}"#);
            }
            if error.kind() == io::ErrorKind::InvalidInput {
                ExitCode::from(2)
            } else {
                ExitCode::from(3)
            }
        }
    }
}
