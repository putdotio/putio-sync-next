#![cfg(target_os = "linux")]
//! The answers of systemd that a test cannot ask of a real one.

use std::fs;
use std::io;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::Path;
use std::time::Duration;
use sync_lab::installed::{Answer, IDLE, Installed, LABEL, OFF, STOPPED, answer, done, off, wait};
use sync_lab::{Library, Link};

const WANTS: &str = ".config/systemd/user/default.target.wants";

fn installed(seed: u64) -> io::Result<Installed> {
    let cli = env!("CARGO_BIN_EXE_lab-cli");
    Installed::new(cli, env!("CARGO_BIN_EXE_lab-daemon"), Library::new(seed))
}

fn script(path: &Path, text: &str) -> io::Result<()> {
    fs::write(path, format!("#!/bin/sh\n{text}\n"))?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o755))
}

/// Run the client with a systemd that answers `cases` in its own way and accepts all the rest.
fn with_systemd(sync: &Installed, cases: &str, args: &[&str]) -> io::Result<Answer> {
    let tools = sync.root.join("tools");
    fs::create_dir_all(&tools)?;
    let cases = format!("case \"$2\" in\n{cases}\n is-active) exit 3;;\nesac");
    script(&tools.join("systemctl"), &cases)?;
    script(&tools.join("loginctl"), "echo Linger=no")?;
    let path = format!("{}:/usr/bin:/bin", tools.display());
    let mut command = sync.command("putio-sync");
    answer(command.env("PATH", path).args(args).spawn()?)
}

#[test]
fn a_refused_service_leaves_nothing_behind() -> io::Result<()> {
    let sync = installed(31)?;
    let refused = with_systemd(&sync, "enable) exit 1;;", &["autostart", "install"])?;
    assert_eq!(refused.code, Some(1));
    assert!(refused.err.contains("did not accept"), "{refused:?}");
    let state = with_systemd(&sync, "", &["autostart", "state"])?;
    assert_eq!(state, done("Missing\n"));
    Ok(())
}

#[test]
fn a_slow_login_service_gets_as_long_as_a_direct_start() -> io::Result<()> {
    let sync = installed(32)?;
    let program = sync.root.join("sync-daemon");
    let start = format!(
        "start) (sleep 12; exec '{}' '{}' --background) > /dev/null 2>&1 &;;",
        program.display(),
        sync.profile().display()
    );
    let install = with_systemd(&sync, "", &["autostart", "install"])?;
    assert_eq!(install.code, Some(0), "{install:?}");
    assert_eq!(sync.cli(&["status"])?, off(IDLE));
    let started = with_systemd(&sync, &start, &["start"])?;
    assert_eq!((started.code, &*started.err), (Some(0), ""), "{started:?}");
    sync.settles("not one service", 1)
}

#[test]
fn a_newer_service_keeps_its_registration() -> io::Result<()> {
    let sync = installed(33)?;
    sync.start()?;
    sync.kill()?;
    let mut newer = sync.command("putio-sync");
    let newer = newer.arg("other-version").arg(sync.profile()).arg("9999");
    let mut newer = newer.spawn()?;
    wait("no newer version", || {
        Ok(sync.cli(&["status"])?.err.contains("Update putio-sync"))
    })?;
    let install = with_systemd(&sync, "", &["autostart", "install"])?;
    assert!(install.err.contains("Update putio-sync"), "{install:?}");
    let state = with_systemd(&sync, "", &["autostart", "state"])?;
    assert_eq!(state, done("Missing\n"));
    assert!(newer.try_wait()?.is_none(), "install ended a newer service");
    Ok(())
}

/// The daemon that the client starts by itself has no login service.
#[test]
fn a_service_that_systemd_does_not_start_is_not_a_success() -> io::Result<()> {
    let mut sync = installed(34)?;
    let quoted = sync.root.with_file_name("the \"new\" one");
    fs::rename(&sync.root, &quoted)?;
    sync.root = quoted;
    let wants = sync.home.path().join(WANTS);
    fs::create_dir_all(&wants)?;
    symlink("../unit", wants.join(format!("{LABEL}.service")))?;
    let broken = "start) exit 1;;\n show) echo LoadState=bad-setting;;";
    let other = "start) exit 1;;\n show) echo LoadState=loaded;;";
    for (cases, cause, state) in [
        (
            broken,
            "does not accept a quote or a backslash",
            "Refused\n",
        ),
        (other, "systemctl --user status", "Installed\n"),
    ] {
        sync.start()?;
        let install = with_systemd(&sync, cases, &["autostart", "install"])?;
        assert_eq!((install.code, &*install.err), (Some(0), ""), "{install:?}");
        assert!(
            install.out.starts_with("Sync runs now, but "),
            "{install:?}"
        );
        assert!(install.out.contains(cause), "{install:?}");
        let seen = with_systemd(&sync, cases, &["autostart", "state"])?;
        assert_eq!(seen, done(state));
        assert_eq!(sync.cli(&["status"])?.code, Some(0));
        sync.kill()?;
    }
    Ok(())
}

