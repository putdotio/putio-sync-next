use std::io;

/// Why a command did not succeed. Each kind has its own exit code.
#[derive(Debug, PartialEq, Eq)]
pub enum Failure {
    Failed(String),
    Usage(String),
    /// The answer of `status` and `problems` when no service runs.
    NotRunning(String),
}

impl Failure {
    pub fn code(&self) -> u8 {
        match self {
            Self::Failed(_) => 1,
            Self::Usage(_) => 2,
            Self::NotRunning(_) => 3,
        }
    }

    pub fn text(&self) -> &str {
        match self {
            Self::Failed(text) | Self::Usage(text) | Self::NotRunning(text) => text,
        }
    }
}

/// A message of the service or of this program. System errors need [`reason`] and a next step.
impl From<io::Error> for Failure {
    fn from(error: io::Error) -> Self {
        Self::Failed(match error.kind() {
            io::ErrorKind::Unsupported if sync_client::wire::newer(&error) => {
                "A newer version of Sync runs. Update putio-sync, then try again.".into()
            }
            io::ErrorKind::Unsupported => {
                "Another version of Sync still runs. Run \"putio-sync start\" to replace it.".into()
            }
            io::ErrorKind::TimedOut => {
                "Sync did not answer in time. Run \"putio-sync stop\", then \"putio-sync start\"."
                    .into()
            }
            io::ErrorKind::UnexpectedEof
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionRefused => {
                "Sync ended before it answered. Run \"putio-sync status\", then try again.".into()
            }
            _ => reason(&error),
        })
    }
}

pub fn reason(error: &io::Error) -> String {
    match (error.raw_os_error(), error.kind()) {
        (None, _) => error.to_string(),
        (_, io::ErrorKind::NotFound) => "It does not exist.".into(),
        (_, io::ErrorKind::PermissionDenied) => "You have no permission.".into(),
        (_, io::ErrorKind::StorageFull) => "The drive is full.".into(),
        (_, io::ErrorKind::ReadOnlyFilesystem) => "The drive is read-only.".into(),
        (_, io::ErrorKind::NotADirectory) => "It is not a folder.".into(),
        (_, io::ErrorKind::IsADirectory) => "It is a folder.".into(),
        _ => format!("The system says: {error}."),
    }
}

#[test]
fn a_service_that_is_gone_is_no_system_error() {
    let error = io::Error::from_raw_os_error(if cfg!(target_os = "macos") { 61 } else { 111 });
    assert_eq!(error.kind(), io::ErrorKind::ConnectionRefused);
    let failure = Failure::from(error);
    assert!(failure.text().starts_with("Sync ended"), "{failure:?}");
}
