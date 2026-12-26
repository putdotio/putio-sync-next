#![cfg(target_os = "linux")]
//! The answers of systemd that a test cannot ask of a real one.

use std::fs;
use std::io;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};
use sync_lab::installed::{Answer, IDLE, Installed, LABEL, OFF, STOPPED, answer, done, off, wait};
use sync_lab::{ACCOUNT, Library, Link};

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
    answer(command(sync, cases, args)?.spawn()?)
}

fn command(sync: &Installed, cases: &str, args: &[&str]) -> io::Result<Command> {
    let tools = sync.root.join("tools");
    fs::create_dir_all(&tools)?;
    let cases = format!("case \"$2\" in\n{cases}\n is-active) exit 3;;\nesac");
    script(&tools.join("systemctl"), &cases)?;
    script(
        &tools.join("loginctl"),
        "[ -e \"$HOME/frozen\" ] && exec sleep 30\n[ -e \"$HOME/lingers\" ] && echo Linger=yes || echo Linger=no",
    )?;
    let path = format!("{}:/usr/bin:/bin", tools.display());
    let mut command = sync.command("putio-sync");
    command.env("PATH", path).args(args);
    Ok(command)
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
";
const PLAN: &str = "Sync will start when you log in and end when you log out, even during a download. To keep it on, run: loginctl enable-linger\n";
const ENDS: &str = "Sync ends when you log out, even during a download. To keep it on, run: loginctl enable-linger\n";
const CLOSE: &str = "You can close this terminal.\n";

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
    let end = format!("change.\n{PLAN}Downloading.\n{ENDS}");
    assert!(added.out.ends_with(&end), "{added:?}");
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
    let added = add("/Music", "~/Music")?;
    assert_eq!(added, done(&format!("{MUSIC}Downloading.\n{ENDS}")));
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
    let folder = ".config/systemd/user";
    let locks = format!(" start) chmod 555 \"$HOME/{folder}\";;");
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
        (41, " enable) exit 1;;", PLAN, refused),
        (42, " start) exit 1;;", PLAN, failed),
        (43, " start) ;;", PLAN, silent),
        (44, &locks, PLAN, String::new()),
    ] {
        let (sync, _) = signed_in(seed, 10)?;
        let folder = sync.home.path().join(folder);
        let mut result = result;
        if result.is_empty() {
            let unit = folder.join(format!("{LABEL}.service"));
            result = format!(
                "Sync still starts at login. Delete \"{}\". You have no permission.\n",
                unit.display()
            );
        }
        let added = with_systemd(&sync, cases, &["add", "/Movies", "~/Movies", "--yes"])?;
        if folder.exists() {
            fs::set_permissions(folder, fs::Permissions::from_mode(0o755))?;
        }
        let end = format!("{MOVIES}{before}Downloading. {CLOSE}{result}");
        assert_eq!(added, done(&end));
        sync.settles("not one service", 1)?;
        let file = sync.home.path().join("Movies/film.mkv");
        wait("nothing arrives", || Ok(file.exists()))?;
    }
    Ok(())
}

const BUS: &str = "DBUS_SESSION_BUS_ADDRESS";
const OWN: &str = "Sync cannot start at login by itself, because it runs in its own D-Bus session, which systemd cannot reach. Run \"putio-sync start\" after each login.\n";

/// A [`working`] systemd with the session bus `/run/bus`.
fn on_a_bus(sync: &Installed) -> String {
    let shows = format!(" show-environment) echo {BUS}=unix:path=/run/bus;;");
    format!("{shows}\n{}", working(sync, ""))
}

