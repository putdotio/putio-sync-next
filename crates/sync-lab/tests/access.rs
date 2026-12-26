//! Who can read a downloaded file. A file or folder that a shell creates with the same umask in the
//! same place shows what is normal there.
#![cfg(any(target_os = "macos", target_os = "linux"))]

use std::fs::{self, Permissions};
use std::io::{self, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt, chown};
use std::path::{Path, PathBuf};
use std::process::Command as Process;
use std::thread;
use std::time::{Duration, Instant};
use sync_client::Command;
use sync_lab::{ACCOUNT, Daemon, Lab, Library};

const DAEMON: &str = env!("CARGO_BIN_EXE_lab-daemon");
const HOUR: Duration = Duration::from_secs(3600);

fn shell(umask: u32, script: &str, path: &Path) -> io::Result<()> {
    let script = format!("umask {umask:03o}; {script}");
    let mut shell = Process::new("sh");
    let status = shell.arg("-c").arg(script).arg("sh").arg(path).status()?;
    assert!(status.success());
    Ok(())
}

/// Show this also when the test passes.
fn skipped(what: &str) -> io::Result<()> {
    writeln!(io::stderr(), "SKIPPED: {what}")
}

/// A group of this user that new files do not get by themselves. CI takes it away in some jobs.
fn second_group() -> io::Result<u32> {
    let ids = |flag| -> io::Result<Vec<u32>> {
        let output = Process::new("id").arg(flag).output()?.stdout;
        let text = String::from_utf8_lossy(&output);
        Ok(text.split_whitespace().flat_map(str::parse).collect())
    };
    let own = ids("-g")?;
    let other = ids("-G")?.into_iter().find(|group| !own.contains(group));
    if other.is_none() {
        skipped("the group checks, because this user has only one group")?;
    }
    Ok(other.unwrap_or(own[0]))
}

/// The permissions, the group and the ACL.
type Access = (u32, u32, Vec<u8>);

fn access(path: &Path) -> io::Result<Access> {
    let meta = fs::metadata(path)?;
    Ok((meta.mode() & 0o7777, meta.gid(), acl(path)))
}

#[cfg(target_os = "macos")]
fn acl(_: &Path) -> Vec<u8> {
    Vec::new()
}

/// What each entry allows after the mask.
#[cfg(target_os = "linux")]
fn acl(path: &Path) -> Vec<u8> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
    let mut acl = vec![0_u8; 4096];
    let name = c"system.posix_acl_access".as_ptr();
    // SAFETY: Both strings end with a zero byte, and the buffer has the given size.
    let size = unsafe { libc::getxattr(path.as_ptr(), name, acl.as_mut_ptr().cast(), acl.len()) };
    acl.truncate(usize::try_from(size).unwrap_or(0));
    let mask = acl.get(4..).and_then(|entries| {
        let mut entries = entries.as_chunks::<8>().0.iter();
        entries.find(|entry| entry[0] == 0x10).map(|entry| entry[2])
    });
    for entry in acl.iter_mut().skip(4).collect::<Vec<_>>().chunks_mut(8) {
        if matches!(*entry[0], 0x02 | 0x04 | 0x08) {
            *entry[2] &= mask.unwrap_or(7);
        }
    }
    acl
}

struct Case {
    lab: Lab,
    local: PathBuf,
    remote: u64,
    _tools: tempfile::TempDir,
}

impl Case {
    fn new(umask: u32, fill: impl FnOnce(&mut Library, u64)) -> io::Result<Self> {
        Self::through("", umask, fill)
    }

    /// Start the daemon through another program.
    fn through(
        program: &str,
        umask: u32,
        fill: impl FnOnce(&mut Library, u64),
    ) -> io::Result<Self> {
        let through = program;
        let mut library = Library::new(22);
        let remote = library.folder(0, "Films");
        fill(&mut library, remote);
        let tools = tempfile::tempdir()?;
        let program = tools.path().join("daemon");
        let script = format!("#!/bin/sh\numask {umask:03o}\nexec {through} '{DAEMON}' \"$@\"\n");
        fs::write(&program, script)?;
        fs::set_permissions(&program, Permissions::from_mode(0o700))?;
        let mut lab = Lab::new(program, library)?;
        lab.downloads = Some((1, HOUR));
        let local = lab.local("films")?;
        Ok(Self {
            lab,
            local,
            remote,
            _tools: tools,
        })
    }

