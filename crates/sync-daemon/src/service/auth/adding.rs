//! Answers `Find`, `Add` and `Remove`. The preview that they make is applied like every other one.

use super::catalog::is_too_large;
use super::{Owner, Scope, changed, signed_out};
use crate::service::folders::{addition, refusal};
use putio_sdk::{File, FileId};
use std::io;
use std::path::{Path, PathBuf};
use sync_client::{Answer, Found, Refusal, Removal};
use sync_core::folders::listed_name;
use sync_core::profile::Profile;

const NEAR: usize = 3;

/// How many letters must be changed, added or left out.
fn distance(a: &str, b: &str) -> usize {
    let b: Vec<_> = b.chars().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, x) in a.chars().enumerate() {
        let mut corner = std::mem::replace(&mut row[0], i + 1);
        for (j, y) in b.iter().enumerate() {
            let change = corner + usize::from(x != *y);
            corner = row[j + 1];
            row[j + 1] = change.min(corner + 1).min(row[j] + 1);
        }
    }
    row[b.len()]
}

/// The names in this folder that the user may have meant, the closest first.
fn near(files: &[File], wanted: &str) -> Vec<String> {
    let wanted = wanted.to_lowercase();
    let length = wanted.chars().count();
    let mut found: Vec<_> = files
        .iter()
        .filter(|file| file.folder && file.name.chars().count().abs_diff(length) <= 2)
        .map(|file| (distance(&file.name.to_lowercase(), &wanted), &file.name))
        .filter(|(distance, _)| *distance <= 2 && *distance < length)
        .collect();
    found.sort();
    found.dedup();
    let names = found.into_iter().take(NEAR);
    names.map(|(_, name)| name.clone()).collect()
}

impl Owner {
    /// List one folder for each part of the path.
    pub(super) async fn find(&mut self, path: &str) -> io::Result<Answer> {
        let auth = self.auth.as_mut().ok_or_else(signed_out)?;
        let (mut id, mut found) = (FileId::ROOT, PathBuf::from("/"));
        for part in path.split('/').filter(|part| !part.is_empty()) {
            let files = auth.level(id).await?;
            found.push(part);
            let same = |file: &&File| {
                file.name == part || listed_name(file.id, &file.name, file.folder) == part
            };
            let mut named = files.iter().filter(same);
            let answer = match (named.next(), named.next()) {
                (Some(_), Some(_)) => Found::Ambiguous { path: found },
                (Some(file), None) if file.folder => {
                    id = file.id;
                    continue;
                }
                (Some(_), None) => Found::File { path: found },
                (None, _) => Found::Missing {
                    path: found,
                    near: near(&files, part),
                },
            };
            return Ok(Answer::Found(answer));
        }
        let id = id.get();
        Ok(Answer::Found(Found::Folder { id, path: found }))
    }

    pub(super) async fn add(
        &mut self,
        profile: &mut Profile,
        account: u64,
        remote: u64,
        local: &Path,
    ) -> io::Result<Answer> {
        if let Err(error) = profile.place(local) {
            return refusal(error).map(Answer::Refused);
        }
        let roots = [FileId::new(remote)];
        match self.review(profile, account, &roots).await {
            Err(error) if is_too_large(&error) => {
                return Ok(Answer::Refused(Refusal::TooLarge));
            }
            result => self.install(profile, result)?,
        }
        let catalog = self.listing.catalog().ok_or_else(signed_out)?;
        match profile.add(catalog, remote, local) {
            Ok(added) => Ok(Answer::Add(addition(catalog, added))),
            Err(error) => refusal(error).map(Answer::Refused),
        }
    }

    pub(super) async fn remove(
        &mut self,
        profile: &mut Profile,
        account: u64,
        name: String,
    ) -> io::Result<Answer> {
        let result = self.review(profile, account, &[]).await;
        self.install(profile, result)?;
        let catalog = self.listing.catalog().ok_or_else(signed_out)?;
        match profile.remove(catalog, &name) {
            Ok((proposal, pair)) => Ok(Answer::Remove(Removal {
                token: proposal.token.clone(),
                name,
                local: pair.local,
                remote: pair.remote,
            })),
            Err(error) => refusal(error).map(Answer::Refused),
        }
    }

    /// List these folders in full, and the place of every folder that is paired already.
    async fn review(
        &mut self,
        profile: &Profile,
        account: u64,
        roots: &[FileId],
    ) -> io::Result<sync_core::folders::Catalog> {
        if self.account().ok_or_else(signed_out)? != account {
            return Err(changed());
        }
        let existing = profile.remote_roots(account, None)?;
        self.scan(account, roots, Scope::Review { existing }).await
    }
}

#[test]
fn similar_names_are_offered_and_others_are_not() {
    let folder = |id, name: &str, folder| File {
        id: FileId::new(id),
        parent: Some(FileId::ROOT),
        name: name.into(),
        folder,
        size: 0,
        updated_at: None,
        crc32: None,
    };
    let files = [
        folder(1, "Movies", true),
        folder(2, "movie", true),
        folder(3, "Moveis", false),
        folder(4, "Music", true),
        folder(5, "TV", true),
    ];
    assert_eq!(near(&files, "MOVIES"), ["Movies", "movie"]);
    assert_eq!(near(&files, "Moveis"), ["Movies"]);
    assert_eq!(near(&files, "Mu"), [""; 0]);
    assert_eq!(near(&files, "xy"), [""; 0]);
}