/// The running Sync holds the sign-in, so the session of the terminal does not matter.
#[test]
fn only_a_sync_on_the_bus_of_systemd_is_handed_over() -> io::Result<()> {
    let own = "unix:path=/tmp/dbus-own,guid=1";
    let shared = "unix:path=/run/bus,guid=1";
    let handed = format!("{PLAN}Downloading.\n{ENDS}");
    for (seed, runs, terminal, end) in [
        (60, own, shared, format!("Downloading. {CLOSE}{OWN}")),
        (61, shared, own, handed.clone()),
        (62, "", own, handed),
    ] {
        let (sync, _) = signed_in(seed, 10)?;
        sync.stop()?;
        let systemd = on_a_bus(&sync);
        let cli = |bus: &str, args: &[&str]| {
            answer(command(&sync, &systemd, args)?.env(BUS, bus).spawn()?)
        };
        assert_eq!(cli(runs, &["start"])?.code, Some(0));
        let first = sync.services()?;
        let added = cli(terminal, &["add", "/Movies", "~/Movies", "--yes"])?;
        assert_eq!(added, done(&format!("{MOVIES}{end}")), "{seed}");
        sync.settles("not one service", 1)?;
        assert_eq!(sync.services()? == first, seed == 60);
    }
    Ok(())
}

#[test]
fn a_promise_outlives_a_start_in_another_session() -> io::Result<()> {
    let (sync, _) = signed_in(63, 10)?;
    let systemd = on_a_bus(&sync);
    let kill = at(&working(&sync, ""), "enable", "kill -s KILL $PPID; exit 1");
    let killed = with_systemd(&sync, &kill, &["add", "/Movies", "~/Movies", "--yes"])?;
    assert_eq!(killed.code, None, "{killed:?}");
    let start = |bus: &str| {
        // systemd cannot start its service either, so the client does.
        let systemd = systemd.replace(" start)", " start) [ -e \"$HOME/broken\" ] && exit 1;");
        answer(
            command(&sync, &systemd, &["start"])?
                .env(BUS, bus)
                .spawn()?,
        )
    };
    let broken = sync.home.path().join("broken");
    fs::write(&broken, "")?;
    sync.kill()?;
    let started = start("unix:path=/tmp/dbus-own")?;
    assert_eq!(started, done(&format!("Sync is running. {CLOSE}{OWN}")));
    fs::remove_file(broken)?;
    sync.kill()?;
    let started = start("unix:path=/run/bus")?;
    assert_eq!(started, done(&format!("Sync is running.\n{ENDS}")));
    let state = with_systemd(&sync, &systemd, &["autostart", "state"])?;
    assert_eq!(state, done("Installed\n"));
    Ok(())
}

/// Then no login service can be registered.
#[test]
fn sync_works_without_a_folder_for_the_start_at_login() -> io::Result<()> {
    let mut library = Library::new(37);
    let movies = library.folder(0, "Movies");
    library.file(movies, "film.mkv", 10);
    let cli = env!("CARGO_BIN_EXE_lab-cli");
    let sync = Installed::new(cli, env!("CARGO_BIN_EXE_lab-daemon"), library)?;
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
            .starts_with("Sync cannot start at login by itself, because HOME is not set."),
        "{install:?}"
    );
    cli(&["start"])?;
    sync.sign_in()?;
    let local = sync.home.path().join("Movies").display().to_string();
    let added = cli(&["add", "/Movies", &local, "--yes"])?;
    assert_eq!((added.code, &*added.err), (Some(0), ""), "{added:?}");
    let end = "Sync cannot start at login by itself, because HOME is not set. Run \"putio-sync start\" after each login.\n";
    let end = format!("change.\nDownloading. {CLOSE}{end}");
    assert!(added.out.ends_with(&end), "{added:?}");
    Ok(())
}

