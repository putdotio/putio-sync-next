use rustix::fs::{FsWord, fstatfs, fstatvfs};
use rustix::ioctl::{Getter, Opcode, ioctl, opcode};
use std::fs::File;
use std::io;
use std::mem::offset_of;
use std::os::unix::fs::MetadataExt;

const XFS: FsWord = 0x5846_5342;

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

pub(super) fn volume_id(dir: &File) -> io::Result<u64> {
    // XFS reports its device number as `f_fsid`.
    if fstatfs(dir)?.f_type == XFS {
        // SAFETY: the kernel writes one `Geometry`, and its fields accept every bit pattern.
        let found = unsafe { ioctl(dir, Getter::<GEOMETRY, Geometry>::new())? };
        let uuid = u128::from_le_bytes(found.uuid);
        return Ok(uuid as u64 ^ (uuid >> 64) as u64);
    }
    match fstatvfs(dir)?.f_fsid {
        // NFS and FUSE have no ID.
        0 => Ok(dir.metadata()?.dev()),
        id => Ok(id),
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
