#![cfg(target_os = "linux")]
//! The answers of systemd that a test cannot ask of a real one.

use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use sync_lab::installed::{
    Answer, IDLE, Installed, LABEL, OFF, STOPPED, answer, done, end, off, wait,
};
use sync_lab::{ACCOUNT, Library, Link};

const ON: &str = "The start at login is on.";
const OFF_NOW: &str = "The start at login is off. To turn it on, run: putio-sync autostart on";
const WANTS: &str = ".config/systemd/user/default.target.wants";

#[test]
fn stop_never_asks_a_silent_service_to_repair_an_old_unit() -> io::Result<()> {
    let sync = installed(362)?;
    sync.start()?;
    sync.stop()?;
    let cases = working(&sync, "");
    let on = with_systemd(&sync, &cases, &["autostart", "on"])?;
    assert_eq!(on.code, Some(0), "{on:?}");
    let path = unit(&sync);
    fs::write(&path, "an earlier unit")?;
    let socket = sync.profile().join(sync_client::SOCKET);
    let _ = fs::remove_file(&socket);
    let mut silent = sync
        .command("putio-sync")
        .arg("other-version")
        .arg(sync.profile())
        .arg("silent")
        .spawn()?;
    wait("no silent service", || Ok(socket.exists()))?;
    let stop = command(&sync, &cases, &["stop"])?
        .env("SYNC_LAB_PATIENCE", "2")
        .spawn()?;
    let result = answer(stop)?;
    let _ = silent.kill();
    let requests = silent.wait_with_output()?;
    assert_eq!(result, done(STOPPED));
    assert_eq!(requests.status.signal(), Some(libc::SIGTERM));
    let text = String::from_utf8_lossy(&requests.stdout);
    assert!(text.contains("\"End\""), "{text}");
    assert_eq!(text.lines().count(), 1, "{text}");
    assert_eq!(fs::read_to_string(path)?, "an earlier unit");
    Ok(())
}

fn masked(mut command: Command, mask: u32) -> Command {
    // SAFETY: the call is safe between fork and exec.
    unsafe {
        command.pre_exec(move || {
            libc::umask(mask);
            Ok(())
        });
    }
    command
}

fn with_umask(command: Command, mask: u32) -> io::Result<Answer> {
    answer(masked(command, mask).spawn()?)
}

fn stale_cache(sync: &Installed) -> String {
    let systemd = working(sync, "").replace(
        " start) touch",
        " start) echo start >> \"$HOME/calls\"; umask 0022; touch",
    );
    format!(" daemon-reload) echo reload >> \"$HOME/calls\"; exit 1;;\n{systemd}")
}

#[test]
fn a_failed_reload_never_starts_the_cached_unit() -> io::Result<()> {
    for later in [false, true] {
        let (sync, film) = signed_in(364, 10)?;
        sync.stop()?;
        let on = command(&sync, &working(&sync, ""), &["autostart", "on"])?;
        assert_eq!(with_umask(on, 0o077)?.code, Some(0));
        let path = unit(&sync);
        let current = fs::read_to_string(&path)?;
        assert!(current.contains("\nUMask=0077\n"));
        fs::write(&path, current.replace("ExecStart=", "ExecStart=/old/"))?;
        let cases = stale_cache(&sync);
        let start = || with_umask(command(&sync, &cases, &["start"])?, 0o022);
        let started = start()?;
        assert_eq!(started.code, Some(0), "{started:?}");
        assert_eq!(fs::read_to_string(&path)?, current);
        if later {
            sync.stop()?;
            let started = start()?;
            assert_eq!(started.code, Some(0), "{started:?}");
        }
        let mode = download(&sync, film)?;
        let calls = fs::read_to_string(sync.home.path().join("calls"))?;
        let expected = if later {
            "reload\nreload\n"
        } else {
            "reload\n"
        };
        assert_eq!(calls, expected, "later={later} mode={mode:04o}");
        assert_eq!(mode, 0o600);
    }
    Ok(())
}

#[test]
fn registration_rejects_a_failed_reload_before_handover() -> io::Result<()> {
    for running in [false, true] {
        let sync = installed(365)?;
        if running {
            let start = command(&sync, "", &["start"])?;
            assert_eq!(with_umask(start, 0o077)?.code, Some(0));
        }
        let before = sync.services()?;
        let on = command(&sync, &stale_cache(&sync), &["autostart", "on"])?;
        let result = with_umask(on, 0o077)?;
        assert_eq!(result.code, Some(1), "{result:?}");
        assert_eq!(sync.services()?, before);
        assert!(!sync.root.join("active-calls").exists());
        let calls = fs::read_to_string(sync.home.path().join("calls"))?;
        assert_eq!(calls, "reload\n");
        assert!(!unit(&sync).exists());
    }
    Ok(())
}

#[test]
fn a_failed_reload_keeps_the_existing_login_choice() -> io::Result<()> {
    for enabled in [true, false] {
        let sync = installed(366)?;
        let args = ["autostart", "on"];
        let on = command(&sync, &working(&sync, ""), &args)?;
        assert_eq!(with_umask(on, 0o022)?.code, Some(0));
        if !enabled {
            let wants = sync.home.path().join(WANTS);
            fs::remove_file(wants.join(format!("{LABEL}.service")))?;
        }
        let cases = stale_cache(&sync);
        let on = command(&sync, &cases, &args)?;
        assert_eq!(with_umask(on, 0o077)?.code, Some(1));
        assert_eq!(state(&sync, &cases)?, if enabled { ON } else { OFF_NOW });
        assert!(fs::read_to_string(unit(&sync))?.contains("\nUMask=0077\n"));
        assert!(sync.services()?.is_empty());
    }
    Ok(())
}

#[test]
fn a_profile_swap_after_enable_restores_the_stopped_service_mask() -> io::Result<()> {
    let sync = installed(368)?;
    let parked = allowed_profile(&sync)?;
    let args = ["autostart", "on"];
    let on = command(&sync, &working(&sync, ""), &args)?;
    assert_eq!(with_umask(on, 0o077)?.code, Some(0));
    let profile = sync.profile();
    let moved = profile.with_extension("moved");
    let cases = format!(
        " daemon-reload) sed -n 's/^UMask=//p' '{}' >> \"$HOME/masks\";;
          enable) mv '{}' '{}' && mv '{}' '{}';;",
        unit(&sync).display(),
        profile.display(),
        moved.display(),
        parked.display(),
        profile.display()
    );
    let failed = with_umask(command(&sync, &cases, &args)?, 0o022)?;
    assert!(moved.is_dir(), "{failed:?}");
    assert_eq!(failed.code, Some(1), "{failed:?}");
    assert!(fs::read_to_string(unit(&sync))?.contains("\nUMask=0077\n"));
    assert_eq!(
        fs::read_to_string(sync.home.path().join("masks"))?,
        "0077\n0022\n0077\n"
    );
    assert_eq!(state(&sync, &cases)?, ON);
    Ok(())
}

#[test]
fn rollback_handles_a_failed_disable_or_permission_reload() -> io::Result<()> {
    for fail_reload in [false, true] {
        let sync = installed(371)?;
        let parked = allowed_profile(&sync)?;
        let args = ["autostart", "on"];
        let on = command(&sync, &working(&sync, ""), &args)?;
        assert_eq!(with_umask(on, 0o077)?.code, Some(0));
        let file = unit(&sync);
        let link = sync.home.path().join(WANTS).join(file.file_name().unwrap());
        fs::remove_file(&link)?;
        let profile = sync.profile();
        let cases = format!(
            " daemon-reload) if [ -e \"$HOME/enabled\" ] && {fail_reload}; then exit 1; fi;;
              enable) touch \"$HOME/enabled\"; ln -s '{}' '{}'; mv '{}' '{}' && mv '{}' '{}';;
              disable) exit 1;;",
            file.display(),
            link.display(),
            profile.display(),
            profile.with_extension("moved").display(),
            parked.display(),
            profile.display()
        );
        let failed = with_umask(command(&sync, &cases, &args)?, 0o022)?;
        assert_eq!(failed.code, Some(1), "{failed:?}");
        assert!(failed.err.contains("profile changed"), "{failed:?}");
        assert!(!link.is_symlink(), "left the disabled service enabled");
        assert!(fs::read_to_string(file)?.contains("\nUMask=0077\n"));
        assert_eq!(
            failed.err.contains("systemctl --user daemon-reload"),
            fail_reload,
            "{failed:?}"
        );
    }
    Ok(())
}

