//! A folder that put.io lists at another place.

use super::moved::kept;
use super::renewed::{complete, entry};
use super::*;
use crate::folders::Reason;
use crate::planner::Action;
use crate::profile::Survey;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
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
        all_in(&self.local)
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

fn all_in(root: &Path) -> io::Result<BTreeMap<String, String>> {
    let (mut found, mut left) = (BTreeMap::new(), vec![root.to_owned()]);
    while let Some(folder) = left.pop() {
        for item in fs::read_dir(folder)? {
            let path = item?.path();
            let name = path.strip_prefix(root).map_err(io::Error::other)?;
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
    let stays = [("Show/S1/a".into(), Reason::FolderTaken)];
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
    assert_eq!((left(&pair)?, survey.next.len()), (70, 0));
    pair = pair.reopen()?;
    for rest in [30, 0] {
        pair.once(None)?;
        assert_eq!(left(&pair)?, rest);
    }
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
    let more = (13, 0, "More", None);
    let own = (6, 13, "own", Some(&b"own"[..]));
    for step in [Boundary::Backup, Boundary::Installed] {
        let mut pair = Pair::holds(&[SHOW, ONE, A, more, own])?;
        let new = (2, 11, "a", Some(&b"second"[..]));
        pair.catalog = catalog(&[SHOW, ONE, new, more, own])?;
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
        let renamed = (13, 0, "Renamed", None);
        let listed = [(10, 0, "Series", None), ONE, new, renamed, own];
        pair.catalog = catalog(&listed)?;
        let survey = pair.once(None);
        let claimed = pair.profile.operation(7, &request)?.claimed();
        fs::set_permissions(&folder, fs::Permissions::from_mode(0o755))?;
        assert!(claimed, "{step:?}");
        assert!(survey?.undoing, "nothing moves before the undo");
        assert!(!pair.local.join("Series").exists());
        assert!(pair.local.join("More/own").exists(), "{step:?}");

        pair.sees(&listed)?;
        let files = [
            ("Series/", ""),
            ("Series/S1/", ""),
            ("Series/S1/a", "second"),
            ("Renamed/", ""),
            ("Renamed/own", "own"),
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

impl Pair {
    /// Survey like the daemon, without downloads, until nothing asks for another survey.
    fn settles(&mut self, items: &[Item]) -> io::Result<Survey> {
        self.catalog = catalog(items)?;
        for _ in 0..12 {
            let survey = self.once(None)?;
            self.clean()?;
            self.profile.reads.wait_idle();
            if !survey.again && !survey.checking && !survey.dropping {
                return Ok(survey);
            }
        }
        panic!("the surveys never end: {:?}", self.all()?);
    }
}

/// Two folders that traded their names, with an edited file of the first one left behind.
fn traded() -> io::Result<(Pair, [Item<'static>; 5])> {
    let files = [
        (2, 11, "a", Some(&b"one"[..])),
        (3, 12, "b", Some(&b"other"[..])),
        (4, 11, "c", Some(&b"third"[..])),
    ];
    let mut pair = Pair::holds(&[
        (11, 0, "A", None),
        (12, 0, "B", None),
        files[0],
        files[1],
        files[2],
    ])?;
    fs::write(pair.local.join("A/c"), b"mine")?;
    let listed = [
        (11, 0, "B", None),
        (12, 0, "A", None),
        files[0],
        files[1],
        files[2],
    ];
    pair.settles(&listed)?;
    let expected = [
        ("A/", ""),
        ("A/b", "other"),
        ("A/c", "mine"),
        ("B/", ""),
        ("B/a", "one"),
    ];
    assert_eq!(pair.all()?, all(&expected));
    Ok((pair, listed))
}

#[test]
fn a_folder_never_leaves_with_files_that_are_at_their_place() -> io::Result<()> {
    let (mut pair, mut listed) = traded()?;
    listed[0].2 = "R";
    pair.settles(&listed)?;
    let mut expected = all(&[
        ("A/", ""),
        ("A/b", "other"),
        ("A/c", "mine"),
        ("R/", ""),
        ("R/a", "one"),
    ]);
    assert_eq!(pair.all()?, expected);

    // A deleted file also has its place there.
    fs::remove_file(pair.local.join("A/b"))?;
    expected.remove("A/b");
    pair.settles(&listed)?;
    listed[0].2 = "S";
    pair.settles(&listed)?;
    expected.remove("R/");
    expected.remove("R/a");
    expected.extend(all(&[("S/", ""), ("S/a", "one")]));
    assert_eq!(pair.all()?, expected);
    assert_eq!(pair.place(3)?, PathBuf::from("A/b"));
    pair.reopen()?;
    Ok(())
}

#[test]
fn an_unfinished_download_never_stops_a_folder_that_stays() -> io::Result<()> {
    let (mut pair, listed) = traded()?;
    let mut items = listed.to_vec();
    items.extend([
        (5, 11, "new", Some(&b"new"[..])),
        (6, 11, "later", Some(&b"later"[..])),
        (7, 12, "more", Some(&b"more"[..])),
    ]);
    pair.catalog = catalog(&items)?;
    let request = pair.request(5)?;
    pair = pair.reopen()?;
    let next = Vec::from(pair.settles(&items)?.next);
    let resumed = Next::Resume(request);
    assert_eq!(next, [Next::Download(7), Next::Download(6), resumed]);
    assert_eq!(pair.sees(&items)?, [5, 6, 7]);
    Ok(())
}

#[test]
fn a_folder_with_a_download_for_its_new_owner_stays() -> io::Result<()> {
    let old = (2, 11, "old", Some(&b"one"[..]));
    let mut pair = Pair::holds(&[(11, 0, "A", None), old])?;
    fs::write(pair.local.join("A/old"), b"mine")?;
    fs::create_dir(pair.local.join("B"))?;
    let new = (3, 12, "new", Some(&b"other"[..]));
    let mut listed = [(11, 0, "B", None), (12, 0, "A", None), old, new];
    let next = Vec::from(pair.settles(&listed)?.next);
    assert_eq!(next, [Next::Download(3)]);
    let request = pair.request(3)?;
    pair = pair.reopen()?;
    listed[0].2 = "C";
    let next = Vec::from(pair.settles(&listed)?.next);
    assert_eq!(next, [Next::Resume(request)]);
    assert_eq!(pair.sees(&listed)?, [3]);
    let files = [
        ("A/", ""),
        ("A/new", "other"),
        ("A/old", "mine"),
        ("B/", ""),
    ];
    assert_eq!(pair.all()?, all(&files));
    Ok(())
}

#[test]
fn a_running_download_holds_back_only_a_folder_that_can_move() -> io::Result<()> {
    let mut pair = Pair::holds(&[SHOW, ONE, A])?;
    let next = (4, 11, "next", Some(&b"next"[..]));
    pair.catalog = catalog(&[SHOW, ONE, A, next])?;
    let request = pair.request(4)?;
    let fetched = pair.fetch(&request, b"next")?;
    fs::create_dir_all(pair.local.join("Series/S1"))?;
    let new = (6, 11, "new", Some(&b"new"[..]));
    let listed = [(10, 0, "Series", None), ONE, A, next, new];
    let offered = Vec::from(pair.settles(&listed)?.next);
    assert_eq!(offered, [Next::Download(6)]);
    let now = pair.ready(&request)?;
    pair.profile.finish_fetch(fetched, now, |_| Ok(()))?;
    assert_eq!(pair.sees(&listed)?, [4, 6]);
    let files = [
        ("Series/", ""),
        ("Series/S1/", ""),
        ("Series/S1/a", "one"),
        ("Series/S1/new", "new"),
        ("Series/S1/next", "next"),
        ("Show/", ""),
        ("Show/S1/", ""),
    ];
    assert_eq!(pair.all()?, all(&files));
    Ok(())
}

#[test]
fn a_folder_moves_as_soon_as_its_unfinished_download_is_dropped() -> io::Result<()> {
    let mut pair = Pair::holds(&[SHOW, ONE, A])?;
    let next = (4, 11, "next", Some(&b"next"[..]));
    pair.catalog = catalog(&[SHOW, ONE, A, next])?;
    pair.request(4)?;
    pair = pair.reopen()?;
    let survey = pair.settles(&[(10, 0, "Series", None), ONE, A, next])?;
    assert_eq!(Vec::from(survey.next), [Next::Download(4)]);
    assert!(pair.local.join("Series/S1/a").exists());
    assert!(!pair.local.join("Show").exists());
    Ok(())
}

#[test]
fn a_folder_moves_while_a_file_deleted_from_it_downloads_elsewhere() -> io::Result<()> {
    let other = (13, 0, "Other", None);
    let mut pair = Pair::holds(&[SHOW, other, ONE, TWO, A, B])?;
    fs::remove_file(pair.local.join("Show/S1/a"))?;
    pair.settles(&[SHOW, other, ONE, TWO, A, B])?;
    let moved = (2, 13, "a", Some(&b"second"[..]));
    pair.catalog = catalog(&[SHOW, other, ONE, TWO, moved, B])?;
    let request = pair.request(2)?;
    let fetched = pair.fetch(&request, b"second")?;
    let listed = [(10, 0, "Series", None), other, ONE, TWO, moved, B];
    pair.settles(&listed)?;
    assert!(pair.local.join("Series/S2/b").exists());
    pair.publish(fetched)?;
    pair.settles(&listed)?;
    assert_eq!(pair.place(2)?, PathBuf::from("Other/a"));
    let files = [
        ("Other/", ""),
        ("Other/a", "second"),
        ("Series/", ""),
        ("Series/S1/", ""),
        ("Series/S2/", ""),
        ("Series/S2/b", "other"),
    ];
    assert_eq!(pair.all()?, all(&files));
    pair.reopen()?;
    Ok(())
}

#[test]
fn many_folders_move_in_steps() -> io::Result<()> {
    const STEP: usize = 16;
    let list = |prefix: &str| -> Vec<(u64, String)> {
        let ids = 100..104 + STEP as u64;
        ids.map(|id| (id, format!("{prefix}{id}"))).collect()
    };
    let items = |names: &[(u64, String)]| -> io::Result<Catalog> {
        let folders = names.iter().map(|(id, name)| entry(*id, 0, name, None));
        let files = names
            .iter()
            .map(|(id, _)| entry(id + 500, *id, "a", Some(b"same")));
        complete(folders.chain(files))
    };
    let mut pair = Pair::new(&[])?;
    pair.catalog = items(&list("old"))?;
    pair.follow_all(|_| b"same")?;
    pair.catalog = items(&list("new"))?;
    let mut found = Vec::new();
    for _ in 0..3 {
        let again = pair.once(None)?.again;
        let names = fs::read_dir(&pair.local)?.map(|item| Ok(item?.file_name()));
        let names = names.collect::<io::Result<Vec<_>>>()?;
        let new = names
            .iter()
            .filter(|name| name.to_string_lossy().starts_with("new"));
        found.push((new.count(), again));
    }
    assert_eq!(found, [(STEP, true), (STEP + 4, true), (STEP + 4, false)]);
    Ok(())
}

/// Folders and files change their names, places and bytes at random. Meanwhile the user edits,
/// deletes and moves files, downloads stop halfway, and Sync dies in the middle of a move.
#[test]
fn random_moves_always_end_and_keep_every_file() -> io::Result<()> {
    let number = |name: &str, or| {
        std::env::var(name).map_or(or, |count| count.parse::<u64>().expect("a number"))
    };
    let first = number("FIRST", 1);
    // Most histories have more records than that.
    super::super::super::folders::LIMIT.set(5);
    for seed in first..first + number("HISTORIES", 3) {
        if let Err(error) = random_history(seed) {
            panic!("history {seed}: {error}");
        }
    }
    Ok(())
}

#[derive(Clone, Debug)]
struct Remote {
    id: u64,
    parent: u64,
    name: String,
    /// The bytes, unless it is a folder.
    bytes: Option<String>,
}

fn path_of(items: &[Remote], id: u64) -> String {
    let item = items.iter().find(|item| item.id == id).expect("an item");
    match item.parent {
        0 => item.name.clone(),
        parent => format!("{}/{}", path_of(items, parent), item.name),
    }
}

/// Every folder comes after the one around it. `None` when folders are inside each other.
fn listing_of(items: &[Remote]) -> Option<Vec<&Remote>> {
    let (mut order, mut left) = (Vec::new(), items.iter().collect::<Vec<_>>());
    while !left.is_empty() {
        let known: BTreeSet<_> = order.iter().map(|item: &&Remote| item.id).collect();
        let ready = |item: &&Remote| item.parent == 0 || known.contains(&item.parent);
        let (next, rest): (Vec<_>, Vec<_>) = left.into_iter().partition(ready);
        if next.is_empty() {
            return None;
        }
        order.extend(next);
        left = rest;
    }
    let names: BTreeSet<_> = order.iter().map(|item| (item.parent, &item.name)).collect();
    (names.len() == order.len()).then_some(order)
}

fn random_history(seed: u64) -> io::Result<()> {
    const FOLDERS: [u64; 4] = [11, 12, 13, 14];
    const NAMES: [&str; 5] = ["A", "B", "C", "D", "E"];
    let mut state = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15);
    let mut pick = |count: usize| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        usize::try_from(state >> 33).expect("a number") % count
    };
    let folder = |(id, name): (u64, &str)| Remote {
        id,
        parent: 0,
        name: name.into(),
        bytes: None,
    };
    let file = |id: u64, parent: u64| Remote {
        id,
        parent,
        name: format!("f{id}"),
        bytes: Some(format!("bytes {id}")),
    };
    let mut items: Vec<_> = FOLDERS.into_iter().zip(NAMES).map(folder).collect();
    items.extend((100..110).map(|id| file(id, FOLDERS[id as usize % 4])));
    let mut pair = Pair::new(&[])?;
    // The bytes that must still be here, and the downloaded bytes of each file.
    let (mut kept, mut had) = (BTreeSet::<String>::new(), BTreeMap::<u64, String>::new());
    // Where each file was when Sync last saw it. A new file replaces a deleted one there.
    let mut seen = BTreeMap::<u64, (u64, String)>::new();
    let (mut history, mut next) = (Vec::new(), 0);
    // Folders that the user deleted or moved, and new files in new folders that must arrive.
    let (mut left, mut fresh) = (BTreeSet::<String>::new(), Vec::<u64>::new());
    for step in 0..8 {
        let order = listing_of(&items).expect("a tree");
        let list = |item: &&Remote| {
            let bytes = item.bytes.as_deref().map(str::as_bytes);
            entry(item.id, item.parent, &item.name, bytes)
        };
        pair.catalog = complete(order.iter().map(list))?;
        for item in &items {
            seen.insert(item.id, (item.parent, item.name.clone()));
        }
        if step > 0 && pick(4) == 0 {
            let stop = [Boundary::Moving, Boundary::Moved, Boundary::Recording][pick(3)];
            let died = pair.once(Some((stop, pick(2)))).is_err();
            history.push(format!("{seed}.{step} died {died} at {stop:?}"));
            pair = pair.reopen()?;
            if pick(2) == 0 {
                continue;
            }
        }
        let mut unfinished = BTreeSet::new();
        for round in 0.. {
            assert!(round < 60, "no end: {history:#?} {:?}", pair.all()?);
            let survey = pair.once(None).map_err(|error| {
                io::Error::other(format!("{error} {history:#?} {:#?}", pair.all().ok()))
            })?;
            pair.clean()?;
            pair.profile.reads.wait_idle();
            let more =
                survey.again || survey.checking || survey.dropping || survey.removed.is_some();
            let mut started = false;
            for next in survey.next {
                let (request, id) = match next {
                    Next::Resume(request) => {
                        let id = pair.profile.operation(7, &request)?.mapping.id;
                        (request, id)
                    }
                    Next::Download(id) => {
                        let source = pair.source()?;
                        let profile = &mut pair.profile;
                        match profile
                            .request_download(&source, "films", id, |_| Ok(()))
                            .map_err(|e| {
                                io::Error::other(format!(
                                    "request {id} {e} {history:#?} {items:#?}"
                                ))
                            })? {
                            Some(request) => (request, id),
                            None => continue,
                        }
                    }
                };
                if unfinished.contains(&id) || (pick(5) == 0 && step < 7) {
                    unfinished.insert(id);
                    continue;
                }
                let item = items.iter().find(|item| item.id == id).expect("a file");
                let bytes = item.bytes.clone().expect("a file");
                started = true;
                match pair.complete(&request, bytes.as_bytes()) {
                    // The next survey decides again, and the round limit ends an endless refusal.
                    Err(error) if error.to_string().contains("checks both again") => continue,
                    done => done?,
                };
                for (id, (parent, name)) in &seen {
                    let gone = items.iter().all(|item| item.id != *id);
                    if gone && (*parent, name) == (item.parent, &item.name) {
                        kept.remove(had.get(id).unwrap_or(&bytes));
                    }
                }
                if let Some(old) = had.insert(id, bytes.clone()) {
                    kept.remove(&old);
                }
                kept.insert(bytes);
            }
            if !more && !started {
                break;
            }
        }
        pair.profile.journal.audit()?;
        let found = pair.all()?;
        for bytes in &kept {
            let here = found.values().any(|found| found == bytes);
            assert!(here, "{bytes} is gone: {history:#?} {found:#?}");
        }
        let promised = pair.offered()?;
        let promised: Vec<_> = promised
            .iter()
            .filter(|&id| !unfinished.contains(id))
            .collect();
        assert!(
            promised.is_empty(),
            "promised {promised:?}: {history:#?} {found:#?} {items:#?}"
        );

        for id in fresh.drain(..) {
            let wanted = items.iter().any(|item| item.id == id);
            let arrived = had.contains_key(&id) || unfinished.contains(&id);
            assert!(
                arrived || !wanted,
                "{id} never arrived: {history:#?} {found:#?} {items:#?}"
            );
        }

        let present: Vec<_> = found
            .iter()
            .filter(|(path, _)| !path.ends_with('/'))
            .collect();
        for _ in 0..pick(3) {
            if present.is_empty() {
                break;
            }
            let (path, _) = present[pick(present.len())];
            let Ok(old) = fs::read_to_string(pair.local.join(path)) else {
                continue;
            };
            let mut done = "edited";
            match pick(4) {
                0 => {
                    let new = format!("mine {seed} {step}");
                    fs::write(pair.local.join(path), &new)?;
                    kept.remove(&old);
                    kept.insert(new);
                }
                1 | 2 => {
                    fs::remove_file(pair.local.join(path))?;
                    kept.remove(&old);
                    done = "deleted";
                }
                _ => {
                    let dirs: Vec<_> = found.keys().filter(|path| path.ends_with('/')).collect();
                    let name = path.rsplit('/').next().expect("a name");
                    let to = match pick(2) {
                        0 => format!("{path} moved"),
                        _ => format!("{}{name}", dirs[pick(dirs.len())]),
                    };
                    let (from, to) = (pair.local.join(path), pair.local.join(to));
                    if to.exists() || !to.parent().is_some_and(Path::exists) {
                        continue;
                    }
                    fs::rename(from, &to)?;
                    history.push(format!("{seed}.{step} to {}", to.display()));
                    done = "moved";
                }
            }
            history.push(format!("{seed}.{step} user {done} {path}"));
            if pick(3) == 0 {
                pair.once(None)?;
            }
        }
        let dirs: Vec<_> = found.keys().filter(|path| path.ends_with('/')).collect();
        if !dirs.is_empty() && pick(6) == 0 {
            let path = dirs[pick(dirs.len())];
            let from = pair.local.join(path);
            left.insert(path.trim_end_matches('/').into());
            if pick(2) == 0 && from.exists() {
                for bytes in all_in(&from)?.values() {
                    kept.remove(bytes);
                }
                fs::remove_dir_all(from)?;
                history.push(format!("{seed}.{step} user deleted {path}"));
            } else if from.exists() {
                fs::rename(&from, pair.local.join(format!("own {step}")))?;
                history.push(format!("{seed}.{step} user moved {path} to own {step}"));
            }
        }
        let id = 200 + step as u64;
        items.push(file(id, FOLDERS[pick(4)]));
        let start = items.clone();
        for _ in 0..1 + pick(3) {
            let before = items.clone();
            let (one, other) = (pick(4), pick(4));
            let at = 4 + pick(items.len() - 4);
            let change = match pick(10) {
                4..=6 if items[at].bytes.is_none() => continue,
                8 | 9 => {
                    // A new folder gets the name that this one had.
                    let old = path_of(&items, items[one].id);
                    let same = path_of(&start, items[one].id) == old;
                    let live = pair.local.join(&old).is_dir() && !left.contains(&old);
                    let (id, inside) = (400 + 2 * next, 401 + 2 * next);
                    next += 1;
                    let mut new = items[one].clone();
                    new.id = id;
                    items[one].name = format!("N{id}");
                    items.extend([new, file(inside, id)]);
                    if same && live {
                        fresh.push(inside);
                    }
                    format!("{} is now N{id}, and {id} is {old}", items[one].id)
                }
                0 | 1 => {
                    items[one].name = NAMES[pick(5)].into();
                    format!("{} is now {}", items[one].id, items[one].name)
                }
                2 => {
                    let name = std::mem::take(&mut items[one].name);
                    let name = std::mem::replace(&mut items[other].name, name);
                    if one == other {
                        items[one].name = before[one].name.clone();
                    } else {
                        items[one].name = name;
                    }
                    format!("{} and {} trade", items[one].id, items[other].id)
                }
                3 => {
                    items[one].parent = [0, FOLDERS[other]][pick(2)];
                    format!("{} is in {}", items[one].id, items[one].parent)
                }
                4 => {
                    items[at].bytes = Some(format!("new {seed} {step} {at}"));
                    format!("{} has new bytes", items[at].id)
                }
                5 => {
                    items[at].parent = FOLDERS[one];
                    format!("{} is in {}", items[at].id, FOLDERS[one])
                }
                6 => {
                    // Another file gets its name.
                    let (parent, name) = (items[at].parent, items[at].name.clone());
                    items[at].name = format!("{name}x");
                    let last = next;
                    next += 1;
                    items.push(Remote {
                        name,
                        ..file(300 + last, parent)
                    });
                    format!("{} gives its name to {}", items[at].id, 300 + last)
                }
                _ => {
                    let id = items.remove(at).id;
                    format!("{id} is deleted on put.io")
                }
            };
            match listing_of(&items) {
                Some(_) => history.push(format!("{seed}.{step} {change}")),
                None => items = before,
            }
        }
        if pick(4) == 0 {
            pair = pair.reopen()?;
        }
    }
    pair.reopen()?;
    Ok(())
}

impl Pair {
    fn actions_after_reads(&mut self) -> io::Result<Vec<(String, Action)>> {
        self.actions()?;
        self.profile.reads.wait_idle();
        self.actions()
    }

    /// The files that `plan` promises.
    fn offered(&mut self) -> io::Result<Vec<u64>> {
        let plan = self.profile.plan_pages(&self.catalog, "films".into())?;
        let items = plan.items.iter();
        let items = items.filter(|item| item.action == Action::Download);
        let ids = items.filter_map(|item| item.remote);
        Ok(ids
            .filter(|&id| self.catalog.version(id).is_some())
            .collect())
    }
}

const SERIES: Item = (10, 0, "Series", None);
const NEWER: Item = (2, 11, "a", Some(b"newer"));

#[test]
fn a_file_moved_on_putio_gets_its_later_version() -> io::Result<()> {
    let other = (13, 0, "Other", None);
    for at_once in [false, true] {
        for edited in [false, true] {
            let mut pair = Pair::holds(&[SHOW, ONE, TWO, other, A, B])?;
            if edited {
                fs::write(pair.local.join("Show/S1/a"), b"two")?;
            }
            if !at_once {
                let moved = (2, 13, "a", Some(&b"one"[..]));
                assert_eq!(pair.sees(&[SHOW, ONE, TWO, other, moved, B])?, [0; 0]);
                assert_eq!(pair.offered()?, [0; 0], "nothing is promised");
            }
            let moved = (2, 13, "a", Some(&b"newer"[..]));
            let listed = [SHOW, ONE, TWO, other, moved, B];
            let expected = if edited { vec![] } else { vec![2] };
            assert_eq!(pair.sees(&listed)?, expected, "{at_once}");
            let review: &[_] = match edited {
                true => &[("Other/a".into(), Action::Conflict)],
                false => &[],
            };
            let actions = pair.actions_after_reads()?.into_iter();
            let actions: Vec<_> = actions.filter(|item| item.0 == "Other/a").collect();
            assert_eq!(actions, review, "{at_once}");
            let (path, bytes) = match edited {
                true => ("Show/S1/a", b"two".to_vec()),
                false => ("Other/a", b"newer".to_vec()),
            };
            assert_eq!(fs::read(pair.local.join(path))?, bytes);
            assert_ne!(pair.local.join("Other/a").exists(), edited);
            pair.reopen()?;
        }
    }
    Ok(())
}

/// Killed between a rename and its record, and put.io renames the folder once more.
#[test]
fn a_folder_with_a_name_from_before_a_crash_gives_a_reason() -> io::Result<()> {
    let mut pair = Pair::holds(&[SHOW, ONE, A])?;
    pair.catalog = catalog(&[SERIES, ONE, A])?;
    assert!(pair.once(Some((Boundary::Moved, 0))).is_err());
    pair = pair.reopen()?;
    let listed = [(10, 0, "Last", None), ONE, NEWER];
    assert_eq!(pair.sees(&listed)?, [0; 0]);
    let elsewhere = [("Series/S1/a".into(), Reason::Elsewhere)];
    assert_eq!(kept(&mut pair)?, elsewhere);
    assert_eq!(pair.offered()?, [0; 0]);
    assert_eq!(fs::read(pair.local.join("Series/S1/a"))?, b"one");
    Ok(())
}

/// The user made this folder, although it has the new name and holds an equal folder.
#[test]
fn a_folder_of_the_user_at_the_new_place_is_not_taken_for_the_moved_one() -> io::Result<()> {
    let mut pair = Pair::holds(&[SHOW, ONE, A])?;
    pair.rename("Show", "mine")?;
    fs::create_dir_all(pair.local.join("Series/S1"))?;
    fs::write(pair.local.join("Series/S1/own"), b"own")?;
    assert_eq!(pair.sees(&[SERIES, ONE, A])?, [0; 0]);
    assert_eq!(pair.place(2)?, PathBuf::from("Show/S1/a"));
    let files = [
        ("Series/", ""),
        ("Series/S1/", ""),
        ("Series/S1/own", "own"),
        ("mine/", ""),
        ("mine/S1/", ""),
        ("mine/S1/a", "one"),
    ];
    assert_eq!(pair.all()?, all(&files));
    pair.reopen()?;
    Ok(())
}

#[test]
fn a_folder_never_moves_to_an_excluded_or_unusable_name() -> io::Result<()> {
    let mut pair = Pair::holds(&[SHOW, ONE, A])?;
    let films = format!("{}exclude = ['Series']\n", pair.films());
    pair.configure(&films)?;
    let files = [("Show/", ""), ("Show/S1/", ""), ("Show/S1/a", "one")];
    assert_eq!(pair.sees(&[SERIES, ONE, A])?, [0; 0]);
    assert_eq!(pair.all()?, all(&files));

    for name in ["n".repeat(300), "What?".into()] {
        let mut pair = Pair::holds(&[SHOW, ONE, A])?;
        let listed = [(10, 0, name.as_str(), None), ONE, A];
        assert_eq!(pair.sees(&listed)?, [0; 0]);
        let stays = [("Show/S1/a".into(), Reason::Unusable)];
        assert_eq!(kept(&mut pair)?, stays, "{name}");
        assert_eq!(pair.all()?, all(&files), "{name}");
    }
    Ok(())
}

#[test]
fn a_folder_never_moves_into_a_folder_that_the_user_deleted() -> io::Result<()> {
    let into = (13, 0, "Into", None);
    let own = (6, 13, "own", Some(&b"own"[..]));
    let mut pair = Pair::holds(&[SHOW, ONE, into, A, own])?;
    fs::remove_dir_all(pair.local.join("Into"))?;
    let listed = [SHOW, into, (11, 13, "S1", None), A, own];
    assert_eq!(pair.sees(&listed)?, [0; 0]);
    let files = [("Show/", ""), ("Show/S1/", ""), ("Show/S1/a", "one")];
    assert_eq!(pair.all()?, all(&files));
    assert_eq!(
        kept(&mut pair)?,
        [("Show/S1/a".into(), Reason::FolderRemoved)]
    );
    Ok(())
}

#[test]
fn only_records_below_the_folder_follow_it() -> io::Result<()> {
    let near = (13, 0, "Show 2", None);
    let mut pair = Pair::holds(&[SHOW, ONE, near, A, (6, 13, "x", Some(b"x"))])?;
    let listed = [SERIES, ONE, near, A, (6, 13, "x", Some(&b"x"[..]))];
    assert_eq!(pair.sees(&listed)?, [0; 0]);
    assert_eq!(pair.place(6)?, PathBuf::from("Show 2/x"));
    assert_eq!(pair.place(2)?, PathBuf::from("Series/S1/a"));
    Ok(())
}

#[test]
fn nothing_moves_after_stop() -> io::Result<()> {
    let mut pair = Pair::holds(&[SHOW, ONE, TWO, A, B])?;
    let before = pair.all()?;
    pair.profile.journal.stop(true)?;
    for listed in [
        [SERIES, ONE, TWO, A, B],
        [SHOW, ONE, TWO, (2, 12, "a", Some(b"one")), B],
    ] {
        pair.catalog = catalog(&listed)?;
        assert!(pair.once(None).is_err());
        assert_eq!(pair.all()?, before);
    }
    Ok(())
}

/// Stop arrives while a survey moves several folders or files.
#[test]
fn stop_ends_the_moves_after_the_current_one() -> io::Result<()> {
    let more = (13, 0, "More", None);
    let into = (14, 0, "Into", None);
    let old = [ONE_TOP, TWO_TOP, more, into, A, B];
    let folders = [(11, 0, "N1", None), (12, 0, "N2", None), more, into, A, B];
    let files = [
        ONE_TOP,
        TWO_TOP,
        more,
        into,
        (2, 14, "a", Some(&b"one"[..])),
        (3, 14, "b", Some(&b"other"[..])),
    ];
    for listed in [folders, files] {
        let mut pair = Pair::holds(&old)?;
        pair.catalog = catalog(&listed)?;
        let source = pair.source()?;
        let read = || Ok(source.clone());
        let db = rusqlite::Connection::open(pair.private("runtime.sqlite"));
        let db = db.map_err(io::Error::other)?;
        let mut moves = 0;
        let stopped = pair.profile.survey(7, "films", &source, read, |at| {
            if at == Boundary::Moving {
                moves += 1;
                db.execute("UPDATE runtime SET stopped=1", [])
                    .map_err(io::Error::other)?;
            }
            Ok(())
        });
        assert!(stopped.is_err());
        assert_eq!(moves, 1);
        db.execute("UPDATE runtime SET stopped=0", [])
            .map_err(io::Error::other)?;
        assert_eq!(pair.sees(&listed)?, [0; 0]);
        let place = pair.place(3)?;
        assert_eq!(fs::read(pair.local.join(&place))?, b"other");
        assert!(["N2/b", "Into/b"].contains(&place.to_str().expect("a path")));
    }
    Ok(())
}

const ONE_TOP: Item = (11, 0, "S1", None);
const TWO_TOP: Item = (12, 0, "S2", None);

/// One folder goes into another that also has a new place. The first one is not carried away.
#[test]
fn a_folder_does_not_move_with_one_that_just_arrived_in_it() -> io::Result<()> {
    let old = [(10, 0, "A", None), (20, 0, "M", None)];
    let files = [
        (2, 10, "a", Some(&b"one"[..])),
        (3, 20, "b", Some(&b"other"[..])),
    ];
    let mut pair = Pair::holds(&[old[0], old[1], files[0], files[1]])?;
    let listed = [
        (30, 0, "M", None),
        (10, 30, "Z", None),
        (20, 0, "W", None),
        files[0],
        files[1],
    ];
    pair.catalog = catalog(&listed)?;
    pair.once(None)?;
    let place = pair.place(2)?;
    assert_eq!(fs::read(pair.local.join(place))?, b"one");
    assert_eq!(pair.sees(&listed)?, [0; 0]);
    assert_eq!(pair.place(2)?, PathBuf::from("M/Z/a"));
    assert_eq!(pair.place(3)?, PathBuf::from("W/b"));
    assert_eq!(fs::read(pair.local.join("M/Z/a"))?, b"one");
    assert_eq!(fs::read(pair.local.join("W/b"))?, b"other");
    pair.reopen()?;
    Ok(())
}

/// A folder goes to the name that another one just left, or into it. After a crash, both still
/// find their records.
#[test]
fn a_folder_waits_for_the_records_of_the_one_before_it() -> io::Result<()> {
    for first in ["A", "X"] {
        for inside in [false, true] {
            let files = [
                (2, 10, "a", Some(&b"one"[..])),
                (3, 20, "b", Some(&b"other"[..])),
            ];
            let old = [(10, 0, first, None), (20, 0, "B", None)];
            let mut pair = Pair::holds(&[old[0], old[1], files[0], files[1]])?;
            fs::write(pair.local.join("B/b"), b"edited here")?;
            fs::write(pair.local.join("B/own"), b"own")?;
            let to = match inside {
                true => [(30, 0, "B", None), (10, 30, "In", None)],
                false => [(30, 0, "Empty", None), (10, 0, "B", None)],
            };
            let listed = [to[0], to[1], (20, 0, "C", None), files[0], files[1]];
            pair.catalog = catalog(&listed)?;
            assert!(pair.once(Some((Boundary::Moved, 0))).is_err());
            pair = pair.reopen()?;
            assert_eq!(pair.sees(&listed)?, [0; 0]);
            let place = if inside { "B/In/a" } else { "B/a" };
            let mut moved = vec![("B/", ""), (place, "one"), ("C/", "")];
            moved.extend([("C/b", "edited here"), ("C/own", "own")]);
            if inside {
                moved.push(("B/In/", ""));
            }
            assert_eq!(pair.all()?, all(&moved), "{first}");
            assert_eq!(pair.place(2)?, PathBuf::from(place));
            assert_eq!(pair.place(3)?, PathBuf::from("C/b"), "{first} {inside}");
            pair.reopen()?;
        }
    }
    Ok(())
}

/// put.io replaced the folder with a new one whose name differs only in letter case.
#[test]
fn a_folder_replaced_by_one_with_other_letter_case_gives_a_reason() -> io::Result<()> {
    let mut pair = Pair::holds(&[(10, 0, "Show", None), (2, 10, "a", Some(b"one"))])?;
    let listed = [(20, 0, "show", None), (2, 20, "a", Some(&b"one"[..]))];
    assert_eq!(pair.sees(&listed)?, [0; 0]);
    assert_eq!(pair.all()?, all(&[("Show/", ""), ("Show/a", "one")]));
    let stays = [("Show/a".into(), Reason::FolderTaken)];
    assert_eq!(kept(&mut pair)?, stays);
    pair.rename("Show", "show")?;
    assert_eq!(pair.sees(&listed)?, [0; 0]);
    assert_eq!(kept(&mut pair)?, []);
    assert_eq!(pair.place(2)?, PathBuf::from("show/a"));
    pair.reopen()?;
    Ok(())
}

/// More folders move than one survey can, and put.io has a new file in the last one.
#[test]
fn a_new_file_waits_until_its_folder_moved() -> io::Result<()> {
    let names: Vec<_> = (0..20)
        .map(|at| (format!("old {at:02}"), format!("new {at:02}")))
        .collect();
    let list = |moved: bool| {
        let mut items = Vec::new();
        for (at, (old, new)) in (0..).zip(&names) {
            let name = if moved { new } else { old };
            items.push((100 + at, 0, name.as_str(), None));
            items.push((200 + at, 100 + at, "a", Some(&b"one"[..])));
        }
        if moved {
            items.push((300, 119, "added", Some(b"added")));
        }
        items
    };
    let mut pair = Pair::holds(&list(false))?;
    fs::write(pair.local.join("old 19/own"), b"own")?;
    let listed = list(true);
    pair.catalog = catalog(&listed)?;
    let survey = pair.once(None)?;
    assert!(survey.again);
    assert_eq!(survey.next, [], "its folder has not moved yet");
    assert_eq!(pair.sees(&listed)?, [300]);
    let files = pair.all()?;
    assert_eq!(files["new 19/own"], "own");
    assert_eq!(files["new 19/added"], "added");
    assert!(!pair.local.join("old 19").exists());
    pair.reopen()?;
    Ok(())
}

#[test]
fn a_folder_that_returns_to_its_old_place_follows_its_new_name() -> io::Result<()> {
    for reopen in [false, true] {
        let mut pair = Pair::holds(&[SHOW, ONE, TWO, A, B])?;
        let away = pair.private("away");
        fs::rename(pair.local.join("Show"), &away)?;
        let listed = [(10, 0, "Series", None), ONE, TWO, A, B];
        assert_eq!(pair.sees(&listed)?, [0; 0]);
        assert_eq!(pair.all()?, BTreeMap::new());
        fs::rename(&away, pair.local.join("Show"))?;
        if reopen {
            pair = pair.reopen()?;
        }
        assert_eq!(pair.sees(&listed)?, [0; 0]);
        assert_eq!(kept(&mut pair)?, []);
        let mut files = vec![("Series/", ""), ("Series/S1/", ""), ("Series/S2/", "")];
        files.extend([("Series/S1/a", "one"), ("Series/S2/b", "other")]);
        assert_eq!(pair.all()?, all(&files));
        pair.reopen()?;
    }
    Ok(())
}

/// More records than one survey writes. The user deleted one file, and put.io gives its name to a
/// new one.
#[test]
fn a_record_that_lost_its_name_never_stops_the_pair() -> io::Result<()> {
    for at in ["01", "20", "44"] {
        let names: Vec<_> = (0..45).map(|at| format!("{at:02}")).collect();
        let list = |moved: bool| {
            let show = if moved { "Series" } else { "Show" };
            let mut items = vec![(10, 0, show, None)];
            for (id, name) in (100..).zip(&names) {
                let other = moved && name == at;
                let name = if other { "renamed" } else { name.as_str() };
                items.push((id, 10, name, Some(&b"same"[..])));
            }
            if moved {
                items.push((900, 10, at, Some(b"added")));
            }
            items
        };
        let mut pair = Pair::holds(&list(false))?;
        // Only one file is left to show that the folder moved, and one survey records 40 files.
        for name in &names[1..] {
            fs::remove_file(pair.local.join("Show").join(name))?;
        }
        let listed = list(true);
        assert_eq!(pair.sees(&listed)?, [900], "{at}");
        let mut pair = pair.reopen()?;
        assert_eq!(pair.sees(&listed)?, [0; 0], "{at}");
        let files = pair.all()?;
        assert_eq!(files[&format!("Series/{at}")], "added");
        assert_eq!(files.len(), 3);
    }
    Ok(())
}

/// The record of a file waits for its interrupted download, and a new file gets its old name.
#[test]
fn a_record_left_behind_by_its_folder_never_stops_the_pair() -> io::Result<()> {
    let other = (13, 0, "Other", None);
    for later in [
        (2, 13, "c", Some(&b"second"[..])),
        (2, 13, "a", Some(b"third")),
        (2, 11, "c", Some(b"second")),
    ] {
        for reopen in [false, true] {
            let mut pair = Pair::holds(&[SHOW, ONE, other, A, (4, 11, "k", Some(b"kept"))])?;
            fs::remove_file(pair.local.join("Show/S1/a"))?;
            let kept = (4, 11, "k", Some(&b"kept"[..]));
            let second = (2, 13, "a", Some(&b"second"[..]));
            pair.catalog = catalog(&[SHOW, ONE, other, second, kept])?;
            let request = pair.request(2)?;
            drop(pair.fetch(&request, b"sec")?);
            let series = (10, 0, "Series", None);
            let added = (5, 11, "a", Some(&b"added"[..]));
            pair.catalog = catalog(&[series, ONE, other, second, kept, added])?;
            pair.once(None)?;
            for _ in 0..3 {
                if pair.once(None)?.next.contains(&Next::Download(5)) {
                    let request = pair.request(5)?;
                    pair.complete(&request, b"added")?;
                }
            }
            if reopen {
                pair = pair.reopen()?;
            }
            let listed = [series, ONE, other, later, kept, added];
            pair.catalog = catalog(&listed)?;
            for _ in 0..3 {
                pair.once(None)?;
            }
            assert_eq!(pair.sees(&listed)?, [2], "{later:?}");
            let files = pair.all()?;
            assert_eq!(files["Series/S1/a"], "added");
            assert_eq!(files["Series/S1/k"], "kept");
            assert_eq!(files.len(), 6);
            pair.reopen()?;
        }
    }
    Ok(())
}

/// A drive can give the number of a deleted folder to a new one, which then looks like the old one.
#[test]
fn a_folder_without_the_downloaded_files_is_not_the_moved_one() -> io::Result<()> {
    for reopen in [false, true] {
        let mut pair = Pair::holds(&[SHOW, (2, 10, "a", Some(b"one"))])?;
        fs::write(pair.local.join("Show/own"), b"own")?;
        fs::remove_file(pair.local.join("Show/a"))?;
        pair.rename("Show", "Series")?;
        if reopen {
            pair = pair.reopen()?;
        }
        assert_eq!(pair.sees(&[SERIES, (2, 10, "a", Some(b"one"))])?, [0; 0]);
        let key = pair.key()?;
        let known = pair.profile.journal.finished_in(&key);
        let known: Vec<_> = known.map(|op| op.local_path()).collect();
        assert_eq!(known, [Path::new("Show/a")]);
        assert_eq!(pair.all()?, all(&[("Series/", ""), ("Series/own", "own")]));
    }
    Ok(())
}

#[test]
fn a_folder_of_the_user_with_one_downloaded_file_is_not_the_moved_one() -> io::Result<()> {
    let (a, b) = (
        (2, 10, "a", Some(&b"one"[..])),
        (3, 10, "b", Some(&b"two"[..])),
    );
    let mut pair = Pair::holds(&[SHOW, a, b])?;
    fs::create_dir(pair.local.join("Series"))?;
    pair.rename("Show/a", "Series/a")?;
    fs::remove_dir_all(pair.local.join("Show"))?;
    assert_eq!(pair.sees(&[SERIES, a, b])?, [0; 0]);
    let mut pair = pair.reopen()?;
    let key = pair.key()?;
    let known = pair.profile.journal.finished_in(&key);
    let known: BTreeSet<_> = known.map(|op| op.local_path()).collect();
    assert_eq!(known, ["Series/a", "Show/b"].map(PathBuf::from).into());
    let newer = (2, 10, "a", Some(&b"newer"[..]));
    assert_eq!(pair.sees(&[SERIES, newer, b])?, [2]);
    assert_eq!(pair.all()?, all(&[("Series/", ""), ("Series/a", "newer")]));
    Ok(())
}

/// The old folder cannot leave, because the user deleted the folder that it would go to.
#[test]
fn a_plan_offers_no_new_version_when_another_folder_has_the_place_of_a_moved_file() -> io::Result<()>
{
    for reopen in [false, true] {
        let (a, other) = ((2, 10, "a", Some(&b"one"[..])), (30, 0, "Other", None));
        let inside = (3, 30, "b", Some(&b"two"[..]));
        let mut pair = Pair::holds(&[SHOW, a, other, inside])?;
        pair.rename("Show/a", "Show/mine")?;
        fs::remove_dir_all(pair.local.join("Other"))?;
        assert_eq!(pair.sees(&[SHOW, a, other, inside])?, [0; 0]);
        if reopen {
            pair = pair.reopen()?;
        }
        let newer = (2, 20, "a", Some(&b"newer"[..]));
        let old = (10, 30, "Show", None);
        let listed = [other, inside, old, (20, 0, "Show", None), newer];
        assert_eq!(pair.sees(&listed)?, [0; 0]);
        assert_eq!(pair.offered()?, [0; 0]);
        assert_eq!(pair.all()?, all(&[("Show/", ""), ("Show/mine", "one")]));
    }
    Ok(())
}

#[test]
fn a_file_takes_the_name_of_one_that_the_same_survey_records_as_deleted() -> io::Result<()> {
    let mut pair = Pair::holds(&[SHOW, ONE, TWO, A, B])?;
    fs::remove_file(pair.local.join("Show/S1/a"))?;
    pair.catalog = catalog(&[SHOW, ONE, TWO, (2, 11, "gone", A.3), (3, 11, "a", B.3)])?;
    for _ in 0..4 {
        pair.once(None)?;
        pair.profile.reads.wait_idle();
    }
    assert_eq!(pair.all()?["Show/S1/a"], "other");
    pair.reopen()?;
    Ok(())
}

/// The user moved its new folder away.
#[test]
fn a_file_that_cannot_leave_does_not_reserve_its_name() -> io::Result<()> {
    for reopen in [false, true] {
        let (a, b) = (
            (2, 10, "a", Some(&b"one"[..])),
            (3, 20, "b", Some(&b"two"[..])),
        );
        let other = (20, 0, "Other", None);
        let mut pair = Pair::holds(&[SHOW, a, other, b])?;
        pair.rename("Other", "own")?;
        if reopen {
            pair = pair.reopen()?;
        }
        let added = (4, 10, "a", Some(&b"added"[..]));
        let listed = [SHOW, added, other, b, (2, 20, "a", Some(b"one"))];
        assert_eq!(pair.sees(&listed)?, [4]);
        assert_eq!(pair.offered()?, [0; 0]);
        let stays = ("Show/a".to_owned(), Reason::FolderRemoved);
        assert_eq!(kept(&mut pair)?, [stays]);
        let files = [("Show/", ""), ("Show/a", "one"), ("Show/a-4", "added")];
        let own = [("own/", ""), ("own/b", "two")];
        assert_eq!(pair.all()?, all(&[&files[..], &own].concat()));
    }
    Ok(())
}

/// Only a folder inside the renamed one was deleted here.
#[test]
fn a_new_folder_gets_the_old_name_of_one_with_a_deleted_folder_inside() -> io::Result<()> {
    let more = (30, 0, "More", None);
    let inner = (6, 30, "m", Some(&b"more"[..]));
    let newer = (2, 11, "a", Some(&b"newer"[..]));
    let new = (5, 30, "x", Some(&b"new"[..]));
    for recorded in [false, true] {
        for reopen in [false, true] {
            for (was_here, together) in [(false, false), (true, false), (true, true)] {
                let mut first = vec![SHOW, ONE, TWO, A, B];
                if was_here {
                    first.extend([more, inner]);
                }
                let mut pair = Pair::holds(&first)?;
                fs::remove_dir_all(pair.local.join("Show/S1"))?;
                if recorded {
                    pair.sees(&first)?;
                }
                if !together {
                    first[0] = SERIES;
                    assert_eq!(pair.sees(&first)?, [0; 0]);
                }
                if reopen {
                    pair = pair.reopen()?;
                }
                let a = if together { A } else { newer };
                let mut listed = vec![SERIES, ONE, TWO, a, B, (30, 0, "Show", None), new];
                let mut files = vec![
                    ("Series/", ""),
                    ("Series/S2/", ""),
                    ("Series/S2/b", "other"),
                    ("Show/", ""),
                    ("Show/x", "new"),
                ];
                if together {
                    files.push(("More/", ""));
                }
                if was_here {
                    listed.push(inner);
                    files.push(("Show/m", "more"));
                }
                assert_eq!(pair.sees(&listed)?, [5]);
                assert_eq!(pair.all()?, all(&files));
                assert_eq!(pair.offered()?, [0; 0]);
            }
        }
    }
    Ok(())
}

/// Sync died after it renamed a folder in which the user had deleted every file.
#[test]
fn a_new_folder_gets_the_old_name_of_an_empty_one_that_moved_before_a_crash() -> io::Result<()> {
    let own = (4, 10, "own", Some(&b"own"[..]));
    let new = (5, 30, "x", Some(&b"new"[..]));
    for (items, gone) in [
        (vec![(10, 0, "", None), own], vec!["own"]),
        (vec![(10, 0, "", None), ONE, TWO, A, B], vec!["S1/a", "S2"]),
    ] {
        for stop in [Boundary::Moved, Boundary::Recording] {
            for recorded in [false, true] {
                let named = |name| {
                    let mut items = items.clone();
                    items[0].2 = name;
                    items
                };
                let mut pair = Pair::holds(&named("Show"))?;
                for path in &gone {
                    let path = pair.local.join("Show").join(path);
                    match path.is_dir() {
                        true => fs::remove_dir_all(path)?,
                        false => fs::remove_file(path)?,
                    }
                }
                if recorded {
                    pair.sees(&named("Show"))?;
                }
                pair.catalog = catalog(&named("Series"))?;
                assert!(pair.once(Some((stop, 0))).is_err());
                assert!(pair.local.join("Series").exists());
                let mut pair = pair.reopen()?;
                let mut listed = named("Series");
                assert_eq!(pair.sees(&listed)?, [0; 0]);
                listed.extend([(30, 0, "Show", None), new]);
                assert_eq!(pair.sees(&listed)?, [5], "{gone:?} {stop:?} {recorded}");
                assert_eq!(pair.all()?["Show/x"], "new");
                let mut pair = pair.reopen()?;
                assert_eq!(pair.sees(&listed)?, [0; 0]);
            }
        }
    }
    Ok(())
}

/// One survey records only two of these files, and the others still have to follow.
#[test]
fn the_files_that_show_a_move_are_recorded_last() -> io::Result<()> {
    super::super::super::folders::LIMIT.set(2);
    let file = |id, parent, name| (id, parent, name, Some(&b"same"[..]));
    let (c, d, g) = (file(3, 11, "c"), file(4, 11, "d"), file(5, 20, "g"));
    let gone = (20, 0, "Gone", None);
    for (items, deleted, parted) in [
        (
            vec![gone, SHOW, ONE, TWO, file(2, 12, "b"), c, d],
            "Show/S1",
            false,
        ),
        // put.io moved S1 into a folder that the user deleted, so S1 stays.
        (
            vec![
                gone,
                SHOW,
                ONE,
                TWO,
                file(2, 10, "b"),
                c,
                d,
                file(6, 12, "k"),
                g,
            ],
            "Show/S2",
            true,
        ),
    ] {
        let mut items = items;
        let mut pair = Pair::new(&[])?;
        while !pair.sees(&items)?.is_empty() {}
        fs::remove_dir_all(pair.local.join(deleted))?;
        items[1] = SERIES;
        if parted {
            fs::remove_dir_all(pair.local.join("Gone"))?;
            items[2].1 = 20;
        }
        assert_eq!(pair.sees(&items)?, [0; 0]);
        let mut pair = pair.reopen()?;
        items.extend([(30, 0, "Show", None), (9, 30, "x", Some(&b"new"[..]))]);
        assert_eq!(pair.sees(&items)?, [9], "{deleted}");
        assert_eq!(pair.all()?["Show/x"], "new");
    }
    Ok(())
}

/// A drive can give the folder at the new place the number of the deleted one.
#[test]
fn a_deleted_folder_is_never_taken_for_a_new_one_at_its_new_place() -> io::Result<()> {
    for reused in [false, true] {
        let first = [SHOW, (2, 10, "a", Some(&b"one"[..]))];
        let mut pair = Pair::holds(&first)?;
        fs::remove_file(pair.local.join("Show/a"))?;
        let spare = pair.local.with_extension("spare");
        fs::rename(pair.local.join("Show"), &spare)?;
        let mut listed = vec![SERIES, first[1], (3, 10, "b", Some(&b"two"[..]))];
        if reused {
            crate::folders::REUSED.set(Some(spare));
        }
        assert_eq!(pair.sees(&listed)?, [3]);
        assert!(crate::folders::REUSED.take().is_none());
        listed.extend([(30, 0, "Show", None), (5, 30, "x", Some(&b"new"[..]))]);
        assert_eq!(pair.sees(&listed)?, [0; 0], "as without folder moves");
        assert!(!pair.local.join("Show").exists());
    }
    Ok(())
}

#[test]
fn a_plan_offers_the_new_version_of_a_file_before_it_moves() -> io::Result<()> {
    let other = (13, 0, "Other", None);
    let mut pair = Pair::holds(&[SHOW, other, (2, 10, "a", Some(b"one"))])?;
    let listed = [SHOW, other, (2, 13, "a", Some(&b"newer"[..]))];
    pair.catalog = catalog(&listed)?;
    assert_eq!(pair.offered()?, [2]);
    assert_eq!(pair.sees(&listed)?, [2]);
    assert_eq!(pair.offered()?, [0; 0]);
    Ok(())
}
