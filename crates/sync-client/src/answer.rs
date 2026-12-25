//! What the daemon answers to `Find`. `Display` is the sentence for the user. Names and paths are not
//! escaped.

use serde::{Deserialize, Serialize};
use std::fmt;
use std::path::PathBuf;

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub enum Answer {
    Found(Found),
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
