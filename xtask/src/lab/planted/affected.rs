//! Pull requests check both sides of a mutation: the code we break and the
//! check that must notice. Main always checks the entire catalogue.
use super::{BUGS, Bug, Catch};
use std::process::Command;

const CATALOGUE: &str = "xtask/src/lab/planted.rs";

fn git(args: &[&str]) -> Result<String, String> {
    let output = Command::new("git")
        .args(args)
        .output()
        .map_err(|e| e.to_string())?;
    if !output.status.success() {
        return Err(format!(
            "Cannot determine the changes: {}",
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    String::from_utf8(output.stdout).map_err(|e| e.to_string())
}

pub(super) fn since(base: &str) -> Result<Vec<&'static Bug>, String> {
    let commit = git(&[
        "rev-parse",
        "--verify",
        "--end-of-options",
        &format!("{base}^{{commit}}"),
    ])?;
    let commit = commit.trim();
    let paths = git(&["diff", "--no-renames", "--name-only", "-z", commit, "--"])?;
    let new = git(&["ls-files", "--others", "--exclude-standard", "-z"])?;
    let files: Vec<_> = paths
        .split_terminator('\0')
        .chain(new.split_terminator('\0'))
        .collect();
    let old = if files.contains(&CATALOGUE) {
        Some(git(&["show", &format!("{commit}:{CATALOGUE}")])?)
    } else {
        None
    };
    Ok(select(&files, old.as_deref()))
}

/// Compare whole entries in the rustfmt-skipped table. If its layout, shared
/// constants or execution code change, we cannot isolate edits safely.
fn changed(old: &str) -> Option<Vec<&'static str>> {
    fn table(text: &str) -> Option<(&str, &str, &str)> {
        let (before, rest) = text.split_once("const BUGS: &[Bug] = &[")?;
        let (body, after) = rest.split_once("\n];")?;
        Some((before, body, after))
    }
    let (before, body, after) = table(include_str!("../planted.rs"))?;
    let (prefix, previous, suffix) = table(old)?;
    if before != prefix || after != suffix {
        return None;
    }
    let mut entries = body.split_inclusive("\n    },");
    let mut names = Vec::new();
    for bug in BUGS {
        let entry = entries.next()?;
        if !entry.contains(&format!("name: {:?},", bug.name)) {
            return None;
        }
        if !previous.contains(entry) {
            names.push(bug.name);
        }
    }
    entries.next().is_none().then_some(names)
}

fn select(files: &[&str], old: Option<&str>) -> Vec<&'static Bug> {
    let all = || BUGS.iter().collect();
    let edits = if files.contains(&CATALOGUE) {
        let Some(names) = old.and_then(changed) else {
            return all();
        };
        names
    } else {
        Vec::new()
    };
    let mut selected = vec![false; BUGS.len()];
    for &file in files {
        // These have their own checks and are not inputs to any planted build.
        if matches!(
            file,
            CATALOGUE | "README.md" | "CONTRIBUTING.md" | "crates/sync-lab/budget.json"
        ) || file.starts_with(".agents/")
            || file.starts_with("testing/environments/rune/")
            || file.starts_with("testing/recovery/")
            || (file.starts_with(".github/workflows/") && file != ".github/workflows/verify.yml")
            || file.starts_with("crates/sync-lab/src/bin/lab-bench/")
        {
            continue;
        }
        let Some((package, path)) = file.strip_prefix("crates/").and_then(|p| p.split_once('/'))
        else {
            return all();
        };
        let suite = path
            .strip_prefix("tests/")
            .and_then(|p| p.split(['/', '.']).next());
        if suite.is_some() && package != "sync-lab" {
            continue;
        }
        let host = file.starts_with("crates/sync-lab/src/bin/lab-host/");
        let module = path
            .strip_prefix("src/")
            .and_then(|p| p.strip_suffix(".rs"));
        let tests = module.is_some_and(|m| m.split('/').any(|part| part == "tests"));
        // Determine coverage for each file independently. An unrelated test
        // edit must never hide a source file with no known checks.
        let mut known = suite.is_some() || host;
        let prefix = module.map(|p| format!("{}::", p.trim_end_matches("/mod").replace('/', "::")));
        for (slot, bug) in selected.iter_mut().zip(BUGS) {
            let affected = bug.file == file
                || match &bug.catch {
                    Catch::Test(name, _) => {
                        suite == Some(*name)
                            || (file == "crates/putio-sync/src/report.rs" && *name == "screens")
                    }
                    Catch::Hunt(_) | Catch::Downloads(_) => host,
                    Catch::Core(name) | Catch::Daemon(name) => {
                        // Unit test fixtures can be imported across modules.
                        package == bug.catch.package()
                            && prefix.as_ref().is_some_and(|p| {
                                tests
                                    || name.strip_prefix(p).is_some_and(|tail| {
                                        !tail.contains("::") || tail.starts_with("tests::")
                                    })
                            })
                    }
                };
            known |= affected;
            *slot |= affected;
        }
        if !known {
            eprintln!("Checking every bug for shared or unmapped input {file:?}.");
            return all();
        }
    }
    BUGS.iter()
        .zip(selected)
        .filter_map(|(bug, touched)| (touched || edits.contains(&bug.name)).then_some(bug))
        .collect()
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn either_side_of_a_check_selects_it() {
        for path in [
            super::super::DOWNLOADS,
            "crates/sync-lab/tests/downloads/hidden.rs",
        ] {
            let bugs = select(&[path], None);
            assert!(bugs.len() < BUGS.len());
            assert!(bugs.iter().any(|b| b.catch.check()
                == "an_interrupted_cancellation_checks_only_its_stage_while_other_files_arrive"));
        }
        assert!(
            select(&["crates/sync-lab/tests/add.rs"], None)
                .iter()
                .any(|b| b.name == "a folder that is too large pauses the other pairs")
        );
        assert!(
            select(&["crates/sync-lab/src/bin/lab-host/downloads.rs"], None)
                .iter()
                .any(|b| b.name == "a missing marker is accepted")
        );
    }

    #[test]
    fn shared_inputs_override_narrow_changes() {
        for file in [
            "Cargo.lock",
            "crates/sync-core/src/limit.rs",
            "crates/sync-lab/src/installed.rs",
            "xtask/src/lab.rs",
            "unknown",
        ] {
            assert_eq!(
                select(&["crates/sync-lab/tests/add.rs", file], None).len(),
                BUGS.len()
            );
        }
        assert!(
            select(
                &[
                    "CONTRIBUTING.md",
                    "crates/sync-lab/tests/desktop_activity.rs"
                ],
                None
            )
            .is_empty()
        );
    }

    #[test]
    fn shared_unit_fixtures_cover_other_modules_in_the_same_crate() {
        let bugs = select(
            &["crates/sync-core/src/profile/operation/removals/tests.rs"],
            None,
        );
        for module in ["previous", "restore"] {
            assert!(bugs.iter().any(|b| {
                b.catch
                    .check()
                    .starts_with(&format!("profile::operation::{module}::"))
            }));
        }
        assert!(bugs.len() < BUGS.len());
    }

    #[test]
    fn a_change_to_a_definition_runs_that_case_and_a_change_to_the_runner_runs_all() {
        let source = include_str!("../planted.rs");
        let old = source.replacen("during shutdown a finished move", "an earlier move", 1);
        let bugs = select(&[CATALOGUE], Some(&old));
        assert_eq!(bugs.len(), 1);
        assert_eq!(
            bugs[0].name,
            "during shutdown a finished move loses its record"
        );
        assert_eq!(
            select(&[CATALOGUE], Some(&format!("{source}\n"))).len(),
            BUGS.len()
        );
        assert_eq!(
            select(&[CATALOGUE], Some("unknown layout")).len(),
            BUGS.len()
        );
    }
}
