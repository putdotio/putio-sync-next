mod compare;
mod legacy;
mod process;
mod resume;

use process::{Process, Terminal, Worker, binary, cli, home, isolated, wait};
use serde_json::json;
use std::io::{self, BufRead, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;
use std::{env, fs, thread};
use sync_testkit::api::{self, Fixture};

const INITIAL: &str = "# Keep me\r\ndownload_limit_kib  =  100   # KiB/s\r\n";
const FIRST: &str = "Revision 1 | Download limit: 100 KiB/s";
const SAVED: &str = "Revision 2 | Download limit: 250 KiB/s";
const MANUAL: &str = "Revision 3 | Download limit: 333 KiB/s";
const RACE: &str = "Revision 4 | Download limit: 444 KiB/s";
const CONFLICT: &str = "A command and an edit saved config.toml at the same moment. Sync keeps the old settings. Put the text that you want in config.toml, then remove config.pending.";
const LOST: &str = "lost acknowledged revision 2 after restart: observed revision 1";

fn require(ok: bool, reason: &str) -> io::Result<()> {
    if !ok {
        return Err(io::Error::other(reason.to_owned()));
    }
    Ok(())
}

fn check_api(fixture: &Fixture, seed: u64) -> io::Result<()> {
    use api::*;
    let client = Client::new(&fixture.address, fixture.token.clone())?;
    let auth = client.request(TOKEN, "", fixture.grant.as_bytes())?;
    require(
        auth.status == 200 && auth.json()?["access_token"] == fixture.token,
        "OAuth exchange failed.",
    )?;
    require(
        client.request(TOKEN, "", fixture.grant.as_bytes())?.status == 400,
        "Reused grant accepted.",
    )?;
    let listing = client.request(LIST, "", &[])?.json()?;
    let file = &listing["files"][0];
    require(
        listing["status"] == "OK"
            && listing["parent"]["id"] == 1
            && listing["cursor"] == serde_json::Value::Null
            && file["name"] == NAME
            && file["size"] == 8,
        "Wrong fixture listing.",
    )?;
    let bytes = seed.to_be_bytes();
    let range = client.request(RANGE, "Range: bytes=3-\r\n", &[])?;
    require(
        range.status == 206
            && range.body == bytes[3..]
            && range.headers.contains("Content-Range: bytes 3-7/8\r\n"),
        "Wrong range response.",
    )?;
    require(
        client.request(RANGE, "Range: bytes=8-\r\n", &[])?.status == 416,
        "Invalid range accepted.",
    )?;
    let tus = "Tus-Resumable: 1.0.0\r\n";
    let created = client.request(CREATE, &format!("{tus}Upload-Length: 8\r\n"), &[])?;
    require(
        created.status == 201 && created.headers.contains("Location: /tus/1\r\n"),
        "TUS create failed.",
    )?;
    let append = |offset, data| {
        client.request(
            APPEND,
            &format!(
                "{tus}Content-Type: application/offset+octet-stream\r\nUpload-Offset: {offset}\r\n"
            ),
            data,
        )
    };
    require(
        append(0, &bytes[..3])?.status == 204 && append(0, &bytes[..3])?.status == 409,
        "TUS accepted a duplicate write.",
    )?;
    let length = client.request(OFFSET, tus, &[])?;
    require(
        length.status == 200
            && length.headers.contains("Upload-Offset: 3\r\n")
            && append(3, &bytes[3..])?.status == 204,
        "TUS resume failed.",
    )?;
    let transfers = client.request(TRANSFERS, "", &[])?.json()?;
    require(
        transfers["status"] == "OK" && transfers["transfers"][0]["file_id"] == 2,
        "Wrong transfer.",
    )?;
    Ok(())
}

fn owner(root: &Path, expected: &str) -> io::Result<Process> {
    let mut owner = Process::spawn(
        isolated(root, &binary("sync-daemon")?)
            .arg(".")
            .env("FIXTURE_SUPERVISED", "1")
            .stdin(Stdio::piped()),
    )?;
    wait("daemon startup", || {
        require(
            owner.0.try_wait()?.is_none(),
            "Daemon exited before startup.",
        )?;
        // Without a service, `snapshot` owns the profile for a moment.
        if UnixStream::connect(root.join("owner.sock")).is_err() {
            return Ok(false);
        }
        let status = cli(root, &["snapshot"])?.output()?;
        if !status.status.success() {
            return Ok(false);
        }
        let actual = String::from_utf8_lossy(&status.stdout);
        if expected == SAVED && actual.trim() == FIRST {
            return Err(io::Error::other(LOST));
        }
        require(actual.trim() == expected, "Unexpected snapshot at startup.")?;
        Ok(true)
    })?;
    let other = Process::spawn(isolated(root, &binary("sync-daemon")?).arg("."))?.output()?;
    require(
        !other.status.success() && String::from_utf8_lossy(&other.stderr).contains("already owned"),
        "Second owner did not report lock contention.",
    )?;
    Ok(owner)
}

fn expect_cli(root: &Path, args: &[&str], expected: &str) -> io::Result<()> {
    let output = cli(root, args)?.output()?;
    require(
        output.status.success() && String::from_utf8_lossy(&output.stdout).trim() == expected,
        expected,
    )
}

fn edit(root: &Path, value: &str) -> io::Result<()> {
    let temp = root.join("editor.tmp");
    fs::write(&temp, INITIAL.replace("100", value))?;
    fs::rename(temp, root.join("config.toml"))
}

fn held_save(root: &Path, revision: &str, limit: &str, phase: &str) -> io::Result<Process> {
    fs::write(root.join("hold"), phase)?;
    let client = cli(root, &["set-limit", limit, revision])?;
    let paused = root.join("paused");
    wait(phase, || {
        Ok(paused.try_exists()? && fs::read_to_string(&paused)? == phase)
    })?;
    fs::remove_file(paused)?;
    Ok(client)
}

fn crash_mid_save(root: &Path, daemon: &mut Process, phase: &str) -> io::Result<()> {
    let interrupted = held_save(root, "4", "999", phase)?;
    daemon.kill()?;
    require(
        !interrupted.output()?.status.success(),
        "Interrupted save acknowledged.",
    )?;
    fs::remove_file(root.join("hold"))
}

/// The revision and the settings text that Sync uses. The record can also name a save that runs.
fn in_use(db: &Path) -> io::Result<(String, String)> {
    let record = fs::read_to_string(db)?;
    let (revision, text) = record.split_once('\n').ok_or(io::ErrorKind::InvalidData)?;
    let text = match text.strip_prefix('\0') {
        Some(json) => serde_json::from_str::<serde_json::Value>(json)?["active"]
            .as_str()
            .ok_or(io::ErrorKind::InvalidData)?
            .to_owned(),
        None => text.to_owned(),
    };
    Ok((revision.to_owned(), text))
}

fn exchange_race(root: &Path, mut daemon: Process) -> io::Result<()> {
    let config = root.join("config.toml");
    let pending = root.join("config.pending");
    let db = root.join("sync.db");
    let old = INITIAL.replace("100", "444");
    let saved = INITIAL.replace("100", "999");
    crash_mid_save(root, &mut daemon, "exchanged")?;
    require(
        fs::read_to_string(&config)? == saved
            && fs::read_to_string(&pending)? == old
            && in_use(&db)? == ("4".into(), old),
        "Wrong files at post-exchange crash.",
    )?;
    let mut daemon = owner(root, "Revision 5 | Download limit: 999 KiB/s")?;
    require(
        !pending.try_exists()? && fs::read_to_string(&db)? == format!("5\n{saved}"),
        "Exchanged save did not recover.",
    )?;
    let client = held_save(root, "5", "777", "checked")?;
    edit(root, "666")?;
    fs::remove_file(root.join("hold"))?;
    let rejected = client.output()?;
    require(
        !rejected.status.success() && String::from_utf8_lossy(&rejected.stderr).contains(CONFLICT),
        "Exchange lost the editor save.",
    )?;
    let both_versions = || -> io::Result<()> {
        require(
            fs::read_to_string(&config)? == INITIAL.replace("100", "777")
                && fs::read_to_string(&pending)? == INITIAL.replace("100", "666")
                && in_use(&db)? == ("5".into(), saved.clone()),
            "Lost a conflicting version.",
        )
    };
    both_versions()?;
    daemon.kill()?;
    let kept = format!("Revision 5 | Download limit: 999 KiB/s\n{CONFLICT}");
    let mut daemon = owner(root, &kept)?;
    both_versions()?;
    daemon.kill()?;
    fs::rename(&config, root.join("client-copy.toml"))?;
    fs::rename(pending, &config)?;
    let _daemon = owner(root, "Revision 6 | Download limit: 666 KiB/s")?;
    require(
        fs::read_to_string(&config)? == INITIAL.replace("100", "666")
            && fs::read_to_string(root.join("client-copy.toml"))? == INITIAL.replace("100", "777"),
        "Conflict resolution lost a version.",
    )
}

fn exercise(
    root: &Path,
    fixture: &Fixture,
    trace: &mut Vec<&str>,
    frames: &mut Vec<String>,
) -> io::Result<bool> {
    fs::write(root.join("config.toml"), INITIAL)?;
    fs::write(root.join("endpoint"), &fixture.address)?;
    fs::write(root.join("credential"), &fixture.token)?;
    let mut daemon = owner(root, FIRST)?;
    let mut tui = Terminal::start(root, frames)?;
    tui.expect(FIRST)?;
    trace.push("started at revision 1 in 80x24 PTY");
    println!(
        "{} {} {} {}",
        root.display(),
        fixture.address,
        daemon.0.id(),
        tui.child.0.id()
    );
    io::stdout().flush()?;
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let _ = tx.send(io::stdin().lock().lines().next().transpose());
    });
    let signal = rx
        .recv_timeout(Duration::from_secs(5))
        .map_err(io::Error::other)??;
    if signal.is_none() {
        return Ok(false);
    }
    require(signal.as_deref() == Some("run"), "Invalid lease command.")?;
    tui.resize()?;
    expect_cli(root, &["set-limit", "250", "1"], SAVED)?;
    trace.push("CLI acknowledged revision 2");
    tui.expect(SAVED)?;
    trace.push("observed revision 2 after resize to 100x30");
    daemon.kill()?;
    const DISCONNECTED: &str = "Disconnected. Reconnecting…";
    tui.expect(DISCONNECTED)?;
    trace.push("daemon killed; TUI disconnected");
    let mut daemon = owner(root, SAVED)?;
    tui.expect(SAVED)?;
    trace.push("TUI reconnected at revision 2");
    let config = root.join("config.toml");
    require(
        fs::read_to_string(&config)? == INITIAL.replace("100", "250"),
        "Save lost TOML formatting.",
    )?;
    edit(root, "333")?;
    tui.expect(MANUAL)?;
    trace.push("observed manual edit");
    edit(root, "false")?;
    tui.expect(&format!("{MANUAL}\r\nSync cannot use config.toml"))?;
    let rejected = cli(root, &["set-limit", "555", "3"])?.output()?;
    require(
        !rejected.status.success()
            && fs::read_to_string(&config)? == INITIAL.replace("100", "false"),
        "Invalid editor input was overwritten.",
    )?;
    daemon.kill()?;
    tui.expect("Disconnected")?;
    let warning = "Sync cannot use config.toml and keeps the old settings. Set download_limit_kib to an integer from 1 to 1048576.";
    let mut daemon = owner(root, &format!("{MANUAL}\n{warning}"))?;
    tui.expect(&format!("{MANUAL}\r\n{warning}"))?;
    edit(root, "333")?;
    tui.expect(MANUAL)?;
    let stale = held_save(root, "3", "999", "staged")?;
    edit(root, "444")?;
    fs::remove_file(root.join("hold"))?;
    let rejection = stale.output()?;
    require(
        !rejection.status.success()
            && String::from_utf8_lossy(&rejection.stderr).contains("Config changed"),
        "Racing edit was acknowledged.",
    )?;
    tui.expect(RACE)?;
    trace.push("preserved racing editor save");
    require(
        !cli(root, &["set-limit", "555", "3"])?
            .output()?
            .status
            .success(),
        "Stale revision accepted.",
    )?;
    crash_mid_save(root, &mut daemon, "staged")?;
    tui.expect("Disconnected")?;
    let daemon = owner(root, RACE)?;
    tui.expect(RACE)?;
    tui.quit()?;
    trace.push("staged save recovered; terminal restored");
    expect_cli(root, &["snapshot"], RACE)?;
    let intact = INITIAL.replace("100", "444");
    require(
        fs::read_to_string(config)? == intact
            && fs::read_to_string(root.join("sync.db"))? == format!("4\n{intact}")
            && !root.join("config.pending").try_exists()?,
        "Incorrect durable state after recovery.",
    )?;
    exchange_race(root, daemon)?;
    trace.push("post-exchange recovery and conflict resolution");
    Ok(true)
}

