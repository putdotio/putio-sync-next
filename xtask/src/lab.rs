mod planted;

use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, ExitStatus};
use std::time::UNIX_EPOCH;
use std::{env, fs};

const TEAR_VERSION: &str = include_str!("../../.tear-version");
/// Tear uses 1 for a failure it found and 3 when it could not run.
const BLOCKED: u8 = 3;
const HUNT_SEED: &str = "218";
/// Milliseconds for one step of a hunt. A busy machine needs more than the ten seconds of Tear.
const STEP: [&str; 2] = ["TEAR_CALL_TIMEOUT_MS", "30000"];
const PLANS: &str = "plans";
const DOWNLOADS: &str = "downloads";
const USAGE: &str = "usage: cargo xtask lab check [NAME | [--since BASE] [--shard I/N]] or lab matrix [BASE] or lab test --shard I/N or lab <hunt [downloads] | replay [downloads] TOKEN> [tear test options] or lab bench [--accept] or lab time REVISION or lab live";
const REMEDY: &str = "Install the Tear version pinned in .tear-version";

fn tear_minimum() -> &'static str {
    TEAR_VERSION.trim()
}

fn parse_version(output: &str) -> Option<[u64; 3]> {
    let mut parts = output.split_whitespace();
    if parts.next()? != "tear" {
        return None;
    }
    let mut version = parts.next()?.split('.');
    let parsed = [
        version.next()?.parse().ok()?,
        version.next()?.parse().ok()?,
        version.next()?.parse().ok()?,
    ];
    version.next().is_none().then_some(parsed)
}

fn tear_supported(output: &str) -> bool {
    let Some(found) = parse_version(output.trim()) else {
        return false;
    };
    let Some(minimum) = parse_version(&format!("tear {}", tear_minimum())) else {
        return false;
    };
    found >= minimum
}

fn tear() -> Result<(), String> {
    let output = Command::new("tear")
        .arg("--version")
        .output()
        .map_err(|error| format!("{REMEDY} ({error})"))?;
    let found = String::from_utf8_lossy(&output.stdout);
    if tear_supported(&found) {
        Ok(())
    } else {
        Err(format!(
            "{REMEDY} (minimum {}, found {:?})",
            tear_minimum(),
            found.trim()
        ))
    }
}

/// Everything after the command goes to `tear test`. A hunt without a seed uses `seed`.
fn options(args: &[String], seed: u64) -> Option<Vec<String>> {
    let (command, rest) = args.split_first()?;
    let (mut options, rest) = match command.as_str() {
        "hunt" => {
            let (test, rest) = match rest.split_first() {
                Some((test, rest)) if test == DOWNLOADS => (DOWNLOADS, rest),
                _ => (PLANS, rest),
            };
            let seeded = |arg: &String| arg.starts_with("--seed");
            let seed = ["--seed".into(), seed.to_string()];
            let seed = (!rest.iter().any(seeded)).then_some(seed);
            let seed = seed.into_iter().flatten();
            let test = ["--test", test].map(String::from);
            (test.into_iter().chain(seed).collect(), rest)
        }
        "replay" => {
            let (test, rest) = match rest.split_first()? {
                (test, rest) if test == DOWNLOADS => (DOWNLOADS, rest),
                _ => (PLANS, rest),
            };
            let (token, rest) = rest.split_first()?;
            let fixed = ["--test", test, "--replay", token].map(String::from);
            (Vec::from(fixed), rest)
        }
        _ => return None,
    };
    options.extend(rest.iter().cloned());
    Some(options)
}

fn target() -> Result<PathBuf, String> {
    let xtask = env::current_exe().map_err(|error| error.to_string())?;
    let target = xtask.parent().and_then(Path::parent);
    Ok(target.ok_or("Run this through cargo xtask.")?.to_owned())
}

/// Build the lab programs and return the path of one.
fn program(name: &str, release: bool) -> Result<PathBuf, String> {
    let mut build = vec!["build", "--frozen", "-p", "sync-lab", "--bins"];
    if release {
        build.push("--release");
    }
    if !super::run(&build) {
        return Err("Cannot build the lab.".into());
    }
    let profile = if release { "release" } else { "debug" };
    Ok(target()?.join(profile).join(name))
}

/// Read a part such as `2/4` as its index from zero and the number of parts.
fn part(shard: &str) -> Option<(usize, usize)> {
    let (index, count) = shard.split_once('/')?;
    let (index, count): (usize, usize) = (index.parse().ok()?, count.parse().ok()?);
    (1..=count).contains(&index).then(|| (index - 1, count))
}

