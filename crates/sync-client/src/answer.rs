//! What the daemon answers to `Find`, `Add` and `Remove`. `Display` is the sentence for the user.
//! Names and paths are not escaped.

use serde::{Deserialize, Serialize};
use std::fmt;
use std::path::PathBuf;

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub enum Answer {
    Found(Found),
    Add(Addition),
    Remove(Removal),
    /// Nothing changed, and there is nothing to apply.
    Refused(Refusal),
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub enum Found {
    Folder {
        id: u64,
        path: PathBuf,
    },
    /// `path` ends at the first name that put.io does not have. `near` are similar names there.
    Missing {
        path: PathBuf,
        near: Vec<String>,
    },
    File {
        path: PathBuf,
    },
    Ambiguous {
        path: PathBuf,
    },
}

/// Apply the token to start. The numbers are from the time of the preview.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct Addition {
    pub token: String,
    pub name: String,
    /// Without links, so it can differ from the path in the command.
    pub local: PathBuf,
    pub remote: u64,
    pub remote_path: PathBuf,
    /// The local folder does not exist. Apply creates it.
    pub create: bool,
    pub total: Amount,
    /// Here already with the same name and size. Sync reads them first, and downloads none that
    /// match.
    pub present: Amount,
    pub download: Amount,
    /// Files that do not arrive, by reason.
    pub skipped: Vec<(Skipped, u64)>,
    /// Free bytes on the drive of the local folder.
    pub free: u64,
    pub fits: bool,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct Amount {
    pub files: u64,
    /// Without the files that have no checksum yet.
    pub bytes: u64,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq, PartialOrd, Ord)]
pub enum Skipped {
    /// Another file or folder has the place.
    Conflict,
    /// The file or its folder cannot have its name on this computer.
    Name,
    /// put.io lists no checksum yet. The file arrives when it does.
    NoChecksum,
    /// The user deleted it here while this folder was synced before.
    Deleted,
    /// An exclude rule in the settings.
    Excluded,
}

/// Apply the token to forget the folder pair. Both copies stay.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct Removal {
    pub token: String,
    pub name: String,
    pub local: PathBuf,
    pub remote: u64,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub enum Refusal {
    Path,
    NotFolder { path: PathBuf },
    NotWritable { path: PathBuf },
    Profile,
    LocalOverlap { pair: String },
    RemoteOverlap { pair: String },
    OtherAccount,
    TooLarge,
    Contents { reason: String },
    OtherPair { pair: String, reason: String },
    SettingsChanged,
    NoPair { name: String },
}

impl fmt::Display for Found {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Folder { path, .. } => write!(f, "{}", path.display()),
            Self::Missing { path, near } => {
                write!(f, "put.io has no {}.", path.display())?;
                if !near.is_empty() {
                    write!(f, " Did you mean {}?", near.join(" or "))?;
                }
                Ok(())
            }
            Self::File { path } => write!(f, "{} is a file. Choose a folder.", path.display()),
            Self::Ambiguous { path } => write!(
                f,
                "put.io has more than one item named {}. Rename one of them.",
                path.display()
            ),
        }
    }
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Path => f.write_str("Choose an absolute folder path without \"..\"."),
            Self::NotFolder { path } => {
                write!(f, "{} is not a folder. Choose a folder.", path.display())
            }
            Self::NotWritable { path } => write!(f, "Sync cannot write to {}.", path.display()),
            Self::Profile => f.write_str("Choose a folder outside the Sync profile."),
            Self::LocalOverlap { pair } => {
                write!(f, "This folder is inside the folder of {pair}, or holds it.")
            }
            Self::RemoteOverlap { pair } => write!(
                f,
                "This put.io folder is inside the one of {pair}, or holds it."
            ),
            Self::OtherAccount => f.write_str("Another put.io account uses this folder."),
            Self::TooLarge => f.write_str(
                "This put.io folder has more than 32,768 items or 4,096 folders. Choose a smaller one.",
            ),
            Self::Contents { reason } => write!(f, "Sync cannot use this folder. {reason}"),
            Self::OtherPair { pair, reason } => write!(f, "{pair} has a problem. {reason}"),
            Self::SettingsChanged => {
                f.write_str("config.toml has folder changes that are not applied.")
            }
            Self::NoPair { name } => write!(f, "There is no folder named {name}."),
        }
    }
}