fn manifest(root: &Path) -> io::Result<serde_json::Value> {
    let mut files = json!({});
    for name in [
        "config.toml",
        "sync.db",
        "config.pending",
        "client-copy.toml",
    ] {
        let path = root.join(name);
        if path.try_exists()? {
            let content = fs::read_to_string(path)?;
            let known = ["100", "250", "333", "444", "666", "777", "999"]
                .iter()
                .any(|limit| {
                    let toml = INITIAL.replace("100", limit);
                    content == toml
                        || (1..=6).any(|revision| content == format!("{revision}\n{toml}"))
                });
            files[name] = if known {
                json!(content)
            } else {
                json!("redacted")
            };
        }
    }
    Ok(files)
}

fn lease(seed: u64) -> io::Result<()> {
    let dir = home()?;
    let fixture = Fixture::start(seed)?;
    check_api(&fixture, seed)?;
    let mut trace = Vec::new();
    let mut frames = Vec::new();
    let completed = exercise(dir.path(), &fixture, &mut trace, &mut frames);
    let record = fixture.finish()?;
    let files = manifest(dir.path())?;
    dir.close()?;
    if matches!(completed, Ok(false)) {
        println!("released");
        return Ok(());
    }
    use api::*;
    let routes = [
        TOKEN, LIST, RANGE, CREATE, APPEND, OFFSET, TRANSFERS, VALIDATE,
    ];
    let requests: Vec<_> = record
        .requests
        .iter()
        .map(|route| {
            if routes.contains(&route.as_str()) {
                route.as_str()
            } else {
                "redacted"
            }
        })
        .collect();
    let actual = match &completed {
        Ok(_) => "revision 2 restored",
        Err(e) if e.to_string() == LOST => LOST,
        Err(_) => "scenario assertion failed",
    };
    println!(
        "{}",
        json!({"actual":actual,"trace":trace,"pty":frames,"requests":requests,"before":{"config.toml":INITIAL},"after":files})
    );
    completed?;
    require(
        record.requests
            == [
                TOKEN, TOKEN, LIST, RANGE, RANGE, CREATE, APPEND, APPEND, OFFSET, APPEND,
                TRANSFERS, VALIDATE, VALIDATE, VALIDATE, VALIDATE, VALIDATE, VALIDATE, VALIDATE,
            ],
        "Unexpected API trace.",
    )?;
    require(
        record.uploaded == seed.to_be_bytes(),
        "Resumed upload bytes differ.",
    )
}

