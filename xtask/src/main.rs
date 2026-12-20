use std::env;
use std::process::{Command, ExitCode, Stdio};

fn cargo(args: &[&str]) -> Command {
    let mut cmd = Command::new(env::var_os("CARGO").unwrap_or_else(|| "cargo".into()));
    cmd.args(args)
        .env("CARGO_NET_OFFLINE", "true")
        .env("RUSTFLAGS", "-Dwarnings")
        .env("RUSTDOCFLAGS", "-Dwarnings")
        .env_remove("CARGO_ENCODED_RUSTFLAGS")
        .env_remove("CARGO_ENCODED_RUSTDOCFLAGS")
        .stderr(Stdio::inherit());
    cmd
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
    let mut packages = tree.lines().map(|line| line.split_whitespace().next());
    packages.next() == Some(Some("putio-sync")) && packages.next().is_none()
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

fn main() -> ExitCode {
    let args: Vec<_> = env::args().skip(1).collect();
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
        Some(command @ ("doctor" | "verify"))
            if args.len() == 1 || (args.len() == 2 && args[1] == "--json") =>
        {
            command == "verify"
        }
        _ => {
            report("usage", "failed", "cargo xtask <doctor|verify> [--json]");
            return ExitCode::from(2);
        }
    };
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
        version.is_ok_and(|v| v.status.success() && v.stdout.starts_with(b"rustc 1.100.1 ")),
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
        "dependencies",
        run(&["fetch", "--frozen"]),
        "Run cargo fetch --locked with network access.",
    );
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
            "Fix compiler and Clippy diagnostics.",
        );
        passed &= check(
            "tests",
            run(&["test", "--frozen", "--workspace"]),
            "Fix workspace test failures.",
        );
    }
    report(
        "sync-scenario",
        "unimplemented",
        "Local API scenarios are tracked in #9.",
    );
    if passed {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

#[cfg(test)]
mod tests {
    use super::cli_only;

    #[test]
    fn reject_unreviewed_cli_dependencies_and_empty_graphs() {
        assert!(cli_only("putio-sync v0.0.0 (/work/cli)\n"));
        assert!(!cli_only("putio-sync v0.0.0\nwgpu v1.0.0\n"));
        assert!(!cli_only(""));
    }
}
