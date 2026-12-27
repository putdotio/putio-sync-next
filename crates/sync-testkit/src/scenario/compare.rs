use super::{FIRST, INITIAL, Process, cli, home, legacy, owner, require};
use serde_json::{Value, json};
use std::path::Path;
use std::time::{Duration, Instant};
use std::{fs, io};
use sync_testkit::api::{Fixture, NAME, VALIDATE};

const TIMEOUT: Duration = Duration::from_secs(5);

pub(super) struct Run {
    pub observations: Vec<String>,
    pub local_after: Vec<Vec<u8>>,
    pub durations: Vec<Duration>,
    pub requests: Vec<String>,
}

pub(super) fn measured(
    mut child: Process,
    start: Instant,
) -> io::Result<(std::process::Output, Duration)> {
    loop {
        let status = child.0.try_wait()?;
        let elapsed = start.elapsed();
        if elapsed >= TIMEOUT {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "Comparison child timed out.",
            ));
        }
        if status.is_some() {
            return Ok((child.output()?, elapsed));
        }
        std::thread::sleep(Duration::from_micros(100));
    }
}

pub(super) fn command(root: &Path, args: &[&str]) -> io::Result<String> {
    let result = cli(root, args)?.output()?;
    require(result.status.success(), &format!("Rust {} failed", args[0]))?;
    String::from_utf8(result.stdout).map_err(io::Error::other)
}

pub(super) fn pair(root: &Path, library: &Path, mode: &str) -> io::Result<String> {
    let config = format!(
        "{INITIAL}[folders.7.pairs.films]\nlocal = {library:?}\nremote = 1\nmode = '{mode}'\n"
    );
    fs::write(root.join("pair.toml"), config)?;
    let preview = command(root, &["folders", "preview", "7", "1", "pair.toml"])?;
    let token = preview
        .lines()
        .find_map(|line| line.strip_prefix("Confirm with: folders apply "))
        .ok_or_else(|| io::Error::other("Missing preview token."))?;
    command(root, &["folders", "apply", token])?;
    let expected = command(root, &["snapshot"])?;
    require(expected.starts_with("Revision 2 |"), "Pair was not saved.")?;
    Ok(expected)
}

pub(super) fn check_library(
    library: &Path,
    expected: &[&str],
    scratch: Option<&str>,
) -> io::Result<()> {
    let mut count = 0;
    let mut found = false;
    for entry in fs::read_dir(library)? {
        let entry = entry?;
        if scratch.is_some_and(|name| entry.file_name() == name) {
            require(
                entry.file_type()?.is_dir() && fs::read_dir(entry.path())?.next().is_none(),
                "Expected an empty legacy scratch directory.",
            )?;
            found = true;
            continue;
        }
        require(
            entry.file_type()?.is_file() && expected.iter().any(|name| entry.file_name() == *name),
            "Unexpected library entry.",
        )?;
        count += 1;
    }
    require(
        count == expected.len() && found == scratch.is_some(),
        "Missing library entry.",
    )
}

fn candidate(seed: u64, local: [u8; 8]) -> io::Result<Run> {
    let fixture = Fixture::start(seed)?;
    let dir = home()?;
    let root = dir.path();
    let files = home()?;
    let library = files.path().canonicalize()?.join("library");
    fs::create_dir(&library)?;
    fs::write(library.join(NAME), local)?;
    fs::write(root.join("config.toml"), INITIAL)?;
    fs::write(root.join("endpoint"), &fixture.address)?;
    fs::write(root.join("credential"), &fixture.token)?;
    let replica = serde_json::to_vec(&[(2, NAME, seed.to_be_bytes())])?;
    fs::write(root.join("replica.json"), &replica)?;
    let mut observations = Vec::new();
    let mut local_after = Vec::new();
    let mut durations = Vec::new();
    let mut expected = FIRST.to_owned();
    for attempt in 0..2 {
        let daemon = owner(root, expected.trim())?;
        if attempt == 0 {
            expected = pair(root, &library, "two-way")?;
        }
        let started = Instant::now();
        loop {
            if started.elapsed() >= TIMEOUT {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "Rust plan is still checking the existing file.",
                ));
            }
            let (result, elapsed) = measured(cli(root, &["plan", "7", "films"])?, started)?;
            require(result.status.success(), "Rust plan failed.")?;
            let plan = String::from_utf8(result.stdout).map_err(io::Error::other)?;
            if let Some(item) = decision(&plan, local == seed.to_be_bytes())? {
                observations.push(item.to_owned());
                durations.push(elapsed);
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        drop(daemon);
        check_library(&library, &[NAME, ".putio-sync-root"], None)?;
        let bytes = fs::read(library.join(NAME))?;
        require(
            bytes == local && fs::read(root.join("replica.json"))? == replica,
            "Plan changed the fixture.",
        )?;
        local_after.push(bytes);
    }
    let record = fixture.finish()?;
    require(
        record.requests == [VALIDATE, VALIDATE],
        "Unexpected Rust requests.",
    )?;
    files.close()?;
    dir.close()?;
    Ok(Run {
        observations,
        local_after,
        durations,
        requests: record.requests,
    })
}

