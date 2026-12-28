use rustix::fs::{FsWord, fstatfs, fstatvfs};
use rustix::ioctl::{Getter, Opcode, ioctl, opcode};
use std::fs::File;
use std::io;
use std::mem::offset_of;
use std::os::fd::AsRawFd;
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;

/// A mount point can be a bind of another directory on the same filesystem.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(super) enum Mount {
    Directory,
    Tmpfs,
    Other,
    Unknown,
}

pub(super) fn mount(dir: &File) -> Mount {
    use rustix::fs::{StatxAttributes, StatxFlags, statx};
    let flags = super::AtFlags::EMPTY_PATH | super::AtFlags::STATX_DONT_SYNC;
    let Ok(stat) = statx(dir, "", flags, StatxFlags::empty()) else {
        return Mount::Unknown;
    };
    let root = StatxAttributes::MOUNT_ROOT;
    if !stat.stx_attributes_mask.contains(root) {
        return Mount::Unknown;
    }
    if !stat.stx_attributes.contains(root) {
        return Mount::Directory;
    }
    if fstatfs(dir).is_ok_and(|fs| fs.f_type == TMPFS) {
        Mount::Tmpfs
    } else {
        Mount::Other
    }
}

impl super::Root {
    /// Only a recreated tmpfs above both drives may change. Compare the mount
    /// points themselves: filesystem IDs alone miss a bind inside the tmpfs.
    pub(super) fn recreated_mount_folder(
        &self,
        saved: &Self,
        current: &super::Parents,
        at: usize,
    ) -> bool {
        let Some(prefix) = saved.mounts.get(..=at) else {
            return false;
        };
        if saved.mounts.len() != saved.parents.len()
            || prefix.contains(&Mount::Unknown)
            || current.mounts.get(..=at) != Some(prefix)
            || self.mounts.get(..=at) != Some(prefix)
            || self.parents.get(..=at) != Some(&current.ids[..=at])
            || prefix.iter().rev().find(|m| **m != Mount::Directory) != Some(&Mount::Tmpfs)
        {
            return false;
        }
        let old = saved.parents[at].volume();
        let now = current.ids[at].volume();
        old.is_some()
            && now.is_some()
            && old != now
            && saved.id.volume().is_some_and(|id| Some(id) != old)
            && self.id.volume().is_some_and(|id| Some(id) != now)
    }
}

const TMPFS: FsWord = 0x0102_1994;
const XFS: FsWord = 0x5846_5342;
const CIFS: FsWord = 0xFF53_4D42;
const SMB2: FsWord = 0xFE53_4D42;

/// `struct xfs_fsop_geom_v1`
#[repr(C)]
struct Geometry {
    _sizes: [u32; 8],
    _blocks: [u64; 4],
    uuid: [u8; 16],
    _rest: [u32; 7],
}

const GEOMETRY: Opcode = opcode::read::<Geometry>(b'X', 100);
const _: () = assert!(size_of::<Geometry>() == 112 && offset_of!(Geometry, uuid) == 64);

/// Why the drive of a folder has no known ID.
#[derive(Debug)]
pub(super) struct Unidentified {
    folder: PathBuf,
    cause: io::Error,
}

impl std::fmt::Display for Unidentified {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self { folder, cause } = self;
        let folder = folder.display();
        write!(
            f,
            "Sync cannot read the ID of the drive that holds {folder}: {cause}"
        )
    }
}

impl std::error::Error for Unidentified {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.cause)
    }
}

fn xfs_id(dir: &File) -> io::Result<u64> {
    // SAFETY: the kernel writes one `Geometry`, and its fields accept every bit pattern.
    let found = unsafe { ioctl(dir, Getter::<GEOMETRY, Geometry>::new()) };
    let found = found.map_err(|errno| {
        let cause = io::Error::from(errno);
        match std::fs::read_link(format!("/proc/self/fd/{}", dir.as_raw_fd())) {
            Ok(folder) => io::Error::new(cause.kind(), Unidentified { folder, cause }),
            Err(_) => cause,
        }
    })?;
    let uuid = u128::from_le_bytes(found.uuid);
    Ok(uuid as u64 ^ (uuid >> 64) as u64)
}

/// The part of `f_fsid` that stays the same, if this file system has one.
fn stable(kind: FsWord, id: u64) -> Option<u64> {
    let id = match kind {
        // The high half is the creation time of the share, and Samba can change it. The low half
        // is the first word of `f_fsid` on every platform: the serial number of the volume.
        CIFS | SMB2 => id & u64::from(u32::MAX),
        _ => id,
    };
    // NFS and FUSE have no ID.
    (id != 0).then_some(id)
}

