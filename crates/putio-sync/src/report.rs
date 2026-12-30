//! What `status` and `problems` tell. Text and JSON are two forms of these types. Only this file
//! reads the types of the service for them, so that a change there cannot break a script.

use crate::service::Off;
use serde::Serialize;
use std::path::Path;
use std::time::UNIX_EPOCH;
use sync_client::{Mode, Pair, Reason, Snapshot, State as Doing};

/// Goes up only when a field goes away or changes its meaning.
const FORMAT: u32 = 1;
const LOOKS: &str = "Sync still looks for changes, so this list is not complete yet.";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Sync {
    Running,
    Stopped,
    NotRunning,
    /// It starts or ends at this moment.
    Changing,
}

#[derive(Debug, Serialize)]
pub struct Status {
    format: u32,
    pub sync: Sync,
    pub message: Option<String>,
    pub signed_in: Option<bool>,
    pub user: Option<String>,
    /// Shared KiB/s, unknown without a signed-in snapshot.
    download_limit_kib: Option<u32>,
    /// `None` while nobody is signed in.
    pub folders: Option<Vec<Folder>>,
    pub problems: Option<u64>,
}

#[derive(Debug, Serialize)]
pub struct Folder {
    pub name: String,
    local: String,
    remote: Option<String>,
    remote_id: u64,
    mode: &'static str,
    pub state: State,
    pub files: Option<Files>,
    downloading_bytes: Option<Bytes>,
    /// None means this folder inherits the shared limit.
    download_limit_kib: Option<u32>,
    effective_download_limit_kib: u32,
    problems: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Looking,
    Checking,
    Downloading,
    Waiting,
    UpToDate,
    Problems,
    Paused,
    Unavailable,
    TooLarge,
    PlanOnly,
}

#[derive(Clone, Copy, Debug, Serialize)]
pub struct Files {
    /// The sum of the others without `deleted_here`.
    pub total: u64,
    pub here: u64,
    pub checking: u64,
    pub downloading: u64,
    pub waiting: u64,
    pub held_back: u64,
    deleted_here: u64,
}

#[derive(Debug, Serialize)]
struct Bytes {
    received: u64,
    total: u64,
}

#[derive(Debug, Serialize)]
pub struct Problems {
    format: u32,
    sync: Sync,
    pub message: Option<String>,
    pub problems: Option<Vec<Problem>>,
}

#[derive(Debug, Serialize)]
pub struct Problem {
    /// `None` when it concerns every folder.
    pub folder: Option<String>,
    pub path: Option<String>,
    remote_id: Option<u64>,
    pub reason: &'static str,
    pub files: u64,
    pub text: String,
    /// Unix seconds. `None` waits for the user.
    pub retry_at: Option<u64>,
}

