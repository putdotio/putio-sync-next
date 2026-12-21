use crate::capabilities::{DISK_MIB, output};
pub use crate::capabilities::{ROOT_REMEDY, WINDOWS_REMEDY, checkout_root, doctor};
pub use crate::capabilities::{require_clean_source, revision};
use serde_json::{Value, json};
use std::env::consts::{ARCH, OS};
use std::fs::{self, File, OpenOptions};
use std::io::{self, IsTerminal};
use std::net::{TcpListener, TcpStream};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::{OpenOptionsExt, symlink_file};
use std::os::windows::io::AsRawHandle;
use std::path::Path;
use std::process::Command;
use std::ptr::null_mut;
use std::time::Duration;
use windows_sys::Win32::Foundation::{
    ERROR_PRIVILEGE_NOT_HELD, ERROR_SHARING_VIOLATION, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_SHARE_READ, FindClose,
    FindFirstFileW, GetDiskFreeSpaceExW, GetVolumeInformationByHandleW, WIN32_FIND_DATAW,
};
use windows_sys::Win32::System::SystemServices::IO_REPARSE_TAG_MOUNT_POINT;

fn filesystem(root: &Path) -> io::Result<String> {
    let file = File::create_new(root.join("volume"))?;
    let mut name = [0u16; 261];
    let capacity = u32::try_from(name.len()).map_err(io::Error::other)?;
    // SAFETY: file owns the handle, name is writable for the supplied UTF-16 length.
    let ok = unsafe {
        GetVolumeInformationByHandleW(
            file.as_raw_handle(),
            null_mut(),
            0,
            null_mut(),
            null_mut(),
            null_mut(),
            name.as_mut_ptr(),
            capacity,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    let end = name
        .iter()
        .position(|&n| n == 0)
        .ok_or(io::ErrorKind::InvalidData)?;
    let filesystem = String::from_utf16(&name[..end]).map_err(io::Error::other)?;
    Ok(match filesystem.as_str() {
        "NTFS" | "ReFS" | "FAT" | "FAT32" | "exFAT" => filesystem,
        _ => "other".into(),
    })
}

fn disk(root: &Path) -> io::Result<bool> {
    let path: Vec<_> = root.as_os_str().encode_wide().chain([0]).collect();
    let mut available = 0;
    // SAFETY: path is NUL-terminated and available is writable for this call.
    let ok = unsafe { GetDiskFreeSpaceExW(path.as_ptr(), &mut available, null_mut(), null_mut()) };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(available >= DISK_MIB * 1024 * 1024)
}

fn file_symlink(root: &Path) -> io::Result<bool> {
    let target = root.join("target");
    let link = root.join("link");
    fs::write(&target, b"sample")?;
    symlink_file(&target, &link).inspect_err(|error| {
        if error.raw_os_error().and_then(|n| u32::try_from(n).ok())
            == Some(ERROR_PRIVILEGE_NOT_HELD)
        {
            eprintln!("Use Windows Developer Mode or a runner with file symlink privileges.");
        }
    })?;
    Ok(link.is_symlink() && fs::read(link)? == b"sample")
}

fn is_junction(path: &Path) -> io::Result<bool> {
    let name: Vec<_> = path.as_os_str().encode_wide().chain([0]).collect();
    let mut entry = WIN32_FIND_DATAW::default();
    // SAFETY: name is NUL-terminated and entry is writable for this call.
    let handle = unsafe { FindFirstFileW(name.as_ptr(), &mut entry) };
    if handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: FindFirstFileW returned a valid search handle owned by this call.
    if unsafe { FindClose(handle) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let required = FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT;
    Ok(entry.dwFileAttributes & required == required
        && entry.dwReserved0 == IO_REPARSE_TAG_MOUNT_POINT)
}

fn directory_junction(root: &Path) -> io::Result<bool> {
    let target = root.join("directory");
    let link = root.join("junction");
    fs::create_dir(&target)?;
    fs::write(target.join("sample"), b"keep")?;
    let windows = std::env::var_os("SystemRoot").ok_or(io::ErrorKind::NotFound)?;
    let result = Command::new(Path::new(&windows).join("System32").join("cmd.exe"))
        .current_dir(root)
        .args(["/d", "/c", "mklink", "/J", "junction", "directory"])
        .output()?;
    if !result.status.success() {
        let message = String::from_utf8_lossy(&result.stderr).to_ascii_lowercase();
        let reason = if message.contains("access is denied") || message.contains("privilege") {
            "permission"
        } else if message.contains("syntax") || message.contains("not recognized") {
            "command"
        } else if message.contains("cannot find") {
            "path"
        } else {
            "unknown"
        };
        eprintln!("mklink: {} ({reason})", result.status);
        return Err(io::Error::other("Cannot create a directory junction."));
    }
    let linked = is_junction(&link)? && fs::read(link.join("sample"))? == b"keep";
    fs::remove_dir(&link)?;
    Ok(linked && fs::read(target.join("sample"))? == b"keep")
}

fn rename_sharing(root: &Path, share: u32) -> io::Result<bool> {
    let from = root.join("from");
    let to = root.join("to");
    fs::write(&from, b"keep")?;
    let reader = OpenOptions::new()
        .read(true)
        .share_mode(share)
        .open(&from)?;
    let Err(error) = fs::rename(&from, &to) else {
        return Ok(false);
    };
    if error.raw_os_error().and_then(|n| u32::try_from(n).ok()) != Some(ERROR_SHARING_VIOLATION) {
        return Err(error);
    }
    if to.try_exists()? || fs::read(&from)? != b"keep" {
        return Ok(false);
    }
    drop(reader);
    let _shared = File::open(&from)?;
    fs::rename(&from, &to)?;
    Ok(!from.try_exists()? && fs::read(to)? == b"keep")
}

fn loopback() -> io::Result<()> {
    let listener = TcpListener::bind(("127.0.0.1", 0))?;
    TcpStream::connect_timeout(&listener.local_addr()?, Duration::from_secs(2))?;
    Ok(())
}

fn observed<T>(name: &str, result: io::Result<T>) -> Option<T> {
    result
        .inspect_err(|error| {
            eprintln!(
                "{name}: {:?} (Windows error {:?})",
                error.kind(),
                error.raw_os_error()
            );
        })
        .ok()
}

pub(crate) fn probe() -> io::Result<Value> {
    let dir = observed("scratch", tempfile::tempdir())
        .ok_or_else(|| io::Error::other("Use a writable temporary directory."))?;
    let root = dir.path().to_owned();
    let filesystem = observed("filesystem", filesystem(&root));
    let disk = observed("disk", disk(&root));
    let symlink = observed("file_symlink", file_symlink(&root)).unwrap_or(false);
    let junction = observed("directory_junction", directory_junction(&root)).unwrap_or(false);
    let sharing =
        observed("rename_sharing", rename_sharing(&root, FILE_SHARE_READ)).unwrap_or(false);
    let cleanup = observed("cleanup", dir.close().and_then(|()| root.try_exists())) == Some(false);
    Ok(json!({
        "os":OS, "arch":ARCH, "filesystem":filesystem, "disk":disk,
        "file_symlink":symlink, "directory_junction":junction,
        "rename_sharing":sharing, "cleanup":cleanup,
        "loopback":loopback().is_ok(), "interactive_terminal":io::stdin().is_terminal(),
        "pty":null, "unix_socket":null, "private_profile":null, "executable":null,
        "desktop_session_detected":null, "interactive_desktop":false,
        "volume_mount":false, "installed_client":false,
        "rustc":output(Command::new("rustc").arg("--version"))?,
        "cargo":output(Command::new("cargo").arg("--version"))?,
    }))
}

#[test]
#[ignore = "requires the hosted NTFS fixture and directory symlink privileges"]
fn ordinary_directories_and_directory_symlinks_are_not_junctions() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let target = dir.path().join("directory");
    fs::create_dir(&target)?;
    let link = dir.path().join("symlink");
    std::os::windows::fs::symlink_dir(&target, &link)?;
    assert!(!is_junction(&target)?);
    assert!(!is_junction(&link)?);
    dir.close()
}

#[test]
#[ignore = "requires the hosted NTFS fixture"]
fn delete_sharing_does_not_count_as_a_blocked_rename() -> io::Result<()> {
    use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_DELETE;
    let dir = tempfile::tempdir()?;
    assert!(!rename_sharing(
        dir.path(),
        FILE_SHARE_READ | FILE_SHARE_DELETE
    )?);
    assert_eq!(fs::read(dir.path().join("to"))?, b"keep");
    dir.close()
}
