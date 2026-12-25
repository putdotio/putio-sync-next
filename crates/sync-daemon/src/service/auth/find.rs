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

/// The items in this folder that a typed name can mean.
fn matching<'a>(files: &'a [File], part: &str) -> Vec<&'a File> {
    let named = |same: fn(&str, &str) -> bool| {
        let same = |file: &&File| {
            same(&file.name, part) || same(&listed_name(file.id, &file.name, file.folder), part)
        };
        files.iter().filter(same).collect::<Vec<_>>()
    };
    let exact = named(|name, part| name == part);
    // A keyboard and put.io can store the same accents in different ways.
    if exact.is_empty() {
        named(same_text)
    } else {
        exact
    }
}

/// The names in this folder that the user may have meant, the closest first.
fn near(files: &[File], wanted: &str) -> Vec<String> {
    let wanted = wanted.to_lowercase();
    let length = wanted.chars().count();
    let mut found: Vec<_> = files
        .iter()
        .filter(|file| file.folder && file.name.chars().count().abs_diff(length) <= 2)
        .map(|file| (distance(&file.name.to_lowercase(), &wanted), file))
        .filter(|(distance, _)| *distance <= 2 && *distance < length)
        .collect();
    found.sort_by_key(|(distance, file)| (*distance, &file.name));
    let listed = |file: &File| listed_name(file.id, &file.name, true).into_owned();
    let names = found.into_iter().map(|(_, file)| listed(file));
    let works = |name: &String| matching(files, name).len() == 1;
    names.filter(works).take(NEAR).collect()
}

impl Owner {
    /// List one folder for each part of the path.
    pub(super) async fn find(&mut self, path: &str) -> io::Result<Answer> {
        // An unset shell variable gives an empty path, which must not mean everything.
        if path.trim().is_empty() {
            return Err(io::Error::other(
                "Name a put.io folder. The whole account is \"/\".",
            ));
        }
        let auth = self.auth.as_mut().ok_or_else(signed_out)?;
        auth.account().ok_or_else(signed_out)?;
        let (mut id, mut found) = (FileId::ROOT, PathBuf::from("/"));
        for part in path.split('/').filter(|part| !part.is_empty()) {
            let files = auth.level(id, &found).await?;
            found.push(part);
            let answer = match matching(&files, part)[..] {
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

#[test]
fn every_offered_name_finds_its_folder() {
    let item = |id, name: &str, folder| File {
        id: FileId::new(id),
        parent: Some(FileId::ROOT),
        name: name.into(),
        folder,
        size: 0,
        updated_at: None,
        crc32: None,
    };
    let long = "n".repeat(300);
    let files = [
        item(1, "AC/DC", true),
        item(2, "AC\u{7}DC", true),
        item(3, "Twice", true),
        item(4, "Twice", true),
        item(5, "Both", true),
        item(6, "Both", false),
        item(7, &long, true),
        item(8, "Taken/", true),
        item(9, "Taken_-8", false),
    ];
    for (wanted, expected) in [
        ("AC_DC", vec![("AC_DC-2", 2), ("AC_DC-1", 1)]),
        ("AC DC", vec![("AC_DC-2", 2), ("AC_DC-1", 1)]),
        ("Twic", vec![]),
        ("Bothh", vec![]),
        ("Taken", vec![]),
        (
            &long[1..],
            vec![(&*listed_name(FileId::new(7), &long, true), 7)],
        ),
    ] {
        let names: Vec<_> = expected.iter().map(|(name, _)| *name).collect();
        assert_eq!(near(&files, wanted), names, "{wanted}");
        for (name, id) in expected {
            assert!(!name.contains(|c: char| c == '/' || c.is_control()));
            let found: Vec<_> = matching(&files, name).iter().map(|file| file.id).collect();
            assert_eq!(found, [FileId::new(id)], "{name}");
        }
    }
}
