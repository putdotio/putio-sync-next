#![cfg(any(target_os = "macos", target_os = "linux"))]

use std::fs::{self, DirBuilder};
use std::io;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, symlink};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::Command;

/// A private folder with a short path, because the path of a socket has a limit.
struct Folder(PathBuf);

impl Folder {
    fn new(name: &str) -> io::Result<Self> {
        let folder = Self(format!("/tmp/putio-sync-{}-{name}", std::process::id()).into());
        DirBuilder::new().mode(0o700).create(&folder.0)?;
        Ok(folder)
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn run(args: &[&str]) -> io::Result<(Option<i32>, String, String)> {
    let output = Command::new(env!("CARGO_BIN_EXE_putio-sync"))
        .args(args)
        .env_clear()
        .output()?;
    let text = |bytes: Vec<u8>| String::from_utf8(bytes).map_err(io::Error::other);
    Ok((
        output.status.code(),
        text(output.stdout)?,
        text(output.stderr)?,
    ))
}

fn failure(folder: &Path, command: &str) -> io::Result<(Option<i32>, String)> {
    let (code, out, err) = run(&["--profile", &folder.to_string_lossy(), command])?;
    let text = out + &err;
    assert!(!text.contains("os error"), "{text}");
    Ok((code, text))
}

#[test]
fn help_and_wrong_usage_have_their_own_exit_codes() -> io::Result<()> {
    for args in [&["--help"][..], &["help"], &["stop", "--help"]] {
        let (code, out, err) = run(args)?;
        assert_eq!((code, &*err), (Some(0), ""));
        assert!(
            out.contains("Usage: putio-sync --profile DIR COMMAND"),
            "{out}"
        );
    }
    let (code, out, _) = run(&["--version"])?;
    assert_eq!(code, Some(0));
    assert!(out.starts_with("putio-sync "), "{out}");
    for (args, text) in [
        (&["sotp"][..], "Unknown command \"sotp\"."),
        (&["--verbose"], "Unknown option \"--verbose\"."),
        (&["stop", "now"], "\"stop\" takes no arguments."),
        (&["plan", "x", "films"], "plan ACCOUNT NAME"),
        (&["folders", "remove"], "folders retry ACCOUNT NAME"),
        (&["status"], "putio-sync --profile DIR COMMAND"),
        (
            &["folders", "preview", "7", "2", "missing.toml"],
            "putio-sync --profile DIR COMMAND",
        ),
        (&["--profile"], "\"--profile\" needs a folder."),
        (&[], "Usage: putio-sync"),
    ] {
        let (code, out, err) = run(args)?;
        assert_eq!((code, &*out), (Some(2), ""), "{args:?}");
        assert!(err.contains(text), "{args:?}: {err}");
        assert!(!err.contains("operation"), "{err}");
    }
    Ok(())
}

#[test]
fn failures_say_what_to_do_without_a_system_error() -> io::Result<()> {
    let folder = Folder::new("failures")?;
    let path = &folder.0;
    for (command, code) in [("status", 3), ("plan", 2), ("folders", 1)] {
        let (found, text) = failure(path, command)?;
        assert_eq!(found, Some(code), "{command}: {text}");
        assert_eq!(text.contains("Sync is not running."), code != 2, "{text}");
    }
    drop(UnixListener::bind(path.join("owner.sock"))?);
    assert_eq!(failure(path, "status")?.0, Some(3));
    fs::remove_file(path.join("owner.sock"))?;

    fs::write(path.join("owner.sock"), "")?;
    let (code, text) = failure(path, "status")?;
    assert_eq!(code, Some(1), "{text}");
    assert!(
        text.contains("Another file has the name \"owner.sock\""),
        "{text}"
    );

    let (_, text) = failure(&path.join("missing"), "status")?;
    assert!(text.contains("It does not exist."), "{text}");
    let open = path.join("open");
    DirBuilder::new().mode(0o755).create(&open)?;
    let (_, text) = failure(&open, "status")?;
    assert!(text.contains("Try: chmod 700"), "{text}");
    fs::write(path.join("file"), "")?;
    symlink(path, path.join("link"))?;
    let mut wrong = vec![
        (path.join("file"), "It is not a folder."),
        (path.join("link"), "It is a link."),
    ];
    if fs::metadata("/")?.uid() != fs::metadata(path)?.uid() {
        wrong.push(("/".into(), "It belongs to another user."));
    }
    for (profile, why) in wrong {
        let (code, text) = failure(&profile, "status")?;
        assert_eq!(code, Some(1), "{text}");
        assert!(text.contains(why), "{text}");
        assert!(!text.contains("chmod"), "{text}");
    }
    let long = path.join("x".repeat(120));
    DirBuilder::new().mode(0o700).create(&long)?;
    let (_, text) = failure(&long, "status")?;
    assert!(text.contains("Its path is too long."), "{text}");
    Ok(())
}
