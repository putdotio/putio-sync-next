#![cfg(any(target_os = "macos", target_os = "linux", windows))]

use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::time::SystemTime;

mod answer;
#[cfg(all(windows, feature = "fixture-pipe"))]
pub mod pipe;
pub mod wire;
pub use answer::{Addition, Amount, Answer, Changed, Found, Refusal, Removal, Review, Skipped};

/// How the error starts when a preview no longer fits.
pub const EXPIRED: &str = "Preview expired.";
/// In the reason of a command that can work once a folder opens.
pub const NOT_OPEN: &str = "does not open yet.";
/// An explicit opt-out takes precedence over an earlier offer.
pub const LOGIN_OFF: &str = "login.off";
/// A confirmed start at login whose handover has not finished.
pub const LOGIN_PROMISED: &str = "login.promised";
/// Stopped status is also available without a verified account.
pub const MOVE_PENDING: &str =
    "A file move may still finish. Sync keeps both names reserved until it verifies the result.";
pub const MOVE_UNKNOWN: &str = "Sync could not check for unfinished file moves.";
#[cfg(unix)]
pub use unix::{
    Ending, LOG, LaunchGuard, LaunchGuardFile, LaunchPin, NO_PIDFD_OPEN, NO_PIDFD_SIGNAL,
    OLD_KERNEL, OWNED, PATIENCE, Peer, REFUSED, Responder, SIGNAL_FAILURE, SIGNAL_GONE, SOCKET,
    STOPPED, Told, UNUSED, call, call_or_end, call_with_progress, check_profile, clear_launch,
    clear_launch_file, clear_stale_launch, clear_stale_launch_file, guard_launch, launch_file,
    launch_pin, process, received, request, respond,
};