/// Over SSH, a closed terminal can be the last logout.
#[test]
fn only_a_sync_that_outlives_the_logout_says_that_the_terminal_can_close() -> io::Result<()> {
    let (sync, _) = signed_in(45, 10)?;
    let systemd = working(&sync, "");
    let cli = |args: &[&str]| with_systemd(&sync, &systemd, args);
    let running = format!("Sync is running. {CLOSE}");
    let ends = format!("Sync is running.\n{ENDS}");
    assert_eq!(cli(&["start"])?, done(&running));
    let added = cli(&["add", "/Movies", "~/Movies", "--yes"])?;
    assert_eq!(added, done(&format!("{MOVIES}{PLAN}Downloading.\n{ENDS}")));
    assert_eq!(cli(&["start"])?, done(&ends));
    let added = cli(&["add", "/Music", "~/Music", "--yes"])?;
    assert_eq!(added, done(&format!("{MUSIC}Downloading.\n{ENDS}")));

    // The service goes on after the user turned it off.
    let folder = sync.home.path().join(".config/systemd/user");
    fs::remove_dir_all(&folder)?;
    assert_eq!(cli(&["start"])?, done(&ends));
    fs::write(sync.home.path().join("lingers"), "")?;
    assert_eq!(cli(&["start"])?, done(&running));

    let (sync, _) = signed_in(46, 10)?;
    fs::write(sync.home.path().join("lingers"), "")?;
    let systemd = working(&sync, "");
    let cli = |args: &[&str]| with_systemd(&sync, &systemd, args);
    let plan = "Sync will start when this computer starts.\n";
    let starts = "Sync starts when this computer starts.\n";
    let added = cli(&["add", "/Movies", "~/Movies", "--yes"])?;
    let end = format!("{MOVIES}{plan}Downloading. {CLOSE}{starts}");
    assert_eq!(added, done(&end));
    let added = cli(&["add", "/Music", "~/Music", "--yes"])?;
    assert_eq!(added, done(&format!("{MUSIC}Downloading. {CLOSE}")));
    Ok(())
}

/// `apply` never registers the start at login, also not with the first folder pair.
#[test]
fn apply_promises_only_what_the_system_does_at_a_logout() -> io::Result<()> {
    let (sync, film) = signed_in(63, 10)?;
    let systemd = working(&sync, "");
    let config = sync.profile().join("config.toml");
    let apply = |name: &str, remote: u64| -> io::Result<Answer> {
        let local = sync.home.path().join(name);
        let pair = format!(
            "\n[folders.{ACCOUNT}.pairs.{name}]\nlocal = {local:?}\nremote = {remote}\nmode = 'download'\n"
        );
        fs::write(&config, fs::read_to_string(&config)? + &pair)?;
        with_systemd(&sync, &systemd, &["apply", "--yes"])
    };
    let shown = |name: &str, text: &str, end: &str| {
        let text = text
            .replace(".\n~", ".\n  ~")
            .replace("\nNothing", "\n\nNothing");
        done(&format!("New: {name}\n  {text}Applied.{end}"))
    };
    let (movies, music) = (film - 1, film + 1);
    let applied = apply("Movies", movies)?;
    assert_eq!(applied, shown("Movies", MOVIES, &format!(" {CLOSE}")));
    assert!(!sync.home.path().join(".config/systemd").exists());

    let install = with_systemd(&sync, &systemd, &["autostart", "install"])?;
    assert_eq!(install.code, Some(0), "{install:?}");
    let applied = apply("Music", music)?;
    assert_eq!(applied, shown("Music", MUSIC, &format!("\n{ENDS}")));
    Ok(())
}

/// Run `act` once, when the client first asks systemd for `verb`, before the answer.
fn at(systemd: &str, verb: &str, act: &str) -> String {
    format!(
        " none) ;;\nesac\nif [ \"$2\" = {verb} ] && [ ! -e \"$HOME/acted\" ]; then\n touch \"$HOME/acted\"\n {act}\nfi\ncase \"$2\" in\n{systemd}"
    )
}

