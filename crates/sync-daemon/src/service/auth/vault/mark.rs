//! A file in the profile that says the user signed out.

use super::Failure;
use std::fs::File;
use std::io;
use std::path::Path;

const NAME: &str = "signed-out";

fn stored(result: io::Result<()>) -> Result<(), Failure> {
    result.map_err(|_| Failure::Unavailable)
}

pub(super) fn is_set(profile: &Path) -> Result<bool, Failure> {
    profile
        .join(NAME)
        .try_exists()
        .map_err(|_| Failure::Unavailable)
}

/// Survives a crash as soon as it returns.
pub(super) fn set(profile: &Path) -> Result<(), Failure> {
    stored(
        File::create(profile.join(NAME))
            .and_then(|file| file.sync_all())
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
