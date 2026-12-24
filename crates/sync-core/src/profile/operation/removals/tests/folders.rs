//! A folder that put.io lists at another place.

use super::moved::kept;
use super::renewed::{complete, entry};
use super::*;
use crate::folders::Reason;
use crate::planner::{Action, Side};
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

/// Folders change their names and parents at random, while files are edited, deleted or only partly
/// downloaded.
#[test]
fn random_moves_always_end_and_keep_every_file() -> io::Result<()> {
    let histories = std::env::var("HISTORIES").map_or(2, |count| count.parse().expect("a count"));
    for seed in 1..=histories {
        if let Err(error) = random_history(seed) {
            panic!("history {seed}: {error}");
        }
    }
    Ok(())
}

fn random_history(seed: u64) -> io::Result<()> {
    const IDS: [u64; 4] = [11, 12, 13, 14];
    const NAMES: [&str; 5] = ["A", "B", "C", "D", "E"];
    let mut state = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15);
    let mut pick = |count: usize| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        usize::try_from(state >> 33).expect("a number") % count
    };
    let names: Vec<_> = (0..200).map(|at| format!("f{at}")).collect();
    let bytes: Vec<_> = (0..200)
        .map(|at| format!("bytes {at}").into_bytes())
        .collect();
    let mut places: Vec<(u64, usize)> = (0..IDS.len()).map(|at| (0, at)).collect();
    let mut files: Vec<(u64, u64)> = (0..8).map(|at| (100 + at, IDS[at as usize % 4])).collect();
    let mut pair = Pair::new(&[])?;
    let (mut kept, mut history) = (BTreeMap::<String, ()>::new(), Vec::new());
    for step in 0..7 {
        let listed: Vec<Item> = {
            let mut order: Vec<usize> = Vec::new();
            while order.len() < IDS.len() {
                let known = |at: &usize| order.iter().any(|&other| IDS[other] == places[*at].0);
                let next = (0..IDS.len())
                    .find(|at| !order.contains(at) && (places[*at].0 == 0 || known(at)));
                order.push(next.expect("no loops"));
            }
            let folders = order.into_iter().map(|at| (&IDS[at], &places[at]));
            let folders = folders.map(|(&id, &(parent, name))| (id, parent, NAMES[name], None));
            let files = files.iter().map(|&(id, parent)| {
                let at = usize::try_from(id).expect("an index") - 100;
                (id, parent, names[at].as_str(), Some(bytes[at].as_slice()))
            });
            folders.chain(files).collect()
        };
        history.push(format!("{places:?} {:?}", files.last()));
        let survey = pair.settles(&listed)?;
        for next in Vec::from(survey.next) {
            let (request, id) = match next {
                Next::Resume(request) => {
                    let id = pair.profile.operation(7, &request)?.mapping.id;
                    (request, id)
                }
                Next::Download(id) => (pair.request(id)?, id),
            };
            // The last new file stays unfinished for one step.
            if step % 2 == 1 && Some(&id) == files.last().map(|(id, _)| id) {
                pair = pair.reopen()?;
                continue;
            }
            pair.complete(
                &request,
                &bytes[usize::try_from(id).expect("an index") - 100],
            )?;
            kept.insert(format!("bytes {}", id - 100), ());
        }
        let survey = pair.settles(&listed)?;
        let open = usize::from(step % 2 == 1);
        assert!(
            survey.next.len() <= open,
            "{seed} {step} {history:#?} {:?}",
            survey.next
        );
        let found = pair.all()?;
        for bytes in kept.keys() {
            assert!(
                found.values().any(|found| found == bytes),
                "{seed} {bytes} {history:#?} {found:#?}"
            );
        }
        let present: Vec<_> = found
            .iter()
            .filter(|(path, _)| !path.ends_with('/'))
            .collect();
        if !present.is_empty() {
            let (path, old) = present[pick(present.len())];
            match pick(3) {
                0 => {
                    let new = format!("mine {seed} {step}");
                    fs::write(pair.local.join(path), &new)?;
                    kept.remove(old);
                    kept.insert(new, ());
                }
                1 => {
                    fs::remove_file(pair.local.join(path))?;
                    kept.remove(old);
                    pair.settles(&listed)?;
                }
                _ => (),
            }
        }
        files.push((100 + files.len() as u64, IDS[pick(4)]));
        let (one, other) = (pick(4), pick(4));
        let before = places.clone();
        match pick(3) {
            0 => places[one].1 = pick(NAMES.len()),
            1 => places.swap(one, other),
            _ => places[one].0 = [0, IDS[other]][pick(2)],
        }
        let unique: std::collections::BTreeSet<_> = places.iter().collect();
        let looped = (0..4).any(|at| {
            let mut above = places[at].0;
            for _ in 0..5 {
                match IDS.iter().position(|id| *id == above) {
                    Some(next) => above = places[next].0,
                    None => return false,
                }
            }
            true
        });
        if unique.len() < 4 || looped {
            places = before;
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

    fn deleted(&mut self) -> io::Result<Vec<u64>> {
        let plan = self.profile.plan_pages(&self.catalog, "films".into())?;
        let items = plan.items.iter();
        let items = items.filter(|item| item.action == Action::ReviewMissing(Side::Local));
        let mut ids: Vec<_> = items.filter_map(|item| item.remote).collect();
        ids.retain(|&id| self.catalog.version(id).is_some());
        ids.sort_unstable();
        Ok(ids)
    }
}

const SERIES: Item = (10, 0, "Series", None);
const NEWER: Item = (2, 11, "a", Some(b"newer"));
const ADDED: Item = (5, 11, "added", Some(b"added"));
const AGAIN: [Item; 2] = [(20, 0, "Show", None), (21, 20, "x", Some(b"new"))];

#[test]
fn a_deleted_folder_stays_deleted_at_its_new_place() -> io::Result<()> {
    for recorded in [false, true] {
        for reopen in [false, true] {
            for choice in [None, Some(2), Some(10)] {
                let mut pair = Pair::holds(&[SHOW, ONE, TWO, A, B])?;
                fs::remove_dir_all(pair.local.join("Show"))?;
                if recorded {
                    pair.settles(&[SHOW, ONE, TWO, A, B])?;
                }
                let mut listed = vec![SERIES, ONE, TWO, A, B, AGAIN[0], AGAIN[1]];
                assert_eq!(pair.sees(&listed)?, [21], "{recorded}");
                if reopen {
                    pair = pair.reopen()?;
                }
                listed[3] = NEWER;
                listed.push(ADDED);
                assert_eq!(pair.sees(&listed)?, [0; 0], "{recorded}");
                let mut files = all(&[("Show/", ""), ("Show/x", "new")]);
                assert_eq!(pair.all()?, files);
                assert_eq!(pair.deleted()?, [2, 3, 5]);
                assert_eq!(pair.offered()?, [0; 0]);
                let Some(choice) = choice else { continue };
                pair.restore(choice)?;
                // The folder exists again, so its new files arrive too.
                let wanted = if choice == 2 {
                    vec![2, 5]
                } else {
                    vec![2, 3, 5]
                };
                assert_eq!(pair.sees(&listed)?, wanted);
                files.extend(all(&[
                    ("Series/", ""),
                    ("Series/S1/", ""),
                    ("Series/S1/a", "newer"),
                    ("Series/S1/added", "added"),
                ]));
                if choice == 10 {
                    files.extend(all(&[("Series/S2/", ""), ("Series/S2/b", "other")]));
                }
                assert_eq!(pair.all()?, files);
                pair.reopen()?;
            }
        }
    }
    Ok(())
}

#[test]
fn a_deleted_folder_follows_every_rename_also_after_a_crash() -> io::Result<()> {
    let mut pair = Pair::holds(&[SHOW, ONE, TWO, A, B])?;
    fs::remove_dir_all(pair.local.join("Show"))?;
    pair.settles(&[SHOW, ONE, TWO, A, B])?;
    pair.catalog = catalog(&[SERIES, ONE, TWO, A, B])?;
    let _ = pair.once(Some((Boundary::Recording, 0)));
    pair = pair.reopen()?;
    assert_eq!(pair.place(2)?, PathBuf::from("Show/S1/a"));
    for (name, inside) in [("Series", 10), ("Show", 10), ("Shows/New", 13)] {
        let above = (13, 0, "Shows", None);
        let show = match inside {
            13 => (10, 13, "New", None),
            _ => (10, 0, name, None),
        };
        let listed = [above, show, ONE, TWO, NEWER, B, ADDED];
        assert_eq!(pair.sees(&listed)?, [0; 0], "{name}");
        assert_eq!(pair.place(2)?, PathBuf::from(name).join("S1/a"));
        assert_eq!(pair.deleted()?, [2, 3, 5], "{name}");
        assert_eq!(pair.all()?, BTreeMap::new());
        pair = pair.reopen()?;
    }
    Ok(())
}

#[test]
fn a_deleted_folder_follows_its_renamed_parent() -> io::Result<()> {
    let mut pair = Pair::holds(&[SHOW, ONE, TWO, A, B])?;
    fs::remove_dir_all(pair.local.join("Show/S1"))?;
    pair.settles(&[SHOW, ONE, TWO, A, B])?;
    let listed = [SERIES, ONE, TWO, NEWER, B, ADDED];
    assert_eq!(pair.sees(&listed)?, [0; 0]);
    let files = [
        ("Series/", ""),
        ("Series/S2/", ""),
        ("Series/S2/b", "other"),
    ];
    assert_eq!(pair.all()?, all(&files));
    assert_eq!(pair.place(2)?, PathBuf::from("Series/S1/a"));
    assert_eq!(pair.deleted()?, [2, 5]);
    pair.reopen()?;
    Ok(())
}

#[test]
fn a_folder_that_the_user_moved_away_is_not_deleted() -> io::Result<()> {
    let mut pair = Pair::holds(&[SHOW, ONE, TWO, A, B])?;
    pair.rename("Show", "mine")?;
    fs::remove_file(pair.local.join("mine/S2/b"))?;
    assert_eq!(pair.sees(&[SERIES, ONE, TWO, A, B])?, [0; 0]);
    assert_eq!(pair.place(2)?, PathBuf::from("Show/S1/a"));
    let files = [
        ("mine/", ""),
        ("mine/S1/", ""),
        ("mine/S1/a", "one"),
        ("mine/S2/", ""),
    ];
    assert_eq!(pair.all()?, all(&files));
    pair.reopen()?;
    Ok(())
}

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

/// The new place already has another folder, so the records of the deleted one stay.
#[test]
fn a_deleted_folder_does_not_take_a_folder_of_the_user() -> io::Result<()> {
    let mut pair = Pair::holds(&[ONE_TOP, A])?;
    // First, because a drive can give a new folder the number of a deleted one.
    fs::create_dir(pair.local.join("New"))?;
    fs::remove_dir_all(pair.local.join("S1"))?;
    fs::write(pair.local.join("New/own"), b"own")?;
    let listed = [(11, 0, "New", None), A];
    assert_eq!(pair.sees(&listed)?, [0; 0]);
    assert_eq!(pair.place(2)?, PathBuf::from("S1/a"));
    assert_eq!(pair.all()?, all(&[("New/", ""), ("New/own", "own")]));
    pair.reopen()?;
    Ok(())
}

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
