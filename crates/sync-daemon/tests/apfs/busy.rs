use super::images;
use nix::libc;
use std::collections::BTreeSet;
use std::ffi::CString;
use std::fs::{self, File};
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

unsafe extern "C" {
    fn proc_listpidspath(
        kind: u32,
        info: u32,
        path: *const libc::c_char,
        flags: u32,
        buffer: *mut libc::c_void,
        size: i32,
    ) -> i32;
}

fn category(command: &[u8]) -> &'static str {
    match command {
        b"sync-daemon" => "sync-daemon",
        b"mds" | b"mds_stores" | b"mdworker" | b"mdworker_shared" => "spotlight",
        b"fseventsd" => "fseventsd",
        b"Finder" => "finder",
        b"diskarbitrationd" | b"diskimages-helper" | b"diskimagesiod" => "disk-services",
        b"" => "unavailable",
        _ => "other",
    }
}

fn holders(mount: &Path) -> io::Result<BTreeSet<&'static str>> {
    const PROC_ALL_PIDS: u32 = 1;
    const PATH_IS_VOLUME: u32 = 1;
    const EXCLUDE_EVTONLY: u32 = 2;
    let path = CString::new(mount.as_os_str().as_encoded_bytes())?;
    let mut pids = [0i32; 64];
    // SAFETY: the path is NUL terminated and the buffer length is in bytes.
    let bytes = unsafe {
        proc_listpidspath(
            PROC_ALL_PIDS,
            0,
            path.as_ptr(),
            PATH_IS_VOLUME | EXCLUDE_EVTONLY,
            pids.as_mut_ptr().cast(),
            size_of_val(&pids).try_into().map_err(io::Error::other)?,
        )
    };
    let bytes = usize::try_from(bytes).map_err(|_| io::Error::last_os_error())?;
    if bytes > size_of_val(&pids) || !bytes.is_multiple_of(size_of::<i32>()) {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut seen = BTreeSet::new();
    if bytes == size_of_val(&pids) {
        seen.insert("truncated");
    }
    for &pid in &pids[..bytes / size_of::<i32>()] {
        if pid == nix::unistd::getpid().as_raw() {
            seen.insert("harness");
        } else {
            let mut name = [0u8; 64];
            // SAFETY: proc_name writes at most the supplied buffer length.
            let length = unsafe {
                libc::proc_name(
                    pid,
                    name.as_mut_ptr().cast(),
                    name.len().try_into().map_err(io::Error::other)?,
                )
            };
            let end = usize::try_from(length).unwrap_or_default();
            seen.insert(category(name.get(..end).unwrap_or_default()));
        }
    }
    Ok(seen)
}

fn mounted(root: &Path) -> io::Result<Option<u64>> {
    let path = root.join("drive");
    match path.symlink_metadata() {
        Ok(meta) if meta.is_dir() => {
            Ok((meta.dev() != root.metadata()?.dev()).then_some(meta.dev()))
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        _ => Err(io::ErrorKind::InvalidData.into()),
    }
}

pub(super) struct Observation(Option<u64>);

pub(super) fn observe(root: &Path) -> Observation {
    let expected = fs::read_to_string(root.join("overwrite.volume"))
        .ok()
        .and_then(|value| value.parse::<u64>().ok());
    let device = mounted(root)
        .ok()
        .flatten()
        .filter(|&dev| Some(dev) == expected);
    let released =
        File::open(root.join("profile/owner.lock")).is_ok_and(|lock| lock.try_lock().is_ok());
    eprintln!("APFS overwrite before-detach profile_released={released}");
    if device.is_some() {
        report(root, "overwrite", "before-detach");
    } else {
        eprintln!("APFS overwrite before-detach holder_probe=unverified-volume");
    }
    Observation(device)
}

fn report(root: &Path, case: &str, phase: &str) {
    match holders(&root.join("drive")) {
        Ok(visible) => eprintln!("APFS {case} {phase} visible_holders={visible:?}"),
        Err(e) => eprintln!("APFS {case} {phase} holder_probe={:?}", e.kind()),
    }
}

pub(super) fn restart(root: &Path, expected: u64, phase: &str) {
    match mounted(root) {
        Ok(Some(device)) if device == expected => report(root, "restart", phase),
        Ok(Some(_)) => eprintln!("APFS restart {phase} volume=changed"),
        Ok(None) => eprintln!("APFS restart {phase} volume=unmounted"),
        Err(error) => eprintln!("APFS restart {phase} holder_probe={:?}", error.kind()),
    }
}

impl Observation {
    pub(super) fn after_failure(self, root: &Path) {
        let volume = match mounted(root) {
            Ok(None) => "unmounted",
            Ok(Some(id)) if self.0 == Some(id) => {
                report(root, "overwrite", "after-failure");
                "mounted"
            }
            Ok(Some(_)) => "changed",
            Err(_) => "unknown",
        };
        let image = match images::other_attached(root) {
            Ok(true) => "attached",
            Ok(false) => "absent",
            Err(_) => "unknown",
        };
        eprintln!("APFS overwrite after-failure volume={volume} image={image}");
    }
}

pub(super) fn check_probe(file: &Path) -> io::Result<()> {
    let root = std::env::current_dir()?;
    let mount = root.join("drive");
    if mounted(&root)? != Some(file.metadata()?.dev()) {
        return Err(io::Error::other("Expected a disposable APFS volume"));
    }
    let held = File::open(file)?;
    assert!(holders(&mount)?.contains("harness"));
    drop(held);
    assert!(!holders(&mount)?.contains("harness"));
    eprintln!("APFS holder-control open=detected closed=released");
    Ok(())
}

#[test]
fn unknown_process_names_are_never_reported() {
    assert_eq!(category(b"mdworker_shared"), "spotlight");
    assert_eq!(category(b"sync-daemon"), "sync-daemon");
    assert_eq!(category(b"untrusted\nname"), "other");
    assert_eq!(category(b""), "unavailable");
}