/// A systemd that enables and starts the unit. `before` runs before `enable`.
fn working(sync: &Installed, before: &str) -> String {
    let wants = sync.home.path().join(WANTS);
    let (wants, link) = (wants.display(), format!("{LABEL}.service"));
    let active = sync.root.join("active");
    let (active, program) = (active.display(), sync.root.join("sync-daemon"));
    let (program, profile) = (program.display(), sync.profile());
    let profile = profile.display();
    format!(
        " is-active) [ -e '{active}' ]; exit;;
 enable) {before}
  echo enable >> '{active}-calls'; mkdir -p '{wants}'; ln -sf ../unit '{wants}/{link}';;
 start) touch '{active}'; '{program}' '{profile}' --background > /dev/null 2>&1 &;;"
    )
}

/// A signed-in Sync, and `/Movies` and `/Music` on put.io with one file each.
fn signed_in(seed: u64, size: u64) -> io::Result<(Installed, u64)> {
    let mut library = Library::new(seed);
    let movies = library.folder(0, "Movies");
    let film = library.file(movies, "film.mkv", size);
    let music = library.folder(0, "Music");
    library.file(music, "song.mp3", 10);
    let cli = env!("CARGO_BIN_EXE_lab-cli");
    let sync = Installed::new(cli, env!("CARGO_BIN_EXE_lab-daemon"), library)?;
    sync.start()?;
    sync.sign_in()?;
    Ok((sync, film))
}

const MOVIES: &str = "Download /Movies to ~/Movies: 1 file, 10 bytes.
~/Movies does not exist yet. Sync creates it.
Nothing on put.io will change.
";
const MUSIC: &str = "Download /Music to ~/Music: 1 file, 10 bytes.
~/Music does not exist yet. Sync creates it.
Nothing on put.io will change.
Downloading. You can close this terminal.
";

#[test]
fn the_first_add_hands_its_running_download_to_systemd() -> io::Result<()> {
    let (sync, film) = signed_in(38, 3_000_000)?;
    sync.lab.cloud.set_link(Link {
        delay: Duration::ZERO,
        pace: Duration::from_millis(5),
    });
    let first = sync.services()?;
    sync.lab.cloud.take_requests();
    // The download runs for a while before the handover.
    let systemd = working(&sync, "sleep 0.5");
    let added = with_systemd(&sync, &systemd, &["add", "/Movies", "~/Movies", "--yes"])?;
    assert_eq!((added.code, &*added.err), (Some(0), ""), "{added:?}");
    assert!(
        added.out.ends_with(
            "Nothing on put.io will change.
Sync will start when you log in.
Downloading.
Sync starts when you log in and ends when you log out. To keep it on, run: loginctl enable-linger
"
        ),
        "{added:?}"
    );
    sync.settles("not one service", 1)?;
    assert_ne!(sync.services()?, first, "systemd did not take over");
    let file = sync.home.path().join("Movies/film.mkv");
    wait("the download does not go on", || Ok(file.exists()))?;
    let bytes = sync.lab.cloud.library(|library| library.bytes(film))?;
    assert!(fs::read(file)? == bytes);
    let mut requests = sync.lab.cloud.take_requests();
    requests.retain(|line| line.starts_with("GET https://s1.put.io/"));
    assert_eq!(requests.len(), 2, "{requests:?}");
    let from = requests[1].rsplit_once("bytes=").and_then(|(_, range)| {
        let start = range.trim_end_matches('-');
        start.parse::<u64>().ok()
    });
    assert!(from.is_some_and(|from| from > 100_000), "{requests:?}");
    Ok(())
}

#[test]
fn a_start_at_login_that_the_user_ended_stays_off() -> io::Result<()> {
    let (sync, _) = signed_in(39, 10)?;
    let systemd = working(&sync, "");
    let add = |remote, local| with_systemd(&sync, &systemd, &["add", remote, local, "--yes"]);
    let state = || with_systemd(&sync, &systemd, &["autostart", "state"]);
    let calls = || fs::read_to_string(sync.root.join("active-calls"));
    let added = add("/Movies", "~/Movies")?;
    assert_eq!(added.code, Some(0), "{added:?}");
    assert_eq!(state()?, done("Installed\n"));

    fs::remove_file(
        sync.home
            .path()
            .join(WANTS)
            .join(format!("{LABEL}.service")),
    )?;
    assert_eq!(add("/Music", "~/Music")?, done(MUSIC));
    assert_eq!(state()?, done("Disabled\n"));
    // Also without any folder pair.
    for name in ["Movies", "Music"] {
        assert_eq!(sync.cli(&["remove", name, "--yes"])?.code, Some(0));
    }
    let added = add("/Movies", "~/Movies")?;
    assert!(!added.out.contains("log in"), "{added:?}");
    assert_eq!(state()?, done("Disabled\n"));

    let folder = sync.home.path().join(".config/systemd/user");
    fs::remove_file(folder.join(format!("{LABEL}.service")))?;
    let added = add("/Music", "~/Music")?;
    assert!(!added.out.contains("log in"), "{added:?}");
    assert_eq!(state()?, done("Missing\n"));
    assert_eq!(calls()?, "enable\n");
    Ok(())
}

