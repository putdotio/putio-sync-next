//! A folder that put.io lists at another place.

use super::moved::kept;
use super::renewed::{complete, entry};
use super::*;
use crate::folders::Reason;
use crate::profile::Survey;
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::time::Duration;

/// The ID, the parent, the name, and the bytes of a file.
type Item<'a> = (u64, u64, &'a str, Option<&'a [u8]>);
const SHOW: Item = (10, 0, "Show", None);
const ONE: Item = (11, 10, "S1", None);
const TWO: Item = (12, 10, "S2", None);
const A: Item = (2, 11, "a", Some(b"one"));
const B: Item = (3, 12, "b", Some(b"other"));

impl Pair {
    fn holds(items: &[Item]) -> io::Result<Self> {
        let mut pair = Pair::new(&[])?;
        pair.sees(items)?;
        Ok(pair)
    }

    /// Follow put.io until nothing is left to do. Return the files that it downloaded.
    fn sees(&mut self, items: &[Item]) -> io::Result<Vec<u64>> {
        self.catalog = catalog(items)?;
        self.follow_all(|id| {
            let item = items.iter().find(|item| item.0 == id);
            item.and_then(|item| item.3).expect("a file")
        })
    }

    fn all(&self) -> io::Result<BTreeMap<String, String>> {
        let (mut found, mut left) = (BTreeMap::new(), vec![self.local.clone()]);
        while let Some(folder) = left.pop() {
            for item in fs::read_dir(folder)? {
                let path = item?.path();
                let name = path.strip_prefix(&self.local).map_err(io::Error::other)?;
                let name = name.to_str().expect("a path").to_owned();
                if name.starts_with(".putio") {
                    continue;
                }
                if path.is_dir() {
                    found.insert(name + "/", String::new());
                    left.push(path);
                } else {
                    found.insert(name, fs::read_to_string(path)?);
                }
            }
        }
        Ok(found)
    }

    fn once(&mut self, stop: Option<(Boundary, usize)>) -> io::Result<Survey> {
        let source = self.source()?;
        let read = || Ok(source.clone());
        let mut seen = 0;
        self.profile.survey(7, "films", &source, read, |at| {
            seen += usize::from(stop.is_some_and(|stop| stop.0 == at));
            match stop {
                Some((stop, count)) if stop == at && seen > count => Err(io::Error::other("crash")),
                _ => Ok(()),
            }
        })
    }
}

fn catalog(items: &[Item]) -> io::Result<Catalog> {
    let items = items.iter();
    complete(items.map(|&(id, parent, name, bytes)| entry(id, parent, name, bytes)))
}

fn all(files: &[(&str, &str)]) -> BTreeMap<String, String> {
    let files = files.iter();
    files.map(|&(a, b)| (a.to_owned(), b.to_owned())).collect()
}

#[test]
fn a_folder_moves_with_everything_inside() -> io::Result<()> {
    for restart in [false, true] {
        let edited = (4, 11, "edited", Some(&b"mine"[..]));
        let removed = (5, 11, "removed", Some(&b"gone"[..]));
        let mut pair = Pair::holds(&[SHOW, ONE, TWO, A, B, edited, removed])?;
        fs::write(pair.local.join("Show/S1/edited"), b"my")?;
        fs::write(pair.local.join("Show/S1/unknown"), b"own")?;
        fs::write(pair.local.join("Show/note"), b"note")?;
        fs::remove_file(pair.local.join("Show/S1/removed"))?;
        pair.survey()?;
        let inode = pair.inode("Show/S1/a")?;
        if restart {
            pair = pair.reopen()?;
        }
        let show = (10, 0, "Series", None);
        let listed = [show, ONE, TWO, A, B, edited, removed];
        assert_eq!(pair.sees(&listed)?, [0; 0]);
        let mut files = all(&[
            ("Series/", ""),
            ("Series/S1/", ""),
            ("Series/S1/a", "one"),
            ("Series/S1/edited", "my"),
            ("Series/S1/unknown", "own"),
            ("Series/S2/", ""),
            ("Series/S2/b", "other"),
            ("Series/note", "note"),
        ]);
        assert_eq!(pair.all()?, files);
        assert_eq!(pair.inode("Series/S1/a")?, inode);
        for (id, path) in [
            (2, "S1/a"),
            (4, "S1/edited"),
            (5, "S1/removed"),
            (3, "S2/b"),
        ] {
            assert_eq!(pair.place(id)?, PathBuf::from("Series").join(path));
        }
        assert_eq!(kept(&mut pair)?, []);
        pair = pair.reopen()?;

        let new = (2, 11, "a", Some(&b"second"[..]));
        let back = [(20, 0, "Show", None), (21, 20, "x", Some(&b"new"[..]))];
        let listed = [show, ONE, TWO, new, B, edited, removed, back[0], back[1]];
        assert_eq!(pair.sees(&listed)?, [2, 21]);
        files.extend(all(&[
            ("Series/S1/a", "second"),
            ("Show/", ""),
            ("Show/x", "new"),
        ]));
        assert_eq!(pair.all()?, files);
        pair.restore(5)?;
        assert_eq!(pair.sees(&listed)?, [5]);
        assert_eq!(fs::read(pair.local.join("Series/S1/removed"))?, b"gone");
        pair.reopen()?;
    }
    Ok(())
}

