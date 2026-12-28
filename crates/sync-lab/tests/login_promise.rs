#![cfg(target_os = "linux")]

use std::fs;
use std::io;
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, OpenOptionsExt, PermissionsExt};
use std::process::{Child, Command};
use std::time::{Duration, Instant};
use sync_lab::Library;
use sync_lab::installed::{Answer, Installed, answer};

fn installed() -> io::Result<Installed> {
    let sync = Installed::new(
        env!("CARGO_BIN_EXE_lab-cli"),
        env!("CARGO_BIN_EXE_lab-daemon"),
        Library::new(410),
    )?;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(sync.profile())?;
    for tool in ["systemctl", "loginctl"] {
        let path = sync.root.join(tool);
        fs::write(&path, "#!/bin/sh\nexit 0\n")?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o755))?;
    }
    Ok(sync)
}

fn change(sync: &Installed, choice: &str) -> io::Result<Child> {
    sync.command("putio-sync")
        .env("PATH", &sync.root)
        .args(["autostart", choice])
        .spawn()
}

fn finish(mut child: Child) -> io::Result<Answer> {
    let deadline = Instant::now() + Duration::from_secs(5);
    while child.try_wait()?.is_none() {
        if Instant::now() >= deadline {
            child.kill()?;
            child.wait()?;
            panic!("autostart blocked");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    answer(child)
}

#[test]
fn a_promise_fifo_never_blocks_or_counts_as_a_saved_choice() -> io::Result<()> {
    for reader in [false, true] {
        let sync = installed()?;
        let promise = sync.profile().join("login.promised");
        let off = sync.profile().join("login.off");
        fs::write(&off, "off")?;
        assert!(Command::new("mkfifo").arg(&promise).status()?.success());
        let _reader = reader
            .then(|| {
                fs::File::options()
                    .read(true)
                    .custom_flags(libc::O_NONBLOCK)
                    .open(&promise)
            })
            .transpose()?;
        let result = finish(change(&sync, "on")?)?;
        assert_eq!(result.code, Some(1), "{result:?}");
        assert!(result.err.contains("cannot use the folder"), "{result:?}");
        assert!(promise.symlink_metadata()?.file_type().is_fifo());
        assert_eq!(fs::read_to_string(off)?, "off");
    }
    Ok(())
}

#[test]
fn a_waiting_login_change_cannot_edit_a_replacement_profile() -> io::Result<()> {
    for choice in ["on", "off"] {
        let sync = installed()?;
        let profile = sync.profile();
        let path = profile.join("login.lock");
        let lock = fs::File::create(&path)?;
        lock.lock()?;
        let mut child = change(&sync, choice)?;
        let descriptors = format!("/proc/{}/fd", child.id());
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if fs::read_dir(&descriptors)?
                .flatten()
                .any(|fd| fs::read_link(fd.path()).ok().as_ref() == Some(&path))
            {
                break;
            }
            if child.try_wait()?.is_some() || Instant::now() >= deadline {
                drop(lock);
                panic!("did not open login.lock: {:?}", finish(child)?);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let moved = profile.with_file_name("original");
        fs::rename(&profile, &moved)?;
        fs::DirBuilder::new().mode(0o700).create(&profile)?;
        for name in ["login.promised", "login.off"] {
            fs::write(profile.join(name), "replacement sentinel")?;
        }
        drop(lock);
        let result = finish(child)?;
        for name in ["login.promised", "login.off"] {
            assert_eq!(
                fs::read_to_string(profile.join(name)).as_deref().ok(),
                Some("replacement sentinel"),
                "{choice}: {name} changed"
            );
            assert!(!moved.join(name).try_exists()?);
        }
        assert!(!profile.join("login.lock").try_exists()?);
        assert_eq!(result.code, Some(1), "{result:?}");
        assert!(result.err.contains("profile changed"), "{result:?}");
    }
    Ok(())
}
