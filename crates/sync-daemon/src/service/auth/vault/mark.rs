//! A file in the profile that says the user signed out, and whether the credential is gone.

use super::Failure;
use std::fs::File;
use std::io::{self, Write};
use std::path::Path;

const NAME: &str = "signed-out";
const GONE: &[u8] = b"removed";

fn stored(result: io::Result<()>) -> Result<(), Failure> {
    result.map_err(|_| Failure::Unavailable)
}

pub(super) fn read(profile: &Path) -> Result<Option<bool>, Failure> {
    match std::fs::read(profile.join(NAME)) {
        Ok(text) => Ok(Some(text == GONE)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(Failure::Unavailable),
    }
}

/// Survives a crash as soon as it returns.
pub(super) fn set(profile: &Path, gone: bool) -> Result<(), Failure> {
    let text = if gone { GONE } else { b"" };
    stored(
        File::create(profile.join(NAME))
            .and_then(|mut file| file.write_all(text).and_then(|()| file.sync_all()))
            .and_then(|()| File::open(profile)?.sync_all()),
    )
}

pub(super) fn clear(profile: &Path) -> Result<(), Failure> {
    stored(match std::fs::remove_file(profile.join(NAME)) {
        Ok(()) => File::open(profile).and_then(|dir| dir.sync_all()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    })
}
