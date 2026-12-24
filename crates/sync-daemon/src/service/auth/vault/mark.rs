//! A file in the profile that says the user signed out, and whether the credential is gone.

use super::Failure;
use std::fs::File;
use std::io::{self, Read};
use std::path::Path;
use sync_core::profile::{open_regular, replace};

const NAME: &str = "signed-out";
const GONE: &str = "removed";

fn stored(result: io::Result<()>) -> Result<(), Failure> {
    result.map_err(|_| Failure::Unavailable)
}

pub(super) fn read(profile: &Path) -> Result<Option<bool>, Failure> {
    let read = |file: File| {
        let mut text = Vec::new();
        file.take(GONE.len() as u64 + 1).read_to_end(&mut text)?;
        Ok(text)
    };
    match open_regular(&profile.join(NAME)).and_then(read) {
        Ok(text) => Ok(Some(text == GONE.as_bytes())),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(Failure::Unavailable),
    }
}

/// Survives a crash as soon as it returns.
pub(super) fn set(profile: &Path, gone: bool) -> Result<(), Failure> {
    stored(replace(profile, NAME, if gone { GONE } else { "" }))
}

pub(super) fn clear(profile: &Path) -> Result<(), Failure> {
    stored(match std::fs::remove_file(profile.join(NAME)) {
        Ok(()) => File::open(profile).and_then(|dir| dir.sync_all()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    })
}