fn order_suites(files: &mut [String]) {
    let rank = |file: &str| match file {
        "live" => 0,
        "door" => 1,
        DOWNLOADS => 2,
        "autostart" => 3,
        _ => 4,
    };
    files.sort_unstable_by(|a, b| (rank(a), a).cmp(&(rank(b), b)));
}

fn suite_shard(position: usize, count: usize) -> usize {
    // The live stand-ins take most of a job even on a warm runner.
    if position == 0 || count == 1 {
        0
    } else {
        1 + (position - 1) % (count - 1)
    }
}

fn test_groups(files: &[String], index: usize, count: usize) -> Vec<Vec<&str>> {
    let cargo = ["test", "--frozen", "--no-fail-fast", "-p", "sync-lab"];
    let mut groups = [cargo.to_vec(), cargo.to_vec(), cargo.to_vec()];
    if index == 0 {
        groups[0].extend(["--lib", "--bins"]);
    }
    for (position, file) in files.iter().enumerate() {
        if suite_shard(position, count) != index {
            continue;
        }
        // Overlap suites that spend much of their time waiting. The last
        // runner also has to build and test the previous daemon afterwards.
        let group = match (count, index, file.as_str()) {
            (4, 0, "live") | (4, 1, "door") => 1,
            (4, 2, DOWNLOADS | "add") => 1,
            (4, 2, "commands" | "events") => 2,
            // Running large scans alongside the queue and system command
            // checks can exhaust their deadlines on a four-core runner.
            (4, 3, "autostart" | "crash" | "edits" | "faults" | "large") => 1,
            _ => 0,
        };
        groups[group].extend(["--test", file]);
    }
    // The live stand-ins mostly wait for throttled transfers.
    if count == 4 && index == 0 && groups[1].len() > cargo.len() {
        groups[1].extend(["--", "--test-threads", "10"]);
    }
    groups
        .into_iter()
        .filter(|group| group.len() > cargo.len())
        .collect()
}

fn suites() -> Result<Vec<String>, String> {
    let failed = |error: std::io::Error| error.to_string();
    let mut files = Vec::new();
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../crates/sync-lab/tests");
    for entry in fs::read_dir(dir).map_err(failed)? {
        let path = entry.map_err(failed)?.path();
        if path.extension().is_some_and(|kind| kind == "rs") {
            let name = path.file_stem().and_then(|name| name.to_str());
            files.push(name.ok_or("Use UTF-8 file names.")?.to_owned());
        }
    }
    order_suites(&mut files);
    Ok(files)
}

/// Run one part of the lab tests. The first part also runs the unit tests.
fn test(shard: &str) -> Result<ExitCode, String> {
    let (index, count) = part(shard).ok_or(USAGE)?;
    let files = suites()?;
    let groups = test_groups(&files, index, count);
    if groups.is_empty() {
        return Err(format!("There are only {} parts.", files.len()));
    }
    let passed = std::thread::scope(|scope| {
        let jobs: Vec<_> = groups
            .iter()
            .map(|args| scope.spawn(|| super::run(args)))
            .collect();
        let mut passed = true;
        for job in jobs {
            passed &= job.join().unwrap();
        }
        passed
    });
    Ok(ExitCode::from(u8::from(!passed)))
}

fn code(status: ExitStatus) -> ExitCode {
    let code = status.code().and_then(|code| u8::try_from(code).ok());
    code.unwrap_or(BLOCKED).into()
}

/// Counts hold only for the build people run, so a benchmark always uses release.
fn bench(args: &[String]) -> Result<ExitCode, String> {
    let status = Command::new(program("lab-bench", true)?)
        .args(args)
        .status();
    status.map(code).map_err(|error| error.to_string())
}

/// Build the lab daemon of another revision from its own sources.
fn daemon_at(revision: &str) -> Result<PathBuf, String> {
    let failed = |error: std::io::Error| error.to_string();
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let root = root.parent().ok_or("Cannot find the checkout.")?;
    let output = Command::new("git")
        .args(["rev-parse", "--verify", "--end-of-options"])
        .arg(format!("{revision}^{{commit}}"))
        .current_dir(root)
        .output()
        .map_err(failed)?;
    let commit = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if !output.status.success() || !commit.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(format!("Cannot find the revision {revision}."));
    }
    let builds = target()?.join("lab-old");
    let build = builds.join(&commit);
    if !build.exists() && builds.exists() {
        fs::remove_dir_all(&builds).map_err(failed)?;
    }
    let (source, archive) = (build.join("source"), build.join("source.tar"));
    fs::create_dir_all(&source).map_err(failed)?;
    let run = |command: &mut Command| match command.status() {
        Ok(status) if status.success() => Ok(()),
        Ok(status) => Err(format!("Cannot build {revision}: {status}")),
        Err(error) => Err(error.to_string()),
    };
    run(Command::new("git")
        .args(["archive", "-o"])
        .arg(&archive)
        .arg(&commit)
        .current_dir(root))?;
    run(Command::new("tar")
        .arg("-xf")
        .arg(&archive)
        .arg("-C")
        .arg(&source))?;
    if !source.join("Cargo.toml").exists() {
        return Err(format!("The sources of {revision} are incomplete."));
    }
    let args = ["build", "--frozen", "--release", "-p", "sync-lab", "--bin"];
    run(super::cargo(&args)
        .args(["lab-daemon", "--target-dir"])
        .arg(build.join("target"))
        .current_dir(&source))?;
    Ok(build.join("target/release/lab-daemon"))
}

