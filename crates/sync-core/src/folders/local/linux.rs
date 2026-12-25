use rustix::fs::{FsWord, fstatfs, fstatvfs};
use rustix::ioctl::{Getter, Opcode, ioctl, opcode};
use std::fs::File;
use std::io;
use std::mem::offset_of;
use std::os::fd::AsRawFd;
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;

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

pub(super) fn volume_id(dir: &File) -> io::Result<u64> {
    let kind = fstatfs(dir)?.f_type;
    // XFS reports its device number as `f_fsid`.
    if kind == XFS {
        return xfs_id(dir);
    }
    match stable(kind, fstatvfs(dir)?.f_fsid) {
        Some(id) => Ok(id),
        None => Ok(dir.metadata()?.dev()),
    }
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
