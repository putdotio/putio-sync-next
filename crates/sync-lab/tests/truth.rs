//! One folder with a problem holds up only itself, and `status` says what is wrong.
#![cfg(any(target_os = "macos", target_os = "linux"))]

use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Command as Process, Stdio};
use std::time::{Duration, Instant};
use std::{fs, io, thread};
use sync_client::{Command, SOCKET, wire};
use sync_lab::installed::answer;
use sync_lab::{Daemon, Fault, Lab, Library, Link};

const DAEMON: &str = env!("CARGO_BIN_EXE_lab-daemon");
const CLI: &str = env!("CARGO_BIN_EXE_lab-cli");
const REFUSED: &str = "Films\n  Cannot check put.io: put.io refused the request (HTTP 403).";
const FINE: [&str; 2] = ["Films   1 file, up to date", "Music   1 file, up to date"];

struct Two {
    lab: Lab,
    films: u64,
    music: u64,
    local: PathBuf,
}

impl Two {
    fn new() -> io::Result<(Self, Daemon)> {
        let mut library = Library::new(227);
        let (films, music) = (library.folder(0, "Films"), library.folder(0, "Music"));
        library.folder(0, "Extra");
        library.file(films, "a.mkv", 1_000);
        library.file(music, "a.flac", 1_000);
        let mut lab = Lab::new(DAEMON, library)?;
        lab.downloads = Some((2, Duration::from_secs(1)));
        let daemon = lab.daemon()?;
        daemon.sign_in(&lab.cloud)?;
        let local = lab.local("here")?;
        let two = Self {
            lab,
            films,
            music,
            local,
        };
        for name in ["Films", "Music"] {
            let (remote, local) = (format!("/{name}"), two.local.join(name));
            fs::create_dir(&local)?;
            two.cli(&["add", &remote, &local.to_string_lossy(), "--yes"])?;
        }
        two.says("status", &FINE)?;
        Ok((two, daemon))
    }

    /// What the user reads, on either output.
    fn cli(&self, args: &[&str]) -> io::Result<String> {
        let mut command = Process::new(CLI);
        let command = command.arg("--profile").arg(self.lab.profile()).args(args);
        let command = command.env_clear().stdin(Stdio::null());
        let command = command.stdout(Stdio::piped()).stderr(Stdio::piped());
        let answer = answer(command.spawn()?)?;
        Ok(answer.out + &answer.err)
    }

    fn says(&self, command: &str, wanted: &[&str]) -> io::Result<String> {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let text = self.cli(&[command])?;
            if wanted.iter().all(|wanted| text.contains(wanted)) {
                return Ok(text);
            }
            assert!(Instant::now() < deadline, "{command}: {text}");
            thread::sleep(Duration::from_millis(50));
        }
    }

    fn music_arrives(&self, name: &str) {
        let cloud = &self.lab.cloud;
        cloud.library(|library| library.file(self.music, name, 500));
        let deadline = Instant::now() + Duration::from_secs(30);
        while !self.local.join("Music").join(name).exists() {
            assert!(Instant::now() < deadline, "{name} did not arrive");
            thread::sleep(Duration::from_millis(50));
        }
    }

    fn slow(&self, millis: u64) {
        self.lab.cloud.set_link(Link {
            delay: Duration::from_millis(millis),
            pace: Duration::ZERO,
        });
    }
}

#[test]
fn a_folder_that_put_io_refuses_stops_only_itself() -> io::Result<()> {
    let (two, daemon) = Two::new()?;
    let refuse = |refusal| two.lab.cloud.refuse_folder(two.films, refusal);
    refuse(Some((403, "AccessDenied")));
    let text = two.says("problems", &[REFUSED])?;
    assert!(text.contains("1 problem."), "{text}");
    two.music_arrives("b.flac");
    daemon.kill()?;
    let daemon = two.lab.daemon()?;
    two.says("problems", &[REFUSED])?;
    two.music_arrives("c.flac");
    two.says("status", &["Films   Not available.", "Signed in"])?;
    let extra = two.local.join("Extra");
    fs::create_dir(&extra)?;
    let added = two.cli(&["add", "/Extra", &extra.to_string_lossy(), "--yes"])?;
    assert!(added.contains("(HTTP 403)"), "{added}");
    assert_eq!(
        two.cli(&["folders", "pause", "Music"])?,
        "Music is paused.\n"
    );
    refuse(None);
    two.says("status", &FINE[..1])?;
    refuse(Some((403, "invalid_token")));
    two.says("status", &["Not signed in. Credential refused."])?;
    drop(daemon);
    Ok(())
}