fn child(action: &str, seed: u64) -> io::Result<Command> {
    let mut command = Command::new(env::current_exe()?);
    command
        .env_clear()
        .env("TMPDIR", env::temp_dir())
        .args([action, &seed.to_string()]);
    Ok(command)
}

fn verify_cleanup(seed: u64, victim: &str) -> io::Result<()> {
    let mut runner = Worker::start(&mut child(victim, seed)?)?;
    let ready = runner.next()?;
    let fields: Vec<_> = ready.rsplitn(4, ' ').collect();
    let [tui, daemon, endpoint, home] = fields.as_slice() else {
        return Err(io::Error::other("Missing live process IDs."));
    };
    require(
        Path::new(home).join("credential").is_file(),
        "No lease to clean up.",
    )?;
    runner.interrupt()?;
    if victim == "runner" {
        require(
            runner.next()? == "released",
            "Worker did not acknowledge release.",
        )?;
    }
    wait("orphan home", || Ok(!Path::new(home).try_exists()?))?;
    for pid in [tui, daemon] {
        let pid = nix::unistd::Pid::from_raw(pid.parse().map_err(io::Error::other)?);
        wait("orphan process", || {
            Ok(nix::sys::signal::kill(pid, None) == Err(nix::errno::Errno::ESRCH))
        })?;
    }
    let endpoint = endpoint
        .parse::<std::net::SocketAddrV4>()
        .map_err(io::Error::other)?;
    require(endpoint.ip().is_loopback(), "Unexpected fixture address.")?;
    let _port = std::net::TcpListener::bind(endpoint)?;
    Ok(())
}

