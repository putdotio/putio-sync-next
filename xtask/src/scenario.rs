use std::io;
use std::process::ExitCode;
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
mod rename;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod local {
    use super::io;
    use crate::cargo;
    use std::path::Path;
    use std::process::{Command, Stdio};
    use std::{
        fs, thread,
        time::{Duration, Instant},
    };
    use sync_testkit::{
        runner::{self, Destination, Job},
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
        command
            .arg("--target-dir")
            .arg(dir)
            .env("CARGO_BUILD_BUILD_DIR", "target")
            .env("TMPDIR", dir);
        if control {
            command.args(["--", "--cfg", "drop_persistence"]);
        }
        Ok(command)
    }

    fn interrupt_build(dir: &Path) -> io::Result<()> {
        let scope = dir.join("interruption");
        fs::create_dir(&scope)?;
        let mut child = sync_testkit::scratch::reexec()?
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
                .any(|e| e.path().join("debug").is_dir())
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
        Destination::prepare(&bundle)?.save(&control)?;
        let replay = Job::replay(&bundle)?;
        scratch.close()?;
        Ok(candidate["status"] == "passed"
            && control["lost_both"] == true
            && replay.control
            && replay.seed == 42)
    }

    pub(super) fn compare(seed: u64, samples: u8, action: &str, release: bool) -> io::Result<()> {
        sync_testkit::api::reject_ambient_auth()?;
        if !runner::checkout_root() {
            return Err(io::Error::other(runner::ROOT_REMEDY));
        }
        for tool in ["legacy-sync", "inspect"] {
            if !Path::new("target/legacy").join(tool).is_file() {
                return Err(io::Error::other(
                    "Prepare Go v2.1.4 using testing/legacy/README.md first.",
                ));
            }
        }
        runner::require_clean_source()?;
        let revision = runner::revision()?;
        let mut scratch = Scratch::open()?;
        let binary = if release {
            scratch.build_release()?;
            "release/sync-testkit"
        } else {
            scratch.build(false)?;
            "debug/sync-testkit"
        };
        let result = Command::new(scratch.path().join(binary))
            .args([action, &seed.to_string(), &samples.to_string()])
            .output()?;
        scratch.close()?;
        if !result.status.success() {
            return Err(io::Error::other(
                String::from_utf8_lossy(&result.stderr).into_owned(),
            ));
        }
        runner::require_clean_source()?;
        if runner::revision()? != revision {
            return Err(io::Error::other(
                "Source revision changed during comparison.",
            ));
        }
        print!(
            "{}",
            String::from_utf8(result.stdout).map_err(io::Error::other)?
        );
        Ok(())
    }