#[test]
fn clearing_a_folder_limit_requires_explicit_null() {
    let mut request = serde_json::json!({
        "SetFolderLimit": {"account":7, "revision":2, "name":"Films"}
    });
    assert!(serde_json::from_value::<Command>(request.clone()).is_err());
    request["SetFolderLimit"]["kib"] = serde_json::Value::Null;
    assert!(matches!(
        serde_json::from_value(request),
        Ok(Command::SetFolderLimit { kib: None, .. })
    ));
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub enum Command {
    Snapshot,
    /// Cancel only the scheduled version shown in Activity.
    CancelDownload {
        account: u64,
        revision: u64,
        name: String,
        token: String,
    },
    Stop,
    Start,
    /// Stop and end the service. The connection closes when its process has ended.
    End,
    RescanLocal {
        account: u64,
        revision: u64,
        name: String,
    },
    PrepareLocal {
        account: u64,
        revision: u64,
        name: String,
        remote: u64,
        request: String,
    },
    Operation {
        account: u64,
        request: String,
        step: Step,
    },
    Login,
    Check {
        ticket: String,
    },
    Restore,
    Logout,
    SetLimit {
        revision: u64,
        kib: u32,
    },
    /// None removes only this folder's override.
    SetFolderLimit {
        account: u64,
        revision: u64,
        name: String,
        // Only explicit null resets the cap. Reject incomplete requests.
        #[serde(deserialize_with = "Option::deserialize")]
        kib: Option<u32>,
    },
    Folders,
    Plan {
        account: u64,
        name: String,
    },
    Browse {
        account: u64,
        parent: u64,
        after: Option<u64>,
    },
    Preview {
        account: u64,
        revision: u64,
        config: String,
    },
    /// Find a put.io folder by its path from the root.
    Find {
        path: String,
    },
    /// Preview a new download-only folder pair. A missing local folder is not an error.
    Add {
        account: u64,
        remote: u64,
        local: PathBuf,
    },
    /// Preview the end of a folder pair. This and its `Apply` work without put.io. Without an
    /// account, the name must be the only one.
    Remove {
        account: Option<u64>,
        name: String,
    },
    /// Preview the folder changes that the user wrote in the settings file.
    Review,
    /// Write the last settings back to a missing file. This needs no put.io.
    WriteBack,
    More {
        token: String,
        after: u64,
    },
    Apply {
        token: String,
    },
    /// Apply the confirmed first add and remember login consent before replying.
    ApplyWithLogin {
        token: String,
    },
    Pause {
        account: u64,
        revision: u64,
        name: String,
        paused: bool,
    },
    /// List what holds files back in the folder pairs. `More` returns the next pages.
    Problems {
        account: u64,
    },
    /// Try the downloads again that failed too often.
    Retry {
        account: u64,
        name: String,
    },
    /// Restore one deleted file or cancelled update, or all of them in one folder.
    RestoreDeleted {
        account: u64,
        name: String,
        remote: u64,
    },
    /// Restore exactly one file from a reviewed plan. Older daemons must reject
    /// this request rather than interpret the ID as a folder to restore.
    RestoreFile {
        account: u64,
        name: String,
        remote: u64,
        token: String,
    },
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub enum Step {
    Inspect,
    Stage,
    Verify,
    Commit,
    Retry,
    Cancel,
    Rollback,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub enum Outcome {
    Intent,
    Allocated,
    Staged,
    Verified,
    Ambiguous,
    RollingBack,
    RolledBack,
    Committed,
    Recovered,
    RemovedLocally,
    Cancelled,
    CleanupPending,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct Operation {
    pub request: String,
    pub pair: String,
    pub remote: u64,
    pub local: String,
    pub outcome: Outcome,
    pub retry: Option<Retry>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct Retry {
    pub attempts: u8,
    pub after: SystemTime,
    pub message: String,
}

#[derive(Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct DeviceLink {
    pub ticket: String,
    pub code: String,
}

impl std::fmt::Debug for DeviceLink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("DeviceLink [redacted]")
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct Snapshot {
    pub cursor: u64,
    pub stopped: bool,
    pub operation: Option<Operation>,
    pub account: Option<u64>,
    /// The name of the signed-in put.io user, once put.io sent it.
    pub user: Option<String>,
    pub link: Option<DeviceLink>,
    pub revision: u64,
    pub download_limit_kib: u32,
    /// One line for a person. The first problem is in it if nothing else is more urgent.
    pub warning: Option<String>,
    /// The part of the warning that neither a problem nor the state of a folder says.
    pub notice: Option<String>,
    /// How many entries the list of problems has.
    pub problems: u64,
    pub folders: Option<Folders>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer: Option<Answer>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct Folders {
    pub account: u64,
    /// A sample of scheduled downloads, followed by recent completions.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub activity: Vec<ActivityFile>,
    pub choices: Vec<(u64, PathBuf)>,
    pub next: Option<(u64, u64)>,
    pub exclude: Vec<String>,
    pub pairs: Vec<Pair>,
    pub preview: Option<Preview>,
    pub plan: Option<Plan>,
    pub problems: Option<Problems>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct ActivityFile {
    /// Opaque, scoped to this running request or queue entry. Older services omit it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cancel: Option<String>,
    pub pair: String,
    /// Relative to the local folder of this pair.
    pub path: PathBuf,
    pub state: ActivityState,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub enum ActivityState {
    Downloading { received: u64, total: u64 },
    Waiting { total: u64 },
    Downloaded,
}

#[test]
fn activity_is_optional_on_the_wire() {
    let old = serde_json::json!({
        "account": 7, "choices": [], "next": null, "exclude": [], "pairs": [],
        "preview": null, "plan": null, "problems": null
    });
    let mut folders: Folders = serde_json::from_value(old.clone()).unwrap();
    assert_eq!(serde_json::to_value(&folders).unwrap(), old);
    folders.activity.push(ActivityFile {
        cancel: None,
        pair: "films".into(),
        path: "new/film".into(),
        state: ActivityState::Downloading {
            received: 1,
            total: 2,
        },
    });
    let value = serde_json::to_value(&folders).unwrap();
    assert_eq!(serde_json::from_value::<Folders>(value).unwrap(), folders);
}

/// One page of the list of problems, as it was when the client asked for it.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct Problems {
    pub token: String,
    pub total: u64,
    pub items: Vec<Problem>,
    pub next: Option<u64>,
}

/// One cause that holds files back.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct Problem {
    /// `None` when it concerns every folder pair.
    pub pair: Option<String>,
    /// Below the paired folder. The first file when one cause holds back many.
    pub path: Option<PathBuf>,
    pub remote: Option<u64>,
    pub reason: Reason,
    /// How many put.io files wait behind it, as far as Sync knows.
    pub files: u64,
    /// What happened and what to do.
    pub text: String,
    /// When Sync tries again by itself. `None` waits for the user.
    pub again: Option<SystemTime>,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub enum Reason {
    CancelledUpdate,
    /// put.io asked for a pause.
    Limited,
    /// put.io does not answer.
    Offline,
    CannotCheck,
    /// A paired folder cannot be reached, for example without its drive.
    FolderMissing,
    CannotCompare,
    DiskFull,
    ReadOnly,
    /// A download failed. Sync tries it again.
    Failed,
    /// A download failed three times and waits for Retry.
    GaveUp,
    /// Another item here has the name of the file.
    Conflict,
    /// The user changed a file that has a new version or a new place on put.io.
    Edited,
    /// The user changed the file, and put.io still has the version from before.
    OwnVersion,
    NameTaken,
    /// An item here has the name of a put.io folder.
    FolderTaken,
    FolderCase,
    /// The folder needs another name here than on put.io.
    FolderName,
    FolderRemoved,
    /// The file has a hard link, so Sync does not move or update it.
    Linked,
    /// The user moved the file here, and put.io has a new version or a third place.
    MovedHere,
    CannotMove,
    /// This computer cannot use the name or such a long path.
    Unusable,
    /// Several put.io items have one path.
    SamePath,
    NoChecksum,
    /// The user deleted the file here, and put.io lists no checksum for it now.
    DeletedNoChecksum,
    /// Sync cannot read a file or folder here.
    Unreadable,
    /// Sync did not find out what happened to the file. It compares the folders again.
    Unclear,
    /// A program edited an old version after its update.
    EditedCopy,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct Plan {
    pub name: String,
    pub token: String,
    /// How many changes are proposed. Restorable files follow them and do not count.
    pub total: u64,
    pub items: Vec<PlanItem>,
    pub next: Option<u64>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct PlanItem {
    pub path: PathBuf,
    pub remote: Option<u64>,
    pub action: Action,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub enum Action {
    CancelledUpdate,
    /// The local file may already match. Sync is still reading it.
    Checking,
    /// put.io lists no checksum yet, so Sync cannot check a download.
    Unlisted,
    /// The folder of the file cannot have its put.io name on this computer.
    FolderName,
    /// Several put.io items have this path, and one could be the new version of a known file.
    SamePath,
    /// The user deleted the file on this computer, and put.io still has it.
    Deleted,
    /// A folder with deleted files or cancelled updates below it.
    DeletedInside,
    Download,
    Upload,
    Conflict,
    Blocked,
    RenameLocal,
    ReviewMissingLocal,
    ReviewMissingRemote,
}

impl Action {
    pub fn restorable(self) -> bool {
        matches!(
            self,
            Self::Deleted | Self::DeletedInside | Self::CancelledUpdate
        )
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub enum Mode {
    Download,
    TwoWay,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct Pair {
    pub name: String,
    pub local: PathBuf,
    pub remote: u64,
    pub remote_path: Option<PathBuf>,
    pub mode: Mode,
    pub download_limit_kib: Option<u32>,
    pub exclude: Vec<String>,
    pub paused: bool,
    pub unavailable: Option<String>,
    /// The daemon uses the original open result when building the problem list.
    #[serde(skip)]
    pub waiting_for_open: bool,
    /// It stopped above its limit.
    pub too_large: bool,
    /// `None` for a two-way folder pair and in a preview.
    pub state: Option<State>,
    /// `None` until the folders were compared once.
    pub files: Option<Files>,
    /// How many problems name this folder pair.
    pub problems: u64,
    /// `None` when no file has to be downloaded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub downloads: Option<Downloads>,
}

/// What a folder pair does now. Only `UpToDate` means that every file is here.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub enum State {
    Looking,
    /// Sync reads files that were already here.
    Checking,
    Downloading,
    /// Files are left, but none can start now.
    Waiting,
    UpToDate,
    /// Nothing is left that Sync can do without the user or a later check.
    UpToDateWithProblems,
    Paused,
    Unavailable,
    Stopped,
}

/// Where the put.io files of a folder pair stand. Excluded files are not counted. `total` is the
/// sum of `here`, `checking`, `blocked` and the running, waiting and held downloads.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct Files {
    pub total: u64,
    /// Files with the version that put.io lists.
    pub here: u64,
    pub checking: u64,
    /// Files that wait behind a conflict or another problem in the list.
    pub blocked: u64,
    /// Files that the user deleted here. They are not in `total`.
    pub deleted: u64,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct Downloads {
    pub running: u64,
    /// Files that start later without the user.
    pub waiting: u64,
    /// Files that failed three times and wait for Retry.
    pub held: u64,
    /// Bytes of the running files that are on this computer.
    pub received: u64,
    /// The full size of the running files.
    pub total: u64,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct Preview {
    pub token: String,
    pub exclude: Vec<String>,
    pub pairs: Vec<Pair>,
    pub removed: Vec<String>,
    pub total: u64,
    pub observations: Vec<Observation>,
    pub next: Option<u64>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct Observation {
    pub pair: String,
    pub remote_id: Option<u64>,
    pub path: PathBuf,
    pub directory: bool,
    pub excluded: bool,
}

pub type Reply = Result<Snapshot, String>;

#[cfg(unix)]
mod unix {
    use super::{Command, Reply, Snapshot, wire};
    use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
    use nix::unistd::geteuid;
    use std::ffi::OsString;
    use std::fs::{self, File, OpenOptions};
    use std::io::{self, Read, Write};
    use std::os::fd::AsFd;
    #[cfg(target_os = "linux")]
    use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd};
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    use std::os::unix::net::UnixStream;
    use std::path::{Path, PathBuf};
    use std::time::{Duration, Instant};
    use wire::send;

    pub const SOCKET: &str = "owner.sock";
    /// The output of a service that runs in the background.
    pub const LOG: &str = "sync.log";
    /// The log line of a background service that cannot use its profile begins with this.
    pub const REFUSED: &str = "Sync could not start. ";
    /// How long a client waits for a sign of life. The lab sets a shorter time.
    pub static PATIENCE: std::sync::OnceLock<Duration> = std::sync::OnceLock::new();
    /// The lab makes Linux take the path of a kernel before 6.5.
    pub static OLD_KERNEL: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    /// The lab makes Linux act as a kernel before 5.3, without `pidfd_open`.
    pub static NO_PIDFD_OPEN: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    /// The lab makes Linux act as a kernel before 5.1, without `pidfd_send_signal`.
    pub static NO_PIDFD_SIGNAL: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    /// The lab makes signaling fail without sending anything.
    pub static SIGNAL_FAILURE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    /// The lab reports a peer as already ended after it received the signal.
    pub static SIGNAL_GONE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    /// Exit code of `sync-daemon`: another process owns the profile now.
    pub const OWNED: i32 = 3;
    /// Exit code of `sync-daemon --is-stopped`: the user stopped Sync.
    pub const STOPPED: i32 = 4;
    /// Exit code of `sync-daemon`: no service ever ran with this profile.
    pub const UNUSED: i32 = 5;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct Peer {
        pub pid: i32,
        #[cfg(target_os = "macos")]
        pub token: [u32; 8],
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Ending {
        None,
        Cooperative,
        Signaled,
    }

    pub struct Told {
        pub reply: io::Result<Snapshot>,
        pub ending: Ending,
    }

    #[cfg(target_os = "macos")]
    mod audit {
        use nix::libc;
        use nix::sys::socket::audit_token_t;

        #[link(name = "bsm")]
        unsafe extern "C" {
            pub fn audit_token_to_pid(token: audit_token_t) -> libc::pid_t;
        }

        unsafe extern "C" {
            pub fn proc_signal_with_audittoken(token: *mut audit_token_t, signal: i32) -> i32;
        }
    }

    pub fn check_profile(profile: &Path) -> io::Result<()> {
        let meta = fs::symlink_metadata(profile)?;
        let path = profile.display();
        let why = if meta.is_symlink() {
            "It is a link. Use the folder that it names.".into()
        } else if !meta.is_dir() {
            "It is not a folder.".into()
        } else if meta.uid() != geteuid().as_raw() {
            "It belongs to another user.".into()
        } else if meta.mode() & 0o077 != 0 {
            format!("Other users can open it. Try: chmod 700 \"{path}\"")
        } else if meta.mode() & 0o700 != 0o700 {
            format!("You have no access to it. Try: chmod 700 \"{path}\"")
        } else {
            return Ok(());
        };
        Err(io::Error::other(format!(
            "Sync cannot use the folder \"{path}\". {why}"
        )))
    }

    /// The profile folder and owner lock tied to a handover into the login service.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct LaunchPin {
        pub profile_dev: u64,
        pub profile_ino: u64,
        pub lock_dev: u64,
        pub lock_ino: u64,
    }

    /// The exact guard file a manager launch read, so cleanup never reaches another launch.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct LaunchGuardFile {
        pub pin: LaunchPin,
        dev: u64,
        ino: u64,
    }

    /// The manager's launch guard, held for the lifetime of the handoff.
    pub struct LaunchGuard {
        path: PathBuf,
        file: File,
        inode: (u64, u64),
        keep: bool,
    }

    const LAUNCH_MAGIC: &str = "putio-sync-launch 1\n";
    const LAUNCH_LIMIT: u64 = 128;

    fn launch_path(profile: &Path) -> io::Result<PathBuf> {
        let name = profile
            .file_name()
            .ok_or_else(|| io::Error::other("Sync cannot locate the profile for launch."))?;
        let mut guard = OsString::from(".");
        guard.push(name);
        guard.push(".launch");
        Ok(profile.with_file_name(guard))
    }

    fn bad_launch() -> io::Error {
        io::Error::other("Sync could not verify the launch guard.")
    }

    fn write_pin(pin: LaunchPin) -> String {
        format!(
            "{LAUNCH_MAGIC}{} {} {} {}\n",
            pin.profile_dev, pin.profile_ino, pin.lock_dev, pin.lock_ino
        )
    }

    fn read_pin(file: &mut File) -> io::Result<LaunchPin> {
        let mut bytes = Vec::new();
        (&mut *file)
            .take(LAUNCH_LIMIT + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() as u64 > LAUNCH_LIMIT {
            return Err(bad_launch());
        }
        let text = std::str::from_utf8(&bytes).map_err(|_| bad_launch())?;
        let rest = text.strip_prefix(LAUNCH_MAGIC).ok_or_else(bad_launch)?;
        let mut parts = rest.split_whitespace();
        let mut number = || -> io::Result<u64> {
            parts
                .next()
                .ok_or_else(bad_launch)?
                .parse()
                .map_err(|_| bad_launch())
        };
        let pin = LaunchPin {
            profile_dev: number()?,
            profile_ino: number()?,
            lock_dev: number()?,
            lock_ino: number()?,
        };
        if parts.next().is_some() {
            return Err(bad_launch());
        }
        Ok(pin)
    }

    fn same_guard(path: &Path, meta: &fs::Metadata) -> bool {
        fs::symlink_metadata(path).is_ok_and(|named| {
            named.is_file() && (named.dev(), named.ino()) == (meta.dev(), meta.ino())
        })
    }

    fn open_guard(path: &Path, write: bool) -> io::Result<Option<File>> {
        let meta = match fs::symlink_metadata(path) {
            Ok(meta) => meta,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        if !meta.is_file() {
            return Ok(None);
        }
        let mut options = OpenOptions::new();
        options
            .read(true)
            .write(write)
            .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK);
        let file = match options.open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied => return Ok(None),
            Err(error) => return Err(error),
        };
        if !file.metadata()?.is_file() {
            return Ok(None);
        }
        Ok(Some(file))
    }

    fn read_guard(path: &Path) -> io::Result<Option<LaunchGuardFile>> {
        let Some(mut file) = open_guard(path, false)? else {
            return Ok(None);
        };
        let meta = file.metadata()?;
        if !meta.is_file() {
            return Ok(None);
        }
        match read_pin(&mut file) {
            Ok(pin) => Ok(Some(LaunchGuardFile {
                pin,
                dev: meta.dev(),
                ino: meta.ino(),
            })),
            Err(_) => Ok(None),
        }
    }

    /// Mark a launch as pinned to this profile until the guard is dropped.
    pub fn guard_launch(profile: &Path, pin: LaunchPin) -> io::Result<LaunchGuard> {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = launch_path(profile)?;
        let parent = path
            .parent()
            .ok_or_else(|| io::Error::other("Sync cannot locate the profile for launch."))?;
        for _ in 0..8 {
            let temp = loop {
                let name = format!(
                    ".sync-launch.{}.{}",
                    std::process::id(),
                    NEXT.fetch_add(1, Ordering::Relaxed)
                );
                let temp = parent.join(name);
                match OpenOptions::new()
                    .read(true)
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
                    .open(&temp)
                {
                    Ok(file) => break (temp, file),
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                    Err(error) => return Err(error),
                }
            };
            let (temp, mut file) = temp;
            let cleanup = |file: &File| {
                if let Ok(meta) = file.metadata()
                    && same_guard(&temp, &meta)
                {
                    let _ = fs::remove_file(&temp);
                }
            };
            if let Err(error) = file.lock() {
                cleanup(&file);
                return Err(error);
            }
            let meta = match file.metadata() {
                Ok(meta) if meta.is_file() => meta,
                Ok(_) => {
                    cleanup(&file);
                    return Err(bad_launch());
                }
                Err(error) => {
                    cleanup(&file);
                    return Err(error);
                }
            };
            if let Err(error) = file
                .write_all(write_pin(pin).as_bytes())
                .and_then(|()| file.sync_all())
            {
                cleanup(&file);
                return Err(error);
            }
            match fs::hard_link(&temp, &path) {
                Ok(()) => {
                    let _ = fs::remove_file(&temp);
                    return Ok(LaunchGuard {
                        path,
                        file,
                        inode: (meta.dev(), meta.ino()),
                        keep: false,
                    });
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    cleanup(&file);
                    drop(file);
                    let meta = match fs::symlink_metadata(&path) {
                        Ok(meta) => meta,
                        Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                        Err(error) => return Err(error),
                    };
                    if !meta.is_file() {
                        return Err(bad_launch());
                    }
                    let mut existing = match OpenOptions::new()
                        .read(true)
                        .write(true)
                        .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
                        .open(&path)
                    {
                        Ok(file) => file,
                        Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                        Err(error) => return Err(error),
                    };
                    let opened = existing.metadata()?;
                    if !opened.is_file() {
                        return Err(bad_launch());
                    }
                    match existing.try_lock() {
                        Ok(()) => {
                            let stale = read_pin(&mut existing).is_ok();
                            if !stale {
                                let _ = existing.unlock();
                                return Err(bad_launch());
                            }
                            if same_guard(&path, &opened) {
                                let _ = fs::remove_file(&path);
                            }
                            let _ = existing.unlock();
                            continue;
                        }
                        Err(std::fs::TryLockError::WouldBlock) => {
                            return Err(io::Error::other("Another launch is pending."));
                        }
                        Err(std::fs::TryLockError::Error(error)) => return Err(error),
                    }
                }
                Err(error) => {
                    cleanup(&file);
                    return Err(error);
                }
            }
        }
        Err(bad_launch())
    }

    /// The exact guard file a launch must honor. Reading never removes or writes it.
    pub fn launch_file(profile: &Path) -> io::Result<Option<LaunchGuardFile>> {
        let path = launch_path(profile)?;
        read_guard(&path)
    }

    /// The pin a launch requires. Reading never removes or writes the guard.
    pub fn launch_pin(profile: &Path) -> io::Result<Option<LaunchPin>> {
        Ok(launch_file(profile)?.map(|file| file.pin))
    }

    /// Remove this exact guard after a pin mismatch.
    pub fn clear_launch_file(profile: &Path, guard: LaunchGuardFile) -> io::Result<()> {
        let path = launch_path(profile)?;
        let Some(mut file) = open_guard(&path, false)? else {
            return Ok(());
        };
        let meta = file.metadata()?;
        if (meta.dev(), meta.ino()) != (guard.dev, guard.ino)
            || read_pin(&mut file).ok() != Some(guard.pin)
        {
            return Ok(());
        }
        if same_guard(&path, &meta) {
            let _ = fs::remove_file(&path);
        }
        Ok(())
    }

    /// Remove a crashed client's exact guard after this launch owns the profile. An active guard stays.
    pub fn clear_stale_launch_file(profile: &Path, guard: LaunchGuardFile) -> io::Result<()> {
        let path = launch_path(profile)?;
        let Some(mut file) = open_guard(&path, true)? else {
            return Ok(());
        };
        let meta = file.metadata()?;
        if (meta.dev(), meta.ino()) != (guard.dev, guard.ino) {
            return Ok(());
        }
        match file.try_lock() {
            Ok(()) => {
                if read_pin(&mut file).ok() == Some(guard.pin) && same_guard(&path, &meta) {
                    let _ = fs::remove_file(&path);
                }
                let _ = file.unlock();
            }
            Err(std::fs::TryLockError::WouldBlock) => (),
            Err(std::fs::TryLockError::Error(error)) => return Err(error),
        }
        Ok(())
    }

    /// Remove a guard with this pin, if it still names this exact pin.
    pub fn clear_launch(profile: &Path, pin: LaunchPin) -> io::Result<()> {
        let Some(guard) = launch_file(profile)? else {
            return Ok(());
        };
        if guard.pin == pin {
            clear_launch_file(profile, guard)?;
        }
        Ok(())
    }

    /// Remove a crashed guard with this pin, if it still names this exact pin.
    pub fn clear_stale_launch(profile: &Path, pin: LaunchPin) -> io::Result<()> {
        let Some(guard) = launch_file(profile)? else {
            return Ok(());
        };
        if guard.pin == pin {
            clear_stale_launch_file(profile, guard)?;
        }
        Ok(())
    }

    impl LaunchGuard {
        /// Wait for the manager's daemon to consume or refuse this guard.
        pub fn wait_for_daemon(mut self, wait: std::time::Duration) {
            let deadline = std::time::Instant::now() + wait;
            while fs::symlink_metadata(&self.path)
                .is_ok_and(|meta| meta.is_file() && (meta.dev(), meta.ino()) == self.inode)
                && std::time::Instant::now() < deadline
            {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            self.keep = true;
        }

        /// Leave this guard for a manager retry or a late start.
        pub fn keep(mut self) {
            self.keep = true;
        }
    }

    impl Drop for LaunchGuard {
        fn drop(&mut self) {
            if self.keep {
                return;
            }
            if fs::symlink_metadata(&self.path)
                .is_ok_and(|meta| meta.is_file() && (meta.dev(), meta.ino()) == self.inode)
            {
                let _ = fs::remove_file(&self.path);
            }
            let _ = self.file.unlock();
        }
    }

    fn check_peer(stream: &UnixStream) -> io::Result<()> {
        #[cfg(target_os = "macos")]
        let uid = nix::unistd::getpeereid(stream)?.0.as_raw();
        #[cfg(target_os = "linux")]
        let uid =
            nix::sys::socket::getsockopt(stream, nix::sys::socket::sockopt::PeerCredentials)?.uid();
        if uid != geteuid().as_raw() {
            return Err(io::Error::other("Unexpected service user."));
        }
        let timeout = Some(Duration::from_secs(3));
        stream.set_read_timeout(timeout)?;
        stream.set_write_timeout(timeout)
    }

    struct TimedStream<'a> {
        stream: &'a UnixStream,
        deadline: Instant,
        idle: Option<Duration>,
    }

    impl Read for TimedStream<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let mut fds = [PollFd::new(self.stream.as_fd(), PollFlags::POLLIN)];
            let left = self.deadline.saturating_duration_since(Instant::now());
            let remaining = PollTimeout::try_from(left).map_err(io::Error::other)?;
            if left.is_zero() || poll(&mut fds, remaining)? == 0 {
                return Err(io::ErrorKind::TimedOut.into());
            }
            let count = self.stream.read(buf)?;
            if let Some(idle) = self.idle {
                self.deadline = Instant::now() + idle;
            }
            Ok(count)
        }
    }

    fn connect(profile: &Path) -> io::Result<UnixStream> {
        check_profile(profile)?;
        let stream = UnixStream::connect(profile.join(SOCKET))?;
        check_peer(&stream).map_err(ended)?;
        Ok(stream)
    }

    /// The service may end at any moment, and each system reports that in its own way.
    fn ended(error: io::Error) -> io::Error {
        match error.raw_os_error() {
            Some(_) => io::Error::new(io::ErrorKind::ConnectionReset, error),
            None => error,
        }
    }

    fn exchange(stream: UnixStream, command: Command) -> io::Result<Snapshot> {
        exchange_with(stream, command, |_| {})
    }

    fn exchange_with(
        stream: UnixStream,
        command: Command,
        show: impl FnMut(usize),
    ) -> io::Result<Snapshot> {
        exchange_version_with(stream, wire::VERSION, command, show)
    }

    fn exchange_version_with(
        mut stream: UnixStream,
        version: u16,
        command: Command,
        show: impl FnMut(usize),
    ) -> io::Result<Snapshot> {
        let adding = matches!(command, Command::Add { .. });
        let ends = matches!(command, Command::End);
        wire::send_from(&mut stream, version, command).map_err(ended)?;
        let idle = *PATIENCE.get_or_init(|| Duration::from_secs(60));
        let mut stream = TimedStream {
            stream: &stream,
            deadline: Instant::now() + idle,
            idle: Some(idle),
        };
        let reply = if adding {
            wire::addition(&mut stream, show)?
        } else {
            wire::receive_from::<Reply>(&mut stream, version)?
        };
        // The system closes the connection when the process of the service ends.
        while ends && stream.read(&mut [0]).is_ok_and(|count| count > 0) {}
        reply.map_err(io::Error::other)
    }

    pub fn call(profile: &Path, command: Command) -> io::Result<Snapshot> {
        exchange(connect(profile)?, command)
    }

    pub fn call_with_progress(
        profile: &Path,
        command: Command,
        show: impl FnMut(usize),
    ) -> io::Result<Snapshot> {
        exchange_with(connect(profile)?, command, show)
    }

    fn identify(stream: &UnixStream) -> io::Result<Peer> {
        #[cfg(target_os = "macos")]
        {
            use nix::sys::socket::{getsockopt, sockopt};
            let token =
                getsockopt(stream, sockopt::LocalPeerToken).map_err(|error| ended(error.into()))?;
            let reported =
                getsockopt(stream, sockopt::LocalPeerPid).map_err(|error| ended(error.into()))?;
            // SAFETY: the kernel returned this audit token for the connected peer.
            let pid = unsafe { audit::audit_token_to_pid(token) };
            if pid <= 1 || pid != reported {
                return Err(io::Error::other("Unexpected service identity."));
            }
            Ok(Peer {
                pid,
                token: token.val,
            })
        }
        #[cfg(target_os = "linux")]
        {
            use nix::sys::socket::{getsockopt, sockopt};
            let credentials = getsockopt(stream, sockopt::PeerCredentials)
                .map_err(|error| ended(error.into()))?;
            Ok(Peer {
                pid: credentials.pid(),
            })
        }
    }

    /// The process of the running service.
    pub fn process(profile: &Path) -> io::Result<i32> {
        let stream = connect(profile)?;
        let peer = identify(&stream)?;
        // The service logs a connection that asks nothing as a failure.
        let _ = exchange(stream, Command::Snapshot);
        Ok(peer.pid)
    }

    #[cfg(target_os = "linux")]
    fn missing_pidfd_signal() -> io::Error {
        io::Error::other(
            "This Linux kernel does not support pidfd_send_signal, which Sync needs to end a service safely. Linux 5.1 or newer is required. Update the kernel and try again.",
        )
    }

    #[cfg(target_os = "linux")]
    fn signal_available() -> io::Result<()> {
        if NO_PIDFD_SIGNAL.get().copied().unwrap_or(false) {
            return Err(missing_pidfd_signal());
        }
        let result = unsafe {
            nix::libc::syscall(
                nix::libc::SYS_pidfd_send_signal,
                -1,
                0,
                std::ptr::null::<nix::libc::siginfo_t>(),
                0,
            )
        };
        if result == -1 && io::Error::last_os_error().raw_os_error() == Some(nix::libc::ENOSYS) {
            return Err(missing_pidfd_signal());
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    fn clone_io(error: &io::Error) -> io::Error {
        match error.raw_os_error() {
            Some(code) => io::Error::from_raw_os_error(code),
            None => io::Error::new(error.kind(), error.to_string()),
        }
    }

    #[cfg(target_os = "linux")]
    fn process_start(pid: i32) -> Option<u64> {
        if pid <= 1 {
            return None;
        }
        let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let (_, fields) = stat.rsplit_once(')')?;
        fields.split_whitespace().nth(19)?.parse().ok()
    }

    // Pin the socket peer before waiting for a reply. Its PID may already
    // belong to someone else by the time we send either signal.
    #[cfg(target_os = "linux")]
    fn linux_fd(stream: &UnixStream, id: i32) -> io::Result<OwnedFd> {
        use nix::sys::socket::{getsockopt, sockopt};
        let mut fd: Option<OwnedFd> = None;
        if !OLD_KERNEL.get().copied().unwrap_or(false) {
            match getsockopt(stream, sockopt::PeerPidfd) {
                Ok(peer) => fd = Some(peer),
                Err(
                    nix::errno::Errno::ENOPROTOOPT
                    | nix::errno::Errno::ENOSYS
                    | nix::errno::Errno::EINVAL,
                ) => {}
                Err(error) => return Err(error.into()),
            }
        }
        if fd.is_none() && !NO_PIDFD_OPEN.get().copied().unwrap_or(false) {
            // Before Linux 6.5 there is no SO_PEERPIDFD. Open a pidfd for
            // the connected peer before the exchange; the socket proves
            // that this process answered or kept the connection open.
            let raw = unsafe { nix::libc::syscall(nix::libc::SYS_pidfd_open, id, 0) };
            if raw < 0 {
                let error = io::Error::last_os_error();
                if error.raw_os_error() != Some(nix::libc::ENOSYS) {
                    return Err(if error.raw_os_error() == Some(nix::libc::ESRCH) {
                        io::Error::new(
                            io::ErrorKind::NotFound,
                            "The service ended before Sync could hold it.",
                        )
                    } else {
                        error
                    });
                }
            } else {
                // SAFETY: pidfd_open returned a new descriptor owned here.
                fd = Some(unsafe { OwnedFd::from_raw_fd(raw as i32) });
            }
        }
        match fd {
            Some(fd) => Ok(fd),
            None => {
                // Linux 5.1 and 5.2 have pidfd_send_signal but not pidfd_open.
                // Its documented PID file descriptor is an open /proc/pid
                // directory, held across the exchange like a pidfd.
                let file = std::fs::OpenOptions::new()
                    .read(true)
                    .custom_flags(nix::libc::O_DIRECTORY | nix::libc::O_CLOEXEC)
                    .open(format!("/proc/{id}"))
                    .map_err(|error| {
                        if error.kind() == io::ErrorKind::NotFound {
                            io::Error::new(
                                io::ErrorKind::NotFound,
                                "The service ended before Sync could hold it.",
                            )
                        } else {
                            error
                        }
                    })?;
                // SAFETY: into_raw_fd gives ownership to the OwnedFd.
                Ok(unsafe { OwnedFd::from_raw_fd(file.into_raw_fd()) })
            }
        }
    }

    struct Pin {
        peer: Peer,
        #[cfg(target_os = "linux")]
        fd: io::Result<OwnedFd>,
        #[cfg(target_os = "linux")]
        start: Option<u64>,
    }

    impl Pin {
        fn new(stream: &UnixStream, peer: Peer) -> Self {
            #[cfg(target_os = "linux")]
            {
                let fd = linux_fd(stream, peer.pid);
                let start = process_start(peer.pid);
                Self { peer, fd, start }
            }
            #[cfg(target_os = "macos")]
            {
                let _ = stream;
                Self { peer }
            }
        }

        fn same_peer(&self, stream: &UnixStream) -> bool {
            let Ok(other) = identify(stream) else {
                return false;
            };
            if other.pid != self.peer.pid {
                return false;
            }
            #[cfg(target_os = "macos")]
            {
                other.token == self.peer.token
            }
            #[cfg(target_os = "linux")]
            {
                self.start.is_some() && process_start(other.pid) == self.start
            }
        }

        fn ready(&self) -> io::Result<()> {
            #[cfg(target_os = "linux")]
            {
                if let Err(error) = &self.fd {
                    return Err(clone_io(error));
                }
                signal_available()?;
            }
            #[cfg(target_os = "macos")]
            {
                let _ = self;
            }
            Ok(())
        }

        fn deliver(&self, signal: i32) -> io::Result<()> {
            #[cfg(target_os = "linux")]
            {
                let fd = match &self.fd {
                    Ok(fd) => fd,
                    Err(error) => return Err(clone_io(error)),
                };
                // SAFETY: fd stays open here; a null siginfo asks the
                // kernel to supply the same information as kill(2).
                let result = unsafe {
                    nix::libc::syscall(
                        nix::libc::SYS_pidfd_send_signal,
                        fd.as_raw_fd(),
                        signal,
                        std::ptr::null::<nix::libc::siginfo_t>(),
                        0,
                    )
                };
                if result == 0 {
                    Ok(())
                } else {
                    Err(io::Error::last_os_error())
                }
            }
            #[cfg(target_os = "macos")]
            {
                let mut peer = nix::sys::socket::audit_token_t {
                    val: self.peer.token,
                };
                // SAFETY: the token came from the kernel for the connected
                // peer. The mutable copy is valid for the duration of the call.
                let result = unsafe { audit::proc_signal_with_audittoken(&mut peer, signal) };
                if result == 0 {
                    Ok(())
                } else {
                    Err(io::Error::last_os_error())
                }
            }
        }

        /// `Ok(true)` when the signal was delivered, `Ok(false)` when the peer
        /// had already ended, and `Err` when the system refused the signal.
        fn signal(&self, signal: i32) -> io::Result<bool> {
            if SIGNAL_FAILURE.get().copied().unwrap_or(false) {
                return Err(io::Error::other("The signal was refused."));
            }
            let result = self.deliver(signal);
            if SIGNAL_GONE.get().copied().unwrap_or(false) {
                return Ok(false);
            }
            match result {
                Ok(()) => Ok(true),
                Err(error) if error.raw_os_error() == Some(nix::libc::ESRCH) => Ok(false),
                Err(error) => Err(error),
            }
        }
    }

    /// End a responsive v24 service through its own protocol. Never send this
    /// to a replacement peer: the reconnect must be the exact peer pinned before
    /// the first exchange, and success requires a saved Stop and a closed socket.
    fn cooperative_end(profile: &Path, pin: &Pin) -> io::Result<Snapshot> {
        let mut stream = connect(profile)?;
        if !pin.same_peer(&stream) {
            return Err(io::Error::other(
                "The service changed before Sync could end it.",
            ));
        }
        wire::send_from(&mut stream, 24, Command::End).map_err(ended)?;
        let idle = *PATIENCE.get_or_init(|| Duration::from_secs(60));
        let mut stream = TimedStream {
            stream: &stream,
            deadline: Instant::now() + idle,
            idle: Some(idle),
        };
        let reply = wire::receive_from::<Reply>(&mut stream, 24)?;
        let snapshot = match reply {
            Ok(snapshot) if snapshot.stopped => snapshot,
            Ok(_) => {
                return Err(io::Error::other(
                    "The earlier service did not save Stop. Transfers may continue.",
                ));
            }
            Err(why) => {
                return Err(io::Error::other(format!(
                    "The earlier service did not save Stop: {why}"
                )));
            }
        };
        let mut byte = [0];
        loop {
            match stream.read(&mut byte) {
                Ok(0) => break,
                Ok(_) => continue,
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::TimedOut
                            | io::ErrorKind::WouldBlock
                            | io::ErrorKind::Interrupted
                    ) =>
                {
                    return Err(io::Error::other(
                        "The earlier service did not end after saving Stop. Transfers may continue.",
                    ));
                }
                Err(error) => return Err(error),
            }
        }
        Ok(snapshot)
    }

    #[cfg(target_os = "macos")]
    fn older_left_running(error: &io::Error) -> io::Error {
        io::Error::other(format!(
            "Sync could not stop the earlier service, so it left the service running. Transfers may continue. Find Sync in Activity Monitor and quit it, then run \"putio-sync stop\" again. {error}"
        ))
    }

    /// Pin the peer and let `prepare` tie the profile to it before the exchange.
    /// If preparation fails, close the connection without sending any command.
    /// Give `ends` the peer PID and result, then try a cooperative v24 End. Before
    /// signaling, `before` may verify the owner or start work that waits for it to
    /// end. After signaling, `after` finishes that work; its third argument is
    /// true when the peer was signaled or had already ended, and false when the
    /// signal call failed.
    pub fn call_or_end<P, B>(
        profile: &Path,
        command: Command,
        ends: impl FnOnce(i32, &io::Result<Snapshot>) -> bool,
        prepare: impl FnOnce(Peer) -> io::Result<P>,
        before: impl FnOnce(Peer, P) -> io::Result<B>,
        after: impl FnOnce(Peer, B, bool) -> io::Result<()>,
    ) -> io::Result<Told> {
        let stream = connect(profile)?;
        let peer = identify(&stream)?;
        let pin = Pin::new(&stream, peer);
        let prepared = prepare(peer)?;
        let result = exchange(stream, command);
        if !ends(peer.pid, &result) || peer.pid <= 1 {
            return Ok(Told {
                reply: result,
                ending: Ending::None,
            });
        }
        if result.as_ref().err().and_then(wire::other_version) == Some(24) {
            match cooperative_end(profile, &pin) {
                Ok(snapshot) => {
                    return Ok(Told {
                        reply: Ok(snapshot),
                        ending: Ending::Cooperative,
                    });
                }
                Err(error) => {
                    #[cfg(target_os = "macos")]
                    {
                        return Err(older_left_running(&error));
                    }
                    #[cfg(not(target_os = "macos"))]
                    {
                        let _ = error;
                    }
                }
            }
        }
        pin.ready().map_err(|error| {
            io::Error::other(format!(
                "Sync cannot safely signal the earlier service: {error}"
            ))
        })?;
        let guard = before(peer, prepared)?;
        let sent = pin.signal(nix::libc::SIGTERM).map_err(|error| {
            io::Error::other(format!(
                "Sync could not signal the earlier service: {error}"
            ))
        });
        if matches!(sent, Ok(true)) {
            // A suspended process takes the signal only when it goes on.
            let _ = pin.signal(nix::libc::SIGCONT);
        }
        let finished = after(peer, guard, sent.is_ok());
        sent?;
        finished?;
        Ok(Told {
            reply: result,
            ending: Ending::Signaled,
        })
    }

    pub struct Responder(UnixStream);

    impl Responder {
        /// Tell the client that its command is still running.
        pub fn beat(&mut self) -> io::Result<()> {
            io::Write::write_all(&mut self.0, b" ")
        }

        pub fn listing(&mut self, count: usize) -> io::Result<()> {
            send(&mut self.0, wire::Frame::Listing(count))
        }

        pub fn reply(mut self, reply: Reply) -> io::Result<()> {
            send(&mut self.0, reply)
        }

        /// Reply and end this process. The connection stays open until the process has ended.
        pub fn reply_last(mut self, reply: Reply) -> ! {
            let _ = send(&mut self.0, reply);
            std::process::exit(0)
        }
    }

    pub fn request(stream: UnixStream) -> io::Result<(Command, Responder)> {
        check_peer(&stream)?;
        let command = wire::command(TimedStream {
            stream: &stream,
            deadline: Instant::now() + Duration::from_secs(1),
            idle: None,
        })?;
        accept(stream, command)
    }

    /// Decode a request whose bytes were already read from `stream`.
    pub fn received(stream: UnixStream, frame: &[u8]) -> io::Result<(Command, Responder)> {
        check_peer(&stream)?;
        let command = wire::command(frame)?;
        accept(stream, command)
    }

    fn accept(
        stream: UnixStream,
        command: Result<Command, Reply>,
    ) -> io::Result<(Command, Responder)> {
        let response = Responder(stream);
        match command {
            Ok(command) => Ok((command, response)),
            Err(reply) => {
                response.reply(reply)?;
                Err(io::ErrorKind::Unsupported.into())
            }
        }
    }

    pub fn respond(stream: UnixStream, handle: impl FnOnce(Command) -> Reply) -> io::Result<()> {
        let (command, response) = request(stream)?;
        response.reply(handle(command))
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::io::Write;

        #[cfg(target_os = "linux")]
        #[test]
        fn a_signal_to_an_ended_peer_is_not_a_failure() -> io::Result<()> {
            let mut child = std::process::Command::new("sleep").arg("30").spawn()?;
            let pid = i32::try_from(child.id()).map_err(io::Error::other)?;
            // SAFETY: pidfd_open only reads the pid and returns a new descriptor.
            let raw = unsafe { nix::libc::syscall(nix::libc::SYS_pidfd_open, pid, 0) };
            if raw < 0 {
                let error = io::Error::last_os_error();
                let _ = child.kill();
                let _ = child.wait();
                if error.raw_os_error() == Some(nix::libc::ENOSYS) {
                    return Ok(());
                }
                return Err(error);
            }
            // SAFETY: raw is the new descriptor returned by pidfd_open.
            let fd = unsafe { std::os::fd::OwnedFd::from_raw_fd(raw as i32) };
            let _ = child.kill();
            let _ = child.wait();
            let pin = Pin {
                peer: Peer { pid },
                fd: Ok(fd),
                start: None,
            };
            assert!(!pin.signal(nix::libc::SIGTERM)?);
            Ok(())
        }

        #[test]
        fn refuse_version_mismatch_before_dispatch() -> io::Result<()> {
            let (mut caller, server) = UnixStream::pair()?;
            caller.write_all(b"[1,\"Snapshot\"]\n")?;
            assert!(respond(server, |_| panic!("dispatched")).is_err());
            let mut reply = String::new();
            caller.read_to_string(&mut reply)?;
            assert!(reply.contains("different versions"), "{reply}");
            Ok(())
        }

        #[test]
        fn only_an_end_lasts_until_the_connection_closes() -> io::Result<()> {
            for (command, waits) in [(Command::End, true), (Command::Stop, false)] {
                let (caller, server) = UnixStream::pair()?;
                let (returned, wait) = std::sync::mpsc::channel();
                let worker = std::thread::spawn(move || -> io::Result<bool> {
                    let (_, mut response) = request(server)?;
                    send(&mut response.0, Reply::Err("done".into()))?;
                    Ok(wait.recv_timeout(Duration::from_millis(500)).is_err())
                });
                assert!(exchange(caller, command).is_err());
                let _ = returned.send(());
                assert_eq!(worker.join().expect("worker")?, waits);
            }
            Ok(())
        }

        #[test]
        fn a_beat_extends_an_idle_wait_but_not_a_deadline() -> io::Result<()> {
            for idle in [Some(Duration::from_millis(500)), None] {
                let (caller, server) = UnixStream::pair()?;
                let worker = std::thread::spawn(move || -> io::Result<()> {
                    let mut response = Responder(server);
                    for _ in 0..8 {
                        std::thread::sleep(Duration::from_millis(100));
                        response.beat()?;
                    }
                    response.reply(Err("done".into()))
                });
                let reply = wire::receive::<Reply>(TimedStream {
                    stream: &caller,
                    deadline: Instant::now() + Duration::from_millis(500),
                    idle,
                });
                assert_eq!(reply.is_ok(), idle.is_some());
                drop(caller);
                let _ = worker.join().expect("worker");
            }
            Ok(())
        }

        #[test]
        fn folder_commands_cross_the_old_frame_boundary_but_stay_bounded() -> io::Result<()> {
            let (mut caller, server) = UnixStream::pair()?;
            check_peer(&caller)?;
            check_peer(&server)?;
            let text = "#".repeat(8192);
            let reader = std::thread::spawn(move || request(server));
            send(
                &mut caller,
                Command::Preview {
                    account: 7,
                    revision: 1,
                    config: text.clone(),
                },
            )?;
            let (Command::Preview { config, .. }, _response) = reader.join().expect("reader")?
            else {
                panic!("expected preview");
            };
            assert_eq!(text, config);
            assert!(
                send(&mut caller, "x".repeat(wire::MAX_FRAME))
                    .unwrap_err()
                    .to_string()
                    .contains("size limit")
            );
            Ok(())
        }

        fn guard_dir() -> io::Result<PathBuf> {
            use std::sync::atomic::{AtomicU64, Ordering};
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let dir = std::env::temp_dir().join(format!(
                "putio-sync-guard-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&dir)?;
            Ok(dir)
        }

        fn test_pin() -> LaunchPin {
            LaunchPin {
                profile_dev: 7,
                profile_ino: 11,
                lock_dev: 13,
                lock_ino: 17,
            }
        }

        #[test]
        fn a_launch_guard_never_clobbers_or_removes_an_unrelated_file() -> io::Result<()> {
            let dir = guard_dir()?;
            let profile = dir.join("profile");
            let path = launch_path(&profile)?;
            let sentinel = b"another program's file\n";
            fs::write(&path, sentinel)?;
            let before = fs::symlink_metadata(&path)?;
            let pin = test_pin();
            assert_eq!(launch_pin(&profile)?, None);
            assert_eq!(launch_file(&profile)?, None);
            assert!(guard_launch(&profile, pin).is_err());
            clear_launch(&profile, pin)?;
            clear_stale_launch(&profile, pin)?;
            assert_eq!(fs::read(&path)?, sentinel);
            let after = fs::symlink_metadata(&path)?;
            assert_eq!((after.dev(), after.ino()), (before.dev(), before.ino()));
            fs::remove_dir_all(dir)?;
            Ok(())
        }

        #[test]
        fn a_launch_guard_never_waits_on_or_removes_a_pipe() -> io::Result<()> {
            use std::ffi::CString;
            use std::os::unix::ffi::OsStrExt;
            use std::os::unix::fs::FileTypeExt;
            let dir = guard_dir()?;
            let profile = dir.join("profile");
            let path = launch_path(&profile)?;
            let name = CString::new(path.as_os_str().as_bytes())
                .map_err(|_| io::Error::other("pipe name"))?;
            // SAFETY: name is a valid NUL-terminated path in an existing folder.
            assert_eq!(unsafe { nix::libc::mkfifo(name.as_ptr(), 0o600) }, 0);
            let pin = test_pin();
            let (done, result) = std::sync::mpsc::channel();
            let worker = std::thread::spawn(move || {
                let read = (|| -> io::Result<()> {
                    assert_eq!(launch_pin(&profile)?, None);
                    assert_eq!(launch_file(&profile)?, None);
                    assert!(guard_launch(&profile, pin).is_err());
                    clear_launch(&profile, pin)?;
                    clear_stale_launch(&profile, pin)?;
                    Ok(())
                })();
                let _ = done.send(read);
            });
            let reply = result
                .recv_timeout(Duration::from_secs(2))
                .map_err(|_| io::Error::other("a launch check blocked on a pipe"))?;
            worker.join().map_err(|_| io::Error::other("worker"))?;
            reply?;
            assert!(fs::symlink_metadata(&path)?.file_type().is_fifo());
            fs::remove_dir_all(dir)?;
            Ok(())
        }

        #[test]
        fn concurrent_readers_never_consume_or_replace_a_held_guard() -> io::Result<()> {
            let dir = guard_dir()?;
            let profile = dir.join("profile");
            let path = launch_path(&profile)?;
            let pin = test_pin();
            let guard = guard_launch(&profile, pin)?;
            let before = fs::symlink_metadata(&path)?;
            let expected = launch_file(&profile)?.ok_or_else(|| io::Error::other("guard"))?;
            assert_eq!(expected.pin, pin);
            let (done, result) = std::sync::mpsc::channel();
            for _ in 0..8 {
                let profile = profile.clone();
                let done = done.clone();
                std::thread::spawn(move || {
                    let read = (|| -> io::Result<()> {
                        for _ in 0..4 {
                            assert_eq!(launch_pin(&profile)?, Some(pin));
                            assert_eq!(launch_file(&profile)?, Some(expected));
                        }
                        Ok(())
                    })();
                    let _ = done.send(read);
                });
            }
            drop(done);
            for _ in 0..8 {
                result
                    .recv_timeout(Duration::from_secs(2))
                    .map_err(|_| io::Error::other("launch reader stuck"))??;
            }
            let competing = LaunchPin {
                lock_ino: pin.lock_ino + 1,
                ..pin
            };
            assert!(guard_launch(&profile, competing).is_err());
            assert!(guard_launch(&profile, pin).is_err());
            clear_stale_launch_file(&profile, expected)?;
            assert!(fs::symlink_metadata(&path)?.is_file());
            let after = fs::symlink_metadata(&path)?;
            assert_eq!((after.dev(), after.ino()), (before.dev(), before.ino()));
            guard.keep();
            let stale = launch_file(&profile)?.ok_or_else(|| io::Error::other("stale"))?;
            assert_eq!(stale, expected);
            clear_stale_launch_file(&profile, stale)?;
            assert!(!path.try_exists()?);
            fs::remove_dir_all(dir)?;
            Ok(())
        }
    }
}