/// A terminal sends its signals to every process of the client.
#[test]
fn a_signal_never_ends_the_handover_halfway() -> io::Result<()> {
    for (seed, (point, name, signal)) in (47..).zip([
        ("daemon-reload", "INT", libc::SIGINT),
        ("enable", "HUP", libc::SIGHUP),
        ("is-active", "TERM", libc::SIGTERM),
        ("start", "INT", libc::SIGINT),
        ("--is-stopped", "INT", libc::SIGINT),
    ]) {
        let (sync, _) = signed_in(seed, 10)?;
        let first = sync.services()?;
        let act = format!("kill -s {name} -- -$PPID");
        if point == "--is-stopped" {
            let (program, real) = (sync.root.join("sync-daemon"), sync.root.join("daemon-real"));
            fs::rename(&program, &real)?;
            let real = real.display();
            script(
                &program,
                &format!("[ \"$2\" = {point} ] && {act}\nexec '{real}' \"$@\""),
            )?;
        }
        let systemd = at(&working(&sync, ""), point, &act);
        let mut add = command(&sync, &systemd, &["add", "/Movies", "~/Movies", "--yes"])?;
        // SAFETY: signal is safe between fork and exec. A test run in the background can ignore
        // these signals, and a new process inherits that.
        unsafe {
            add.pre_exec(move || {
                libc::signal(signal, libc::SIG_DFL);
                Ok(())
            })
        };
        let output = add.process_group(0).spawn()?.wait_with_output()?;
        assert_eq!(output.status.signal(), Some(signal), "{point}: {output:?}");
        let end = format!("Downloading.\n{ENDS}");
        let shown = String::from_utf8_lossy(&output.stdout).into_owned();
        assert!(shown.ends_with(&end), "{point}: {output:?}");
        let state = with_systemd(&sync, "", &["autostart", "state"])?;
        assert_eq!(state, done("Installed\n"), "{point}");
        assert!(sync.root.join("active").exists(), "{point}");
        wait("nothing arrives", || {
            Ok(sync.home.path().join("Movies/film.mkv").exists())
        })?;
        let left = sync.services()?;
        assert!(!left.contains(&first[0]), "{point}: no handover");
        assert_eq!(sync.cli(&["status"])?.code, Some(0), "{point}");
        assert!(!sync.profile().join("login.promised").exists());
    }
    Ok(())
}

#[test]
fn a_service_that_starts_while_signals_wait_still_obeys_them() -> io::Result<()> {
    let (sync, _) = signed_in(57, 10)?;
    let first = sync.services()?;
    let add = ["add", "/Movies", "~/Movies", "--yes"];
    let added = with_systemd(&sync, " start) exit 1;;", &add)?;
    assert_eq!(added.code, Some(0), "{added:?}");
    let services = sync.services()?;
    assert_eq!(services.len(), 1);
    assert_ne!(services, first);
    // SAFETY: kill takes no pointers, and the process belongs to this test.
    unsafe { libc::kill(services[0], libc::SIGTERM) };
    sync.settles("the service ignores SIGTERM", 0)
}

/// Sync runs already, so nothing but these questions can take long.
#[test]
fn a_system_that_does_not_answer_delays_nobody() -> io::Result<()> {
    let (sync, _) = signed_in(58, 10)?;
    let systemd = working(&sync, "");
    let frozen = format!(" is-active) exec sleep 30;;\n{systemd}");
    let soon = |systemd: &str, args: &[&str]| {
        let start = Instant::now();
        let answer = with_systemd(&sync, systemd, args)?;
        let time = start.elapsed();
        assert!(time < Duration::from_secs(15), "{args:?}: {time:?}");
        Ok::<_, io::Error>(answer)
    };
    let running = done("Sync is running.\n");
    assert_eq!(soon(&frozen, &["start"])?, running);
    let logind = sync.home.path().join("frozen");
    fs::write(&logind, "")?;
    assert_eq!(soon(&systemd, &["start"])?, running);
    let first = soon(&systemd, &["add", "/Movies", "~/Movies", "--yes"])?;
    assert_eq!(first, done(&format!("{MOVIES}{PLAN}Downloading.\n{ENDS}")));
    let second = soon(&systemd, &["add", "/Music", "~/Music", "--yes"])?;
    assert_eq!(second, done(&format!("{MUSIC}Downloading.\n")));
    fs::remove_file(logind)?;
    assert_eq!(soon(&frozen, &["start"])?, running);
    Ok(())
}

