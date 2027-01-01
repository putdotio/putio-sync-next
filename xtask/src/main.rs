use std::env;
use std::process::{Command, ExitCode, Stdio};

#[cfg(any(target_os = "macos", target_os = "linux"))]
mod lab;
mod scenario;
mod sdk_package;

fn cargo(args: &[&str]) -> Command {
    let mut cmd = Command::new(env::var_os("CARGO").unwrap_or_else(|| "cargo".into()));
    cmd.args(args)
        .env("CARGO_NET_OFFLINE", "true")
        .env("CARGO_BUILD_WARNINGS", "deny")
        .env("RUSTFLAGS", "-Dwarnings")
        .env("RUSTDOCFLAGS", "-Dwarnings")
        .env_remove("CARGO_ENCODED_RUSTFLAGS")
        .env_remove("CARGO_ENCODED_RUSTDOCFLAGS")
        .stderr(Stdio::inherit());
    cmd
}

fn pinned_rust() -> Option<&'static str> {
    include_str!("../../rust-toolchain.toml")
        .lines()
        .find_map(|line| line.strip_prefix("channel = \"")?.strip_suffix('"'))
}

fn cli_policy() -> bool {
    let result = cargo(&[
        "tree",
        "--frozen",
        "-p",
        "putio-sync",
        "--all-features",
        "--target",
        "all",
        "--edges",
        "normal,build",
        "--prefix",
        "none",
        "--format",
        "{p}",
    ])
    .output();
    match result {
        Ok(output) if output.status.success() => {
            let tree = String::from_utf8_lossy(&output.stdout);
            let allowed = cli_only(&tree);
            if !allowed {
                eprint!("{tree}");
            }
            allowed
        }
        Ok(_) => false,
        Err(error) => {
            eprintln!("{error}");
            false
        }
    }
}

fn cli_only(tree: &str) -> bool {
    const ALLOWED: &[&str] = &[
        "sync-client",
        "nix",
        "autocfg",
        "bitflags",
        "cfg-if",
        "cfg_aliases",
        "libc",
        "memoffset",
        "serde",
        "serde_core",
        "serde_derive",
        "serde_json",
        "itoa",
        "memchr",
        "proc-macro2",
        "quote",
        "syn",
        "unicode-ident",
        "zmij",
    ];
    let mut packages = tree.lines().map(|line| line.split_whitespace().next());
    packages.next() == Some(Some("putio-sync"))
        && packages.all(|name| name.is_some_and(|name| ALLOWED.contains(&name)))
}

