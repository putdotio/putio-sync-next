//! Files that follow their place on put.io. The rename needs no request in the journal: after a
//! crash, the next scan finds the file at its new place and only records it.

use super::removals::Listing;
use super::{Boundary, Profile, Source, stale, unattended};
use crate::filenames::Directory;
use crate::folders::{
    Mode, Move, Poll, Reason, Stamp, Subfolder, Successor, descendant, directory_key,
};
use crate::profile::reads::Digest;
use rustix::fs::{AtFlags, RenameFlags, renameat_with, statat};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

/// How many files one survey moves at most, so that commands and downloads get their turn.
pub(super) const MOVES: usize = 16;

fn failed(error: io::Error) -> Reason {
    Reason::Failed(unattended(error).to_string())
}

/// The same file at another name.
fn is_file(dir: &File, name: &str, inode: u64) -> io::Result<Option<Stamp>> {
    match statat(dir, name, AtFlags::SYMLINK_NOFOLLOW) {
        Err(rustix::io::Errno::NOENT) => Ok(None),
        Err(error) => Err(error.into()),
        Ok(entry) => Ok(Stamp::of(&entry).filter(|_| entry.st_ino == inode)),
    }
}

/// Rename a checked file without replacing anything. `None` when it changed since the check or its
/// new name is taken.
fn rename(
    (from, name): (&File, &str),
    (to, target): (&File, &str),
    next: &Move,
) -> io::Result<Option<Stamp>> {
    let inode = next.file.identity;
    match renameat_with(from, name, to, target, RenameFlags::NOREPLACE) {
        Err(rustix::io::Errno::EXIST | rustix::io::Errno::NOENT) => return Ok(None),
        result => result.map_err(crate::folders::write_error)?,
    }
    let moved = is_file(to, target, inode)?
        .filter(|now| (now.size, now.modified) == (next.stamp.size, next.stamp.modified));
    if moved.is_none() {
        // Somebody changed the file after the check. An edited file stays where it was.
        let _ = renameat_with(to, target, from, name, RenameFlags::NOREPLACE);
    }
    Ok(moved)
}