/// The kill leaves a complete service, which the next login starts.
#[test]
fn a_login_after_a_killed_handover_ends_the_promise() -> io::Result<()> {
    let (sync, _) = signed_in(59, 10)?;
    let systemd = working(&sync, "");
    let wants = sync.home.path().join(WANTS);
    let link = wants.join(format!("{LABEL}.service"));
    // systemd still completes the registration for the killed client.
    let kill = format!(
        "kill -s KILL $PPID; mkdir -p '{}'; ln -sf ../unit '{}'; exit",
        wants.display(),
        link.display()
    );
    let add = ["add", "/Movies", "~/Movies", "--yes"];
    let killed = with_systemd(&sync, &at(&systemd, "enable", &kill), &add)?;
    assert_eq!(killed.code, None, "{killed:?}");
    wait("no registration", || Ok(link.symlink_metadata().is_ok()))?;
    let promise = sync.profile().join("login.promised");
    assert!(promise.exists());
    // The login: systemd runs the service.
    fs::write(sync.root.join("active"), "")?;
    let cli = |args: &[&str]| with_systemd(&sync, &systemd, args);
    assert_eq!(cli(&["status"])?.code, Some(0));
    assert!(!promise.exists());
    fs::remove_dir_all(&wants)?;
    assert_eq!(cli(&["start"])?.code, Some(0));
    assert_eq!(cli(&["autostart", "state"])?, done("Disabled\n"));
    Ok(())
}

#[test]
fn start_completes_a_handover_that_was_killed() -> io::Result<()> {
    let kill = "kill -s KILL $PPID; exit 1";
    // The first question to systemd comes before the one to the user.
    let second = format!(
        "rm \"$HOME/acted\"; [ -e \"$HOME/asked\" ] && {{ {kill}; }}; touch \"$HOME/asked\""
    );
    for (seed, (point, act, state)) in (52..).zip([
        ("show-environment", &*second, "Missing\n"),
        ("enable", kill, "Disabled\n"),
        ("start", kill, "Installed\n"),
    ]) {
        let (sync, _) = signed_in(seed, 10)?;
        let systemd = working(&sync, "");
        let add = ["add", "/Movies", "~/Movies", "--yes"];
        let killed = with_systemd(&sync, &at(&systemd, point, act), &add)?;
        assert_eq!(killed.code, None, "{point}: {killed:?}");
        let cli = |args: &[&str]| with_systemd(&sync, &systemd, args);
        assert_eq!(cli(&["autostart", "state"])?, done(state), "{point}");
        let start = done(&format!("Sync is running.\n{ENDS}"));
        assert_eq!(cli(&["start"])?, start, "{point}");
        assert_eq!(cli(&["autostart", "state"])?, done("Installed\n"));
        sync.settles("not one service", 1)?;
        wait("nothing arrives", || {
            Ok(sync.home.path().join("Movies/film.mkv").exists())
        })?;
        // From here on, only the user decides.
        fs::remove_dir_all(sync.home.path().join(WANTS))?;
        assert_eq!(cli(&["start"])?, start, "{point}");
        assert_eq!(cli(&["autostart", "state"])?, done("Disabled\n"));
    }
    Ok(())
}

#[test]
fn a_stop_during_the_handover_is_no_failure_of_add() -> io::Result<()> {
    for (seed, point) in [(55, "enable"), (56, "start")] {
        let (sync, _) = signed_in(seed, 10)?;
        let client = sync.root.join("putio-sync");
        let stop = format!("'{}' stop > /dev/null", client.display());
        let systemd = at(&working(&sync, ""), point, &stop);
        let add = ["add", "/Movies", "~/Movies", "--yes"];
        let added = with_systemd(&sync, &systemd, &add)?;
        let end = format!("{MOVIES}{PLAN}Added. {OFF}");
        assert_eq!(added, done(&end), "{point}");
        let state = with_systemd(&sync, "", &["autostart", "state"])?;
        assert_eq!(state, done("Installed\n"), "{point}");
        assert_eq!(sync.cli(&["status"])?, off(OFF));
    }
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