fn path(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

impl From<Off> for Status {
    fn from(off: Off) -> Self {
        Self {
            format: FORMAT,
            sync: match off {
                Off::Stopped(_) => Sync::Stopped,
                Off::Idle | Off::Because(_) => Sync::NotRunning,
                Off::Changing => Sync::Changing,
            },
            message: Some(off.text()),
            signed_in: None,
            user: None,
            download_limit_kib: None,
            folders: None,
            problems: None,
        }
    }
}

impl From<Snapshot> for Status {
    fn from(seen: Snapshot) -> Self {
        if seen.stopped {
            return Off::Stopped(crate::service::move_notice(&seen)).into();
        }
        let signed_in = seen.account.is_some();
        let folders = seen.folders.filter(|_| signed_in);
        let shared = seen.download_limit_kib;
        let folders: Option<Vec<_>> = folders.map(|all| {
            all.pairs
                .into_iter()
                .map(|pair| Folder::new(pair, shared))
                .collect()
        });
        let warning = seen.warning;
        let whole = |text: String| text.lines().collect::<Vec<_>>().join(" ");
        let message = match &folders {
            None if !signed_in => warning.map(|text| {
                // The last line says why nobody is signed in, often with the text of another one.
                let last = text.lines().last().unwrap_or_default();
                let others = text.lines().filter(|line| !last.contains(line));
                others.chain([last]).collect::<Vec<_>>().join(" ")
            }),
            None => warning
                .map(whole)
                .or(Some("Looking for your folders on put.io...".into())),
            Some(_) => seen.notice.map(whole),
        };
        Self {
            format: FORMAT,
            sync: Sync::Running,
            message,
            signed_in: Some(signed_in),
            user: seen.user.filter(|_| signed_in),
            download_limit_kib: signed_in.then_some(shared),
            problems: folders.as_ref().map(|_| seen.problems),
            folders,
        }
    }
}

impl Status {
    /// The same moment for `problems`.
    pub fn with(self, problems: Option<Vec<Problem>>) -> Problems {
        let mut folders = self.folders.iter().flatten();
        let looks = folders.any(Folder::first_look).then(|| LOOKS.to_owned());
        let message: Vec<_> = self.message.into_iter().chain(looks).collect();
        Problems {
            format: FORMAT,
            sync: self.sync,
            message: Some(message.join(" ")).filter(|text| !text.is_empty()),
            problems,
        }
    }
}

impl Folder {
    /// Whether Sync has not compared this folder since its start, and no problem says why.
    fn first_look(&self) -> bool {
        let ends = [
            State::Paused,
            State::Unavailable,
            State::TooLarge,
            State::PlanOnly,
        ];
        self.files.is_none() && self.problems == 0 && !ends.contains(&self.state)
    }

    fn new(pair: Pair, shared: u32) -> Self {
        let downloads = pair.downloads.unwrap_or_default();
        Self {
            download_limit_kib: pair.download_limit_kib,
            effective_download_limit_kib: shared.min(pair.download_limit_kib.unwrap_or(shared)),
            state: match pair.state {
                _ if pair.paused => State::Paused,
                _ if pair.unavailable.is_some() => State::Unavailable,
                _ if pair.too_large => State::TooLarge,
                _ if pair.mode == Mode::TwoWay => State::PlanOnly,
                None | Some(Doing::Looking | Doing::Stopped) => State::Looking,
                Some(Doing::Checking) => State::Checking,
                Some(Doing::Downloading) => State::Downloading,
                Some(Doing::Waiting) => State::Waiting,
                Some(Doing::UpToDate) => State::UpToDate,
                Some(Doing::UpToDateWithProblems) => State::Problems,
                Some(Doing::Paused) => State::Paused,
                Some(Doing::Unavailable) => State::Unavailable,
            },
            files: pair.files.map(|files| Files {
                total: files.total,
                here: files.here,
                checking: files.checking,
                downloading: downloads.running,
                waiting: downloads.waiting,
                held_back: files.blocked + downloads.held,
                deleted_here: files.deleted,
            }),
            downloading_bytes: (downloads.running > 0).then_some(Bytes {
                received: downloads.received,
                total: downloads.total,
            }),
            mode: match pair.mode {
                Mode::Download => "download",
                Mode::TwoWay => "two_way",
            },
            local: path(&pair.local),
            remote: pair.remote_path.as_deref().map(path),
            remote_id: pair.remote,
            problems: pair.problems,
            name: pair.name,
        }
    }
}

impl From<sync_client::Problem> for Problem {
    fn from(problem: sync_client::Problem) -> Self {
        let again = problem.again;
        Self {
            folder: problem.pair,
            path: problem.path.as_deref().map(path),
            remote_id: problem.remote,
            reason: reason(problem.reason),
            files: problem.files,
            text: problem.text,
            retry_at: again.map(|at| at.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()),
        }
    }
}

fn reason(reason: Reason) -> &'static str {
    match reason {
        Reason::Limited => "limited",
        Reason::Offline => "offline",
        Reason::CannotCheck => "cannot_check",
        Reason::FolderMissing => "folder_missing",
        Reason::CannotCompare => "cannot_compare",
        Reason::DiskFull => "disk_full",
        Reason::ReadOnly => "read_only",
        Reason::Failed => "failed",
        Reason::GaveUp => "gave_up",
        Reason::Conflict => "conflict",
        Reason::Edited => "edited",
        Reason::OwnVersion => "own_version",
        Reason::NameTaken => "name_taken",
        Reason::FolderTaken => "folder_taken",
        Reason::FolderCase => "folder_case",
        Reason::FolderName => "folder_name",
        Reason::FolderRemoved => "folder_removed",
        Reason::Linked => "linked",
        Reason::MovedHere => "moved_here",
        Reason::CannotMove => "cannot_move",
        Reason::Unusable => "unusable",
        Reason::SamePath => "same_path",
        Reason::NoChecksum => "no_checksum",
        Reason::DeletedNoChecksum => "deleted_no_checksum",
        Reason::Unreadable => "unreadable",
        Reason::CancelledUpdate => "cancelled_update",
        Reason::Unclear => "unclear",
        Reason::EditedCopy => "edited_copy",
    }
}