fn time(args: &[String]) -> Result<ExitCode, String> {
    let [revision] = args else {
        return Err(USAGE.into());
    };
    if cfg!(not(all(target_os = "linux", target_arch = "x86_64"))) {
        return Err("Run this on x86-64 Linux.".into());
    }
    let old = daemon_at(revision)?;
    let bench = program("lab-bench", true)?;
    let status = Command::new(&bench)
        .arg("--time")
        .arg(old)
        .arg(bench.with_file_name("lab-daemon"))
        .status();
    status.map(code).map_err(|error| error.to_string())
}

/// The token arrives on standard input, which the program inherits. It takes the place of this
/// process, so that signals reach it and it can clean up.
fn live(args: &[String]) -> Result<ExitCode, String> {
    let live = program("lab-live", true)?;
    let revision = Command::new("git")
        .args([
            "describe",
            "--always",
            "--exclude=*",
            "--abbrev=40",
            "--dirty",
        ])
        .output()
        .map_err(|error| error.to_string())?;
    let error = Command::new(live)
        .arg("--revision")
        .arg(String::from_utf8_lossy(&revision.stdout).trim())
        .args(args)
        .exec();
    Err(error.to_string())
}

fn hunt(options: &[String]) -> Result<ExitCode, String> {
    tear()?;
    let host = program("lab-host", !cfg!(debug_assertions))?;
    let host = host.to_str().ok_or("Use a UTF-8 target path.")?;
    eprintln!("tear test {}", options.join(" "));
    let status = Command::new("tear")
        .env(STEP[0], STEP[1])
        .args(["test", "--host", &format!("'{host}'")])
        .args(options)
        .status()
        .map_err(|error| error.to_string())?;
    Ok(code(status))
}

pub fn run(args: &[String]) -> ExitCode {
    let seed = UNIX_EPOCH.elapsed().map_or(1, |time| time.as_secs());
    let result = match args {
        [command] if command == "matrix" => planted::matrix(None),
        [command, base] if command == "matrix" => planted::matrix(Some(base)),
        [command] if command == "check" => planted::check("", None, None),
        [command, flag, shard] if command == "check" && flag == "--shard" => {
            planted::check("", Some(shard), None)
        }
        [command, flag, base] if command == "check" && flag == "--since" => {
            planted::check("", None, Some(base))
        }
        [command, flag, base, part, shard]
            if command == "check" && flag == "--since" && part == "--shard" =>
        {
            planted::check("", Some(shard), Some(base))
        }
        [command, only] if command == "check" && !only.starts_with("--") => {
            planted::check(only, None, None)
        }
        [command, flag, shard] if command == "test" && flag == "--shard" => test(shard),
        [command, rest @ ..] if command == "bench" => bench(rest),
        [command, rest @ ..] if command == "time" => time(rest),
        [command, rest @ ..] if command == "live" => live(rest),
        _ => options(args, seed)
            .ok_or_else(|| USAGE.into())
            .and_then(|options| hunt(&options)),
    };
    result.unwrap_or_else(|error| {
        eprintln!("{error}");
        BLOCKED.into()
    })
}

#[cfg(test)]
mod tests {
    use super::{
        options, order_suites, parse_version, part, suite_shard, tear_minimum, tear_supported,
        test_groups,
    };

    #[test]
    fn tear_accepts_minimum_and_later_versions() {
        let minimum = tear_minimum();
        let [major, minor, patch] = parse_version(&format!("tear {minimum}"))
            .expect(".tear-version must be MAJOR.MINOR.PATCH");
        assert!(tear_supported(&format!("tear {minimum}")));
        assert!(tear_supported(&format!(
            "tear {major}.{minor}.{}",
            patch + 1
        )));
        assert!(tear_supported(&format!("tear {major}.{}.0", minor + 1)));
        assert!(tear_supported(&format!("tear {}.0.0", major + 1)));
        let older = if patch > 0 {
            Some(format!("tear {major}.{minor}.{}", patch - 1))
        } else if minor > 0 {
            Some(format!("tear {major}.{}.999", minor - 1))
        } else if major > 0 {
            Some(format!("tear {}.999.999", major - 1))
        } else {
            None
        };
        if let Some(older) = older {
            assert!(!tear_supported(&older));
        }
        assert!(!tear_supported(&format!("other {minimum}")));
    }

