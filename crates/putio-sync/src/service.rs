//! The service of one profile. The service owns every decision.

use crate::failure::{Failure, reason};
use std::fs;
use std::io;
use std::os::unix::fs::FileTypeExt;
use std::path::{Path, PathBuf};
use sync_client::{Command, SOCKET, Snapshot, call, check_profile};

pub struct Service {
    profile: PathBuf,
}

/// No service took the connection.
fn unreached(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
    )
}

impl Service {
    pub fn new(profile: Option<PathBuf>) -> Result<Self, Failure> {
        let profile = profile.ok_or_else(|| {
            Failure::Usage("Name the folder of Sync: putio-sync --profile DIR COMMAND".into())
        })?;
        let service = Self { profile };
        match fs::symlink_metadata(&service.profile) {
            Err(error) => Err(service.unusable(&reason(&error))),
            Ok(_) => service.check().map(|()| service),
        }
    }

    pub fn profile(&self) -> &Path {
        &self.profile
    }

    fn unusable(&self, why: &str) -> Failure {
        let path = self.profile.display();
        Failure::Failed(format!("Sync cannot use the folder \"{path}\". {why}"))
    }

    fn check(&self) -> Result<(), Failure> {
        check_profile(&self.profile).map_err(|_| {
            let path = self.profile.display();
            self.unusable(&format!(
                "It must be a folder that is yours and that nobody else can open. Try: chmod 700 \"{path}\""
            ))
        })
    }

    fn explain(&self, error: io::Error) -> Failure {
        let socket = self.profile.join(SOCKET);
        if fs::symlink_metadata(&socket).is_ok_and(|meta| !meta.file_type().is_socket()) {
            return self.unusable(&format!(
                "Another file has the name \"{SOCKET}\" there. Move it away."
            ));
        }
        if error.kind() == io::ErrorKind::InvalidInput {
            return self.unusable("Its path is too long. Use a shorter one.");
        }
        if unreached(&error) {
            let path = self.profile.display();
            return Failure::NotRunning(format!(
                "Sync is not running. Start it with: sync-daemon \"{path}\""
            ));
        }
        error.into()
    }

    pub fn send(&self, command: Command) -> Result<Snapshot, Failure> {
        match call(&self.profile, command).map_err(|error| self.explain(error)) {
            Err(Failure::NotRunning(text)) => Err(Failure::Failed(text)),
            result => result,
        }
    }

    pub fn status(&self) -> Result<Snapshot, Failure> {
        call(&self.profile, Command::Snapshot).map_err(|error| self.explain(error))
    }
}
