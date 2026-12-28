//! What the daemon answers to `Find`, `Add`, `Remove` and `Review`. `Display` is the sentence for the user.
//! Names and paths are not escaped.

use serde::{Deserialize, Serialize};
use std::fmt;
use std::path::PathBuf;

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub enum Answer {
    Found(Found),
    Add(Addition),
    Remove(Removal),
    Review(Review),
    /// The settings file has no folder changes.
    Unchanged,
    /// The settings file is gone, and `WriteBack` can repair that.
    Missing,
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
    pub warnings: Vec<String>,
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
    CancelledUpdate,
    /// An exclude rule in the settings.
    Excluded,
}

/// Apply the token to forget the folder pair. Both copies stay.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct Removal {
    pub token: String,
    /// Show this before the user confirms. Without a sign-in, it can be any account.
    pub account: u64,
    pub name: String,
    pub local: PathBuf,
    pub remote: u64,
    /// The user name of the account and the put.io path. `None` when Sync does not know them now.
    pub user: Option<String>,
    pub remote_path: Option<PathBuf>,
}

/// Apply the token to use every change in the settings file, all or none.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct Review {
    pub token: String,
    /// New pairs, and pairs with another folder or mode.
    pub changed: Vec<Changed>,
    pub removed: Vec<Removal>,
    /// Limits or exclude patterns change too.
    pub rules: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct Changed {
    pub now: Addition,
    /// Sync shows only a plan for it.
    pub two_way: bool,
    pub paused: bool,
    /// The folders until now. `None` for a new pair.
    pub before: Option<Removal>,
    /// Files that were here before download again, also those that the user deleted.
    pub again: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub enum Refusal {
    /// The reason of one pair among several.
    Pair {
        name: String,
        reason: Box<Refusal>,
    },
    Path,
    WholeDrive,
    /// The local path has characters that the settings cannot store.
    Characters,
    NotFolder {
        path: PathBuf,
    },
    NotWritable {
        path: PathBuf,
    },
    Profile,
    LocalOverlap {
        pair: String,
    },
    RemoteOverlap {
        pair: String,
    },
    OtherAccount,
    /// The put.io folder is above a limit, such as "more than 32,768 items".
    TooLarge {
        path: PathBuf,
        excess: String,
    },
    Waiting {
        path: PathBuf,
        advice: String,
    },
    Contents {
        reason: String,
    },
    /// Downloads to a drive with this format fail.
    Drive {
        format: String,
    },
    /// This link or special file is in the local folder.
    Link {
        path: PathBuf,
    },
    /// This folder below the local folder has the marker of a folder pair.
    Nested {
        path: PathBuf,
    },
    /// This hidden folder came with a copy of a paired folder.
    Copied {
        path: PathBuf,
    },
    /// Another pair has a problem.
    OtherPair {
        pair: String,
        reason: String,
    },
    /// Sync knows this folder under the name of another pair.
    NameTaken {
        pair: String,
    },
    NoPair {
        name: String,
        /// The names that exist.
        known: Vec<String>,
    },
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
            Self::Pair { name, reason } => write!(f, "{name}: {reason}"),
            Self::Path => f.write_str("Choose an absolute folder path without \"..\"."),
            Self::WholeDrive => f.write_str("Choose a folder, not the whole drive."),
            Self::Characters => f.write_str(
                "The path of the local folder has a line break, a tab or another character that Sync cannot store. Choose another folder.",
            ),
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
            Self::TooLarge { path, excess } => write!(
                f,
                "The put.io folder {} has {excess}. Choose a smaller one, or move items out of it on put.io.",
                path.display()
            ),
            Self::Waiting { path, advice } => {
                write!(f, "{} {} {advice}", path.display(), crate::NOT_OPEN)
            }
            Self::Contents { reason } => write!(f, "Sync cannot use this local folder. {reason}"),
            Self::Drive { format } => write!(
                f,
                "Sync cannot download to this drive yet, because its format is {format}. Choose a folder on another drive."
            ),
            Self::Link { path } => write!(
                f,
                "{} in the local folder is a link or a special file. Move it out, or choose another folder.",
                path.display()
            ),
            Self::Nested { path } => {
                let path = path.display();
                write!(
                    f,
                    "{path} in the local folder was a Sync folder. If no folder pair uses it now, delete the hidden file {path}/.putio-sync-root and try again. Files that you deleted there can then come back."
                )
            }
            Self::Copied { path } => {
                let path = path.display();
                write!(
                    f,
                    "The local folder is a copy of a Sync folder and has its hidden folder {path}. Move {path} out of the local folder and try again, or choose another folder. It can hold old versions of your files."
                )
            }
            Self::OtherPair { pair, reason } => {
                write!(f, "Sync cannot check the folder pair {pair}. {reason}")
            }
            Self::NameTaken { pair } => write!(
                f,
                "Sync knows this folder as {pair}, and another folder pair has that name now. With a new name, files that you deleted here would come back. Remove {pair} first, or choose another local folder."
            ),
            Self::NoPair { name, known } if known.is_empty() => {
                write!(f, "There is no folder named {name}, and no other one to remove.")
            }
            Self::NoPair { name, known } => write!(
                f,
                "There is no folder named {name}. Your folders: {}.",
                known.join(", ")
            ),
        }
    }
}
