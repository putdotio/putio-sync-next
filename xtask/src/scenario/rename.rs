use super::{ExitCode, Request, io};
use serde_json::{Value, json};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::Path;
use sync_core::filenames::{Directory, NameMap};
use sync_testkit::{fixture_file, runner};

#[cfg(unix)]
fn identity(file: &File) -> io::Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let info = file.metadata()?;
    Ok((info.dev(), info.ino()))
}

#[cfg(windows)]
fn identity(file: &File) -> io::Result<(u64, u64)> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
    };
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: file owns the handle and info is writable for this call.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((
        u64::from(info.dwVolumeSerialNumber),
        u64::from(info.nFileIndexHigh) << 32 | u64::from(info.nFileIndexLow),
    ))
}

fn directory() -> Directory {
    Directory {
        account: 7,
        pair: "media".into(),
        root_marker: "a".repeat(32),
        parent: 0,
    }
}

#[cfg(windows)]
fn denied_rename(source: &Path, target: &Path) -> io::Result<bool> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::{
        Foundation::ERROR_SHARING_VIOLATION, Storage::FileSystem::FILE_SHARE_READ,
    };
    let _reader = File::options()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .open(source)?;
    let denied = fs::rename(source, target)
        .err()
        .and_then(|e| e.raw_os_error());
    Ok(denied == i32::try_from(ERROR_SHARING_VIOLATION).ok() && !target.try_exists()?)
}

fn exercise(seed: u64, substitute: bool) -> io::Result<bool> {
    let scratch = tempfile::tempdir()?;
    let root = scratch.path();
    let saved = root.join("names.json");
    let source = root.join("original.mkv");
    let target = root.join("movie.mkv");
    let bytes = seed.to_be_bytes();
    let input = [(1, "movie.mkv")];
    let receipt = root.join("receipt.json");
    {
        let original = NameMap::new(directory())?
            .plan([(1, "original.mkv")], [], 255)
            .proposed;
        fs::write(&saved, original.checkpoint()?)?;
        fs::write(&source, bytes)?;
        fs::write(
            &receipt,
            serde_json::to_vec(&identity(&fixture_file(&source)?)?)?,
        )?;
        #[cfg(windows)]
        if !denied_rename(&source, &target)? || fs::read(&source)? != bytes {
            return Ok(false);
        }
        fs::rename(&source, &target)?;
        if substitute {
            fs::rename(&target, root.join("retained.mkv"))?;
            fs::write(&target, bytes)?;
        }
    }
    let expected: (u64, u64) = serde_json::from_slice(&fs::read(receipt)?)?;
    let checkpoint = fs::read(&saved)?;
    let old = NameMap::reopen(directory(), &checkpoint)?;
    let plan = old.plan(input, [], 255);
    if old.get(1).is_none_or(|m| m.local != "original.mkv")
        || plan.proposed.get(1).is_none_or(|m| m.local != "movie.mkv")
        || !plan.blocked.is_empty()
        || source.try_exists()?
    {
        return Ok(false);
    }
    let file = fixture_file(&target)?;
    let found = identity(&file)?;
    let mut actual = Vec::new();
    file.take(9).read_to_end(&mut actual)?;
    if actual != bytes {
        return Ok(false);
    }
    if expected.1 != 0 && found == expected {
        fs::write(&saved, plan.proposed.checkpoint()?)?;
    }
    let resumed = NameMap::reopen(directory(), &fs::read(&saved)?)?;
    let passed = if substitute {
        resumed == old && fs::read(root.join("retained.mkv"))? == bytes
    } else {
        resumed == plan.proposed && resumed.plan(input, [], 255) == plan
    };
    scratch.close()?;
    Ok(passed)
}

fn recipe(seed: u64, revision: &str) -> Value {
    json!({"version": 2, "scenario": "rename-recovery", "seed": seed, "revision": revision,
           "fault": "after-rename-before-checkpoint", "control": "same-bytes-different-file"})
}

fn execute(request: Request<'_>) -> io::Result<Value> {
    sync_testkit::api::reject_ambient_auth()?;
    if !runner::checkout_root() {
        return Err(io::Error::other(runner::ROOT_REMEDY));
    }
    if request.replay.is_some() || request.bundle.is_some() {
        runner::require_clean_source()?;
    }
    let revision = runner::revision()?;
    let seed = if let Some(path) = request.replay {
        let mut bytes = Vec::new();
        fixture_file(Path::new(path))?
            .take(1025)
            .read_to_end(&mut bytes)?;
        if bytes.len() > 1024 {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let input: Value = serde_json::from_slice(&bytes)?;
        let seed = input["seed"].as_u64().ok_or(io::ErrorKind::InvalidData)?;
        if input != recipe(seed, &revision) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        seed
    } else {
        request.seed.unwrap_or(42)
    };
    let recovered = exercise(seed, false)?;
    let refused = exercise(seed, true)?;
    let status = if recovered && refused {
        "passed"
    } else {
        "failed"
    };
    let input = recipe(seed, &revision);
    if let Some(path) = request.bundle {
        let mut file = File::create_new(path)?;
        writeln!(file, "{input}")?;
        file.sync_all()?;
    }
    Ok(
        json!({"version":2,"check":"runner","scenario":"rename-recovery","status":status,
        "input":input,"os":std::env::consts::OS,"arch":std::env::consts::ARCH,
        "checkpoint_recovered":recovered,"substitution_refused":refused,
        "client":"filename-map-fixture","delete_sharing_checked":cfg!(windows)}),
    )
}

pub(super) fn run(request: Request<'_>, json: bool) -> ExitCode {
    let (report, code) = match execute(request) {
        Ok(report) if report["status"] == "passed" => (report, ExitCode::SUCCESS),
        Ok(report) => (report, ExitCode::FAILURE),
        Err(error) => (
            json!({"version":2,"check":"runner","scenario":"rename-recovery","status":"blocked",
                   "reason":format!("{:?}", error.kind())}),
            ExitCode::from(3),
        ),
    };
    if json {
        println!("{report}");
    } else {
        println!("rename-recovery: {}", report["status"]);
    }
    code
}
