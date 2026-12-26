//! The mode, group and ACL of a downloaded file. A file is private while it downloads, so it gets
//! its access just before it gets its name.

use super::fetch::open_file;
use super::{Change, Operation, Profile, Receipt, stale};
use rustix::fs::{Gid, Mode, fchmod, fchown};
use std::fs::File;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::sync::OnceLock;

/// The umask of this process, without changing it for the other threads.
fn umask(profile: &File) -> io::Result<u32> {
    static UMASK: OnceLock<u32> = OnceLock::new();
    if let Some(mask) = UMASK.get() {
        return Ok(*mask);
    }
    let mask = read_umask(profile)?;
    Ok(*UMASK.get_or_init(|| mask))
}

#[cfg(target_os = "linux")]
fn read_umask(_: &File) -> io::Result<u32> {
    let status = std::fs::read_to_string("/proc/self/status")?;
    let mask = status.lines().find_map(|line| line.strip_prefix("Umask:"));
    let mask = mask.and_then(|mask| u32::from_str_radix(mask.trim(), 8).ok());
    mask.ok_or_else(|| io::ErrorKind::Unsupported.into())
}

/// macOS shows the umask only in the mode of a new file. A crash can leave an old one.
#[cfg(target_os = "macos")]
fn read_umask(profile: &File) -> io::Result<u32> {
    use rustix::fs::{AtFlags, OFlags, openat, unlinkat};
    let name = ".umask";
    if unlinkat(profile, name, AtFlags::empty()).is_err() {
        let _ = unlinkat(profile, name, AtFlags::REMOVEDIR);
    }
    let flags =
        OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
    let all = Mode::RWXU | Mode::RWXG | Mode::RWXO;
    let mode = File::from(openat(profile, name, flags, all)?)
        .metadata()?
        .mode();
    unlinkat(profile, name, AtFlags::empty())?;
    Ok(!mode & 0o777)
}

/// Without its group, a file gives the group of this user only what it gives everybody.
fn without_group(mode: u32) -> u32 {
    mode & (0o707 | (mode & 0o007) << 3)
}

#[cfg(target_os = "linux")]
mod acl {
    use super::File;
    use rustix::fs::{XattrFlags, fgetxattr, fremovexattr, fsetxattr};
    use rustix::io::{Errno, Result};

    const ACCESS: &str = "system.posix_acl_access";
    const DEFAULT: &str = "system.posix_acl_default";
    /// A version, then entries of a tag, permissions and an ID, all little-endian.
    const HEADER: usize = 4;
    const ENTRY: usize = 8;
    const OWNER: u8 = 0x01;
    const GROUP: u8 = 0x04;
    const OTHER: u8 = 0x20;

    /// `None` when there is no ACL, or the drive has none at all.
    fn found<T>(result: Result<T>) -> Result<Option<T>> {
        match result {
            Err(Errno::NODATA | Errno::OPNOTSUPP) => Ok(None),
            result => result.map(Some),
        }
    }

    fn read(file: &File, name: &str) -> Result<Option<Vec<u8>>> {
        let mut acl = vec![0; 4096];
        let Some(size) = found(fgetxattr(file, name, &mut acl[..]))? else {
            return Ok(None);
        };
        acl.truncate(size);
        if size <= HEADER || !(size - HEADER).is_multiple_of(ENTRY) {
            return Err(Errno::INVAL);
        }
        Ok(Some(acl))
    }

    /// Copy the ACL of the replaced file, or the one that the folder gives to new files. Return
    /// whether there is one. After an error, the mode alone could give more access than the ACL.
    pub fn copy(old: Option<&File>, dir: &File, to: &File, grouped: bool) -> Result<bool> {
        let acl = match old {
            Some(old) => read(old, ACCESS),
            None => read(dir, DEFAULT),
        }?;
        // The private folder can have passed on an ACL of its own.
        found(fremovexattr(to, ACCESS))?;
        let Some(mut acl) = acl else {
            return Ok(false);
        };
        let entries = acl[HEADER..].as_chunks::<ENTRY>().0;
        let other = entries.iter().find(|entry| entry[0] == OTHER);
        let other = other.map_or(0, |entry| entry[2]);
        for entry in acl[HEADER..].as_chunks_mut::<ENTRY>().0 {
            if old.is_none() {
                entry[2] &= 0o6;
            }
            match entry[0] {
                OWNER => entry[2] |= 0o4,
                GROUP if !grouped => entry[2] &= other,
                _ => (),
            }
        }
        fsetxattr(to, ACCESS, &acl, XattrFlags::empty()).map(|()| true)
    }
}

impl Profile {
    /// Give a checked file the access of the file that it replaces, or of any new file in its
    /// folder. A drive or a group can refuse a part of it. The file then arrives with less access.
    pub(super) fn give_access(
        &self,
        op: &Operation,
        scratch: &File,
        dir: &File,
        file: Receipt,
    ) -> io::Result<()> {
        let old = match op.change {
            Change::Create => None,
            Change::Replace(_) => Some(open_file(dir, &op.mapping.local)?),
            _ => return Ok(()),
        };
        let stage = open_file(scratch, &op.stage())?;
        let staged = stage.metadata()?;
        if staged.ino() != file.identity {
            return Err(stale());
        }
        let (mode, group) = if let Some(old) = &old {
            let old = old.metadata()?;
            (old.mode() & 0o777, old.gid())
        } else {
            let folder = dir.metadata()?;
            let inherits = cfg!(target_os = "macos") || folder.mode() & 0o2000 != 0;
            let own = || rustix::process::getegid().as_raw();
            let group = if inherits { folder.gid() } else { own() };
            let mask = umask(&self.journal.scratch(&self.root)?).unwrap_or(0o077);
            (0o666 & !mask, group)
        };
        let grouped =
            group == staged.gid() || fchown(&stage, None, Some(Gid::from_raw(group))).is_ok();
        #[cfg(target_os = "linux")]
        let copied = acl::copy(old.as_ref(), dir, &stage, grouped);
        #[cfg(target_os = "macos")]
        let copied = rustix::io::Result::Ok(false);
        if copied == Ok(false) {
            let mode = if grouped { mode } else { without_group(mode) };
            // Sync reads the file again later.
            let _ = fchmod(&stage, Mode::from_bits_truncate((mode | 0o400) as _));
        }
        self.seen.moved(scratch, &op.stage())
    }
}

#[cfg(target_os = "macos")]
#[test]
fn nothing_left_in_the_profile_changes_the_umask() -> io::Result<()> {
    use std::fs;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt, symlink};

    let dir = tempfile::tempdir()?;
    let (probe, target) = (dir.path().join(".umask"), dir.path().join("target"));
    let profile = File::open(dir.path())?;
    let mut options = File::options();
    options.write(true).create_new(true).mode(0o777);
    let normal = !options.open(&target)?.metadata()?.mode() & 0o777;
    fs::set_permissions(&target, fs::Permissions::from_mode(0o666))?;
    for left in ["nothing", "file", "link", "folder"] {
        match left {
            "file" => {
                fs::write(&probe, "")?;
                fs::set_permissions(&probe, fs::Permissions::from_mode(0o600))?;
            }
            "link" => symlink(&target, &probe)?,
            "folder" => fs::create_dir(&probe)?,
            _ => (),
        }
        assert_eq!(read_umask(&profile)?, normal, "{left}");
        assert!(fs::symlink_metadata(&probe).is_err(), "{left}");
        assert_eq!(target.metadata()?.mode() & 0o777, 0o666, "{left}");
    }
    Ok(())
}