/// The folder pair is saved and Sync runs in every case.
#[test]
fn an_add_without_a_start_at_login_still_succeeds() -> io::Result<()> {
    let soon = "Sync will start when you log in.\n";
    let after = "Run \"putio-sync start\" after each login.\n";
    let none = format!(
        "Sync cannot start at login by itself, because this system has no systemd for your user. {after}"
    );
    let refused = format!(
        "Sync cannot start at login by itself, because systemd did not accept its service. {after}"
    );
    let silent = format!(
        "Sync cannot start at login by itself, because systemd did not start its service. {after}"
    );
    let failed = format!(
        "Sync runs now, but systemd did not start its service, so it may not start at login. To see why, run: systemctl --user status {LABEL}.service\n"
    );
    for (seed, cases, before, result) in [
        (40, " show-environment) exit 1;;", "", none),
        (41, " enable) exit 1;;", soon, refused),
        (42, " start) exit 1;;", soon, failed),
        (43, " start) ;;", soon, silent),
    ] {
        let (sync, _) = signed_in(seed, 10)?;
        let added = with_systemd(&sync, cases, &["add", "/Movies", "~/Movies", "--yes"])?;
        let end = "Downloading. You can close this terminal.\n";
        assert_eq!(added, done(&format!("{MOVIES}{before}{end}{result}")));
        sync.settles("not one service", 1)?;
        let file = sync.home.path().join("Movies/film.mkv");
        wait("nothing arrives", || Ok(file.exists()))?;
    }
    Ok(())
}

/// Then no login service can be registered.
#[test]
fn sync_works_without_a_folder_for_the_start_at_login() -> io::Result<()> {
    let sync = installed(37)?;
    let state = sync.home.path().join(".local/state");
    let cli = |args: &[&str]| {
        let mut command = sync.command("putio-sync");
        command.env_remove("HOME").env("XDG_STATE_HOME", &state);
        answer(command.args(args).spawn()?)
    };
    // The second start finds a running Sync.
    for command in ["start", "start", "status", "stop"] {
        let seen = cli(&[command])?;
        assert_eq!(
            (seen.code, &*seen.err),
            (Some(0), ""),
            "{command}: {seen:?}"
        );
    }
    assert_eq!(cli(&["status"])?, off(OFF));
    let install = cli(&["autostart", "install"])?;
    assert_eq!(install.code, Some(1), "{install:?}");
    assert!(
        install
            .err
            .starts_with("HOME is not set, so Sync cannot start at login."),
        "{install:?}"
    );
    Ok(())
}

/// For example a folder of root, or a full disk.
#[test]
fn a_unit_that_cannot_change_never_blocks_start_or_stop() -> io::Result<()> {
    let sync = installed(35)?;
    let folder = sync.home.path().join(".config/systemd/user");
    fs::create_dir_all(&folder)?;
    let unit = folder.join(format!("{LABEL}.service"));
    sync.start()?;
    fs::write(&unit, "an earlier unit")?;
    fs::set_permissions(&folder, fs::Permissions::from_mode(0o555))?;
    let start = with_systemd(&sync, "", &["start"])?;
    let running = sync.services()?;
    sync.kill()?;
    let mut earlier = sync.command("putio-sync");
    let earlier = earlier.arg("other-version").arg(sync.profile()).arg("1");
    let mut earlier = earlier.spawn()?;
    wait("no earlier version", || {
        Ok(sync.cli(&["status"])?.err.contains("Another version"))
    })?;
    let stop = with_systemd(&sync, "", &["stop"])?;
    let left = earlier.try_wait()?.is_none();
    earlier.kill()?;
    earlier.wait()?;
    fs::set_permissions(&folder, fs::Permissions::from_mode(0o755))?;
    assert_eq!(start.code, Some(0), "{start:?}");
    assert_eq!(running.len(), 1);
    assert_eq!((stop.code, &*stop.out), (Some(0), STOPPED), "{stop:?}");
    assert!(!left, "the earlier version still runs");
    for text in [start.err, stop.err] {
        assert_eq!(text.matches("Warning: ").count(), 1, "{text}");
        assert!(text.contains(&*unit.to_string_lossy()), "{text}");
        assert!(text.contains("You have no permission."), "{text}");
    }
    Ok(())
}

#[test]
fn a_unit_that_the_user_turned_off_is_not_called_installed() -> io::Result<()> {
    let sync = installed(36)?;
    let state = || with_systemd(&sync, "", &["autostart", "state"]);
    with_systemd(&sync, "", &["autostart", "install"])?;
    assert_eq!(state()?, done("Disabled\n"));
    let wants = sync.home.path().join(WANTS);
    fs::create_dir(&wants)?;
    symlink("../unit", wants.join(format!("{LABEL}.service")))?;
    assert_eq!(state()?, done("Installed\n"));
    Ok(())
}