#[test]
fn a_failed_lookup_at_the_start_hides_no_folder() -> io::Result<()> {
    let (two, daemon) = Two::new()?;
    daemon.kill()?;
    let refuse = |refusal| two.lab.cloud.refuse_folder(two.films, refusal);
    refuse(Some((503, "ServiceUnavailable")));
    let daemon = two.lab.daemon()?;
    two.says("status", &["Films   Not available.", FINE[1]])?;
    two.music_arrives("b.flac");
    daemon.kill()?;
    refuse(None);
    two.lab.cloud.fail(1, Fault::Limited(3_600));
    let _daemon = two.lab.daemon()?;
    let paused = ["Films   Looking", "Music   Looking", "Problems: 1."];
    two.says("status", &paused)?;
    two.says("problems", &["put.io asked for a pause of 60 min."])?;
    Ok(())
}

#[test]
fn a_failed_lookup_during_a_command_changes_no_other_folder() -> io::Result<()> {
    let (mut two, daemon) = Two::new()?;
    daemon.kill()?;
    two.lab.downloads = Some((2, Duration::from_secs(3_600)));
    let _daemon = two.lab.daemon()?;
    two.says("status", &FINE)?;
    let refusal = Some((503, "ServiceUnavailable"));
    two.lab.cloud.refuse_folder(two.films, refusal);
    let paused = two.cli(&["folders", "pause", "Music"])?;
    assert_eq!(paused, "Music is paused.\n");
    let status = two.cli(&["status"])?;
    assert!(status.contains(FINE[0]), "{status}");
    let extra = two.local.join("Extra");
    fs::create_dir(&extra)?;
    let added = two.cli(&["add", "/Extra", &extra.to_string_lossy(), "--yes"])?;
    assert!(added.contains("(HTTP 503)"), "{added}");
    let status = two.cli(&["status"])?;
    assert!(status.contains(FINE[0]), "{status}");
    Ok(())
}

#[test]
fn a_sign_in_that_the_client_leaves_still_shows_the_folders() -> io::Result<()> {
    let (two, daemon) = Two::new()?;
    for name in ["Films", "Music"] {
        two.cli(&["folders", "pause", name])?;
    }
    daemon.call(Command::Logout)?;
    let link = daemon.call(Command::Login)?.link.expect("a link");
    two.lab.cloud.approve(&link.code)?;
    // The user can check a link once every two seconds.
    thread::sleep(Duration::from_millis(2_100));
    two.lab.cloud.take_requests();
    // Sync looks for a client that left every five seconds.
    two.slow(4_000);
    let mut client = UnixStream::connect(two.lab.profile().join(SOCKET))?;
    let ticket = link.ticket;
    wire::send(&mut client, Command::Check { ticket })?;
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut requests = Vec::new();
    while requests.len() < 3 {
        assert!(Instant::now() < deadline, "{requests:?}");
        requests.extend(two.lab.cloud.take_requests());
        thread::sleep(Duration::from_millis(20));
    }
    drop(client);
    two.says(
        "status",
        &["Films   Paused.", "Music   Paused.", "Signed in"],
    )?;
    let rest = two.lab.cloud.take_requests();
    let ended = rest.iter().any(|line| line.contains("files/list"));
    assert!(!ended, "the scan ended before the client left: {rest:?}");
    Ok(())
}

#[test]
fn a_status_during_a_command_says_what_is_wrong_and_what_it_waits_for() -> io::Result<()> {
    const BUSY: &str = "Another command is running.";
    const BROKEN: &str = "Sync cannot use config.toml";
    let (two, daemon) = Two::new()?;
    let config = two.lab.profile().join("config.toml");
    let text = fs::read_to_string(&config)?;
    fs::write(&config, format!("{text}\n[broken"))?;
    two.says("status", &[BROKEN])?;
    thread::scope(|scope| -> io::Result<()> {
        two.slow(500);
        let plan = scope.spawn(|| daemon.plan("Music").map(drop));
        let status = two.says("status", &[BUSY])?;
        assert!(status.contains(BROKEN), "{status}");
        plan.join().expect("a plan")?;
        two.slow(0);
        fs::write(&config, &text)?;
        two.says("status", &FINE)?;
        two.lab.cloud.fail_call(2, Fault::Limited(60));
        let plan = scope.spawn(|| daemon.plan("Music").map(drop));
        let wait = "Waiting, because put.io asked for a pause of 1 min.";
        two.says("status", &[wait])?;
        daemon.call(Command::Stop)?;
        let _ = plan.join().expect("an end of the plan");
        Ok(())
    })
}

#[test]
fn a_damaged_marker_in_a_subfolder_names_that_folder() -> io::Result<()> {
    let (two, _daemon) = Two::new()?;
    let folder = two.local.join("Films/Old/Deep");
    fs::create_dir_all(&folder)?;
    fs::write(folder.join(".putio-sync-root"), "x")?;
    let named = "The folder Old/Deep here has a damaged .putio-sync-root file.";
    let plan = two.cli(&["plan", "Films"])?;
    assert!(plan.starts_with(named), "{plan}");
    two.cli(&["folders", "retry", "Films"])?;
    two.says("problems", &[named])?;
    fs::remove_file(folder.join(".putio-sync-root"))?;
    two.says("status", &FINE)?;
    Ok(())
}
