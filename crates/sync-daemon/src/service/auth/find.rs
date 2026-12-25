//! Answers `Find`.

use super::{Owner, signed_out};
use putio_sdk::{File, FileId};
use std::io;
use std::path::PathBuf;
use sync_client::{Answer, Found};
use sync_core::filenames::same_text;
use sync_core::folders::listed_name;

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
            let named = |same: fn(&str, &str) -> bool| {
                let same = |file: &&File| {
                    same(&file.name, part)
                        || same(&listed_name(file.id, &file.name, file.folder), part)
                };
                files.iter().filter(same).collect::<Vec<_>>()
            };
            let exact = named(|name, part| name == part);
            // A keyboard and put.io can store the same accents in different ways.
            let matches = if exact.is_empty() {
                named(same_text)
            } else {
                exact
            };
            let answer = match matches[..] {
                [_, _, ..] => Found::Ambiguous { path: found },
                [file] if file.folder => {
                    id = file.id;
                    continue;
                }
                [_] => Found::File { path: found },
                [] => Found::Missing {
                    path: found,
                    near: near(&files, part),
                },
            };
            return Ok(Answer::Found(answer));
        }
        let id = id.get();
        Ok(Answer::Found(Found::Folder { id, path: found }))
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
    assert_eq!(near(&files, "Moveis"), ["Movies", "movie"]);
    assert_eq!(near(&files, "Mu"), [""; 0]);
    assert_eq!(near(&files, "xy"), [""; 0]);
}