    #[test]
    fn new_suites_keep_long_tests_on_separate_shards() {
        let mut files =
            ["door", "downloads", "edits", "large", "live", "autostart"].map(String::from);
        order_suites(&mut files);
        assert_eq!(files[..4], ["live", "door", "downloads", "autostart"]);
        assert_eq!(files[4..], ["edits", "large"]);
        let shards = |count| std::array::from_fn(|i| suite_shard(i, count));
        assert_eq!(shards(4), [0, 1, 2, 3, 1, 2]);
        assert_eq!(shards(1), [0; 6]);
    }

    #[test]
    fn only_the_live_stand_ins_get_extra_threads() {
        let mut files = ["live", "door", "autostart", "downloads", "extra"].map(String::from);
        order_suites(&mut files);
        let groups = test_groups(&files, 0, 4);
        assert_eq!(groups.len(), 2);
        assert_eq!(
            groups[1][5..],
            ["--test", "live", "--", "--test-threads", "10"]
        );
        assert_eq!(groups[0][5..], ["--lib", "--bins"]);
        for index in 1..4 {
            for group in test_groups(&files, index, 4) {
                assert!(!group.contains(&"--"));
            }
        }
    }

    #[test]
    fn timing_sensitive_queues_and_system_commands_do_not_overlap_large_scans() {
        let files = super::suites().unwrap();
        for index in 0..4 {
            let groups = test_groups(&files, index, 4);
            let sensitive = groups.iter().filter(|group| {
                group
                    .iter()
                    .any(|name| matches!(*name, "autostart" | "edits" | "large"))
            });
            assert!(sensitive.count() <= 1, "overlapping suites: {groups:?}");
        }
    }

    #[test]
    fn every_suite_runs_once_even_with_fewer_shards() {
        let mut files =
            ["door", "autostart", "a", "live", "downloads", "b", "scan"].map(String::from);
        order_suites(&mut files);
        for count in 1..=files.len() {
            let mut found = Vec::new();
            let mut units = Vec::new();
            for index in 0..count {
                let groups = test_groups(&files, index, count);
                assert!(!groups.is_empty());
                for args in groups {
                    assert!(args.contains(&"--no-fail-fast"));
                    assert_eq!(args.contains(&"--lib"), args.contains(&"--bins"));
                    if args.contains(&"--lib") {
                        units.push(index);
                    }
                    for pair in args.windows(2) {
                        if pair[0] == "--test" {
                            found.push(pair[1].to_owned());
                        }
                    }
                }
            }
            order_suites(&mut found);
            assert_eq!(found, files);
            assert_eq!(units, [0]);
        }
        assert!(test_groups(&files, files.len(), files.len() + 1).is_empty());
    }

    #[test]
    fn parts_count_from_one() {
        assert_eq!(part("1/1"), Some((0, 1)));
        assert_eq!(part("4/4"), Some((3, 4)));
        for wrong in ["", "1", "0/4", "5/4", "1/0", "a/b"] {
            assert_eq!(part(wrong), None, "{wrong}");
        }
    }

    #[test]
    fn commands_pass_their_options_to_tear() {
        let parse = |line: &str| {
            let args: Vec<_> = line.split(' ').map(String::from).collect();
            options(&args, 9).map(|options| options.join(" "))
        };
        let hunt = parse("hunt --runs 5000 --seed 7");
        assert_eq!(hunt.as_deref(), Some("--test plans --runs 5000 --seed 7"));
        let hunt = parse("hunt --runs 5000");
        assert_eq!(hunt.as_deref(), Some("--test plans --seed 9 --runs 5000"));
        let hunt = parse("hunt --seeds 1..4");
        assert_eq!(hunt.as_deref(), Some("--test plans --seeds 1..4"));
        let hunt = parse("hunt downloads --runs 9");
        assert_eq!(hunt.as_deref(), Some("--test downloads --seed 9 --runs 9"));
        let replay = parse("replay tpbt1_x --twice");
        assert_eq!(
            replay.as_deref(),
            Some("--test plans --replay tpbt1_x --twice")
        );
        let replay = parse("replay downloads tpbt1_x");
        assert_eq!(replay.as_deref(), Some("--test downloads --replay tpbt1_x"));
        assert_eq!(parse("replay"), None);
        assert_eq!(parse("replay downloads"), None);
        assert_eq!(parse("bench"), None);
    }
}