fn daemon_controls() -> io::Result<()> {
    let dir = home()?;
    let root = dir.path();
    fs::write(root.join("config.toml"), INITIAL)?;
    fs::write(root.join("credential"), "0".repeat(32))?;
    fs::write(root.join("deny-network"), [])?;
    for (endpoint, ambient, expected) in [
        ("127.0.0.1:1", false, "Fixture tried to dial"),
        ("127.0.0.1:1", true, "ambient authentication"),
        ("192.0.2.1:80", false, "Expected a loopback socket address"),
    ] {
        fs::write(root.join("endpoint"), endpoint)?;
        let mut command = isolated(root, &binary("sync-daemon")?);
        if ambient {
            command.env("PUTIO_PASSWORD", "synthetic");
        }
        let output = Process::spawn(command.arg("."))?.output()?;
        require(
            !output.status.success()
                && String::from_utf8_lossy(&output.stderr).contains(expected)
                && !root.join("owner.sock").try_exists()?,
            &format!("Expected daemon refusal: {expected}"),
        )?;
    }
    dir.close()
}

pub fn run() -> io::Result<()> {
    api::reject_ambient_auth()?;
    let args: Vec<_> = env::args().skip(1).collect();
    if args == ["__scratch"] {
        return sync_testkit::scratch::serve(|_, _| Err(io::Error::other("Profile cannot build.")));
    }
    if let [action, seed, samples] = args.as_slice()
        && action == "resume"
    {
        return resume::run(
            seed.parse().map_err(io::Error::other)?,
            samples.parse().map_err(io::Error::other)?,
        );
    }
    if let [action, seed, samples] = args.as_slice()
        && action == "compare"
    {
        return compare::run(
            seed.parse().map_err(io::Error::other)?,
            samples.parse().map_err(io::Error::other)?,
        );
    }
    let [action, seed] = args.as_slice() else {
        return Err(io::Error::other("Supply a scenario and seed."));
    };
    let seed = seed.parse::<u64>().map_err(io::Error::other)?;
    match action.as_str() {
        "legacy" => legacy::reproduce(seed),
        "lease" => lease(seed),
        "runner" => {
            let mut worker = Process::spawn(child("lease", seed)?.stdin(Stdio::piped()))?;
            wait("interruption", || Ok(worker.0.try_wait()?.is_some()))
        }
        "shared-state" => {
            let mut first = Worker::start(&mut child("lease", seed)?)?;
            let mut second = Worker::start(&mut child("lease", seed)?)?;
            let a = first.next()?;
            let b = second.next()?;
            let roots = |s: &str| s.rsplitn(4, ' ').map(str::to_owned).collect::<Vec<_>>();
            let (a, b) = (roots(&a), roots(&b));
            require(
                a.len() == 4 && b.len() == 4 && a[2] != b[2] && a[3] != b[3],
                "Concurrent leases share a port or home.",
            )?;
            first.resume()?;
            second.resume()?;
            let observations = [first.next()?, second.next()?];
            for observation in observations {
                println!("{observation}");
            }
            let a = first.finish()?;
            let b = second.finish()?;
            require(a && b, "Concurrent shared-state replay failed.")?;
            daemon_controls()?;
            verify_cleanup(seed, "runner")?;
            verify_cleanup(seed, "lease")?;
            let control = Process::spawn(
                child("lease", seed)?
                    .env("PUTIO_PASSWORD", "synthetic")
                    .stderr(Stdio::piped()),
            )?
            .output()?;
            require(
                !control.status.success()
                    && String::from_utf8_lossy(&control.stderr).contains("ambient authentication"),
                "Ambient authentication accepted.",
            )
        }
        _ => Err(io::Error::other("Unknown scenario.")),
    }
}