#[test]
fn only_the_folder_that_moved_takes_its_files_along() -> io::Result<()> {
    let other = (13, 0, "Other", None);
    let mut pair = Pair::holds(&[SHOW, ONE, TWO, A, B])?;
    fs::write(pair.local.join("Show/note"), b"note")?;
    let moved = (11, 13, "S1", None);
    assert_eq!(pair.sees(&[SHOW, other, moved, TWO, A, B])?, [0; 0]);
    let mut files = all(&[
        ("Other/", ""),
        ("Other/S1/", ""),
        ("Other/S1/a", "one"),
        ("Show/", ""),
        ("Show/S2/", ""),
        ("Show/S2/b", "other"),
        ("Show/note", "note"),
    ]);
    assert_eq!(pair.all()?, files);

    let inside = (13, 11, "Deep", None);
    let deep = [SHOW, ONE, inside, (12, 13, "S2", None), A, B];
    assert_eq!(pair.sees(&deep)?, [0; 0]);
    files = all(&[
        ("Other/", ""),
        ("Show/", ""),
        ("Show/S1/", ""),
        ("Show/S1/Deep/", ""),
        ("Show/S1/Deep/S2/", ""),
        ("Show/S1/Deep/S2/b", "other"),
        ("Show/S1/a", "one"),
        ("Show/note", "note"),
    ]);
    assert_eq!(pair.all()?, files);
    pair.reopen()?;
    Ok(())
}

#[test]
fn a_folder_that_is_still_listed_stays() -> io::Result<()> {
    let mut pair = Pair::holds(&[SHOW, ONE, TWO, A, B])?;
    fs::write(pair.local.join("Show/note"), b"note")?;
    let other = (13, 0, "Other", None);
    let moved = [(11, 13, "S1", None), (12, 13, "S2", None)];
    assert_eq!(pair.sees(&[SHOW, other, moved[0], moved[1], A, B])?, [0; 0]);
    let files = [
        ("Other/", ""),
        ("Other/S1/", ""),
        ("Other/S1/a", "one"),
        ("Other/S2/", ""),
        ("Other/S2/b", "other"),
        ("Show/", ""),
        ("Show/note", "note"),
    ];
    assert_eq!(pair.all()?, all(&files));
    Ok(())
}

#[test]
fn a_folder_whose_children_parted_stays() -> io::Result<()> {
    let mut pair = Pair::holds(&[SHOW, ONE, TWO, A, B])?;
    fs::write(pair.local.join("Show/note"), b"note")?;
    let folders = [(13, 0, "X", None), (14, 0, "Y", None)];
    let moved = [(11, 13, "S1", None), (12, 14, "S2", None)];
    let listed = [folders[0], folders[1], moved[0], moved[1], A, B];
    assert_eq!(pair.sees(&listed)?, [0; 0]);
    let files = [
        ("Show/", ""),
        ("Show/note", "note"),
        ("X/", ""),
        ("X/S1/", ""),
        ("X/S1/a", "one"),
        ("Y/", ""),
        ("Y/S2/", ""),
        ("Y/S2/b", "other"),
    ];
    assert_eq!(pair.all()?, all(&files));
    Ok(())
}