fn decision(plan: &str, equal: bool) -> io::Result<Option<&str>> {
    let (_, items) = plan
        .split_once("Read-only plan for films. No files changed.\n")
        .ok_or_else(|| io::Error::other("Missing read-only plan."))?;
    let items = items.trim();
    if equal && items == "No changes proposed." {
        return Ok(Some(items));
    }
    let item = items
        .strip_prefix("Changes proposed: 1.\n")
        .ok_or_else(|| io::Error::other("Expected one proposed change."))?;
    if item == format!("Checking existing file | {NAME:?} | remote 2") {
        return Ok(None);
    }
    require(
        !equal && item == format!("Conflict: keep both copies | {NAME:?} | remote 2"),
        "Unexpected plan for a file without a baseline.",
    )?;
    Ok(Some(item))
}

pub(super) fn summary(values: &[u128]) -> Value {
    let mut sorted = values.to_vec();
    sorted.sort_unstable();
    let n = sorted.len();
    json!({"samples": values, "min": sorted[0], "max": sorted[n-1],
        "median": (sorted[(n-1)/2] + sorted[n/2]) as f64 / 2.0})
}

fn scenario(seed: u64, equal: bool, samples: u8) -> io::Result<Value> {
    let local = if equal { seed } else { !seed }.to_be_bytes();
    let mut times = [Vec::new(), Vec::new(), Vec::new(), Vec::new()];
    let mut outcome = Value::Null;
    for round in 0..=samples {
        let observe = |client: &str, result: io::Result<Run>| {
            result.map_err(|e| {
                io::Error::new(
                    e.kind(),
                    format!("{client} seed {seed} identical={equal} round {round}: {e}"),
                )
            })
        };
        let go = || observe("Go", legacy::observe(seed, local));
        let rust = || observe("Rust", candidate(seed, local));
        let (go, rust) = if round % 2 == 0 {
            (go()?, rust()?)
        } else {
            let rust = rust()?;
            (go()?, rust)
        };
        let false_synced = go
            .observations
            .iter()
            .zip(&go.local_after)
            .filter(|(row, bytes)| {
                row.starts_with("synced ") && bytes.as_slice() != seed.to_be_bytes()
            })
            .count();
        let observed = json!({
            "case": if equal { "identical" } else { "same-size-different" },
            "local_hex": format!("{:016x}", u64::from_be_bytes(local)),
            "remote_hex": format!("{seed:016x}"),
            "local_unchanged": go.local_after.iter().chain(&rust.local_after).all(|bytes| bytes == &local),
            "go": {"bolt": go.observations.iter().map(|s| s.trim()).collect::<Vec<_>>(),
                   "false_synced": false_synced, "requests": go.requests},
            "rust": {"plan": rust.observations, "reviews": rust.observations.iter().filter(|s| s.starts_with("Conflict:")).count(), "requests": rust.requests}
        });
        if round == 0 {
            outcome = observed;
            continue;
        }
        require(outcome == observed, "Outcomes changed between samples.")?;
        for (series, duration) in times
            .iter_mut()
            .zip(go.durations.into_iter().chain(rust.durations))
        {
            series.push(duration.as_micros());
        }
    }
    if samples > 0 {
        outcome["diagnostic_us"] = json!({
            "go_once": [summary(&times[0]), summary(&times[1])],
            "rust_plan": [summary(&times[2]), summary(&times[3])]
        });
    }
    Ok(outcome)
}

pub(super) fn build_directory() -> io::Result<&'static str> {
    let exe = std::env::current_exe()?;
    Ok(
        match exe
            .parent()
            .and_then(|dir| dir.file_name())
            .and_then(|s| s.to_str())
        {
            Some("release") => "release",
            Some("debug") => "debug",
            _ => "unknown",
        },
    )
}