fn run(args: &[&str]) -> bool {
    match cargo(args).stdout(std::io::stderr()).status() {
        Ok(status) => status.success(),
        Err(error) => {
            eprintln!("{error}");
            false
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos", windows, test))]
fn runner_required(verify: bool, windows: bool) -> bool {
    !verify || !windows
}

fn main() -> ExitCode {
    let args: Vec<_> = env::args().skip(1).collect();
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if args == ["__probe_ipc"] {
        return if sync_testkit::runner::probe_ipc().is_ok() {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        };
    }
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    if args == ["ubuntu"] || args == ["__ubuntu"] {
        let result = if args == ["ubuntu"] {
            sync_testkit::ubuntu::run()
        } else {
            sync_testkit::ubuntu::supervise()
        };
        return match result {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("{error}");
                ExitCode::FAILURE
            }
        };
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if args == ["__scratch"] {
        return match sync_testkit::scratch::serve(scenario::build) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("{error}");
                ExitCode::FAILURE
            }
        };
    }
    let json = args.iter().any(|arg| arg == "--json");
    let report = |check: &str, status: &str, message: &str| {
        if json {
            println!(r#"{{"check":"{check}","status":"{status}","message":"{message}"}}"#);
        } else if message.is_empty() {
            println!("{status}: {check}");
        } else {
            println!("{status}: {check} {message}");
        }
    };
    let verify = match args.first().map(String::as_str) {
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        Some("compare") => return scenario::compare(&args[1..]),
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        Some("lab") => return lab::run(&args[1..]),
        Some("scenario" | "replay") => return scenario::run(&args),
        Some(command @ ("doctor" | "verify"))
            if args[1..].iter().all(|arg| {
                matches!(
                    arg.as_str(),
                    "--json" | "--offline" | "--without-lab" | "--without-tests"
                )
            }) =>
        {
            command == "verify"
        }
        _ => {
            report(
                "usage",
                "usage",
                "cargo xtask <doctor|verify [--without-lab | --without-tests]|scenario NAME|replay FILE|ubuntu> [--json] or compare [resume] [--release] [--seed N] [--samples 2..50] or lab <check|test|hunt|replay TOKEN|live> on Linux or macOS, or lab <bench|time REVISION> on x86-64 Linux",
            );
            return ExitCode::from(2);
        }
    };
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    if !sync_testkit::runner::checkout_root() {
        report("runner", "blocked", sync_testkit::runner::ROOT_REMEDY);
        return ExitCode::from(3);
    }
    let check = |name, ok, remedy| {
        if ok {
            report(name, "passed", "");
        } else {
            report(name, "failed", remedy);
        }
        ok
    };
    let version = Command::new("rustc").arg("--version").output();
    let mut passed = check(
        "rustc",
        version.is_ok_and(|v| {
            v.status.success()
                && pinned_rust().is_some_and(|pin| {
                    String::from_utf8_lossy(&v.stdout).starts_with(&format!("rustc {pin} "))
                })
        }),
        "Unset RUSTUP_TOOLCHAIN and run rustup toolchain install --no-self-update in the checkout.",
    );
    passed &= check(
        "rustfmt",
        run(&["fmt", "--version"]),
        "Run rustup component add rustfmt.",
    );
    passed &= check(
        "clippy",
        run(&["clippy", "--version"]),
        "Run rustup component add clippy.",
    );
    passed &= check(
        "tar",
        Command::new("tar")
            .arg("--version")
            .output()
            .is_ok_and(|out| out.status.success()),
        "Install tar with gzip support and add it to PATH.",
    );
    let fetch: &[&str] = if cfg!(windows) && !verify {
        &["fetch", "--frozen", "--target", "host-tuple"]
    } else {
        &["fetch", "--frozen"]
    };
    passed &= check(
        "dependencies",
        run(fetch),
        "Run cargo fetch --locked with network access.",
    );
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    if runner_required(verify, cfg!(windows)) {
        passed &= sync_testkit::runner::doctor(json).unwrap_or_else(|error| {
            eprintln!("{error}");
            report(
                "runner",
                "blocked",
                "Check temporary storage and toolchain.",
            );
            false
        });
    }
    if verify && passed {
        passed &= check(
            "cli-dependencies",
            cli_policy(),
            "Review new CLI dependencies. Keep desktop and GPU code out of the CLI.",
        );
        passed &= check(
            "format",
            run(&["fmt", "--all", "--check"]),
            "Run cargo fmt --all.",
        );
        passed &= check(
            "lint",
            run(&[
                "clippy",
                "--frozen",
                "--workspace",
                "--all-targets",
                "--",
                "-D",
                "warnings",
            ]),
            "Fix Cargo, compiler and Clippy diagnostics.",
        );
        let mut tests = vec!["test", "--frozen", "--workspace"];
        if args.iter().any(|arg| arg == "--without-lab") {
            tests.extend(["--exclude", "sync-lab"]);
        }
        let with_tests = !args.iter().any(|arg| arg == "--without-tests");
        if with_tests {
            passed &= check("tests", run(&tests), "Fix workspace test failures.");
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if with_tests {
            passed &= check(
                "first-launch",
                run(&[
                    "test",
                    "--frozen",
                    "-p",
                    "sync-daemon",
                    "--features",
                    "fixture",
                    "--test",
                    "first_launch",
                    "--test",
                    "recovery",
                ]),
                "Run cargo test --frozen -p sync-daemon --features fixture --test first_launch --test recovery with a PTY and loopback.",
            );
        }
        passed &= check(
            "sdk-package",
            sdk_package::verify(),
            "Check the SDK archive, standalone dependencies and external public API test.",
        );
        #[cfg(windows)]
        let remedy = sync_testkit::runner::WINDOWS_REMEDY;
        #[cfg(not(windows))]
        let remedy = "Run cargo xtask scenario shared-state --seed 42 on Linux or macOS with a PTY and loopback.";
        passed &= check("sync-scenario", scenario::verify(), remedy);
    } else if !cfg!(any(target_os = "macos", target_os = "linux", windows)) {
        report(
            "sync-scenario",
            "unsupported",
            "Local scenarios need Linux or macOS.",
        );
    }
    if passed {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

#[cfg(test)]
mod tests {
    use super::{cargo, cli_only};
    use std::{env, fs, io, process};

    #[test]
    fn windows_defers_runner_failure_to_the_scenario_gate_only_for_verify() {
        assert!(!super::runner_required(true, true));
        assert!(super::runner_required(false, true));
        assert!(super::runner_required(true, false));
        assert!(super::runner_required(false, false));
    }

    #[test]
    fn cargo_rejects_unused_dependencies() -> io::Result<()> {
        let root = env::temp_dir().join(format!("xtask-unused-{}", process::id()));
        fs::create_dir(&root)?;
        fs::create_dir(root.join("dep"))?;
        let dependency = "[workspace]\n[dependencies]\ndep = { path = 'dep' }\n";
        for (dir, name, extra) in [
            (root.clone(), "app", dependency),
            (root.join("dep"), "dep", ""),
        ] {
            fs::write(
                dir.join("Cargo.toml"),
                format!(
                    "[package]\nname = '{name}'\nedition = '2024'\n[lib]\npath = 'lib.rs'\n{extra}"
                ),
            )?;
            fs::write(dir.join("lib.rs"), "")?;
        }
        let result = cargo(&["check"])
            .current_dir(&root)
            .env("CARGO_TARGET_DIR", root.join("target"))
            .stderr(process::Stdio::piped())
            .output();
        fs::remove_dir_all(root)?;
        let output = result?;
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            !output.status.success() && stderr.contains("cargo::unused_dependencies"),
            "{stderr}"
        );
        Ok(())
    }

    #[test]
    fn reject_unreviewed_cli_dependencies_and_empty_graphs() {
        assert!(cli_only("putio-sync v0.0.0 (/work/cli)\n"));
        assert!(cli_only(
            "putio-sync v0.0.0\nsync-client v0.0.0\nnix v0.31.4\n"
        ));
        assert!(!cli_only(
            "putio-sync v0.0.0\nsync-client v0.0.0\nsync-desktop v0.0.0\n"
        ));
        assert!(!cli_only("putio-sync v0.0.0\nwgpu v1.0.0\n"));
        assert!(!cli_only(""));
    }
}
