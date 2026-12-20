use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;

#[repr(C)]
struct VolumeInfo {
    length: u32,
    returned: libc::attribute_set_t,
    uuid: libc::uuid_t,
}

impl VolumeInfo {
    fn empty() -> Self {
        Self {
            length: 0,
            returned: libc::attribute_set_t {
                commonattr: 0,
                volattr: 0,
                dirattr: 0,
                fileattr: 0,
                forkattr: 0,
            },
            uuid: [0; 16],
        }
    }

    fn verified_uuid(self) -> io::Result<libc::uuid_t> {
        if self.length as usize != size_of::<Self>()
            || self.returned.commonattr & libc::ATTR_CMN_RETURNED_ATTRS == 0
            || self.returned.volattr & libc::ATTR_VOL_UUID == 0
            || self.uuid == [0; 16]
        {
            return Err(io::Error::other("Cannot verify the folder's volume UUID."));
        }
        Ok(self.uuid)
    }
}

pub(super) fn volume_uuid(dir: &File) -> io::Result<libc::uuid_t> {
    let mut request = libc::attrlist {
        bitmapcount: libc::ATTR_BIT_MAP_COUNT,
        reserved: 0,
        commonattr: libc::ATTR_CMN_RETURNED_ATTRS,
        volattr: libc::ATTR_VOL_INFO | libc::ATTR_VOL_UUID,
        dirattr: 0,
        fileattr: 0,
        forkattr: 0,
    };
    let mut info = VolumeInfo::empty();
    // SAFETY: dir stays open. Both C layouts live through the call. The kernel writes at
    // most the supplied buffer size, and all output fields accept every bit pattern.
    let result = unsafe {
        libc::fgetattrlist(
            dir.as_raw_fd(),
            (&raw mut request).cast(),
            (&raw mut info).cast(),
            size_of::<VolumeInfo>(),
            libc::FSOPT_REPORT_FULLSIZE,
        )
    };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    info.verified_uuid()
}

#[test]
fn require_the_complete_nonzero_volume_uuid() {
    let valid = || {
        let mut info = VolumeInfo::empty();
        info.length = 40;
        info.returned.commonattr = libc::ATTR_CMN_RETURNED_ATTRS;
        info.returned.volattr = libc::ATTR_VOL_UUID;
        info.uuid = [1; 16];
        info
    };
    assert_eq!(valid().verified_uuid().unwrap(), [1; 16]);
    let mut short = valid();
    short.length -= 1;
    assert!(short.verified_uuid().is_err());
    let mut missing = valid();
    missing.returned.volattr = 0;
    assert!(missing.verified_uuid().is_err());
    let mut nil = valid();
    nil.uuid = [0; 16];
    assert!(nil.verified_uuid().is_err());
}