#[test]
fn a_folder_that_just_got_the_new_name_is_not_replaced() -> io::Result<()> {
    let mut pair = Pair::holds(&[SHOW, ONE, A])?;
    pair.catalog = catalog(&[(10, 0, "Series", None), ONE, A])?;
    let (source, place) = (pair.source()?, pair.local.join("Series"));
    let mut inode = None;
    let read = || Ok(source.clone());
    pair.profile.survey(7, "films", &source, read, |at| {
        if at == Boundary::Moving && inode.is_none() {
            fs::create_dir(&place)?;
            inode = Some(fs::metadata(&place)?.ino());
        }
        Ok(())
    })?;
    assert_eq!(Some(fs::metadata(&place)?.ino()), inode);
    Ok(())
}

#[test]
fn a_folder_changes_only_the_case_of_its_name() -> io::Result<()> {
    let mut pair = Pair::holds(&[SHOW, ONE, A])?;
    let listed = [(10, 0, "SHOW", None), ONE, A];
    assert_eq!(pair.sees(&listed)?, [0; 0]);
    let files = [("SHOW/", ""), ("SHOW/S1/", ""), ("SHOW/S1/a", "one")];
    assert_eq!(pair.all()?, all(&files));
    assert_eq!(pair.actions()?, []);
    pair = pair.reopen()?;
    let new = (2, 11, "a", Some(&b"second"[..]));
    assert_eq!(pair.sees(&[listed[0], ONE, new])?, [2]);
    Ok(())
}

#[test]
fn folders_in_a_chain_move_and_traded_folders_keep_every_file() -> io::Result<()> {
    let folder = |id, name| (id, 0, name, None);
    let (a, b) = (
        (2, 11, "a", Some(&b"one"[..])),
        (3, 12, "b", Some(&b"other"[..])),
    );
    let mut pair = Pair::holds(&[folder(11, "A"), folder(12, "B"), a, b])?;
    fs::write(pair.local.join("A/mine"), b"my")?;
    assert_eq!(
        pair.sees(&[folder(11, "B"), folder(12, "C"), a, b])?,
        [0; 0]
    );
    let chain = [
        ("B/", ""),
        ("B/a", "one"),
        ("B/mine", "my"),
        ("C/", ""),
        ("C/b", "other"),
    ];
    assert_eq!(pair.all()?, all(&chain));

    assert_eq!(
        pair.sees(&[folder(11, "C"), folder(12, "B"), a, b])?,
        [0; 0]
    );
    let trade = [
        ("B/", ""),
        ("B/b", "other"),
        ("B/mine", "my"),
        ("C/", ""),
        ("C/a", "one"),
    ];
    assert_eq!(pair.all()?, all(&trade));
    pair.reopen()?;
    Ok(())
}

#[test]
fn a_taken_place_is_never_replaced() -> io::Result<()> {
    let listed = [(10, 0, "Series", None), ONE, A];
    let mut pair = Pair::holds(&[SHOW, ONE, A])?;
    fs::write(pair.local.join("Series"), b"mine")?;
    assert_eq!(pair.sees(&listed)?, [0; 0]);
    assert_eq!(fs::read(pair.local.join("Series"))?, b"mine");
    assert_eq!(fs::read(pair.local.join("Show/S1/a"))?, b"one");
    let stays = [("Show/S1/a".into(), Reason::NameTaken)];
    assert_eq!(kept(&mut pair)?, stays);

    let mut pair = Pair::holds(&[SHOW, ONE, A])?;
    fs::create_dir_all(pair.local.join("Series/S1"))?;
    fs::write(pair.local.join("Series/S1/mine"), b"my")?;
    fs::write(pair.local.join("Show/S1/unknown"), b"own")?;
    assert_eq!(pair.sees(&listed)?, [0; 0]);
    let files = [
        ("Series/", ""),
        ("Series/S1/", ""),
        ("Series/S1/a", "one"),
        ("Series/S1/mine", "my"),
        ("Show/", ""),
        ("Show/S1/", ""),
        ("Show/S1/unknown", "own"),
    ];
    assert_eq!(pair.all()?, all(&files));
    Ok(())
}

#[test]
fn another_folder_at_the_old_place_stays() -> io::Result<()> {
    let mut pair = Pair::holds(&[SHOW, ONE, A])?;
    fs::rename(pair.local.join("Show"), pair.local.join("away"))?;
    fs::create_dir_all(pair.local.join("Show/S1"))?;
    fs::write(pair.local.join("Show/S1/mine"), b"my")?;
    pair.sees(&[(10, 0, "Series", None), ONE, A])?;
    assert_eq!(fs::read(pair.local.join("Show/S1/mine"))?, b"my");
    assert_eq!(fs::read(pair.local.join("away/S1/a"))?, b"one");
    Ok(())
}