#[cfg(test)]
thread_local! {
    static SHARE: std::cell::Cell<Option<(u64, FsWord, u64)>> = const { std::cell::Cell::new(None) };
}

fn filesystem(dir: &File) -> io::Result<(FsWord, u64)> {
    #[cfg(test)]
    if let Some((inode, kind, id)) = SHARE.get()
        && dir.metadata()?.ino() == inode
    {
        return Ok((kind, id));
    }
    let kind = fstatfs(dir)?.f_type;
    // XFS reports its device number as `f_fsid`.
    if kind == XFS {
        return Ok((kind, xfs_id(dir)?));
    }
    Ok((kind, fstatvfs(dir)?.f_fsid))
}

fn volume(dir: &File) -> io::Result<(u64, bool)> {
    let (kind, id) = filesystem(dir)?;
    if kind == XFS {
        return Ok((id, false));
    }
    match stable(kind, id) {
        Some(id) => Ok((id, matches!(kind, CIFS | SMB2))),
        None => Ok((dir.metadata()?.dev(), false)),
    }
}

pub(super) fn volume_id(dir: &File) -> io::Result<u64> {
    volume(dir).map(|(id, _)| id)
}

pub(super) fn identity(dir: &File) -> io::Result<(super::Identity, bool)> {
    let inode = dir.metadata()?.ino();
    let (volume, serial) = volume(dir)?;
    Ok((super::Identity { volume, inode }, serial))
}

#[test]
fn a_volume_has_the_id_of_its_file_system_and_not_its_device_number() -> io::Result<()> {
    let path = "/dev/shm";
    let output = std::process::Command::new("stat")
        .args(["-f", "-c", "%i", path])
        .output()?;
    let text = String::from_utf8(output.stdout).map_err(io::Error::other)?;
    let id = u64::from_str_radix(text.trim(), 16).map_err(io::Error::other)?;
    // `stat` prints the two halves in the other order.
    let id = id.rotate_left(32);
    let dir = File::open(path)?;
    assert_ne!(id, dir.metadata()?.dev());
    assert_eq!(super::volume(&dir)?, Some(id));
    Ok(())
}

#[test]
fn a_share_is_known_by_its_serial_number_only() {
    const EXT4: FsWord = 0xEF53;
    let (serial, created, later) = (0x89AB_CDEF, 0x0123_4567 << 32, 0xFEDC_BA98 << 32);
    for kind in [CIFS, SMB2] {
        assert_eq!(stable(kind, created | serial), Some(serial));
        assert_eq!(stable(kind, later | serial), Some(serial));
        assert_eq!(stable(kind, created), None);
    }
    assert_eq!(stable(EXT4, created | serial), Some(created | serial));
    assert_eq!(stable(EXT4, created), Some(created));
    assert_eq!(stable(EXT4, 0), None);
}

#[test]
fn an_unreadable_drive_id_names_the_folder() -> io::Result<()> {
    // Another file system does not know the request.
    let error = xfs_id(&File::open("/dev/shm")?).unwrap_err();
    let error = super::root_error(error);
    let text = error.to_string();
    assert!(
        text.starts_with("Sync cannot read the ID of the drive that holds /dev/shm: "),
        "{text}"
    );
    let cause = std::error::Error::source(&error).and_then(|cause| cause.downcast_ref());
    assert_eq!(
        cause.and_then(io::Error::raw_os_error),
        Some(rustix::io::Errno::NOTTY.raw_os_error())
    );
    Ok(())
}

