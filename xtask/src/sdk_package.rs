use super::cargo;
use std::path::Path;
use std::process::{Command, Stdio};
use std::{env, fs, io, process};

pub fn verify() -> bool {
    match isolated_check() {
        Ok(()) => true,
        Err(error) => {
            eprintln!("SDK package: {error}");
            false
        }
    }
}

fn isolated_check() -> io::Result<()> {
    let temp = env::temp_dir().canonicalize()?;
    if temp.starts_with(env::current_dir()?.canonicalize()?) {
        return Err(io::Error::other(
            "Use a temporary directory outside the checkout.",
        ));
    }
    let root = temp.join(format!("putio-sdk-{}", process::id()));
    fs::create_dir(&root)?;
    let result = check(&root);
    let cleanup = fs::remove_dir_all(root);
    result.and(cleanup)
}

fn run(command: &mut Command) -> io::Result<()> {
    let status = command.stdout(io::stderr()).status()?;
    if !status.success() {
        return Err(io::Error::other(format!(
            "{command:?} exited with {status}"
        )));
    }
    Ok(())
}

fn graph(dir: &Path, package: &str, expected: &[&str]) -> io::Result<()> {
    let output = cargo(&[
        "tree",
        "--frozen",
        "-p",
        package,
        "--target",
        "all",
        "--all-features",
        "--prefix",
        "none",
        "--format",
        "{p}",
    ])
    .current_dir(dir)
    .output()
    .map_err(|error| {
        io::Error::other(format!("Could not run cargo tree for {package}: {error}"))
    })?;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "cargo tree for {package} in {} failed with {}",
            dir.display(),
            output.status
        )));
    }
    let tree = String::from_utf8_lossy(&output.stdout);
    eprint!("{tree}");
    const REGISTRY: &[&str] = &[
        "base64",
        "httpdate",
        "percent-encoding",
        "serde_json",
        "itoa",
        "memchr",
        "serde",
        "serde_core",
        "serde_derive",
        "proc-macro2",
        "unicode-ident",
        "quote",
        "syn",
        "zmij",
    ];
    let mut entries = tree.lines().map(|line| line.split_whitespace());
    if !expected
        .iter()
        .all(|name| entries.next().and_then(|mut row| row.next()) == Some(name))
        || !entries.all(|mut row| {
            row.next().is_some_and(|name| REGISTRY.contains(&name))
                && row
                    .skip(1)
                    .all(|field| matches!(field, "(*)" | "(proc-macro)"))
        })
    {
        return Err(io::Error::other(format!(
            "Unexpected dependency graph for {package}. Review the SDK registry allowlist and remove local or Git dependencies."
        )));
    }
    Ok(())
}

fn check(root: &Path) -> io::Result<()> {
    graph(Path::new("."), "putio-sdk", &["putio-sdk"])?;
    let target = root.join("build");
    run(cargo(&[
        "package",
        "-p",
        "putio-sdk",
        "--locked",
        "--allow-dirty",
        "--target-dir",
    ])
    .arg(&target))?;
    let archive = fs::read_dir(target.join("package"))?
        .map(|entry| entry.map(|e| e.path()))
        .collect::<io::Result<Vec<_>>>()?
        .into_iter()
        .find(|path| path.extension().is_some_and(|ext| ext == "crate"))
        .ok_or_else(|| io::Error::other("Cargo produced no .crate archive."))?;
    let sdk = root.join("sdk");
    fs::create_dir(&sdk)?;
    run(Command::new("tar")
        .arg("-xzf")
        .arg(archive)
        .arg("--strip-components=1")
        .current_dir(&sdk))?;
    graph(&sdk, "putio-sdk", &["putio-sdk"])?;

    let consumer = root.join("consumer");
    fs::create_dir(&consumer)?;
    fs::write(
        consumer.join("Cargo.toml"),
        r#"[package]
name = "sdk-consumer"
edition = "2024"

[workspace]

[dependencies]
putio-sdk = { path = "../sdk" }
"#,
    )?;
    let tests = consumer.join("tests");
    fs::create_dir(&tests)?;
    for name in ["public_api.rs", "download.rs"] {
        let source = sdk.join("tests").join(name);
        fs::copy(&source, tests.join(name)).map_err(|error| {
            io::Error::other(format!("Could not copy {}: {error}", source.display()))
        })?;
    }
    let test = |target: &str| {
        let mut command = cargo(&["test", "--frozen"]);
        command
            .current_dir(&consumer)
            .env("CARGO_TARGET_DIR", consumer.join(target))
            .env("CARGO_TERM_COLOR", "never");
        command
    };
    run(cargo(&["generate-lockfile", "--offline"]).current_dir(&consumer))?;
    graph(&consumer, "sdk-consumer", &["sdk-consumer", "putio-sdk"])?;
    run(test("target").args(["--test", "public_api", "--test", "download"]))?;

    fs::write(sdk.join("src/lib.rs"), "")?;
    let broken = test("broken")
        .args(["--test", "public_api"])
        .stderr(Stdio::piped())
        .output()?;
    if broken.status.success()
        || !String::from_utf8_lossy(&broken.stderr)
            .contains("unresolved import `putio_sdk::FileId`")
    {
        eprint!("{}", String::from_utf8_lossy(&broken.stderr));
        return Err(io::Error::other(
            "The consumer must detect a missing FileId export.",
        ));
    }
    eprintln!("The external consumer rejected the missing FileId export.");
    fs::copy(sdk.join("Cargo.toml.orig"), sdk.join("Cargo.toml"))?;
    graph(&sdk, "putio-sdk", &["putio-sdk"])
}