    pub(super) fn execute(request: super::Request<'_>, json: bool) -> io::Result<bool> {
        sync_testkit::api::reject_ambient_auth()?;
        if !runner::checkout_root() {
            return Err(io::Error::other(runner::ROOT_REMEDY));
        }
        if request.replay.is_some() || request.bundle.is_some() {
            runner::require_clean_source()?;
        }
        let job = match request.replay {
            Some(path) => Job::replay(Path::new(path))?,
            None => Job {
                seed: request.seed.unwrap_or(42),
                control: request.control,
            },
        };
        let destination = request
            .bundle
            .map(|file| Destination::prepare(Path::new(file)))
            .transpose()
            .map_err(|error| io::Error::other(format!("Cannot prepare --bundle: {error} Use a new file in an existing, writable directory outside the checkout.")))?;
        let mut scratch = Scratch::open()?;
        if request.legacy {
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
        let report = job.execute(&mut scratch, request.required)?;
        runner::finish(
            &report,
            destination,
            scratch.close(),
            json,
            io::stdout().lock(),
        )
    }
}

#[derive(Default)]
struct Request<'a> {
    rename: bool,
    replay: Option<&'a str>,
    legacy: bool,
    seed: Option<u64>,
    control: bool,
    bundle: Option<&'a str>,
    required: Option<&'a str>,
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn comparison_options(args: &[String]) -> Option<(u64, u8, bool)> {
    let mut seed = None;
    let mut samples = None;
    let mut release = false;
    let mut args = args.iter();
    while let Some(flag) = args.next() {
        match flag.as_str() {
            "--release" if !release => release = true,
            "--seed" if seed.is_none() => seed = Some(args.next()?.parse().ok()?),
            "--samples" if samples.is_none() => {
                samples = Some(args.next()?.parse().ok().filter(|n| (2..=50).contains(n))?)
            }
            _ => return None,
        }
    }
    Some((seed.unwrap_or(42), samples.unwrap_or(0), release))
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
pub fn compare(args: &[String]) -> ExitCode {
    let (action, args) = match args {
        [first, rest @ ..] if first == "resume" => ("resume", rest),
        _ => ("compare", args),
    };
    let Some((seed, samples, release)) = comparison_options(args) else {
        eprintln!("Use cargo xtask compare [resume] [--release] [--seed N] [--samples 2..50]");
        return ExitCode::from(2);
    };
    match local::compare(seed, samples, action, release) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
#[test]
fn comparison_requires_bounded_explicit_samples() {
    let parse = |text: &str| {
        comparison_options(
            &text
                .split_whitespace()
                .map(str::to_owned)
                .collect::<Vec<_>>(),
        )
    };
    assert_eq!(parse(""), Some((42, 0, false)));
    assert_eq!(parse("--samples 50 --seed 0"), Some((0, 50, false)));
    assert_eq!(parse("--samples 2 --release --seed 0"), Some((0, 2, true)));
    for invalid in [
        "--release --release",
        "--seed --release",
        "--seed",
        "--seed 1 --seed 2",
        "--samples 0",
        "--samples 1",
        "--samples 51",
        "--samples 2 --samples 3",
        "--live 1",
    ] {
        assert_eq!(parse(invalid), None);
    }
}

impl<'a> Request<'a> {
    fn parse(args: &'a [String]) -> Option<Self> {
        let mut flags = args.iter().map(String::as_str);
        let value = |s: &&str| !s.is_empty() && !s.starts_with('-');
        let action = flags.next()?;
        let name = flags.next().filter(value)?;
        let mut request = Self::default();
        match (action, name) {
            ("replay", path) => request.replay = Some(path),
            ("scenario", "legacy") => request.legacy = true,
            ("scenario", "rename-recovery") => request.rename = true,
            ("scenario", "shared-state") => (),
            _ => return None,
        }
        let mut json = false;
        while let Some(flag) = flags.next() {
            match flag {
                "--scenario" if request.replay.is_some() && !request.rename => {
                    if flags.next()? != "rename-recovery" {
                        return None;
                    }
                    request.rename = true;
                }
                "--seed" if request.replay.is_none() && request.seed.is_none() => {
                    request.seed = Some(flags.next()?.parse().ok()?)
                }
                "--drop-persistence"
                    if request.replay.is_none() && !request.legacy && !request.control =>
                {
                    request.control = true
                }
                "--bundle" if !request.legacy && request.bundle.is_none() => {
                    request.bundle = Some(flags.next().filter(value)?)
                }
                "--require" if !request.legacy && request.required.is_none() => {
                    request.required = Some(flags.next().filter(value)?)
                }
                "--json" if !json => json = true,
                _ => return None,
            }
        }
        if request.rename && (request.control || request.required.is_some()) {
            return None;
        }
        Some(request)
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
    let Some(request) = Request::parse(args) else {
        eprintln!(
            "Use cargo xtask scenario shared-state [--drop-persistence] or scenario rename-recovery [--seed N] or replay FILE [--scenario rename-recovery] [--bundle NEW_FILE] [--json]"
        );
        if json {
            println!(r#"{{"version":2,"check":"usage","status":"usage"}}"#);
        }
        return ExitCode::from(2);
    };
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    if request.rename {
        return rename::run(request, json);
    }
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    let result = local::execute(request, json);
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    let result: io::Result<bool> = {
        #[cfg(windows)]
        if !request.legacy {
            let message = if sync_testkit::runner::checkout_root() {
                sync_testkit::runner::WINDOWS_REMEDY
            } else {
                sync_testkit::runner::ROOT_REMEDY
            };
            if json {
                let action = if request.replay.is_some() {
                    r#""action":"replay""#
                } else {
                    r#""scenario":"shared-state""#
                };
                println!(
                    r#"{{"version":2,"check":"runner",{action},"status":"blocked","message":"{message}"}}"#
                );
            } else {
                eprintln!("{message}");
            }
            return ExitCode::from(3);
        }
        let _ = request;
        Err(io::Error::other("Local scenarios need Linux or macOS."))
    };
    match result {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(error) => {
            eprintln!("{error}");
            if json {
                println!(r#"{{"version":2,"check":"runner","status":"blocked"}}"#);
            }
            ExitCode::from(3)
        }
    }
}