pub(super) fn run(seed: u64, samples: u8) -> io::Result<()> {
    require(
        samples == 0 || (2..=50).contains(&samples),
        "Invalid sample count.",
    )?;
    let cases = [
        scenario(seed, false, samples)?,
        scenario(seed, true, samples)?,
    ];
    let report = json!({
        "version": 1, "seed": seed, "file": NAME, "phases": ["first", "restart"],
        "go": "v2.1.4 once, loopback GET overlay, Bolt inspection",
        "rust": "fixture daemon, local replica, read-only CLI plan",
        "rust_build_directory": build_directory()?,
        "rust_debug_assertions": cfg!(debug_assertions),
        "limits": "Different work; no speed ratio. Requested sleep between exit polls: 100 us. Rust timing includes all plan launches and requested 10 ms waits for file checks. No transfers.",
        "rust_head": sync_testkit::runner::revision()?,
        "clean": sync_testkit::runner::require_clean_source().is_ok(),
        "expected_go_source": "1d3581a6eb02e8dddc5b1c8d4ce48dbd0afc7e0a",
        "cases": cases
    });
    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn measured_rejects_an_exit_observed_after_the_deadline() -> io::Result<()> {
        let mut child = Process::spawn(&mut std::process::Command::new("/usr/bin/true"))?;
        assert!(child.0.wait()?.success());
        let error = measured(child, Instant::now() - TIMEOUT).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        Ok(())
    }

    #[test]
    fn comparison_requires_exact_library_files() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        fs::write(dir.path().join(NAME), b"local")?;
        check_library(dir.path(), &[NAME], None)?;
        fs::write(dir.path().join("conflict"), b"local")?;
        assert!(check_library(dir.path(), &[NAME], None).is_err());
        fs::remove_file(dir.path().join("conflict"))?;
        let expected = [NAME, ".putio-sync-root"];
        assert!(check_library(dir.path(), &expected, None).is_err());
        assert!(check_library(dir.path(), &[NAME], Some(expected[1])).is_err());
        let marker = dir.path().join(expected[1]);
        fs::create_dir(&marker)?;
        assert!(check_library(dir.path(), &expected, None).is_err());
        check_library(dir.path(), &[NAME], Some(expected[1]))?;
        let extra = marker.join("unexpected");
        fs::write(&extra, b"copy")?;
        assert!(check_library(dir.path(), &[NAME], Some(expected[1])).is_err());
        fs::remove_file(extra)?;
        fs::remove_dir(&marker)?;
        fs::write(marker, b"marker")?;
        assert!(check_library(dir.path(), &[NAME], Some(expected[1])).is_err());
        check_library(dir.path(), &expected, None)?;
        Ok(())
    }

    #[test]
    fn plan_requires_the_exact_file_and_decision() {
        let header = "Read-only plan for films. No files changed.\n";
        let one = format!("{header}Changes proposed: 1.\n");
        let checking = format!("{one}Checking existing file | {NAME:?} | remote 2");
        for equal in [true, false] {
            assert_eq!(decision(&checking, equal).unwrap(), None);
            assert!(decision(&format!("{checking}0"), equal).is_err());
        }
        let item = format!("Conflict: keep both copies | {NAME:?} | remote 2");
        assert_eq!(
            decision(&format!("{one}{item}\n"), false).unwrap(),
            Some(item.as_str())
        );
        assert!(decision(&format!("{one}{item}\n"), true).is_err());
        let unchanged = format!("{header}No changes proposed.\n");
        assert_eq!(
            decision(&unchanged, true).unwrap(),
            Some("No changes proposed.")
        );
        assert!(decision(&unchanged, false).is_err());
        for invalid in ["No changes proposed.", "Upload", "Download", ""] {
            assert!(decision(&format!("{one}{invalid}"), false).is_err());
        }
        assert!(decision(&format!("{one}{item}\n{item}"), false).is_err());
        assert!(decision(&format!("{one}{item}0"), false).is_err());
    }

    #[test]
    fn summaries_preserve_order_and_spread() {
        assert_eq!(
            summary(&[9, 2, 6, 3]),
            json!({"samples":[9,2,6,3],"median":4.5,"min":2,"max":9})
        );
        assert_eq!(summary(&[20, 1, 7])["median"], 7.0);
    }
}
