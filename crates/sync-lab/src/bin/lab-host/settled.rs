//! What a download-only folder holds once Sync is done, worked out without the daemon's code.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// Every text that the user writes starts with this. No put.io file does.
pub const MINE: &[u8] = b"mine ";

/// The files on put.io by path, with their IDs.
pub type Remote = BTreeMap<PathBuf, (u64, Vec<u8>)>;
pub type Files = BTreeMap<PathBuf, Vec<u8>>;

pub fn mine(bytes: &[u8]) -> bool {
    bytes.starts_with(MINE)
}

/// The local folder, and what the user can remember about it.
#[derive(Clone, Default)]
pub struct Model {
    pub files: Files,
    folders: BTreeSet<PathBuf>,
    /// The newest version that Sync put at each path.
    last: Files,
    /// Versions that the user deleted before Sync can have saved that they arrived.
    unsaved: Files,
}

/// The folder after Sync looked at put.io, and why each file is there or not.
#[derive(Default)]
pub struct Settled {
    pub model: Model,
    /// The IDs of the files that arrive, by path.
    pub arrives: BTreeMap<PathBuf, u64>,
    /// Some arriving file replaces an old version.
    pub updated: bool,
    /// Some file of the user keeps its name, although put.io has another file for it.
    pub kept: bool,
    /// Some file stays deleted.
    pub deleted: bool,
    /// Some file stays away, because the user deleted its folder.
    pub folder_deleted: bool,
}

fn folders_above(path: &Path) -> impl Iterator<Item = &Path> {
    let above = path.ancestors().skip(1);
    above.filter(|folder| !folder.as_os_str().is_empty())
}

impl Model {
    /// This file is in the folder now. The user can have put it there, or can have seen it arrive.
    pub fn put(&mut self, path: &Path, bytes: &[u8]) {
        let folders = folders_above(path).map(Path::to_owned);
        self.folders.extend(folders);
        if !mine(bytes) {
            self.unsaved.remove(path);
            self.last.insert(path.to_owned(), bytes.to_vec());
        }
        self.files.insert(path.to_owned(), bytes.to_vec());
    }

    /// Whether Sync already put this version here.
    pub fn arrived(&self, path: &Path, bytes: &[u8]) -> bool {
        self.last.get(path).is_some_and(|last| last == bytes)
    }

    /// The user deleted this version while a kill kept Sync from saving that it arrived.
    pub fn unsaved(&mut self, path: &Path, bytes: Vec<u8>) {
        self.unsaved.insert(path.to_owned(), bytes);
    }

    pub fn may_return(&self, path: &Path, bytes: &[u8]) -> bool {
        self.unsaved
            .get(path)
            .is_some_and(|unsaved| unsaved == bytes)
    }

    /// Sync downloads this deleted version again.
    pub fn returns(&mut self, path: &Path) {
        self.unsaved.remove(path);
        self.last.remove(path);
    }

    pub fn delete_folder(&mut self, folder: &Path) {
        self.files.retain(|path, _| !path.starts_with(folder));
        self.folders.retain(|path| !path.starts_with(folder));
    }

    /// Whether the user deleted the folder of this file. Only then is a folder missing that ever
    /// held a file from put.io.
    fn lost_folder(&self, path: &Path) -> bool {
        let missing = folders_above(path).filter(|folder| !self.folders.contains(*folder));
        let top = missing.last();
        top.is_some_and(|top| self.last.keys().any(|path| path.starts_with(top)))
    }

    /// Whether a new version of this file arrives.
    pub fn accepts(&self, path: &Path) -> bool {
        !self.files.get(path).is_some_and(|bytes| mine(bytes)) && !self.lost_folder(path)
    }

    /// A file arrives unless the user has one there, deleted this version or deleted its folder.
    pub fn settle(&self, remote: &Remote) -> Settled {
        let mut settled = Settled {
            model: self.clone(),
            ..Settled::default()
        };
        for (path, (id, bytes)) in remote {
            match self.files.get(path) {
                Some(local) if mine(local) => settled.kept = true,
                Some(local) if local == bytes => (),
                None if self.lost_folder(path) => settled.folder_deleted = true,
                None if self.last.get(path) == Some(bytes) => settled.deleted = true,
                local => {
                    settled.updated |= local.is_some();
                    settled.arrives.insert(path.clone(), *id);
                    settled.model.put(path, bytes);
                }
            }
        }
        settled
    }
}