impl Profile {
    /// Move some files to the place that put.io lists, then record them together. Return the files
    /// that moved.
    pub(super) fn move_files(
        &mut self,
        key: &[u8],
        scan: &mut Poll,
        listing: &Listing<'_>,
        read: &impl Fn() -> io::Result<Source>,
        observe: &mut impl FnMut(Boundary) -> io::Result<()>,
    ) -> io::Result<BTreeSet<u64>> {
        let source = listing.source;
        let pending = listing.pending;
        let current = |next: &Move| !pending(next.id) && !next.over.is_some_and(pending);
        let mut ready = std::mem::take(&mut scan.moves.ready);
        // The same survey can have recorded an older deletion of the file after its scan.
        ready.retain(|next| {
            let known = self.journal.last_download(key, next.id);
            current(next)
                && known.is_some_and(|op| !op.is_removed() && op.receipt() == Some(next.file))
        });
        if ready.is_empty() || !self.journal.can_resume(key) {
            return Ok(BTreeSet::new());
        }
        let root = &scan.baseline.directory;
        if read()?.catalog != source.catalog {
            return Err(stale());
        }
        let settings = Self::saved_settings(&self.active, root.account)?;
        let open = self
            .bindings
            .open(&self.root, &settings, root.account, &root.pair);
        let (binding, dir) = open?;
        if binding.key()? != scan.identity || settings.pairs[&root.pair].mode != Mode::Download {
            return Err(stale());
        }
        let mut folders = BTreeMap::<PathBuf, (File, Vec<u8>)>::new();
        let (mut moved, mut digests) = (Vec::new(), Vec::new());
        let mut changed = BTreeMap::<u64, File>::new();
        let mut refused = BTreeSet::new();
        let mut ready = ready.into_iter().peekable();
        let mut keep = |next: &Move, reason: Reason| {
            self.reads.defer_move(
                root.account,
                &root.pair,
                next.file.identity,
                Some(reason.clone()),
            );
            scan.moves.keep(next, reason);
        };
        // A step creates folders only for its own files.
        while moved.is_empty() && ready.peek().is_some() {
            let (mut batch, mut files) = (Vec::new(), BTreeMap::new());
            while batch.len() < MOVES
                && let Some(next) = ready.next()
            {
                if refused.contains(&next.folder) && !self.journal.is_restoring(key, next.id) {
                    keep(&next, Reason::FolderRemoved);
                    continue;
                }
                if !folders.contains_key(&next.folder) {
                    let opened =
                        self.open_destination(source, &root.pair, next.id)
                            .and_then(|open| match open {
                                true => descendant(&dir, &next.folder).map(Some),
                                false => Ok(None),
                            });
                    match opened {
                        Ok(Some(to)) => {
                            let at = directory_key(&to)?;
                            folders.insert(next.folder.clone(), (to, at));
                        }
                        Ok(None) => {
                            keep(&next, Reason::FolderRemoved);
                            refused.insert(next.folder);
                            continue;
                        }
                        Err(error) => {
                            keep(&next, failed(error));
                            continue;
                        }
                    }
                }
                let (_, at) = &folders[&next.folder];
                let (identity, subfolder) = if next.folder.as_os_str().is_empty() {
                    (scan.identity.clone(), None)
                } else {
                    let subfolder = Subfolder {
                        root: root.parent,
                        root_identity: scan.identity.clone(),
                        path: next.folder.clone(),
                    };
                    (subfolder.key_of(at.clone())?, Some(subfolder))
                };
                batch.push(Successor {
                    from: next.id,
                    directory: Directory {
                        parent: next.parent,
                        ..root.clone()
                    },
                    identity,
                    subfolder,
                    mapping: next.mapping.clone(),
                    file: next.file,
                    removed: false,
                    over: next.over,
                    joined: false,
                });
                files.insert(next.id, next);
            }
            self.keep_free_names(key, &mut batch)?;
            let free: BTreeSet<_> = batch.iter().map(|next| next.from).collect();
            for (_, next) in files.iter().filter(|(id, _)| !free.contains(id)) {
                keep(next, Reason::NameTaken);
            }
            for next in batch {
                self.running()?;
                let file = &files[&next.from];
                self.reads
                    .defer_move(root.account, &root.pair, file.file.identity, None);
                let old = file.path.parent().unwrap_or(Path::new(""));
                let name = file.path.file_name().and_then(|name| name.to_str());
                let name = name.ok_or_else(stale)?;
                let (to, _) = &folders[&file.folder];
                let unchanged = descendant(&dir, old).and_then(|from| {
                    let same = is_file(&from, name, file.file.identity)? == Some(file.stamp);
                    Ok(same.then_some(from))
                });
                observe(Boundary::Moving)?;
                if !current(file) {
                    continue;
                }
                let attempt = || {
                    let Some(from) = unchanged? else {
                        return Ok(None);
                    };
                    let target = next.mapping.local.as_str();
                    let stamp = rename((&from, name), (to, target), file)?;
                    if stamp.is_some() {
                        self.seen.moved(to, target)?;
                        changed.insert(from.metadata()?.ino(), from);
                        changed.insert(to.metadata()?.ino(), to.try_clone()?);
                    }
                    Ok(stamp)
                };
                match attempt() {
                    Ok(Some(stamp)) => {
                        digests.push(Digest {
                            scope: scan.scope.clone(),
                            inode: file.file.identity,
                            stamp,
                            content: file.file.content,
                        });
                        moved.push(next);
                    }
                    Ok(None) => (),
                    Err(error) => keep(file, failed(error)),
                }
            }
        }
        if moved.is_empty() {
            return Ok(BTreeSet::new());
        }
        for folder in changed.values() {
            folder.sync_all()?;
        }
        observe(Boundary::Moved)?;
        let ids = moved.iter().map(|next| next.from).collect();
        self.record_places(key, moved, &digests, observe)?;
        Ok(ids)
    }
}