    /// Share the folder with a group, as people do for a media server.
    fn share(&self, group: u32) -> io::Result<()> {
        chown(&self.local, None, Some(group))?;
        fs::set_permissions(&self.local, Permissions::from_mode(0o2775))
    }

    fn start(&self) -> io::Result<Daemon> {
        self.lab.headless(&self.lab.cloud.token())
    }

    fn pair(&self) -> io::Result<Daemon> {
        let daemon = self.start()?;
        daemon.pair("films", &self.local, self.remote)?;
        Ok(daemon)
    }

    fn check(&self, daemon: &Daemon) -> io::Result<()> {
        let (account, name) = (ACCOUNT, "films".into());
        daemon.call(Command::Retry { account, name }).map(drop)
    }

    /// Wait until every listed file is here.
    fn synced(&self) -> io::Result<()> {
        let listed = self.lab.cloud.library(|library| {
            let files = library.tree(self.remote).into_iter();
            let files = files.filter_map(|(path, id)| Some((path, library.bytes(id).ok()?)));
            files.collect::<Vec<_>>()
        });
        let here = || {
            let mut files = listed.iter();
            files.all(|(path, bytes)| {
                fs::read(self.local.join(path)).is_ok_and(|found| found == *bytes)
            })
        };
        let deadline = Instant::now() + Duration::from_secs(40);
        while !here() {
            assert!(Instant::now() < deadline, "not synced");
            thread::sleep(Duration::from_millis(10));
        }
        Ok(())
    }

    /// Wait until every arrival is recorded. A file that looks edited stays in the plan.
    fn recorded(&self, daemon: &Daemon) -> io::Result<()> {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let plan = daemon.settled_plan("films")?;
            if plan.is_empty() {
                return Ok(());
            }
            assert!(Instant::now() < deadline, "{plan:?}");
            thread::sleep(Duration::from_millis(20));
        }
    }

    /// Compare a file and a folder with new ones of a shell in the same place.
    fn normal(&self, umask: u32, file: &str, folder: &str) -> io::Result<()> {
        for (script, path) in [(": > \"$1\"", file), ("mkdir \"$1\"", folder)] {
            let path = self.local.join(path);
            let probe = path.with_file_name("probe");
            shell(umask, script, &probe)?;
            let wanted = access(&probe)?;
            let _ = fs::remove_file(&probe).or_else(|_| fs::remove_dir(&probe));
            assert_eq!(access(&path)?, wanted, "{umask:03o} {}", path.display());
        }
        Ok(())
    }
}

fn nested(library: &mut Library, remote: u64) {
    library.file(remote, "film.mkv", 70_000);
    let show = library.folder(remote, "Show");
    let season = library.folder(show, "Season");
    library.file(season, "one.mkv", 70_000);
    library.file(show, "two.mkv", 70_000);
}

#[test]
fn a_download_has_the_access_of_any_new_file_in_its_folder() -> io::Result<()> {
    for umask in [0o022, 0o002, 0o077] {
        for shared in [false, true] {
            let case = Case::new(umask, nested)?;
            if shared {
                case.share(second_group()?)?;
            }
            let _daemon = case.pair()?;
            case.synced()?;
            case.normal(umask, "film.mkv", "Show")?;
            case.normal(umask, "Show/two.mkv", "Show/Season")?;
            let private = |name| fs::metadata(case.lab.profile().join(name));
            assert_eq!(private("runtime.sqlite")?.mode() & 0o777, 0o600);
            assert_eq!(private("")?.mode() & 0o777, 0o700);
        }
    }
    Ok(())
}

