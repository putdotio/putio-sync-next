//! Runs test programs side by side. Most of them wait more than they work, but some have deadlines,
//! so half of the processors stay free.

use super::cargo;
use serde_json::Value;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, PoisonError};
use std::thread;
use std::time::Instant;

#[derive(Debug, PartialEq)]
struct Program {
    path: PathBuf,
    /// Cargo runs a test in the folder of its package.
    package: PathBuf,
}

fn programs(messages: &str) -> io::Result<Vec<Program>> {
    let mut found = Vec::new();
    for line in messages.lines().filter(|line| line.starts_with('{')) {
        let message: Value = serde_json::from_str(line)?;
        let (Some(path), Some(manifest), Some(true)) = (
            message["executable"].as_str(),
            message["manifest_path"].as_str(),
            message["profile"]["test"].as_bool(),
        ) else {
            continue;
        };
        let package = Path::new(manifest).parent();
        found.push(Program {
            path: path.into(),
            package: package.ok_or(io::ErrorKind::InvalidData)?.into(),
        });
    }
    Ok(found)
}

fn build(args: &[&str]) -> io::Result<Vec<Program>> {
    let output = cargo(&["test", "--frozen", "--no-run"])
        .arg("--message-format=json-render-diagnostics")
        .args(args)
        .output()?;
    if !output.status.success() {
        return Err(io::Error::other("Cannot build the tests."));
    }
    let found = programs(&String::from_utf8_lossy(&output.stdout))?;
    if found.is_empty() {
        return Err(io::Error::other("Cargo built no tests."));
    }
    Ok(found)
}

/// Run one program and print its output in one piece.
fn passes(program: &Program) -> bool {
    let start = Instant::now();
    let output = Command::new(&program.path)
        .current_dir(&program.package)
        .env("CARGO_MANIFEST_DIR", &program.package)
        .stdin(Stdio::null())
        .output();
    let mut screen = io::stderr().lock();
    let _ = writeln!(screen, "     Running {}", program.path.display());
    match output {
        Ok(output) => {
            let _ = screen.write_all(&output.stdout);
            let _ = screen.write_all(&output.stderr);
            let seconds = start.elapsed().as_secs_f32();
            let _ = writeln!(screen, "     {} in {seconds:.1} s", output.status);
            output.status.success()
        }
        Err(error) => {
            let _ = writeln!(screen, "{error}");
            false
        }
    }
}

/// Build each selection of tests, then run all of their programs. Every program runs, even after
/// one fails.
pub fn run(selections: &[&[&str]]) -> io::Result<bool> {
    let mut all = Vec::new();
    for selection in selections {
        all.extend(build(selection)?);
    }
    let lanes = thread::available_parallelism().map_or(1, |cores| cores.get().div_ceil(2));
    let waiting = Mutex::new(all);
    let next = || waiting.lock().unwrap_or_else(PoisonError::into_inner).pop();
    let lane = || {
        let mut passed = true;
        while let Some(program) = next() {
            passed &= passes(&program);
        }
        passed
    };
    Ok(thread::scope(|scope| {
        let lanes: Vec<_> = (0..lanes).map(|_| scope.spawn(lane)).collect();
        let results = lanes.into_iter().map(|lane| lane.join().unwrap_or(false));
        results.fold(true, |all, passed| all & passed)
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_test_programs_run() -> io::Result<()> {
        let messages = r#"
{"reason":"compiler-artifact","manifest_path":"/w/a/Cargo.toml","profile":{"test":false},"executable":"/t/a"}
{"reason":"compiler-artifact","manifest_path":"/w/a/Cargo.toml","profile":{"test":true},"executable":"/t/a-1"}
{"reason":"compiler-artifact","manifest_path":"/w/b/Cargo.toml","profile":{"test":true},"executable":null}
{"reason":"build-finished","success":true}
"#;
        let expected = Program {
            path: "/t/a-1".into(),
            package: "/w/a".into(),
        };
        assert_eq!(programs(messages)?, [expected]);
        assert!(programs("{").is_err());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn a_program_that_fails_or_cannot_start_does_not_pass() {
        let runs = |path: &str| {
            passes(&Program {
                path: path.into(),
                package: "/".into(),
            })
        };
        assert!(runs("/usr/bin/true"));
        assert!(!runs("/usr/bin/false"));
        assert!(!runs("/usr/bin/no-such-test"));
    }
}