#[test]
fn a_crash_while_a_folder_moves_leaves_only_records_to_write() -> io::Result<()> {
    for stop in [Boundary::Moving, Boundary::Moved, Boundary::Recording] {
        let removed = (5, 11, "removed", Some(&b"gone"[..]));
        let mut pair = Pair::holds(&[SHOW, ONE, TWO, A, B, removed])?;
        fs::write(pair.local.join("Show/S1/a"), b"my")?;
        fs::remove_file(pair.local.join("Show/S1/removed"))?;
        pair.survey()?;
        let show = (10, 0, "Series", None);
        pair.catalog = catalog(&[show, ONE, TWO, A, B, removed])?;
        assert!(pair.once(Some((stop, 0))).is_err());
        pair = pair.reopen()?;
        assert_eq!(pair.sees(&[show, ONE, TWO, A, B, removed])?, [0; 0]);
        let files = [
            ("Series/", ""),
            ("Series/S1/", ""),
            ("Series/S1/a", "my"),
            ("Series/S2/", ""),
            ("Series/S2/b", "other"),
        ];
        assert_eq!(pair.all()?, all(&files), "{stop:?}");
        for (id, path) in [(2, "S1/a"), (3, "S2/b"), (5, "S1/removed")] {
            assert_eq!(pair.place(id)?, PathBuf::from("Series").join(path));
        }
        pair.reopen()?;
    }
    Ok(())
}

#[test]
fn a_folder_that_moved_on_both_sides_is_only_recorded() -> io::Result<()> {
    let mut pair = Pair::holds(&[SHOW, ONE, A])?;
    pair.rename("Show", "Series")?;
    pair.catalog = catalog(&[(10, 0, "Series", None), ONE, A])?;
    pair.once(Some((Boundary::Moving, 0)))?;
    assert_eq!(pair.place(2)?, PathBuf::from("Series/S1/a"));

    let mut pair = Pair::holds(&[SHOW, ONE, A])?;
    pair.rename("Show", "Mine")?;
    pair.sees(&[(10, 0, "Series", None), ONE, A])?;
    assert_eq!(
        pair.all()?,
        all(&[("Mine/", ""), ("Mine/S1/", ""), ("Mine/S1/a", "one")])
    );
    Ok(())
}

#[test]
fn a_folder_waits_for_its_download() -> io::Result<()> {
    let mut pair = Pair::holds(&[SHOW, ONE, A])?;
    let next = (4, 11, "next", Some(&b"next"[..]));
    pair.catalog = catalog(&[SHOW, ONE, A, next])?;
    let request = pair.request(4)?;
    let fetched = pair.fetch(&request, b"next")?;
    let listed = [
        (10, 0, "Series", None),
        ONE,
        A,
        next,
        (6, 11, "new", Some(&b"new"[..])),
    ];
    pair.catalog = catalog(&listed)?;
    let survey = pair.once(None)?;
    assert_eq!(survey.next.len(), 0);
    assert_eq!(fs::read(pair.local.join("Show/S1/a"))?, b"one");
    assert!(!pair.local.join("Series").exists());
    let now = pair.ready(&request)?;
    pair.profile.finish_fetch(fetched, now, |_| Ok(()))?;
    assert_eq!(pair.sees(&listed)?, [4, 6]);
    let files = [
        ("Series/", ""),
        ("Series/S1/", ""),
        ("Series/S1/a", "one"),
        ("Series/S1/new", "new"),
        ("Series/S1/next", "next"),
    ];
    assert_eq!(pair.all()?, all(&files));
    Ok(())
}