/// The owner, more users, the group, the mask and everybody else.
#[cfg(target_os = "linux")]
fn set_acl(path: &Path, name: &std::ffi::CStr, users: u32, allows: [u8; 5]) -> io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let entry = |tag: u8, allows: u8, id: u32| {
        let id = id.to_le_bytes();
        [tag, 0, allows, 0, id[0], id[1], id[2], id[3]]
    };
    let [owner, user, group, mask, other] = allows;
    let mut acl = vec![2, 0, 0, 0];
    acl.extend(entry(0x01, owner, u32::MAX));
    acl.extend((0..users).flat_map(|index| entry(0x02, user, 12_345 + index)));
    for (tag, allows) in [(0x04, group), (0x10, mask), (0x20, other)] {
        acl.extend(entry(tag, allows, u32::MAX));
    }
    let path = std::ffi::CString::new(path.as_os_str().as_bytes())?;
    let (path, name) = (path.as_ptr(), name.as_ptr());
    // SAFETY: Both strings end with a zero byte, and the value has the given size.
    match unsafe { libc::setxattr(path, name, acl.as_ptr().cast(), acl.len(), 0) } {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

#[cfg(target_os = "linux")]
const DEFAULT: &std::ffi::CStr = c"system.posix_acl_default";

/// Sync cannot read an ACL of this size. In a user namespace, it cannot set one for a user that the
/// namespace does not know.
#[cfg(target_os = "linux")]
#[test]
fn a_download_stays_private_when_its_acl_cannot_be_copied() -> io::Result<()> {
    let namespace = "unshare -U --map-current-user";
    for (through, users) in [("", 600), (namespace, 1)] {
        let probe = Process::new("sh")
            .arg("-c")
            .arg(format!("{through} true"))
            .output()?;
        if !probe.status.success() {
            skipped("an ACL that cannot be set, because user namespaces are not allowed")?;
            continue;
        }
        let mut film = 0;
        let mut case = Case::through(through, 0o022, |library, remote| {
            film = library.file(remote, "film.mkv", 70_000);
        })?;
        // Other drives have no room for the large one.
        let memory = tempfile::tempdir_in("/dev/shm")?;
        if users > 1 {
            case.local = memory.path().join("films");
            fs::create_dir(&case.local)?;
        }
        let path = case.local.join("film.mkv");
        set_acl(&case.local, DEFAULT, users, [7, 7, 5, 7, 0])?;
        let daemon = case.pair()?;
        case.synced()?;
        assert_eq!(access(&path)?.0, 0o600, "new, {users} users");
        case.recorded(&daemon)?;
        set_acl(&path, c"system.posix_acl_access", users, [6, 6, 0, 6, 0])?;
        assert_eq!(access(&path)?.0, 0o660);
        let size = 80_000;
        case.lab
            .cloud
            .library(|library| library.overwrite(film, size))?;
        case.check(&daemon)?;
        case.synced()?;
        assert_eq!(access(&path)?.0, 0o600, "update, {users} users");
        case.recorded(&daemon)?;
    }
    Ok(())
}

/// The folder gives one more user access to new files, also below it.
#[cfg(target_os = "linux")]
#[test]
fn a_download_inherits_the_default_acl_of_its_folder() -> io::Result<()> {
    for umask in [0o022, 0o077] {
        let case = Case::new(umask, nested)?;
        set_acl(&case.local, DEFAULT, 1, [7, 7, 5, 7, 0])?;
        let _daemon = case.pair()?;
        case.synced()?;
        assert_ne!(access(&case.local.join("film.mkv"))?.2, Vec::<u8>::new());
        case.normal(umask, "film.mkv", "Show")?;
        case.normal(umask, "Show/two.mkv", "Show/Season")?;
    }
    Ok(())
}

#[test]
fn a_new_version_keeps_the_access_of_the_old_file() -> io::Result<()> {
    let group = second_group()?;
    let modes = [0o600, 0o640, 0o664, 0o444, 0o755];
    let mut ids = Vec::new();
    let case = Case::new(0o022, |library, remote| {
        ids = modes
            .iter()
            .map(|mode| library.file(remote, format!("{mode:o}.mkv"), 70_000))
            .collect();
    })?;
    let mine = case.local.join("mine.txt");
    fs::write(&mine, "mine")?;
    fs::set_permissions(&mine, Permissions::from_mode(0o604))?;
    let daemon = case.pair()?;
    case.synced()?;
    let path = |mode: &u32| case.local.join(format!("{mode:o}.mkv"));
    for mode in &modes {
        chown(path(mode), None, Some(group))?;
        fs::set_permissions(path(mode), Permissions::from_mode(*mode))?;
    }
    let own = (fs::metadata(&mine)?.ctime(), access(&mine)?);
    case.lab.cloud.library(|library| {
        for id in &ids {
            library.overwrite(*id, 80_000)?;
        }
        io::Result::Ok(())
    })?;
    case.check(&daemon)?;
    case.synced()?;
    for mode in &modes {
        assert_eq!(access(&path(mode))?, (*mode, group, Vec::new()));
    }
    assert_eq!((fs::metadata(&mine)?.ctime(), access(&mine)?), own);
    case.recorded(&daemon)?;
    Ok(())
}

/// Folders in this place get a group that the user is not in.
#[cfg(target_os = "macos")]
#[test]
fn a_download_arrives_without_the_group_of_its_folder() -> io::Result<()> {
    let shared = tempfile::tempdir_in("/private/tmp")?;
    let mut case = Case::new(0o002, nested)?;
    case.local = shared.path().to_owned();
    let _daemon = case.pair()?;
    case.synced()?;
    let (mode, group, _) = access(&case.local.join("film.mkv"))?;
    assert_ne!(group, fs::metadata(&case.local)?.gid());
    assert_eq!(mode, 0o644);
    Ok(())
}

fn stage(profile: &Path) -> Option<fs::Metadata> {
    let mut entries = fs::read_dir(profile).ok()?.flatten();
    let found = entries.find(|entry| entry.path().extension().is_some_and(|end| end == "stage"));
    found?.metadata().ok()
}

/// Kill the daemon at each side of the moment when a staged file gets its access. Until every byte
/// is there, only the user can read it.
#[test]
fn a_kill_around_the_change_of_access_changes_nothing() -> io::Result<()> {
    const SIZE: u64 = 300_000;
    let group = second_group()?;
    for updates in [false, true] {
        let mut film = 0;
        let case = Case::new(0o002, |library, remote| {
            film = library.file(remote, "film.mkv", SIZE);
        })?;
        case.share(group)?;
        let mut daemon = case.pair()?;
        case.synced()?;
        if updates {
            let film = case.local.join("film.mkv");
            fs::set_permissions(film, Permissions::from_mode(0o660))?;
        }
        let (mut before, mut after) = (0, 0);
        for round in 0..200 {
            let size = SIZE + round;
            let name = if updates {
                "film.mkv".into()
            } else {
                format!("{round}.mkv")
            };
            film = case.lab.cloud.library(|library| match updates {
                true => library.overwrite(film, size),
                false => Ok(library.file(case.remote, &name, size)),
            })?;
            case.check(&daemon)?;
            let deadline = Instant::now() + Duration::from_secs(40);
            let path = case.local.join(&name);
            let arrived = || fs::metadata(&path).is_ok_and(|found| found.len() == size);
            let wide = round % 4 != 0;
            while !arrived() {
                assert!(Instant::now() < deadline, "no new version");
                let Some(found) = stage(&case.lab.profile()) else {
                    continue;
                };
                let open = found.mode() & 0o077 != 0;
                assert!(!open || found.len() == size, "a part is not private");
                if found.len() == size && open == wide {
                    break;
                }
            }
            let process = daemon.id() as libc::pid_t;
            // SAFETY: This is our own child, and nobody has waited for it.
            unsafe { libc::kill(process, libc::SIGSTOP) };
            if let Some(found) = stage(&case.lab.profile()) {
                match found.mode() & 0o077 {
                    0 => before += 1,
                    _ => after += 1,
                }
            }
            daemon.kill()?;
            daemon = case.start()?;
            case.check(&daemon)?;
            case.synced()?;
            let mode = if updates { 0o660 } else { 0o664 };
            assert_eq!(access(&path)?, (mode, group, Vec::new()), "{round}");
            case.recorded(&daemon)?;
            if before >= 2 && after >= 2 {
                break;
            }
        }
        assert!(before >= 2 && after >= 2, "{before} before, {after} after");
    }
    Ok(())
}