#[test]
fn a_failed_reload_cannot_delete_a_later_registration() -> io::Result<()> {
    let sync = installed(369)?;
    let file = unit(&sync);
    let cases = format!(
        " daemon-reload) echo later > '{0}.later' && mv '{0}.later' '{0}'; exit 1;;",
        file.display()
    );
    let failed = with_systemd(&sync, &cases, &["autostart", "on"])?;
    assert_eq!(failed.code, Some(1), "{failed:?}");
    assert_eq!(fs::read(file)?, b"later\n");
    Ok(())
}

#[test]
fn changing_a_stopped_mask_never_overwrites_a_later_registration() -> io::Result<()> {
    for step in ["protected", "relaxed", "enable"] {
        let sync = installed(370)?;
        let args = ["autostart", "on"];
        let on = command(&sync, &working(&sync, ""), &args)?;
        assert_eq!(with_umask(on, 0o077)?.code, Some(0));
        let file = unit(&sync);
        let cases = format!(
            " daemon-reload|enable)
              step=enable
              if [ \"$2\" = daemon-reload ]; then
                step=protected
                grep -q '^UMask=0022$' '{0}' && step=relaxed
              fi
              [ \"$step\" = {step} ] || exit 0
              echo later > '{0}.later' && mv '{0}.later' '{0}'
              [ \"$step\" = protected ];;",
            file.display()
        );
        let failed = with_umask(command(&sync, &cases, &args)?, 0o022)?;
        assert_eq!(failed.code, Some(1), "{step}: {failed:?}");
        assert_eq!(fs::read(&file)?, b"later\n", "{step}");
    }
    Ok(())
}

#[test]
fn a_failed_registration_cannot_relax_a_stopped_service() -> io::Result<()> {
    for failure in ["reload", "second", "enable"] {
        let (sync, film) = signed_in(367, 10)?;
        sync.stop()?;
        let args = ["autostart", "on"];
        let path = unit(&sync);
        let cases = working(&sync, "").replace(
            " start) touch",
            &format!(
                " start) umask \"$(sed -n 's/^UMask=//p' '{}')\" || exit 1; touch",
                path.display()
            ),
        );
        let on = command(&sync, &cases, &args)?;
        assert_eq!(with_umask(on, 0o077)?.code, Some(0));
        let broken = format!(
            " daemon-reload) sed -n 's/^UMask=//p' '{}' >> \"$HOME/masks\"
              [ {failure} = reload ] && exit 1
              [ {failure} = second ] && [ $(wc -l < \"$HOME/masks\") -eq 2 ] && exit 1
              exit 0;;
              enable) [ {failure} = enable ] && exit 1; exit 0;;",
            path.display()
        );
        let on = command(&sync, &broken, &args)?;
        let failed = with_umask(on, 0o022)?;
        assert_eq!(failed.code, Some(1), "{failure}: {failed:?}");
        assert!(sync.services()?.is_empty());
        let masks = fs::read_to_string(sync.home.path().join("masks"))?;
        let saved = fs::read_to_string(&path)?;
        let start = with_umask(command(&sync, &cases, &["start"])?, 0o022)?;
        assert_eq!(start.code, Some(0), "{start:?}");
        let mode = download(&sync, film)?;
        assert_eq!(mode, 0o600, "{failure}: {masks:?} mode={mode:04o}");
        assert!(saved.contains("\nUMask=0077\n"), "{saved}");
        assert_eq!(state(&sync, &cases)?, ON);
        assert!(masks.starts_with("0077\n"), "{failure}: {masks:?}");
    }
    Ok(())
}

#[test]
fn a_failed_systemd_start_keeps_downloads_private() -> io::Result<()> {
    fallback("exit 1", true)
}

fn fallback(action: &str, registered: bool) -> io::Result<()> {
    let mut library = Library::new(361);
    let movies = library.folder(0, "Movies");
    let film = library.file(movies, "film.mkv", 10);
    let cli = env!("CARGO_BIN_EXE_lab-cli");
    let sync = Installed::new(cli, env!("CARGO_BIN_EXE_lab-daemon"), library)?;
    let start = with_umask(command(&sync, "", &["start"])?, 0o077)?;
    assert_eq!(start.code, Some(0), "{start:?}");
    sync.sign_in()?;
    let first = sync.services()?[0];
    let cases = format!(" start) {action};;\n{}", working(&sync, ""));
    let on = command(&sync, &cases, &["autostart", "on"])?;
    let result = with_umask(on, 0o022)?;
    assert_eq!(result.code, Some(1), "{result:?}");
    assert!(result.err.contains("systemd did not start"), "{result:?}");
    if registered {
        assert!(fs::read_to_string(unit(&sync))?.contains("\nUMask=0077\n"));
    } else {
        let cause = "because systemd did not start its service.";
        assert!(result.err.contains(cause), "{result:?}");
        assert!(!unit(&sync).exists());
    }
    sync.settles("replacement", 1)?;
    let second = sync.services()?[0];
    assert_ne!(first, second);
    assert_eq!(download(&sync, film)?, 0o600);
    Ok(())
}

#[test]
fn upgrading_an_older_service_keeps_downloads_private() -> io::Result<()> {
    let (sync, film) = signed_in(362, 10)?;
    sync.kill()?;
    let cases = working(&sync, "").replace(
        " start) touch",
        &format!(
            " start) umask \"$(sed -n 's/^UMask=//p' '{}')\" || exit 1; touch",
            unit(&sync).display()
        ),
    );
    let on = command(&sync, &cases, &["autostart", "on"])?;
    assert_eq!(with_umask(on, 0o022)?.code, Some(0));
    let path = unit(&sync);
    let current = fs::read_to_string(&path)?;
    let old = current.replace("UMask=0022\n", "");
    assert_ne!(old, current);
    fs::write(&path, old)?;
    let mut earlier = masked(sync.command("putio-sync"), 0o077)
        .arg("other-version")
        .arg(sync.profile())
        .arg("1")
        .spawn()?;
    wait("no earlier version", || {
        Ok(sync.cli(&["status"])?.err.contains("Another version"))
    })?;
    let status = fs::read_to_string(format!("/proc/{}/status", earlier.id()))?;
    assert!(status.lines().any(|line| line == "Umask:\t0077"));
    let start = with_umask(command(&sync, &cases, &["start"])?, 0o022)?;
    let _ = earlier.kill();
    assert_eq!(earlier.wait()?.signal(), Some(libc::SIGTERM));
    assert_eq!(start.code, Some(0), "{start:?}");
    let repaired = fs::read_to_string(path)?;
    let mode = download(&sync, film)?;
    assert!(
        repaired.contains("\nUMask=0077\n"),
        "{repaired}mode={mode:04o}"
    );
    assert_eq!(mode, 0o600);
    Ok(())
}

fn download(sync: &Installed, film: u64) -> io::Result<u32> {
    let services = sync.services()?;
    assert_eq!(services.len(), 1);
    let file = sync.home.path().join("Movies/film.mkv");
    assert!(!file.exists());
    let add = with_systemd(
        sync,
        "show-environment) exit 1;;",
        &["add", "/Movies", "~/Movies", "--yes"],
    )?;
    assert_eq!(add.code, Some(0), "{add:?}");
    wait("download", || Ok(file.exists()))?;
    assert_eq!(sync.services()?, services);
    assert_eq!(fs::read(&file)?, sync.lab.cloud.library(|l| l.bytes(film))?);
    Ok(fs::metadata(&file)?.permissions().mode() & 0o777)
}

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
    let cases = format!("case \"$2\" in\n{cases}\n is-active) echo inactive; exit 3;;\nesac");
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

/// The first sentences of `autostart`: [`ON`], [`OFF_NOW`] or another cause.
fn state(sync: &Installed, cases: &str) -> io::Result<String> {
    let seen = with_systemd(sync, cases, &["autostart"])?;
    assert_eq!((seen.code, &*seen.err), (Some(0), ""), "{seen:?}");
    let on = seen.out.starts_with(ON);
    Ok(if on { ON } else { seen.out.trim_end() }.to_owned())
}

fn unit(sync: &Installed) -> PathBuf {
    let folder = sync.home.path().join(".config/systemd/user");
    folder.join(format!("{LABEL}.service"))
}

#[test]
fn a_refused_service_leaves_nothing_behind() -> io::Result<()> {
    let sync = installed(31)?;
    let refused = with_systemd(&sync, "enable) exit 1;;", &["autostart", "on"])?;
    assert_eq!(refused.code, Some(1));
    assert!(refused.err.contains("did not accept"), "{refused:?}");
    let state = state(&sync, "")?;
    assert_eq!(state, OFF_NOW);
    Ok(())
}

/// systemd has a umask of its own, and downloads get the one of the service.
#[test]
fn the_service_keeps_the_umask_of_the_user() -> io::Result<()> {
    let sync = installed(35)?;
    for (umask, wanted) in [(0o077, "\nUMask=0077\n"), (0o022, "\nUMask=0022\n")] {
        let on = command(&sync, &working(&sync, ""), &["autostart", "on"])?;
        let on = with_umask(on, umask)?;
        assert_eq!(on.code, Some(0), "{on:?}");
        let text = fs::read_to_string(unit(&sync))?;
        assert!(text.contains(wanted), "{text}");
        assert_eq!(state(&sync, "")?, ON);
    }
    Ok(())
}

#[test]
fn handover_keeps_a_more_restrictive_daemon_umask() -> io::Result<()> {
    let sync = installed(37)?;
    let start = command(&sync, "", &["start"])?;
    let cases = working(&sync, "").replace(
        " start) touch",
        &format!(
            " start) umask \"$(sed -n 's/^UMask=//p' '{}')\" || exit 1; touch",
            unit(&sync).display()
        ),
    );
    let cases = format!(" daemon-reload) echo reload >> \"$HOME/calls\";;\n{cases}");
    let on = command(&sync, &cases, &["autostart", "on"])?;
    let started = with_umask(start, 0o077)?;
    assert_eq!(started.code, Some(0), "{started:?}");
    let first = sync.services()?;
    let enabled = with_umask(on, 0o022)?;
    assert_eq!(enabled.code, Some(0), "{enabled:?}");
    let calls = fs::read_to_string(sync.home.path().join("calls"))?;
    assert_eq!(calls, "reload\n");
    sync.settles("not one service", 1)?;
    assert_ne!(sync.services()?, first);
    let text = fs::read_to_string(unit(&sync))?;
    assert!(text.contains("\nUMask=0077\n"), "{text}");
    let pid = sync.services()?[0];
    let status = fs::read_to_string(format!("/proc/{pid}/status"))?;
    assert!(status.lines().any(|line| line == "Umask:\t0077"));
    Ok(())
}

#[test]
fn a_handover_stops_when_the_profile_changes_during_the_stopped_check() -> io::Result<()> {
    let sync = installed(100)?;
    let parked = allowed_profile(&sync)?;
    let parked_lock = fs::read(parked.join("owner.lock"))?;
    assert!(!saved_stopped(&parked)?);
    sync.start()?;
    let (moved, _) = swap_on_daemon_call(&sync, "--is-stopped", 2, &parked)?;
    let systemd = working(&sync, "");
    let on = with_systemd(&sync, &systemd, &["autostart", "on"])?;
    assert_eq!(on.code, Some(1), "{on:?}");
    assert!(on.err.contains("moved or changed"), "{on:?}");
    assert!(
        !sync.root.join("active").exists(),
        "the login manager started Sync"
    );
    assert_eq!(fs::read(sync.profile().join("owner.lock"))?, parked_lock);
    assert!(!saved_stopped(&sync.profile())?);
    assert_eq!(fs::read(moved.join("owner.lock"))?.len(), 32);
    assert!(!launch_guard(&sync).try_exists()?);
    assert!(sync.services()?.is_empty());
    Ok(())
}

#[test]
fn a_profile_swap_at_enable_rolls_back_only_a_new_login_service() -> io::Result<()> {
    for (existing, enabled, replaced) in [
        (false, false, false),
        (true, true, false),
        (true, false, false),
        (false, false, true),
    ] {
        let sync = installed(109)?;
        let parked = allowed_profile(&sync)?;
        fs::write(parked.join("login.promised"), "sentinel")?;
        let lock = fs::read(parked.join("owner.lock"))?;
        sync.start()?;
        let original = sync.services()?;
        let file = unit(&sync);
        let link = sync.home.path().join(WANTS).join(file.file_name().unwrap());
        if existing {
            fs::create_dir_all(link.parent().unwrap())?;
            fs::write(&file, "UMask=0077\n")?;
        }
        if enabled {
            symlink(&file, &link)?;
        }
        let profile = sync.profile();
        let moved = profile.with_extension("moved");
        let mut swap = format!(
            "mv '{}' '{}' && mv '{}' '{}'",
            profile.display(),
            moved.display(),
            parked.display(),
            profile.display()
        );
        if replaced {
            swap.push_str(&format!(
                "\n rm '{}' && echo later > '{}'",
                file.display(),
                file.display()
            ));
        }
        let systemd = format!(
            "{}\n disable) rm -f '{}';;",
            working(&sync, &swap),
            link.display()
        );
        let on = with_systemd(&sync, &systemd, &["autostart", "on"])?;
        assert!(moved.is_dir(), "{on:?}");
        fs::rename(&profile, &parked)?;
        fs::rename(&moved, &profile)?;
        assert_eq!(on.code, Some(1), "{on:?}");
        assert!(on.err.contains("moved or changed"), "{on:?}");
        assert_eq!(sync.services()?, original);
        assert_eq!(fs::read(parked.join("owner.lock"))?, lock);
        assert_eq!(fs::read(parked.join("login.promised"))?, b"sentinel");
        assert_eq!(file.try_exists()?, existing || replaced);
        assert_eq!(link.is_symlink(), enabled || replaced);
        if replaced {
            assert_eq!(fs::read(&file)?, b"later\n");
        }
    }
    Ok(())
}

#[test]
fn a_manager_query_cannot_redirect_handover_to_another_running_profile() -> io::Result<()> {
    let sync = installed(107)?;
    let other = installed(108)?;
    sync.start()?;
    other.start()?;
    let original = sync.services()?;
    let replacement = other.services()?;
    let profile = sync.profile();
    let moved = profile.with_extension("moved");
    let swap = format!(
        "mv '{}' '{}' && mv '{}' '{}'",
        profile.display(),
        moved.display(),
        other.profile().display(),
        profile.display()
    );
    let systemd = at(&working(&sync, ""), "is-active", &swap);
    let on = with_systemd(&sync, &systemd, &["autostart", "on"])?;
    assert!(moved.is_dir(), "manager query did not run: {on:?}");
    fs::rename(&profile, other.profile())?;
    fs::rename(&moved, &profile)?;
    assert_eq!(other.services()?, replacement, "signaled the replacement");
    assert_eq!(sync.services()?, original);
    assert!(!unit(&sync).try_exists()?);
    assert_eq!(on.code, Some(1), "{on:?}");
    assert!(on.err.contains("moved or changed"), "{on:?}");
    assert!(!sync.root.join("active").exists());
    assert!(!launch_guard(&sync).try_exists()?);
    Ok(())
}

#[test]
fn the_login_manager_cannot_start_a_replacement_profile() -> io::Result<()> {
    let sync = installed(101)?;
    let parked = allowed_profile(&sync)?;
    let parked_lock = fs::read(parked.join("owner.lock"))?;
    assert!(!saved_stopped(&parked)?);
    sync.start()?;
    let profile = sync.profile();
    let moved = profile.with_extension("moved");
    let swapped = sync.root.join("swapped");
    let swap = format!(
        "touch '{}'; mv '{}' '{}'; mv '{}' '{}'",
        swapped.display(),
        profile.display(),
        moved.display(),
        parked.display(),
        profile.display()
    );
    let socket = profile.join(sync_client::SOCKET);
    let base = working(&sync, "");
    let old = "--background > /dev/null 2>&1 &;;";
    let started = format!(
        "--background > /dev/null 2>&1 & child=$!; i=0; while [ $i -lt 100 ] && kill -0 $child 2>/dev/null; do [ -S '{}' ] && break; i=$((i+1)); sleep 0.01; done;;",
        socket.display()
    );
    let base = base.replace(old, &started);
    assert_ne!(base, working(&sync, ""), "the start case changed");
    let systemd = at(&base, "start", &swap);
    let on = with_systemd(&sync, &systemd, &["autostart", "on"])?;
    assert_eq!(on.code, Some(1), "{on:?}");
    assert!(on.err.contains("moved or changed"), "{on:?}");
    assert!(swapped.exists());
    assert_eq!(fs::read(profile.join("owner.lock"))?, parked_lock);
    assert!(!saved_stopped(&profile)?);
    assert_eq!(fs::read(moved.join("owner.lock"))?.len(), 32);
    assert!(!launch_guard(&sync).try_exists()?);
    assert!(sync.services()?.is_empty());
    Ok(())
}

#[test]
fn a_failed_handover_keeps_its_pin_before_recovery_side_effects() -> io::Result<()> {
    let sync = installed(102)?;
    let parked = allowed_profile(&sync)?;
    let parked_lock = fs::read(parked.join("owner.lock"))?;
    assert!(!saved_stopped(&parked)?);
    sync.start()?;
    let (moved, _) = swap_on_daemon_call(&sync, "--is-stopped", 1, &parked)?;
    let systemd = working(&sync, "");
    let on = with_systemd(&sync, &systemd, &["autostart", "on"])?;
    assert_eq!(on.code, Some(1), "{on:?}");
    assert!(on.err.contains("moved or changed"), "{on:?}");
    assert!(!unit(&sync).try_exists()?, "left a new login service");
    assert!(!sync.root.join("active").exists(), "recovery started Sync");
    assert_eq!(fs::read(sync.profile().join("owner.lock"))?, parked_lock);
    assert!(!saved_stopped(&sync.profile())?);
    assert_eq!(fs::read(moved.join("owner.lock"))?.len(), 32);
    assert!(!launch_guard(&sync).try_exists()?);
    assert!(sync.services()?.is_empty());
    Ok(())
}

#[test]
fn a_replacement_promise_sentinel_survives_a_failed_handover() -> io::Result<()> {
    let sync = installed(103)?;
    let parked = allowed_profile(&sync)?;
    fs::write(parked.join("login.promised"), "replacement sentinel")?;
    let parked_lock = fs::read(parked.join("owner.lock"))?;
    assert!(!saved_stopped(&parked)?);
    sync.start()?;
    let (moved, _) = swap_on_daemon_call(&sync, "--is-stopped", 1, &parked)?;
    let systemd = working(&sync, "");
    let on = with_systemd(&sync, &systemd, &["autostart", "on"])?;
    assert_eq!(on.code, Some(1), "{on:?}");
    assert!(on.err.contains("moved or changed"), "{on:?}");
    assert_eq!(
        fs::read_to_string(sync.profile().join("login.promised"))?,
        "replacement sentinel"
    );
    assert!(!moved.join("login.promised").try_exists()?);
    assert_eq!(fs::read(sync.profile().join("owner.lock"))?, parked_lock);
    assert!(!saved_stopped(&sync.profile())?);
    assert_eq!(fs::read(moved.join("owner.lock"))?.len(), 32);
    assert!(!launch_guard(&sync).try_exists()?);
    assert!(sync.services()?.is_empty());
    Ok(())
}

#[test]
fn an_unpinned_background_daemon_does_not_consume_the_handover_guard() -> io::Result<()> {
    let sync = installed(104)?;
    sync.start()?;
    sync.stop()?;
    let profile = sync.profile();
    let profile_meta = fs::metadata(&profile)?;
    let lock_meta = fs::metadata(profile.join("owner.lock"))?;
    let pin = sync_client::LaunchPin {
        profile_dev: profile_meta.dev(),
        profile_ino: profile_meta.ino(),
        lock_dev: lock_meta.dev(),
        lock_ino: lock_meta.ino(),
    };
    let guard = sync_client::guard_launch(&profile, pin)?;
    let token = sync_client::launch_file(&profile)?
        .ok_or_else(|| io::Error::other("the launch guard was not written"))?;
    assert_eq!(token.pin, pin);
    let mut daemon = sync.command("sync-daemon");
    daemon.arg(&profile).arg("--background");
    assert_eq!(answer(daemon.spawn()?)?.code, Some(0));
    assert_eq!(sync_client::launch_file(&profile)?, Some(token));
    assert!(launch_guard(&sync).try_exists()?);
    guard.keep();
    let mut retry = sync.command("sync-daemon");
    let mut retry = retry.arg(&profile).arg("--background").spawn()?;
    wait("the manager retry stayed", || {
        Ok(retry.try_wait()?.is_some())
    })?;
    assert_eq!(answer(retry)?.code, Some(0));
    assert!(!launch_guard(&sync).try_exists()?);
    assert!(sync.services()?.is_empty());
    Ok(())
}

#[test]
fn a_stale_manager_guard_refuses_a_replacement_profile() -> io::Result<()> {
    let sync = installed(105)?;
    let parked = allowed_profile(&sync)?;
    let parked_lock = fs::read(parked.join("owner.lock"))?;
    assert!(!saved_stopped(&parked)?);
    sync.start()?;
    sync.kill()?;
    let profile = sync.profile();
    let moved = profile.with_extension("moved");
    let profile_meta = fs::metadata(&profile)?;
    let lock_meta = fs::metadata(profile.join("owner.lock"))?;
    let pin = sync_client::LaunchPin {
        profile_dev: profile_meta.dev(),
        profile_ino: profile_meta.ino(),
        lock_dev: lock_meta.dev(),
        lock_ino: lock_meta.ino(),
    };
    let guard = sync_client::guard_launch(&profile, pin)?;
    guard.keep();
    fs::rename(&profile, &moved)?;
    fs::rename(&parked, &profile)?;
    let mut daemon = sync.command("sync-daemon");
    daemon.arg(&profile).arg("--background");
    let mut daemon = daemon.spawn()?;
    wait("the late manager stayed", || {
        Ok(daemon.try_wait()?.is_some())
    })?;
    assert_eq!(answer(daemon)?.code, Some(0));
    assert!(!launch_guard(&sync).try_exists()?);
    assert_eq!(fs::read(profile.join("owner.lock"))?, parked_lock);
    assert!(!saved_stopped(&profile)?);
    assert!(sync.services()?.is_empty());
    Ok(())
}

#[test]
fn another_registration_cannot_relax_a_pending_umask() -> io::Result<()> {
    let sync = installed(39)?;
    let cases = working(&sync, "");
    let run = |args: &[&str], mask| with_umask(command(&sync, &cases, args)?, mask);
    let on = ["autostart", "on"];
    assert_eq!(run(&on, 0o022)?.code, Some(0));
    assert_eq!(run(&["start"], 0o022)?.code, Some(0));
    let first = sync.services()?;
    for mask in [0o077, 0o022] {
        let changed = run(&on, mask)?;
        assert_eq!(changed.code, Some(0), "{changed:?}");
        let saved = fs::read_to_string(unit(&sync))?;
        assert!(saved.contains("\nUMask=0077\n"), "{saved}");
        assert!(changed.err.contains("putio-sync stop"), "{changed:?}");
        assert_eq!(sync.services()?, first);
    }
    Ok(())
}

#[test]
fn start_repairs_a_service_without_a_umask() -> io::Result<()> {
    let sync = installed(36)?;
    let cases = working(&sync, "");
    let install = with_systemd(&sync, &cases, &["autostart", "on"])?;
    assert_eq!(install.code, Some(0), "{install:?}");
    let path = unit(&sync);
    let text = fs::read_to_string(&path)?;
    let old: String = text
        .split_inclusive('\n')
        .filter(|line| !line.starts_with("UMask="))
        .collect();
    assert_ne!(old, text);
    fs::write(&path, old)?;
    let started = with_umask(command(&sync, &cases, &["start"])?, 0o077)?;
    assert_eq!(started.code, Some(0), "{started:?}");
    let repaired = fs::read_to_string(path)?;
    assert!(repaired.contains("\nUMask=0077\n"), "{repaired}");
    let moved = repaired
        .replace("UMask=0077", "UMask=0177")
        .replace("ExecStart=", "ExecStart=/old/");
    fs::write(unit(&sync), moved)?;
    let again = with_systemd(&sync, &cases, &["start"])?;
    assert_eq!(again.code, Some(0), "{again:?}");
    assert!(again.err.contains("putio-sync stop"), "{again:?}");
    let current = fs::read_to_string(unit(&sync))?;
    assert!(current.contains("\nUMask=0177\n"), "{current}");
    assert!(!current.contains("/old/"));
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
    let install = with_systemd(&sync, "", &["autostart", "on"])?;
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
    let install = with_systemd(&sync, "", &["autostart", "on"])?;
    assert!(install.err.contains("Update putio-sync"), "{install:?}");
    let state = state(&sync, "")?;
    assert_eq!(state, OFF_NOW);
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
    for (cases, cause, shown) in [
        (
            broken,
            "does not accept a quote or a backslash",
            "The start at login does not work, because ",
        ),
        (other, "systemctl --user status", ON),
    ] {
        sync.start()?;
        let install = with_systemd(&sync, cases, &["autostart", "on"])?;
        assert_eq!((install.code, &*install.out), (Some(1), ""), "{install:?}");
        assert!(
            install.err.starts_with("Sync runs now, but "),
            "{install:?}"
        );
        assert!(install.err.contains(cause), "{install:?}");
        let seen = state(&sync, cases)?;
        assert!(seen.starts_with(shown), "{seen}");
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
        " is-active) [ -e '{active}' ] && echo active || {{ echo inactive; exit 3; }};;
 enable) {before}
  echo enable >> '{active}-calls'; mkdir -p '{wants}'; ln -sf ../unit '{wants}/{link}';;
 start) touch '{active}'; mask=$(sed -n 's/^UMask=//p' \"$HOME/.config/systemd/user/{link}\" 2>/dev/null); [ -n \"$mask\" ] && umask \"$mask\"; '{program}' '{profile}' --background > /dev/null 2>&1 &;;"
    )
}

fn saved_stopped(profile: &Path) -> io::Result<bool> {
    let db =
        rusqlite::Connection::open(profile.join("runtime.sqlite")).map_err(io::Error::other)?;
    db.query_row("SELECT stopped FROM runtime", [], |row| row.get(0))
        .map_err(io::Error::other)
}

fn allowed_profile(sync: &Installed) -> io::Result<PathBuf> {
    let profile = sync.profile();
    let parked = profile.with_extension("parked");
    sync.start()?;
    sync.kill()?;
    assert!(!saved_stopped(&profile)?);
    fs::rename(&profile, &parked)?;
    Ok(parked)
}

fn swap_on_daemon_call(
    sync: &Installed,
    flag: &str,
    call: u32,
    parked: &Path,
) -> io::Result<(PathBuf, PathBuf)> {
    let program = sync.root.join("sync-daemon");
    let real = sync.root.join("sync-daemon-real");
    let profile = sync.profile();
    let moved = profile.with_extension("moved");
    let swapped = sync.root.join("swapped");
    let calls = sync.root.join("flag-calls");
    let (profile_text, moved_text, parked_text, swapped_text, calls_text, real_text) = (
        profile.display().to_string(),
        moved.display().to_string(),
        parked.display().to_string(),
        swapped.display().to_string(),
        calls.display().to_string(),
        real.display().to_string(),
    );
    fs::rename(&program, &real)?;
    script(
        &program,
        &format!(
            "if [ \"$2\" = '{flag}' ]; then\n             n=0\n             [ -f '{calls_text}' ] && n=$(cat '{calls_text}')\n             n=$((n+1))\n             echo \"$n\" > '{calls_text}'\n             if [ \"$n\" = {call} ] && [ ! -e '{swapped_text}' ]; then\n             touch '{swapped_text}'\n             mv '{profile_text}' '{moved_text}'\n             mv '{parked_text}' '{profile_text}'\n             fi\n             fi\n             exec '{real_text}' \"$@\""
        ),
    )?;
    Ok((moved, real))
}

fn launch_guard(sync: &Installed) -> PathBuf {
    let profile = sync.profile();
    let mut name = std::ffi::OsString::from(".");
    name.push(profile.file_name().unwrap_or_default());
    name.push(".launch");
    profile.with_file_name(name)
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
const PLAN: &str = "Sync will start when you log in and end when you log out, even during a download. To keep it on after a logout, run: loginctl enable-linger\n";
const ENDS: &str = "Sync ends when you log out, even during a download. To keep it on after a logout, run: loginctl enable-linger\n";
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
    let log = fs::read_to_string(sync.profile().join("sync.log"))?;
    assert!(!log.contains("connection closed"), "{log}");
    Ok(())
}

#[test]
fn a_start_at_login_that_the_user_ended_stays_off() -> io::Result<()> {
    let (sync, _) = signed_in(39, 10)?;
    let systemd = working(&sync, "");
    let add = |remote, local| with_systemd(&sync, &systemd, &["add", remote, local, "--yes"]);
    let state = || state(&sync, &systemd);
    let calls = || fs::read_to_string(sync.root.join("active-calls"));
    let added = add("/Movies", "~/Movies")?;
    assert_eq!(added.code, Some(0), "{added:?}");
    assert_eq!(state()?, ON);

    fs::remove_file(
        sync.home
            .path()
            .join(WANTS)
            .join(format!("{LABEL}.service")),
    )?;
    let added = add("/Music", "~/Music")?;
    assert_eq!(added, done(&format!("{MUSIC}Downloading.\n{ENDS}")));
    assert_eq!(state()?, OFF_NOW);
    // Also without any folder pair.
    for name in ["Movies", "Music"] {
        assert_eq!(sync.cli(&["remove", name, "--yes"])?.code, Some(0));
    }
    let added = add("/Movies", "~/Movies")?;
    assert!(!added.out.contains("log in"), "{added:?}");
    assert_eq!(state()?, OFF_NOW);

    let folder = sync.home.path().join(".config/systemd/user");
    fs::remove_file(folder.join(format!("{LABEL}.service")))?;
    let added = add("/Music", "~/Music")?;
    assert!(!added.out.contains("log in"), "{added:?}");
    assert_eq!(state()?, OFF_NOW);
    assert_eq!(calls()?, "enable\n");
    Ok(())
}

/// The folder pair is saved and Sync runs in every case.
#[test]
fn an_add_without_a_start_at_login_still_succeeds() -> io::Result<()> {
    let folder = ".config/systemd/user";
    let locks = format!(" start) chmod 555 \"$HOME/{folder}\";;");
    let after = "Run \"putio-sync start\" after each login.\n";
    let again = "Run \"putio-sync start\" after each login, or try again with \"putio-sync autostart on\".\n";
    let none = format!(
        "Sync cannot start at login by itself, because this system has no systemd for your user. {after}"
    );
    let refused = format!(
        "Sync cannot start at login by itself, because systemd did not accept its service. {again}"
    );
    let silent = format!(
        "Sync cannot start at login by itself, because systemd did not start its service. {again}"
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
const OWN: &str = "Sync cannot start at login by itself, because it runs in its own D-Bus session, which systemd cannot reach. Run \"putio-sync start\" after each login, or restart Sync in a normal session and run \"putio-sync autostart on\".\n";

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
    let state = state(&sync, &systemd)?;
    assert_eq!(state, ON);
    Ok(())
}

#[test]
fn a_promise_outlives_a_start_after_a_peer_vanishes() -> io::Result<()> {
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
    // The listener belongs to a parent that exits before the connection is
    // accepted, so start sees a peer that is already gone.
    let mut ghost = sync.command("putio-sync");
    ghost.arg("other-version").arg(sync.profile()).arg("vanish");
    assert_eq!(answer(ghost.spawn()?)?.code, Some(0));
    let started = start("unix:path=/tmp/dbus-own")?;
    assert_eq!(started, done(&format!("Sync is running. {CLOSE}{OWN}")));
    fs::remove_file(broken)?;
    sync.kill()?;
    let started = start("unix:path=/run/bus")?;
    assert_eq!(started, done(&format!("Sync is running.\n{ENDS}")));
    let state = state(&sync, &systemd)?;
    assert_eq!(state, ON);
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
    let install = cli(&["autostart", "on"])?;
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
    let plan = "Sync will start when this computer starts. After a restart, downloads may wait until you log in with your password.\n";
    let starts = "Sync starts when this computer starts. After a restart, downloads may wait until you log in with your password.\n";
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

    let install = with_systemd(&sync, &systemd, &["autostart", "on"])?;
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
        let state = state(&sync, "")?;
        assert_eq!(state, ON, "{point}");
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
    assert_eq!(state(&sync, &systemd)?, OFF_NOW);
    Ok(())
}

#[test]
fn start_completes_a_handover_that_was_killed() -> io::Result<()> {
    let kill = "kill -s KILL $PPID; exit 1";
    // The first question to systemd comes before the one to the user.
    let second = format!(
        "rm \"$HOME/acted\"; [ -e \"$HOME/asked\" ] && {{ {kill}; }}; touch \"$HOME/asked\""
    );
    for (seed, (point, act, shown)) in (52..).zip([
        ("show-environment", &*second, OFF_NOW),
        ("enable", kill, OFF_NOW),
        ("start", kill, ON),
    ]) {
        let (sync, _) = signed_in(seed, 10)?;
        let systemd = working(&sync, "");
        let add = ["add", "/Movies", "~/Movies", "--yes"];
        let killed = with_systemd(&sync, &at(&systemd, point, act), &add)?;
        assert_eq!(killed.code, None, "{point}: {killed:?}");
        let cli = |args: &[&str]| with_systemd(&sync, &systemd, args);
        assert_eq!(state(&sync, &systemd)?, shown, "{point}");
        let start = done(&format!("Sync is running.\n{ENDS}"));
        assert_eq!(cli(&["start"])?, start, "{point}");
        assert_eq!(state(&sync, &systemd)?, ON);
        sync.settles("not one service", 1)?;
        wait("nothing arrives", || {
            Ok(sync.home.path().join("Movies/film.mkv").exists())
        })?;
        // From here on, only the user decides.
        fs::remove_dir_all(sync.home.path().join(WANTS))?;
        assert_eq!(cli(&["start"])?, start, "{point}");
        assert_eq!(state(&sync, &systemd)?, OFF_NOW);
    }
    Ok(())
}

#[test]
fn two_starts_can_only_complete_one_promise_once() -> io::Result<()> {
    let sync = installed(81)?;
    sync.start()?;
    let promise = sync.profile().join("login.promised");
    fs::write(&promise, "")?;
    let cases = working(&sync, "").replace(
        " start) touch",
        " start) touch \"$HOME/transferring\"
          timeout 10 sh -c 'until test -e \"$HOME/resume\"; do sleep 0.01; done' || exit 1
          touch",
    );
    let cases = at(
        &cases,
        "show-environment",
        "timeout 10 sh -c 'until test -e \"$HOME/transferring\"; do sleep 0.01; done' || exit 1",
    );
    let start = command(&sync, &cases, &["start"])?;
    let other = command(&sync, &cases, &["start"])?;
    let late = masked(other, 0o022).spawn()?;
    wait("no login check", || {
        Ok(sync.home.path().join("acted").exists())
    })?;
    let first = masked(start, 0o077).spawn()?;
    let completed = answer(late)?;
    let saved = fs::read_to_string(unit(&sync))?;
    fs::write(sync.home.path().join("resume"), "")?;
    let expected = done(&format!("Sync is running.\n{ENDS}"));
    assert_eq!(answer(first)?, expected);
    assert_eq!(completed, expected);
    assert!(!promise.exists());
    assert!(saved.contains("\nUMask=0077\n"), "{saved}");
    assert_eq!(
        fs::read_to_string(sync.root.join("active-calls"))?,
        "enable\n"
    );
    assert_eq!(state(&sync, &cases)?, ON);
    Ok(())
}

#[test]
fn completing_a_promise_after_stop_keeps_saved_permissions() -> io::Result<()> {
    let sync = installed(82)?;
    let client = sync.root.join("putio-sync");
    let stop = format!(
        "rm '{}' && '{}' stop > /dev/null || exit 1",
        sync.root.join("active").display(),
        client.display()
    );
    let cases = working(&sync, "");
    let on = ["autostart", "on"];
    let register = |mask| with_umask(command(&sync, &cases, &on)?, mask);
    assert_eq!(register(0o077)?.code, Some(0));
    let promise = sync.profile().join("login.promised");
    fs::write(&promise, "")?;
    let start = command(&sync, &at(&cases, "show-environment", &stop), &["start"])?;
    let result = with_umask(start, 0o022)?;
    assert_eq!(result.code, Some(0), "{result:?}");
    assert!(sync.services()?.is_empty());
    assert!(!promise.exists());
    assert_eq!(
        fs::read_to_string(sync.root.join("active-calls"))?,
        "enable\nenable\n"
    );
    let saved = fs::read_to_string(unit(&sync))?;
    assert!(saved.contains("\nUMask=0077\n"), "{saved}");
    assert_eq!(register(0o022)?.code, Some(0));
    assert!(fs::read_to_string(unit(&sync))?.contains("\nUMask=0022\n"));
    Ok(())
}

#[test]
fn off_during_the_last_login_check_prevents_registration() -> io::Result<()> {
    let (sync, _) = signed_in(79, 10)?;
    let client = sync.root.join("putio-sync");
    let systemd = format!(
        " show-environment) if [ -e \"$HOME/Movies\" ]; then
           '{}' autostart off > /dev/null || exit 1
           touch \"$HOME/turned-off\"
         fi;;\n{}",
        client.display(),
        working(&sync, "")
    );
    let first = sync.services()?;
    let added = with_systemd(&sync, &systemd, &["add", "/Movies", "~/Movies", "--yes"])?;
    assert_eq!(added.code, Some(0), "{added:?}");
    assert!(sync.home.path().join("turned-off").exists());
    assert!(sync.profile().join("login.off").exists());
    assert!(!unit(&sync).exists(), "{added:?}");
    assert!(!sync.root.join("active-calls").exists());
    assert_eq!(sync.services()?, first);
    Ok(())
}

#[test]
fn a_pair_saved_between_find_and_add_ends_the_login_offer() -> io::Result<()> {
    use std::os::unix::net::UnixListener;
    let (sync, _) = signed_in(80, 10)?;
    let systemd = working(&sync, "");
    let socket = sync.profile().join(sync_client::SOCKET);
    let real = socket.with_extension("real");
    fs::rename(&socket, &real)?;
    let listener = UnixListener::bind(&socket)?;
    listener.set_nonblocking(true)?;
    let later = command(&sync, &systemd, &["add", "/Music", "~/Music", "--yes"])?.spawn()?;
    let mut found = None;
    wait("no Find request", || match listener.accept() {
        Ok((stream, _)) => {
            found = Some(sync_client::request(stream)?);
            Ok(true)
        }
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => Ok(false),
        Err(error) => Err(error),
    })?;
    fs::rename(real, socket)?;
    let (find, reply) = found.unwrap();
    assert!(matches!(find, sync_client::Command::Find { .. }));
    let empty = sync_client::call(&sync.profile(), find)?;
    assert!(empty.folders.as_ref().unwrap().pairs.is_empty());
    let first = sync
        .command("putio-sync")
        .env("PATH", &sync.root)
        .args(["add", "/Movies", "~/Movies", "--yes"])
        .spawn()?;
    assert_eq!(answer(first)?.code, Some(0));
    reply.reply(Ok(empty))?;
    let added = answer(later)?;
    assert_eq!(added.code, Some(0), "{added:?}");
    assert!(!added.out.contains(PLAN), "{added:?}");
    assert!(!unit(&sync).exists());
    for name in ["Movies", "Music"] {
        assert!(sync.home.path().join(name).exists());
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
        let state = state(&sync, "")?;
        assert_eq!(state, ON, "{point}");
        assert_eq!(sync.cli(&["status"])?, off(OFF));
    }
    Ok(())
}

#[test]
fn a_stop_during_the_handover_is_not_cleared() -> io::Result<()> {
    let (sync, _) = signed_in(78, 10)?;
    let program = sync.root.join("sync-daemon");
    let real = sync.root.join("sync-daemon-real");
    fs::rename(&program, &real)?;
    let client = sync.root.join("putio-sync");
    script(
        &program,
        &format!(
            "[ \"$2\" = --is-stopped ] && [ ! -e \"$HOME/stop-raced\" ] && {{\n touch \"$HOME/stop-raced\"\n '{}' stop > /dev/null\n}}\nexec '{}' \"$@\"",
            client.display(),
            real.display()
        ),
    )?;
    let systemd = working(&sync, "");
    let add = ["add", "/Movies", "~/Movies", "--yes"];
    let added = with_systemd(&sync, &systemd, &add)?;
    let end = format!("{MOVIES}{PLAN}Added. {OFF}");
    assert_eq!(added, done(&end));
    assert_eq!(state(&sync, "")?, ON);
    assert_eq!(sync.cli(&["status"])?, off(OFF));
    assert!(sync.services()?.is_empty());
    Ok(())
}

#[test]
fn an_interrupted_handover_saves_no_stop() -> io::Result<()> {
    let (sync, _) = signed_in(79, 10)?;
    let program = sync.root.join("sync-daemon");
    let real = sync.root.join("sync-daemon-real");
    fs::rename(&program, &real)?;
    script(
        &program,
        &format!(
            "if [ \"$2\" = --is-stopped ] && [ ! -e \"$HOME/handover-killed\" ]; then\n touch \"$HOME/handover-killed\"\n kill -s KILL $PPID\nfi\nexec '{}' \"$@\"",
            real.display()
        ),
    )?;
    let systemd = working(&sync, "");
    let add = ["add", "/Movies", "~/Movies", "--yes"];
    let mut command = command(&sync, &systemd, &add)?;
    let output = command.spawn()?.wait_with_output()?;
    assert_eq!(output.status.signal(), Some(libc::SIGKILL));
    assert_eq!(sync.cli(&["status"])?, off(IDLE));
    assert_eq!(
        fs::read(sync.profile().join("owner.lock"))?.len(),
        32,
        "the interrupted handover saved Stop"
    );
    assert!(sync.services()?.is_empty());
    let started = with_systemd(&sync, &systemd, &["start"])?;
    assert_eq!(started.code, Some(0), "{started:?}");
    sync.settles("no service after the interrupted handover", 1)?;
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
    assert!(stop.err.is_empty(), "{stop:?}");
    let text = start.err;
    assert_eq!(text.matches("Warning: ").count(), 1, "{text}");
    assert!(text.contains(&*unit.to_string_lossy()), "{text}");
    assert!(text.contains("You have no permission."), "{text}");
    Ok(())
}

#[test]
fn a_unit_that_the_user_turned_off_is_not_called_installed() -> io::Result<()> {
    let sync = installed(36)?;
    let state = || state(&sync, "");
    with_systemd(&sync, "", &["autostart", "on"])?;
    assert_eq!(state()?, OFF_NOW);
    let wants = sync.home.path().join(WANTS);
    fs::create_dir(&wants)?;
    symlink("../unit", wants.join(format!("{LABEL}.service")))?;
    assert_eq!(state()?, ON);
    Ok(())
}

#[test]
fn a_start_at_login_that_was_turned_off_stays_off() -> io::Result<()> {
    let (sync, film) = signed_in(70, 10)?;
    let systemd = working(&sync, "");
    let cli = |args: &[&str]| with_systemd(&sync, &systemd, args);
    let calls = || fs::read_to_string(sync.root.join("active-calls"));
    assert_eq!(cli(&["add", "/Movies", "~/Movies", "--yes"])?.code, Some(0));
    let service = sync.services()?;
    let off_now = done(&format!(
        "The start at login is off. Sync goes on, but does not start again by itself.\n{ENDS}"
    ));
    for _ in 0..2 {
        assert_eq!(cli(&["autostart", "off"])?, off_now);
        assert_eq!(sync.services()?, service, "off ended Sync");
        assert!(!unit(&sync).exists());
    }
    // What a killed `add` leaves.
    fs::write(sync.profile().join("login.promised"), "")?;
    let runs = || -> io::Result<()> {
        assert!(!unit(&sync).exists(), "the start at login came back");
        assert_eq!(state(&sync, &systemd)?, OFF_NOW);
        assert_eq!(calls()?, "enable\n");
        Ok(())
    };
    assert_eq!(cli(&["start"])?.code, Some(0));
    runs()?;
    assert_eq!(cli(&["remove", "Movies", "--yes"])?.code, Some(0));
    let added = cli(&["add", "/Music", "~/Music", "--yes"])?;
    assert_eq!(added, done(&format!("{MUSIC}Downloading.\n{ENDS}")));
    runs()?;
    let config = sync.profile().join("config.toml");
    let local = sync.home.path().join("Again");
    let pair = format!(
        "\n[folders.{ACCOUNT}.pairs.Again]\nlocal = {local:?}\nremote = {}\nmode = 'download'\n",
        film - 1
    );
    fs::write(&config, fs::read_to_string(&config)? + &pair)?;
    assert_eq!(cli(&["apply", "--yes"])?.code, Some(0));
    runs()?;
    assert_eq!(cli(&["stop"])?, done(STOPPED));
    let off_now = done("The start at login is off.\n");
    assert_eq!(cli(&["autostart", "off"])?, off_now);
    assert_eq!(cli(&["start"])?.code, Some(0));
    runs()?;
    for _ in 0..2 {
        let on = cli(&["autostart", "on"])?;
        assert_eq!(on, done(&format!("{ON}\n{PLAN}")));
        assert_eq!(cli(&["autostart"])?, on);
        sync.settles("not one service", 1)?;
    }
    Ok(())
}

#[test]
fn turning_it_on_never_starts_a_sync_that_does_not_run() -> io::Result<()> {
    let sync = installed(71)?;
    let systemd = working(&sync, "");
    let cli = |args: &[&str]| with_systemd(&sync, &systemd, args);
    // Before Sync ever ran there is no profile.
    assert_eq!(
        cli(&["autostart", "off"])?,
        done("The start at login is off.\n")
    );
    assert!(sync.profile().join("login.off").exists());
    let idle = done(&format!("{ON} {IDLE}{PLAN}"));
    let stopped = done(&format!(
        "{ON} Sync is stopped, and stays off after a login too, until you run \"putio-sync start\".\n"
    ));
    for text in [idle, stopped] {
        assert_eq!(cli(&["autostart", "on"])?, text);
        assert_eq!(cli(&["autostart"])?, text);
        assert!(sync.services()?.is_empty(), "autostart on started Sync");
        assert!(!sync.root.join("active").exists());
        cli(&["start"])?;
        assert!(sync.root.join("active").exists(), "not through systemd");
        sync.settles("not one service", 1)?;
        fs::remove_file(sync.root.join("active"))?;
        assert_eq!(cli(&["stop"])?, done(STOPPED));
        sync.settles("a stopped service stays", 0)?;
    }
    Ok(())
}

#[test]
fn a_service_that_the_user_masked_stays_masked() -> io::Result<()> {
    let (sync, _) = signed_in(72, 10)?;
    let systemd = format!(" start) exit 1;;\n{}", working(&sync, ""));
    let cli = |args: &[&str]| with_systemd(&sync, &systemd, args);
    let unit = unit(&sync);
    fs::create_dir_all(unit.with_file_name(""))?;
    symlink("/dev/null", &unit)?;
    let why = format!(
        "You masked its service. To allow it again, run: systemctl --user unmask {LABEL}.service"
    );
    let on = cli(&["autostart", "on"])?;
    assert_eq!((on.code, on.err), (Some(1), format!("{why}\n")));
    let shown = format!("The start at login is off. {why}");
    for args in [
        &["start"][..],
        &["add", "/Movies", "~/Movies", "--yes"],
        &["stop"],
        &["start"],
        &["autostart", "off"],
    ] {
        let seen = cli(args)?;
        assert_eq!((seen.code, &*seen.err), (Some(0), ""), "{args:?}: {seen:?}");
        assert_eq!(fs::read_link(&unit)?, Path::new("/dev/null"), "{args:?}");
        assert_eq!(state(&sync, &systemd)?, shown, "{args:?}");
    }
    sync.settles("not one service", 1)
}

const HINT: &str = "Sync does not start at login. To turn it on, run: putio-sync autostart on\n";

/// `status` looks at files only, so a systemd that hangs cannot delay it.
#[test]
fn status_names_the_way_to_turn_it_on() -> io::Result<()> {
    let (sync, _) = signed_in(73, 10)?;
    let run = sync.home.path().join("run");
    fs::create_dir_all(run.join("systemd"))?;
    let hangs = " *) exec sleep 30;;";
    let status = |args: &[&str]| {
        let mut command = command(&sync, hangs, args)?;
        let start = Instant::now();
        let seen = answer(command.env("XDG_RUNTIME_DIR", &run).spawn()?)?;
        assert!(start.elapsed() < Duration::from_secs(5), "{seen:?}");
        assert_eq!((seen.code, &*seen.err), (Some(0), ""), "{seen:?}");
        Ok::<_, io::Error>(seen.out)
    };
    let hinted = || Ok::<_, io::Error>(status(&["status"])?.ends_with(HINT));
    let private = run.join("systemd/private");
    fs::write(&private, "")?;
    assert!(!hinted()?, "without a folder");
    let systemd = working(&sync, "exit 1;");
    let added = with_systemd(&sync, &systemd, &["add", "/Movies", "~/Movies", "--yes"])?;
    assert_eq!(added.code, Some(0), "{added:?}");
    assert!(hinted()?, "after an add that systemd refused");
    assert!(!status(&["status", "--json"])?.contains("login"));
    let profile = sync.profile().display().to_string();
    assert!(!status(&["--profile", &profile, "status"])?.contains(HINT));
    fs::remove_file(&private)?;
    assert!(!hinted()?, "without systemd");
    fs::write(&private, "")?;

    let systemd = working(&sync, "");
    let cli = |args: &[&str]| with_systemd(&sync, &systemd, args);
    assert_eq!(cli(&["autostart", "on"])?.code, Some(0));
    assert!(!hinted()?, "while it is on");
    fs::remove_dir_all(sync.home.path().join(WANTS))?;
    assert!(hinted()?, "after systemctl disable");
    assert_eq!(cli(&["autostart", "off"])?.code, Some(0));
    assert!(!hinted()?, "after autostart off");

    fs::remove_file(sync.profile().join("login.off"))?;
    sync.kill()?;
    assert!(
        command(&sync, "", &["start"])?
            .env(BUS, "unix:path=/own")
            .status()?
            .success()
    );
    wait("no folder", || Ok(status(&["status"])?.contains("Movies")))?;
    assert!(!hinted()?, "in another D-Bus session");
    Ok(())
}

#[test]
fn a_second_add_completes_a_handover_that_was_killed() -> io::Result<()> {
    let (sync, _) = signed_in(74, 10)?;
    let systemd = working(&sync, "");
    let kill = at(&systemd, "enable", "kill -s KILL $PPID; exit 1");
    let killed = with_systemd(&sync, &kill, &["add", "/Movies", "~/Movies", "--yes"])?;
    assert_eq!(killed.code, None, "{killed:?}");
    let added = with_systemd(&sync, &systemd, &["add", "/Music", "~/Music", "--yes"])?;
    assert_eq!(added, done(&format!("{MUSIC}Downloading.\n{ENDS}")));
    assert_eq!(state(&sync, &systemd)?, ON);
    sync.settles("not one service", 1)
}

#[test]
fn autostart_refuses_wrong_words_and_other_profiles() -> io::Result<()> {
    let sync = installed(75)?;
    let wrong = sync.cli(&["autostart", "maybe"])?;
    assert_eq!(wrong.code, Some(2), "{wrong:?}");
    assert!(wrong.err.contains("autostart [on|off]"), "{wrong:?}");
    for words in [
        &["autostart"][..],
        &["autostart", "on"],
        &["autostart", "off"],
    ] {
        let help = sync.cli(&[words, &["--help"]].concat())?;
        assert_eq!(help.code, Some(0), "{words:?}");
        assert!(help.out.contains("autostart [on|off]"), "{help:?}");
    }
    let other = sync.lab.local("other")?.display().to_string();
    fs::set_permissions(&other, fs::Permissions::from_mode(0o700))?;
    for words in [
        &["autostart"][..],
        &["autostart", "on"],
        &["autostart", "off"],
    ] {
        let seen = sync.cli(&[&["--profile", &*other], words].concat())?;
        let text = "Sync starts at login only without \"--profile\".\n";
        assert_eq!((seen.code, &*seen.err), (Some(2), text), "{words:?}");
    }
    Ok(())
}

/// Only this process has the token, so a Sync that systemd starts would be signed out.
#[test]
fn a_sync_with_a_piped_token_is_never_handed_over() -> io::Result<()> {
    let (sync, _) = signed_in(76, 10)?;
    sync.kill()?;
    let mut piped = sync.command("sync-daemon");
    piped.arg(sync.profile()).arg("--token-stdin");
    let mut piped = piped
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    let mut input = piped.stdin.take().ok_or(io::ErrorKind::BrokenPipe)?;
    input.write_all(sync.lab.cloud.token().as_bytes())?;
    drop(input);
    let run = sync.home.path().join("run");
    fs::create_dir_all(run.join("systemd"))?;
    fs::write(run.join("systemd/private"), "")?;
    let systemd = working(&sync, "");
    let cli = |args: &[&str]| {
        let mut command = command(&sync, &systemd, args)?;
        answer(command.env("XDG_RUNTIME_DIR", &run).spawn()?)
    };
    wait("not signed in", || {
        Ok(cli(&["status"])?.out.contains("Signed in"))
    })?;
    let service = sync.services()?;
    let why = "Sync cannot start at login by itself, because its sign-in came from standard input and is not saved. Sync can save one only with a keyring, such as GNOME Keyring. If you have one, run \"putio-sync stop\", \"putio-sync start\" and \"putio-sync login\". Then run \"putio-sync autostart on\".\n";
    let added = cli(&["add", "/Movies", "~/Movies", "--yes"])?;
    assert_eq!(added, done(&format!("{MOVIES}Downloading. {CLOSE}{why}")));
    assert!(!cli(&["status"])?.out.contains(HINT));
    let on = cli(&["autostart", "on"])?;
    assert_eq!((on.code, &*on.err), (Some(1), why), "{on:?}");
    fs::write(sync.profile().join("login.promised"), "")?;
    let started = cli(&["start"])?;
    assert_eq!(started, done(&format!("Sync is running. {CLOSE}{why}")));
    let added = cli(&["add", "/Music", "~/Music", "--yes"])?;
    assert_eq!(added, done(&format!("{MUSIC}Downloading. {CLOSE}{why}")));
    assert_eq!(sync.services()?, service, "systemd took over");
    assert!(!unit(&sync).exists());
    end(&service);
    piped.wait()?;
    Ok(())
}

#[test]
fn autostart_on_leaves_no_service_that_systemd_does_not_start() -> io::Result<()> {
    fallback("exit 0", false)
}

#[test]
fn a_choice_that_sync_cannot_save_changes_nothing() -> io::Result<()> {
    let sync = installed(78)?;
    sync.start()?;
    let systemd = working(&sync, "");
    let cli = |args: &[&str]| with_systemd(&sync, &systemd, args);
    assert_eq!(cli(&["autostart", "on"])?.code, Some(0));
    fs::create_dir(sync.profile().join("login.off"))?;
    let off = cli(&["autostart", "off"])?;
    assert_eq!((off.code, &*off.out), (Some(1), ""), "{off:?}");
    assert!(unit(&sync).exists(), "off without a saved choice");
    assert_eq!(state(&sync, &systemd)?, ON);
    Ok(())
}