#[test]
fn a_missing_child_requires_the_previewed_share_serial() -> io::Result<()> {
    use crate::folders::{Catalog, Entry, FileId};
    use crate::profile::Profile;
    use std::fs;

    let scratch = tempfile::tempdir()?;
    let base = scratch.path().canonicalize()?;
    let profile = base.join("profile");
    let share = base.join("share");
    fs::create_dir(&profile)?;
    fs::create_dir(&share)?;
    let meta = share.metadata()?;
    let serial = meta.dev();
    assert!((1..=u64::from(u32::MAX)).contains(&serial));
    let mounted = Some((meta.ino(), CIFS, serial));
    let unknown = Some((meta.ino(), SMB2, 9 << 32));
    let catalog = Catalog::new(
        7,
        [Entry {
            id: FileId::new(1),
            parent: FileId::ROOT,
            name: "Films".into(),
            directory: true,
            version: None,
        }],
    )?
    .with_complete_trees(&[FileId::ROOT])?;
    fs::write(profile.join("config.toml"), "download_limit_kib = 100\n")?;
    let mut p = Profile::open(&profile)?;
    let local = share.join("new/films");
    SHARE.set(mounted);
    let token = p.add(&catalog, 1, &local)?.token;
    SHARE.set(unknown);
    assert!(p.apply(&catalog, &token, |_| Ok(())).is_err());
    assert_eq!(fs::read_dir(&share)?.count(), 0);

    SHARE.set(mounted);
    let (planned, _) = super::Root::expect(&local, &profile)?;
    fs::create_dir(share.join("new"))?;
    SHARE.set(unknown);
    assert!(planned.create(&local, &profile, &[]).is_err());
    assert_eq!(fs::read_dir(share.join("new"))?.count(), 0);
    SHARE.set(mounted);
    planned.create(&local, &profile, &[])?;
    assert!(local.is_dir());
    SHARE.set(None);
    Ok(())
}

