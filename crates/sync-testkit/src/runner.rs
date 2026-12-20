use crate::scratch::{BUILD_SECONDS, DISK_MIB, Scratch, WORKERS, check_disk};
use nix::sys::statfs::statfs;
use serde_json::{Value, json};
use std::env::consts::{ARCH, OS};
use std::fs::{self, File, OpenOptions};
use std::io::{self, IsTerminal, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use std::{env, thread};

const LOST: &str = "lost acknowledged revision 2 after restart: observed revision 1";
const RUN_SECONDS: u64 = 60;
const MAX_BUNDLE: u64 = 65536;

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
        Command::new("stat")
            .args(["-f", "-c", "%T"])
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
        && REQUIRED.iter().all(|key| capabilities[key] == true);
    let status = if ready { "passed" } else { "blocked" };
    if json {
        println!(
            "{}",
            json!({"check":"runner","version":1,"status":status,"capabilities":capabilities})
        );
    } else {
        println!("{status}: runner {capabilities}");
    }
    Ok(ready)
}

const REQUIRED: [&str; 5] = ["pty", "loopback", "executable", "disk", "private_profile"];

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Job {
    pub seed: u64,
    pub control: bool,
}

impl Job {
    fn input(self, revision: &str, artifacts: &Value) -> Value {
        json!({
            "version":1, "revision":revision, "client":"fixture-daemon+cli+tui",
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
        let job = Self {
            seed: input["seed"].as_u64().ok_or_else(invalid)?,
            control: input["drop_persistence"].as_bool().ok_or_else(invalid)?,
        };
        let hashes = &input["sha256"];
        if evidence["version"] != 1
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
        if !REQUIRED.iter().all(|key| platform[key] == true)
            || required.is_some_and(|key| !REQUIRED.contains(&key))
        {
            return Err(io::Error::other("Missing required runner capability."));
        }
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
        let mut child = Command::new(bin.join("sync-testkit"))
            .args(["shared-state", &self.seed.to_string()])
            .env_clear()
            .env("TMPDIR", scratch.path())
            .stdin(Stdio::null())
            .stdout(File::create(&stdout)?)
            .stderr(File::create(&stderr)?)
            .spawn()?;
        let deadline = Instant::now() + Duration::from_secs(RUN_SECONDS);
        let status = loop {
            if let Some(status) = child.try_wait()? {
                break status;
            }
            if Instant::now() >= deadline {
                child.kill()?;
                child.wait()?;
                return Err(io::Error::other("Scenario timeout."));
            }
            thread::sleep(Duration::from_millis(25));
        };
        check_disk(scratch.path(), DISK_MIB)?;
        let observations: Vec<Value> =
            serde_json::Deserializer::from_reader(File::open(stdout)?.take(MAX_BUNDLE))
                .into_iter()
                .collect::<Result<_, _>>()?;
        let mut diagnostics = String::new();
        File::open(stderr)?
            .take(8192)
            .read_to_string(&mut diagnostics)?;
        eprint!("{diagnostics}");
        let lost = !status.success()
            && observations.len() == WORKERS
            && observations.iter().all(|o| o["actual"] == LOST)
            && diagnostics.matches(LOST).count() == WORKERS;
        let passed = status.success()
            && observations.len() == WORKERS
            && observations
                .iter()
                .all(|o| o["actual"] == "revision 2 restored");
        let outcome = if passed { "passed" } else { "failed" };
        Ok(json!({
            "version":1,"check":"shared-state","seed":self.seed,"drop_persistence":self.control,
            "input":input, "platform":platform,"status":outcome,"lost_both":lost,
            "observations":observations,
            "substitutions":["loopback API","synthetic OAuth","fixture build"],
            "skipped":["installed client","interactive desktop","volume mounting","power loss"],
            "next":if passed {"inspect recovered copies"} else {"replay bundle and inspect restart state"}
        }))
    }
}

pub fn save(path: &Path, report: &Value) -> io::Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    if parent.canonicalize()?.starts_with(env::current_dir()?) {
        return Err(io::Error::other("Save evidence outside the checkout."));
    }
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    writeln!(file, "{report}")?;
    file.sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replay_cannot_choose_paths_or_weaken_the_oracle() -> io::Result<()> {
        let job = Job {
            seed: 7,
            control: true,
        };
        let revision = "1".repeat(40);
        let hashes = json!({"sync-daemon":"a".repeat(64),"putio-sync":"b".repeat(64),"sync-testkit":"c".repeat(64)});
        let original = json!({"version":1,"input":job.input(&revision,&hashes)});
        assert_eq!(Job::validate(&original, &revision)?, job);
        for (key, value) in [
            ("version", json!(2)),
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
        save(&path, &first)?;
        assert!(save(&path, &json!({"status":"passed"})).is_err());
        assert_eq!(
            serde_json::from_reader::<_, Value>(File::open(path)?)?,
            first
        );
        check_disk(root.path(), DISK_MIB)?;
        assert!(check_disk(root.path(), 0).is_err());
        root.close()
    }
}
