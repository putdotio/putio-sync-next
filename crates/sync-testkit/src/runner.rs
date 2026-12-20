use crate::scratch::{BUILD_SECONDS, DISK_MIB, RUN_SECONDS, Scratch, WORKERS};
use nix::sys::statfs::statfs;
use serde_json::{Value, json};
use std::env;
use std::env::consts::{ARCH, OS};
use std::fs::{self, File, OpenOptions};
use std::io::{self, IsTerminal, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::Command;

const LOST: &str = "lost acknowledged revision 2 after restart: observed revision 1";
const MAX_BUNDLE: u64 = 65536;
pub const ROOT_REMEDY: &str =
    "Run cargo xtask from the checkout root containing Cargo.toml and xtask/.";
const IPC_REMEDY: &str = "Use a TMPDIR on a filesystem that supports Unix socket bind and connect.";

pub fn checkout_root() -> bool {
    Path::new("Cargo.toml").is_file()
        && Path::new("xtask/Cargo.toml").is_file()
        && (Path::new(".git").exists() || Path::new(".archive-revision").is_file())
}

pub fn probe_ipc() -> io::Result<()> {
    let socket = Path::new("./owner.sock");
    let listener = UnixListener::bind(socket)?;
    let result = UnixStream::connect(socket).and_then(|_client| listener.accept());
    fs::remove_file(socket)?;
    result.map(|_| ())
}

fn supports_ipc(dir: &Path) -> io::Result<bool> {
    Ok(Command::new(env::current_exe()?)
        .env_clear()
        .current_dir(dir)
        .arg("__probe_ipc")
        .status()?
        .success())
}

fn output(command: &mut Command) -> io::Result<String> {
    let result = command.output()?;
    if !result.status.success() {
        return Err(io::Error::other("Runner prerequisite unavailable."));
    }
    Ok(String::from_utf8(result.stdout)
        .map_err(io::Error::other)?
        .trim()
        .to_owned())
}

fn hex(value: &str, size: usize) -> bool {
    value.len() == size && value.bytes().all(|b| b.is_ascii_hexdigit())
}

fn revision() -> io::Result<String> {
    let revision = if Path::new(".git").exists() {
        output(Command::new("git").args(["rev-parse", "HEAD"]))?
    } else {
        fs::read_to_string(".archive-revision")?.trim().to_owned()
    };
    if !hex(&revision, 40) {
        return Err(io::Error::other("Invalid source revision."));
    }
    Ok(revision)
}

pub fn require_clean_source() -> io::Result<()> {
    if Path::new(".git").exists()
        && !output(Command::new("git").args(["status", "--porcelain"]))?.is_empty()
    {
        return Err(io::Error::other(
            "Use a clean checkout for portable evidence.",
        ));
    }
    Ok(())
}

fn digest(path: &Path) -> io::Result<String> {
    #[cfg(target_os = "macos")]
    let mut command = Command::new("/usr/bin/shasum");
    #[cfg(target_os = "macos")]
    command.args(["-a", "256"]);
    #[cfg(target_os = "linux")]
    let mut command = Command::new("sha256sum");
    let line = output(command.stdin(File::open(path)?))?;
    let hash = line.split_whitespace().next().unwrap_or_default();
    if !hex(hash, 64) {
        return Err(io::Error::other("Missing SHA-256."));
    }
    Ok(hash.to_owned())
}

fn probe() -> io::Result<Value> {
    let dir = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()?;
    let stat = statfs(dir.path())?;
    #[cfg(target_os = "macos")]
    let block_size = u64::from(stat.block_size());
    #[cfg(target_os = "linux")]
    let block_size = u64::try_from(stat.block_size()).map_err(io::Error::other)?;
    let free = stat.blocks_available().saturating_mul(block_size);
    #[cfg(target_os = "macos")]
    let filesystem = stat.filesystem_type_name();
    #[cfg(target_os = "linux")]
    let filesystem = output(
        Command::new("findmnt")
            .args(["-n", "-o", "FSTYPE", "-T"])
            .arg(dir.path()),
    )?;
    let executable = dir.path().join("executable");
    fs::copy("/usr/bin/true", &executable)?;
    #[cfg(target_os = "macos")]
    let desktop = fs::metadata("/dev/console").is_ok_and(|console| {
        fs::metadata(dir.path()).is_ok_and(|profile| console.uid() == profile.uid())
    });
    #[cfg(target_os = "linux")]
    let desktop = env::var_os("DISPLAY").is_some() || env::var_os("WAYLAND_DISPLAY").is_some();
    let capabilities = json!({
        "os":OS, "arch":ARCH, "filesystem":filesystem,
        "pty":nix::pty::openpty(None,None).is_ok(),
        "loopback":std::net::TcpListener::bind(("127.0.0.1",0)).is_ok(),
        "unix_socket":supports_ipc(dir.path())?,
        "executable":Command::new(executable).status().is_ok_and(|s|s.success()),
        "disk":free >= DISK_MIB * 1024 * 1024,
        "private_profile":dir.path().metadata()?.mode() & 0o777 == 0o700,
        "interactive_terminal":io::stdin().is_terminal(),
        "desktop_session_detected":desktop,
        "interactive_desktop":false,
        "volume_mount":false,
        "installed_client":false,
        "rustc":output(Command::new("rustc").arg("--version"))?,
        "cargo":output(Command::new("cargo").arg("--version"))?,
    });
    dir.close()?;
    Ok(capabilities)
}

pub fn doctor(json: bool) -> io::Result<bool> {
    let capabilities = probe()?;
    let ready = crate::api::reject_ambient_auth().is_ok()
        && require_capabilities(&capabilities, None).is_ok();
    let status = if ready { "passed" } else { "blocked" };
    let message = if capabilities["unix_socket"] == true {
        ""
    } else {
        IPC_REMEDY
    };
    if json {
        println!(
            "{}",
            json!({"check":"runner","version":2,"status":status,"capabilities":capabilities,"message":message})
        );
    } else {
        println!("{status}: runner {capabilities} {message}");
    }
    Ok(ready)
}

const REQUIRED: [&str; 6] = [
    "pty",
    "loopback",
    "unix_socket",
    "executable",
    "disk",
    "private_profile",
];

fn require_capabilities(platform: &Value, required: Option<&str>) -> io::Result<()> {
    if platform["unix_socket"] != true {
        return Err(io::Error::other(IPC_REMEDY));
    }
    if !REQUIRED.iter().all(|key| platform[key] == true)
        || required.is_some_and(|key| !REQUIRED.contains(&key))
    {
        return Err(io::Error::other("Missing required runner capability."));
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Job {
    pub seed: u64,
    pub control: bool,
}

impl Job {
    fn input(self, revision: &str, artifacts: &Value) -> Value {
        json!({
            "version":2, "revision":revision, "client":"fixture-daemon+cli+tui",
            "target":"native","required":REQUIRED,"sha256":artifacts,
            "scenario":"shared-state","fixture":1,"seed":self.seed,
            "drop_persistence":self.control,
            "faults":["kill-after-ack","invalid-edit","racing-edit","kill-staged","kill-exchanged","conflicting-exchange"],
            "expected":"revision 2 restored",
            "budget":{"workers":WORKERS,"disk_mib":DISK_MIB,"build_seconds":BUILD_SECONDS,"run_seconds":RUN_SECONDS}
        })
    }

    pub fn replay(path: &Path) -> io::Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(nix::libc::O_NONBLOCK | nix::libc::O_NOFOLLOW)
            .open(path)?;
        if !file.metadata()?.is_file() || file.metadata()?.len() > MAX_BUNDLE {
            return Err(io::Error::other("Expected a small regular bundle file."));
        }
        let evidence: Value = serde_json::from_reader(file.take(MAX_BUNDLE))?;
        Self::validate(&evidence, &revision()?)
    }

    fn validate(evidence: &Value, revision: &str) -> io::Result<Self> {
        let invalid = || io::Error::other("Unsupported bundle, revision or runner contract.");
        let input = &evidence["input"];
        if evidence["version"] == 1 {
            return Err(io::Error::other(
                "Version 1 bundles predate the Unix socket requirement. Replay with the original checkout at input.revision.",
            ));
        }
        let job = Self {
            seed: input["seed"].as_u64().ok_or_else(invalid)?,
            control: input["drop_persistence"].as_bool().ok_or_else(invalid)?,
        };
        let hashes = &input["sha256"];
        if evidence["version"] != 2
            || hashes.as_object().is_none_or(|map| map.len() != 3)
            || !["sync-testkit", "sync-daemon", "putio-sync"]
                .iter()
                .all(|key| hashes[key].as_str().is_some_and(|s| hex(s, 64)))
            || input != &job.input(revision, hashes)
        {
            return Err(invalid());
        }
        Ok(job)
    }

    pub fn execute(self, scratch: &mut Scratch, required: Option<&str>) -> io::Result<Value> {
        crate::api::reject_ambient_auth()?;
        let platform = probe()?;
        require_capabilities(&platform, required)?;
        let revision = revision()?;
        scratch.build(false)?;
        if self.control {
            scratch.build(true)?;
        }
        let bin = scratch.path().join("debug");
        let mut hashes = json!({});
        for name in ["sync-testkit", "sync-daemon", "putio-sync"] {
            hashes[name] = json!(digest(&bin.join(name))?);
        }
        let input = self.input(&revision, &hashes);
        let stdout = scratch.path().join("observations");
        let stderr = scratch.path().join("diagnostics");
        let success = scratch.run(self.seed)?;
        let observations: Vec<Value> =
            serde_json::Deserializer::from_reader(File::open(stdout)?.take(MAX_BUNDLE))
                .into_iter()
                .collect::<Result<_, _>>()?;
        let mut diagnostics = String::new();
        File::open(stderr)?
            .take(8192)
            .read_to_string(&mut diagnostics)?;
        eprint!("{diagnostics}");
        let lost = !success
            && observations.len() == WORKERS
            && observations.iter().all(|o| o["actual"] == LOST)
            && diagnostics.matches(LOST).count() == WORKERS;
        let passed = success
            && observations.len() == WORKERS
            && observations
                .iter()
                .all(|o| o["actual"] == "revision 2 restored");
        let outcome = if passed { "passed" } else { "failed" };
        Ok(json!({
            "version":2,"check":"shared-state","seed":self.seed,"drop_persistence":self.control,
            "input":input, "platform":platform,"status":outcome,"lost_both":lost,
            "observations":observations,
            "substitutions":["loopback API","synthetic OAuth","fixture build"],
            "skipped":["installed client","interactive desktop","volume mounting","power loss"],
            "next":if passed {"inspect recovered copies"} else {"replay bundle and inspect restart state"}
        }))
    }
}

pub struct Destination {
    parent: PathBuf,
    directory: File,
    path: PathBuf,
}

impl Destination {
    pub fn prepare(path: &Path) -> io::Result<Self> {
        let name = path
            .file_name()
            .filter(|name| {
                path.as_os_str()
                    .as_encoded_bytes()
                    .ends_with(name.as_encoded_bytes())
            })
            .ok_or_else(|| io::Error::other("Supply a new bundle filename."))?;
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."))
            .canonicalize()?;
        if parent.starts_with(env::current_dir()?) {
            return Err(io::Error::other("Save evidence outside the checkout."));
        }
        let path = parent.join(name);
        match fs::symlink_metadata(&path) {
            Ok(_) => {
                return Err(io::Error::other(
                    "Bundle destination already exists. Choose a new file.",
                ));
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            Err(e) => return Err(e),
        }
        let directory = File::open(&parent)?;
        tempfile::tempfile_in(&parent)?;
        Ok(Self {
            parent,
            directory,
            path,
        })
    }

    pub fn save(self, report: &Value) -> io::Result<()> {
        let original = self.directory.metadata()?;
        let current = fs::symlink_metadata(&self.parent)?;
        if (original.dev(), original.ino()) != (current.dev(), current.ino())
            || self.parent.canonicalize()?.starts_with(env::current_dir()?)
        {
            return Err(io::Error::other("Bundle directory changed during the run."));
        }
        let mut file = tempfile::NamedTempFile::new_in(&self.parent)?;
        writeln!(file, "{report}")?;
        file.as_file().sync_all()?;
        file.persist_noclobber(self.path).map_err(|e| e.error)?;
        Ok(())
    }
}

pub fn finish(
    report: &Value,
    destination: Option<Destination>,
    cleanup: io::Result<()>,
    json: bool,
    mut output: impl Write,
) -> io::Result<bool> {
    let saved = destination.map(|dest| dest.save(report)).transpose();
    if let Err(error) = &saved {
        eprintln!("Could not save bundle: {error}. Keep the JSON report on stdout.");
    }
    if let Err(error) = &cleanup {
        eprintln!("Fixture cleanup failed: {error}");
    }
    let complete = saved.is_ok() && cleanup.is_ok();
    if json || !complete {
        writeln!(output, "{report}")?;
    } else {
        writeln!(
            output,
            "{}: shared-state seed {}",
            report["status"], report["seed"]
        )?;
    }
    Ok(complete && report["status"] == "passed")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scratch::check_disk;

    #[test]
    fn replay_cannot_choose_paths_or_weaken_the_oracle() -> io::Result<()> {
        let job = Job {
            seed: 7,
            control: true,
        };
        let revision = "1".repeat(40);
        let hashes = json!({"sync-daemon":"a".repeat(64),"putio-sync":"b".repeat(64),"sync-testkit":"c".repeat(64)});
        let original = json!({"version":2,"input":job.input(&revision,&hashes)});
        assert_eq!(Job::validate(&original, &revision)?, job);
        let mut older = original.clone();
        older["version"] = json!(1);
        older["input"]["version"] = json!(1);
        older["input"]["required"] =
            json!(["pty", "loopback", "executable", "disk", "private_profile"]);
        assert!(
            Job::validate(&older, &revision)
                .unwrap_err()
                .to_string()
                .contains("input.revision")
        );
        for (key, value) in [
            ("version", json!(1)),
            ("seed", json!(-1)),
            ("expected", json!(LOST)),
            ("target", json!("windows")),
            ("required", json!([])),
            ("budget", json!({"workers":99})),
            ("faults", json!([])),
            ("profile", json!("~")),
            ("client", json!("installed")),
            ("sha256", json!({})),
        ] {
            let mut changed = original.clone();
            changed["input"][key] = value;
            assert!(Job::validate(&changed, &revision).is_err(), "{key}");
        }
        assert!(Job::validate(&original, &"2".repeat(40)).is_err());
        Ok(())
    }

    #[test]
    fn keep_first_failure_and_refuse_an_exhausted_disk_budget() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("evidence.json");
        let first = json!({"status":"failed"});
        Destination::prepare(&path)?.save(&first)?;
        assert!(Destination::prepare(&path).is_err());
        assert_eq!(
            serde_json::from_reader::<_, Value>(File::open(path)?)?,
            first
        );
        check_disk(root.path(), DISK_MIB)?;
        assert!(check_disk(root.path(), 0).is_err());
        root.close()
    }

    #[test]
    fn reject_bad_destinations_before_building() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let dangling = root.path().join("dangling");
        std::os::unix::fs::symlink(root.path().join("absent"), &dangling)?;
        for path in [
            env::current_dir()?.join("report.json"),
            root.path().to_owned(),
            root.path().join("missing/report.json"),
            dangling,
            root.path().join("file/"),
        ] {
            assert!(Destination::prepare(&path).is_err());
        }
        root.close()
    }

    #[test]
    fn late_collision_keeps_the_winner_and_prints_the_complete_report() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("control.json");
        let first = Destination::prepare(&path)?;
        let second = Destination::prepare(&path)?;
        let winner = json!({"status":"failed","seed":7});
        first.save(&winner)?;
        let report = json!({"status":"failed","seed":42,"observations":[{"actual":LOST}]});
        let mut stdout = Vec::new();
        assert!(!finish(&report, Some(second), Ok(()), false, &mut stdout)?);
        assert_eq!(serde_json::from_slice::<Value>(&stdout)?, report);
        assert_eq!(
            serde_json::from_reader::<_, Value>(File::open(path)?)?,
            winner
        );
        assert_eq!(fs::read_dir(root.path())?.count(), 1);
        root.close()
    }

    #[test]
    fn replaced_directory_cannot_redirect_a_bundle() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let dir = root.path().join("out");
        fs::create_dir(&dir)?;
        let dest = Destination::prepare(&dir.join("result.json"))?;
        fs::rename(&dir, root.path().join("moved"))?;
        fs::create_dir(&dir)?;
        let mut stdout = Vec::new();
        let report = json!({"status":"passed"});
        assert!(!finish(&report, Some(dest), Ok(()), true, &mut stdout)?);
        assert_eq!(serde_json::from_slice::<Value>(&stdout)?, report);
        assert_eq!(fs::read_dir(dir)?.count(), 0);
        root.close()
    }

    #[test]
    fn missing_socket_blocks_even_when_every_other_capability_is_available() {
        let mut platform = json!({});
        for key in REQUIRED {
            platform[key] = json!(true);
        }
        assert!(require_capabilities(&platform, None).is_ok());
        platform["unix_socket"] = json!(false);
        assert_eq!(
            require_capabilities(&platform, None)
                .unwrap_err()
                .to_string(),
            IPC_REMEDY
        );
    }
}