#[test]
fn a_verified_share_survives_an_unmount_and_a_binding_swap() -> io::Result<()> {
    use crate::folders::{Catalog, Entry, FileId};
    use crate::profile::Profile;
    use std::fs;

    let scratch = tempfile::tempdir()?;
    let base = scratch.path().canonicalize()?;
    let profile = base.join("profile");
    let films = base.join("films");
    let docs = base.join("docs");
    for dir in [&profile, &films, &docs] {
        fs::create_dir(dir)?;
    }
    let entries = [(1, "Films"), (2, "Docs")].map(|(id, name)| Entry {
        id: FileId::new(id),
        parent: FileId::ROOT,
        name: name.into(),
        directory: true,
        version: None,
    });
    let catalog = Catalog::new(7, entries)?.with_complete_trees(&[FileId::ROOT])?;
    let inode = fs::metadata(&films)?.ino();
    // A missing serial falls back to st_dev, even when that number matches the saved serial.
    let serial = fs::metadata(&films)?.dev();
    assert!((1..=u64::from(u32::MAX)).contains(&serial));
    SHARE.set(Some((inode, CIFS, serial)));
    let first = format!(
        "download_limit_kib = 100\n[folders.7.pairs.films]\nlocal = {films:?}\nremote = 1\nmode = 'download'\n"
    );
    let both =
        format!("{first}[folders.7.pairs.docs]\nlocal = {docs:?}\nremote = 2\nmode = 'download'\n");
    fs::write(profile.join("config.toml"), "download_limit_kib = 100\n")?;
    let mut p = Profile::open(&profile)?;
    let token = p.preview(&catalog, 1, first.clone())?.token.clone();
    SHARE.set(Some((inode, SMB2, 9 << 32)));
    assert!(p.apply(&catalog, &token, |_| Ok(())).is_err());
    assert!(!films.join(".putio-sync-root").try_exists()?);
    SHARE.set(Some((inode, CIFS, serial)));
    let token = p.preview(&catalog, 1, first)?.token.clone();
    p.apply(&catalog, &token, |_| Ok(()))?;
    drop(p);
    let db = profile.join("sync.db");
    let saved = fs::read_to_string(&db)?;
    let flag = "\"stable_serial\":true,";
    assert!(saved.contains(flag));
    let old = saved.replace(flag, "");
    fs::write(&db, &old)?;
    SHARE.set(None);
    let mut p = Profile::open(&profile)?;
    assert!(p.preview(&catalog, 2, both.clone()).is_err());
    SHARE.set(Some((inode, SMB2, (9 << 32) | serial)));
    let marker = films.join(".putio-sync-root");
    let contents = fs::read(&marker)?;
    fs::remove_file(&marker)?;
    assert!(p.folders(&catalog)?.1[0].unavailable.is_some());
    assert_eq!(fs::read_to_string(&db)?, old);
    fs::write(&marker, &contents)?;
    let pending = profile.join("config.pending");
    fs::write(&pending, "pending")?;
    assert!(p.folders(&catalog)?.1[0].unavailable.is_none());
    assert_eq!(fs::read_to_string(&db)?, old);
    fs::remove_file(pending)?;
    let blocked = profile.join("sync.db.new");
    fs::create_dir(&blocked)?;
    assert!(p.folders(&catalog)?.1[0].unavailable.is_none());
    assert_eq!(fs::read_to_string(&db)?, old);
    fs::remove_dir(blocked)?;
    SHARE.set(Some((inode, SMB2, 9 << 32)));
    assert!(p.folders(&catalog)?.1[0].unavailable.is_some());
    assert!(p.plan(&catalog, "films").is_err());
    drop(p);
    let mut p = Profile::open(&profile)?;
    SHARE.set(None);
    assert!(p.preview(&catalog, 2, both.clone()).is_err());
    let settings = p.folders(&catalog)?.0;
    drop(p);
    SHARE.set(Some((inode, SMB2, (9 << 32) | serial)));
    // The checkpoint is already visible when the directory sync fails.
    let mut record: serde_json::Value = serde_json::from_str(old.split_once('\0').unwrap().1)?;
    let bindings: crate::folders::Bindings = serde_json::from_value(record["bindings"].take())?;
    let statuses = bindings.status(&profile, &catalog, &settings, || {
        record["bindings"] = serde_json::to_value(&bindings)?;
        let temp = profile.join("sync.db.new");
        fs::write(&temp, format!("2\n\0{record}"))?;
        File::open(&temp)?.sync_all()?;
        fs::rename(temp, &db)?;
        Err(io::Error::other("directory sync failed"))
    });
    assert!(statuses[0].unavailable.is_none());
    SHARE.set(None);
    let known = bindings.root(7, "films").unwrap();
    assert!(!known.is_away(&films, &super::Root::replaced()));
    let visible = fs::read_to_string(&db)?;
    let record: serde_json::Value = serde_json::from_str(visible.split_once('\0').unwrap().1)?;
    let reopened: crate::folders::Bindings = serde_json::from_value(record["bindings"].clone())?;
    let failed = reopened.confirm_serials(|| Err(io::Error::other("directory sync failed")));
    assert!(failed.is_err());
    let known = reopened.root(7, "films").unwrap();
    assert!(!known.is_away(&films, &super::Root::replaced()));
    let mut p = Profile::open(&profile)?;
    p.preview(&catalog, 2, both.clone())?;
    SHARE.set(Some((inode, SMB2, 9 << 32)));
    assert!(p.folders(&catalog)?.1[0].unavailable.is_some());
    p.pause(&catalog, 2, "films", true)?;
    drop(p);
    let mut p = Profile::open(&profile)?;
    assert!(p.folders(&catalog)?.1[0].unavailable.is_some());
    SHARE.set(None);
    p.preview(&catalog, 3, both.clone())?;
    drop(p);
    fs::write(&db, &old)?;
    let mut p = Profile::open(&profile)?;
    SHARE.set(Some((inode, SMB2, (9 << 32) | serial)));
    let token = p.preview(&catalog, 2, both.clone())?.token.clone();
    assert!(p.folders(&catalog)?.1[0].unavailable.is_none());
    assert_eq!(fs::read_to_string(&db)?, saved);
    SHARE.set(None);
    p.apply(&catalog, &token, |_| Ok(()))?;
    drop(p);
    let mut p = Profile::open(&profile)?;
    let edit = both.replace(".docs]", ".more]");
    assert!(p.preview(&catalog, 3, edit.clone()).is_ok());
    SHARE.set(Some((inode, SMB2, 9 << 32)));
    assert!(p.preview(&catalog, 3, edit.clone()).is_err());
    let (_, statuses) = p.folders(&catalog)?;
    let films_status = statuses.iter().find(|s| s.name == "films").unwrap();
    assert!(films_status.unavailable.is_some());
    assert!(p.plan(&catalog, "films").is_err());
    drop(p);
    let mut p = Profile::open(&profile)?;
    assert!(p.preview(&catalog, 3, edit.clone()).is_err());
    SHARE.set(Some((inode, SMB2, serial)));
    assert!(p.preview(&catalog, 3, edit.clone()).is_ok());
    fs::remove_file(&marker)?;
    assert!(p.preview(&catalog, 3, edit).is_err());
    fs::write(&marker, &contents)?;
    let swapped = both
        .replace(".docs]", ".swap]")
        .replace(".films]", ".docs]")
        .replace(".swap]", ".films]");
    let token = p.preview(&catalog, 3, swapped)?.token.clone();
    p.apply(&catalog, &token, |_| Ok(()))?;
    let saved = fs::read_to_string(db)?;
    let checkpoint: serde_json::Value = serde_json::from_str(saved.split_once('\0').unwrap().1)?;
    let bindings = &checkpoint["bindings"]["7"];
    assert_eq!(bindings["docs"]["stable_serial"], true);
    assert!(bindings["films"].get("stable_serial").is_none());
    SHARE.set(None);
    Ok(())
}