#[test]
fn the_records_of_a_large_folder_follow_in_steps() -> io::Result<()> {
    const RECORDS: usize = super::super::super::folders::RECORDS;
    let names: Vec<_> = (0..RECORDS + 70).map(|at| format!("{at:04}")).collect();
    let mut items = vec![SHOW, ONE, TWO];
    let files = (100..).zip(&names);
    items.extend(files.map(|(id, name)| {
        let folder = if id < 110 { 12 } else { 11 };
        (id, folder, name.as_str(), Some(&b"same"[..]))
    }));
    let mut pair = Pair::new(&[])?;
    pair.catalog = catalog(&items)?;
    while !pair.sees(&items)?.is_empty() {}
    // put.io no longer lists S2, so its records can only follow together with the others.
    items.retain(|item| item.0 != 12 && item.1 != 12);
    items[0].2 = "Series";
    pair.catalog = catalog(&items)?;
    let left = |pair: &Pair| {
        let key = pair.key()?;
        let files = pair.profile.journal.finished_in(&key);
        io::Result::Ok(
            files
                .filter(|op| op.local_path().starts_with("Show"))
                .count(),
        )
    };
    assert_eq!(left(&pair)?, names.len());
    let survey = pair.once(None)?;
    assert!(survey.again);
    // The scan after the move also recorded files that it found at their new places.
    assert_eq!(
        (left(&pair)?, survey.next.len()),
        (70 - super::super::RECORDS, 0)
    );
    pair = pair.reopen()?;
    pair.once(None)?;
    assert_eq!(left(&pair)?, 0);
    let survey = pair.once(None)?;
    assert!(!survey.again);
    assert_eq!(survey.kept, []);
    assert!(!pair.local.join("Show").exists());
    pair.reopen()?;
    Ok(())
}

#[test]
fn a_folder_waits_for_a_claimed_request() -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    for step in [Boundary::Backup, Boundary::Installed] {
        let mut pair = Pair::holds(&[SHOW, ONE, A])?;
        let new = (2, 11, "a", Some(&b"second"[..]));
        pair.catalog = catalog(&[SHOW, ONE, new])?;
        let request = pair.request(2)?;
        let fetched = pair.fetch_apart(&request, b"second")?;
        let now = pair.ready(&request)?;
        pair.profile.finish_fetch(fetched, now, |_| Ok(()))?;
        let source = pair.source()?;
        let read = || Ok(source.clone());
        let profile = &mut pair.profile;
        profile.advance(7, &request, Goal::Verify, now, read, |_| Ok(()))?;
        let stop = |at| match at == step {
            true => Err(io::Error::other("crash")),
            false => Ok(()),
        };
        let result = profile.advance(7, &request, Goal::Commit, now, read, stop);
        assert!(result.is_err());
        pair = pair.reopen()?;
        assert!(pair.profile.operation(7, &request)?.claimed());

        let folder = pair.local.join("Show/S1");
        fs::set_permissions(&folder, fs::Permissions::from_mode(0o555))?;
        let listed = [(10, 0, "Series", None), ONE, new];
        pair.catalog = catalog(&listed)?;
        let survey = pair.once(Some((Boundary::Moving, 0)));
        let claimed = pair.profile.operation(7, &request)?.claimed();
        fs::set_permissions(&folder, fs::Permissions::from_mode(0o755))?;
        assert!(claimed, "{step:?}");
        assert_eq!(survey?.next.len(), 0);
        assert!(!pair.local.join("Series").exists());

        pair.sees(&listed)?;
        let files = [
            ("Series/", ""),
            ("Series/S1/", ""),
            ("Series/S1/a", "second"),
        ];
        assert_eq!(pair.all()?, all(&files), "{step:?}");
        pair.reopen()?;
    }
    Ok(())
}

#[test]
fn a_replaced_version_is_deleted_on_time_after_its_folder_moved() -> io::Result<()> {
    let mut pair = Pair::holds(&[SHOW, ONE, A])?;
    let new = (2, 11, "a", Some(&b"second"[..]));
    assert_eq!(pair.sees(&[SHOW, ONE, new])?, [2]);
    let request = pair.profile.latest(7)?.expect("an update").id;
    let copy = pair.private(&pair.profile.operation(7, &request)?.backup());
    assert_eq!(fs::read(&copy)?, b"one");
    pair.sees(&[(10, 0, "Series", None), ONE, new])?;
    assert_eq!(pair.place(2)?, PathBuf::from("Series/S1/a"));
    pair = pair.reopen()?;
    let day = Duration::from_secs(24 * 3600);
    let start = SystemTime::now();
    for (days, kept) in [(0, true), (29, true), (30, false)] {
        while pair.profile.clean_previous(start + days * day)? {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(copy.exists(), kept, "{days} days");
    }
    assert_eq!(fs::read(pair.local.join("Series/S1/a"))?, b"second");
    Ok(())
}
