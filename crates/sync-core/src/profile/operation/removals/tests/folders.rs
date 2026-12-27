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
        if stop.is_some() {
            self.check_moves()?;
        }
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

/// Only unchanged files move. The rest stays in the old folder.
#[test]
fn the_files_of_a_renamed_folder_move_one_by_one() -> io::Result<()> {
    let own = (4, 11, "edited", Some(&b"third"[..]));
    let empty = (14, 10, "Empty", None);
    for reopen in [false, true] {
        for listed in [
            vec![SERIES, ONE, TWO, empty, A, B, own],
            vec![
                (20, 0, "Series", None),
                (10, 20, "Show", None),
                ONE,
                TWO,
                empty,
                A,
                B,
                own,
            ],
        ] {
            let mut pair = Pair::holds(&[SHOW, ONE, TWO, empty, A, B, own])?;
            fs::write(pair.local.join("Show/S1/edited"), b"my")?;
            fs::write(pair.local.join("Show/S1/unknown"), b"own")?;
            fs::create_dir(pair.local.join("Show/Own"))?;
            let inode = fs::metadata(pair.local.join("Show/S1/a"))?.ino();
            if reopen {
                pair = pair.reopen()?;
            }
            let to = match listed.len() {
                7 => "Series",
                _ => "Series/Show",
            };
            assert_eq!(pair.sees(&listed)?, [0; 0]);
            assert_eq!(
                kept(&mut pair)?,
                [("Show/S1/edited".into(), Reason::Edited)]
            );
            assert_eq!(pair.offered()?, [0; 0]);
            assert_eq!(fs::metadata(pair.local.join(to).join("S1/a"))?.ino(), inode);
            let mut found = pair.all()?;
            assert_eq!(found.remove(&format!("{to}/S1/a")).as_deref(), Some("one"));
            assert_eq!(
                found.remove(&format!("{to}/S2/b")).as_deref(),
                Some("other")
            );
            let folders = [format!("{to}/"), format!("{to}/S1/"), format!("{to}/S2/")];
            for folder in folders {
                assert!(found.remove(&folder).is_some(), "{folder}");
            }
            found.remove("Series/");
            let left = [
                ("Show/", ""),
                ("Show/Own/", ""),
                ("Show/S1/", ""),
                ("Show/S1/edited", "my"),
                ("Show/S1/unknown", "own"),
                ("Show/S2/", ""),
            ];
            found.remove("Show/Empty/");
            assert_eq!(found, all(&left));
            let mut later = listed.clone();
            let at = later.iter().position(|item| item.0 == 2).expect("a file");
            later[at] = NEWER;
            assert_eq!(pair.sees(&later)?, [2]);
            assert_eq!(fs::read(pair.local.join(to).join("S1/a"))?, b"newer");
        }
    }
    Ok(())
}

#[test]
fn files_follow_folders_that_pass_on_or_trade_their_names() -> io::Result<()> {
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
        ("A/", ""),
        ("A/mine", "my"),
        ("B/", ""),
        ("B/a", "one"),
        ("C/", ""),
        ("C/b", "other"),
    ];
    assert_eq!(pair.all()?, all(&chain));

    assert_eq!(
        pair.sees(&[folder(11, "C"), folder(12, "B"), a, b])?,
        [0; 0]
    );
    let trade = [
        ("A/", ""),
        ("A/mine", "my"),
        ("B/", ""),
        ("B/b", "other"),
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
    let stays = [("Series".into(), Reason::FolderTaken)];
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
fn a_folder_renamed_on_both_sides_is_only_recorded() -> io::Result<()> {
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
fn files_that_return_to_their_old_folder_follow_its_new_name() -> io::Result<()> {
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
        files.extend([("Show/", ""), ("Show/S1/", ""), ("Show/S2/", "")]);
        files.extend([("Series/S1/a", "one"), ("Series/S2/b", "other")]);
        assert_eq!(pair.all()?, all(&files));
        pair.reopen()?;
    }
    Ok(())
}

/// Until the folder has the new name here too, its files get no new versions either.
#[test]
fn a_change_of_only_the_letter_case_of_a_folder_moves_nothing() -> io::Result<()> {
    // put.io renamed the folder, or replaced it with a new one.
    for id in [10, 20] {
        let mut pair = Pair::holds(&[SHOW, (2, 10, "a", Some(b"one"))])?;
        let listed = [(id, 0, "show", None), (2, id, "a", Some(&b"newer"[..]))];
        assert_eq!(pair.sees(&listed)?, [0; 0]);
        assert_eq!(pair.all()?, all(&[("Show/", ""), ("Show/a", "one")]));
        let stays = [("Show".into(), Reason::FolderCase)];
        assert_eq!(kept(&mut pair)?, stays);
        assert_eq!(pair.offered()?, [0; 0]);
        pair.rename("Show", "show")?;
        assert_eq!(pair.sees(&listed)?, [2], "{id}");
        assert_eq!(kept(&mut pair)?, []);
        assert_eq!(pair.all()?, all(&[("show/", ""), ("show/a", "newer")]));
        pair.reopen()?;
    }
    Ok(())
}

/// The reason does not need a file that Sync could move.
#[test]
fn a_folder_with_other_capitals_gives_a_reason_without_any_unchanged_file() -> io::Result<()> {
    let files = [ONE, (2, 11, "a", Some(&b"one"[..]))];
    let listed = |show: &'static str, one: &'static str| {
        [(10, 0, show, None), (11, 10, one, None), files[1]]
    };
    for (deleted, new) in [(true, false), (false, false), (true, true)] {
        let mut pair = Pair::holds(&listed("Show", "S1"))?;
        let path = pair.local.join("Show/S1/a");
        match deleted {
            true => fs::remove_file(path)?,
            false => fs::write(path, b"my")?,
        }
        pair.sees(&listed("Show", "S1"))?;
        let mut items = listed("Show", "s1").to_vec();
        if new {
            items.push((5, 11, "x", Some(b"new")));
        }
        assert_eq!(pair.sees(&items)?, [0; 0]);
        let stays = [("Show/S1".into(), Reason::FolderCase)];
        assert_eq!(kept(&mut pair)?, stays);
        pair = pair.reopen()?;
        pair.sees(&listed("SHOW", "s1"))?;
        assert_eq!(kept(&mut pair)?, [("Show".into(), Reason::FolderCase)]);
    }
    // Both folders are on put.io, so neither one is a new name of the other.
    let mut pair = Pair::holds(&listed("Show", "S1"))?;
    let mut items = listed("Show", "S1").to_vec();
    items.extend([(20, 0, "show", None), (5, 20, "x", Some(&b"new"[..]))]);
    pair.sees(&items)?;
    assert_eq!(kept(&mut pair)?, []);
    Ok(())
}

#[test]
fn a_new_folder_gets_the_name_of_a_renamed_one() -> io::Result<()> {
    let more = (30, 0, "More", None);
    let inner = (6, 30, "m", Some(&b"more"[..]));
    let new = (5, 30, "x", Some(&b"new"[..]));
    let show = [(30, 0, "Show", None), new];
    // Before that, the user deletes one inner folder, all files, or nothing.
    for deleted in [vec!["Show/S1"], vec!["Show/S1/a", "Show/S2/b"], vec![]] {
        for (was_here, together, reopen) in [
            (false, false, false),
            (false, true, true),
            (true, false, true),
            (true, true, false),
        ] {
            let mut items = vec![SHOW, ONE, TWO, A, B];
            if was_here {
                items.extend([more, inner]);
            }
            let mut pair = Pair::holds(&items)?;
            for path in &deleted {
                let path = pair.local.join(path);
                match path.is_dir() {
                    true => fs::remove_dir_all(path)?,
                    false => fs::remove_file(path)?,
                }
            }
            items[0] = SERIES;
            if !together {
                assert_eq!(pair.sees(&items)?, [0; 0]);
            }
            if reopen {
                pair = pair.reopen()?;
            }
            items.retain(|item| item.0 != 30);
            items.splice(0..0, show);
            assert_eq!(pair.sees(&items)?, [5], "{deleted:?}");
            assert_eq!(pair.all()?["Show/x"], "new");
            assert_eq!(pair.all()?.contains_key("Show/m"), was_here);
            assert_eq!(pair.offered()?, [0; 0]);
        }
    }
    Ok(())
}

#[test]
fn a_file_never_moves_into_a_folder_that_the_user_deleted() -> io::Result<()> {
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

#[test]
fn a_running_download_holds_back_no_other_file() -> io::Result<()> {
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
        pair.check_moves()?;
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

/// The old folder still has a record of a deleted file that arrived in another folder.
#[test]
fn a_file_with_the_name_of_an_old_record_gives_a_reason_and_frees_its_name() -> io::Result<()> {
    let b = (3, 10, "b", Some(&b"two"[..]));
    for reopen in [false, true] {
        let mut pair = Pair::holds(&[SHOW, (2, 10, "a", Some(b"one")), b])?;
        fs::remove_file(pair.local.join("Show/a"))?;
        let other = [
            SHOW,
            (20, 0, "Other", None),
            (2, 20, "a", Some(&b"newer"[..])),
        ];
        let mut items = other.to_vec();
        items.push(b);
        assert_eq!(pair.sees(&items)?, [2]);
        if reopen {
            pair = pair.reopen()?;
        }
        let mut items = other.to_vec();
        items.extend([(3, 10, "a", b.3), (4, 10, "b", Some(&b"new"[..]))]);
        assert_eq!(pair.sees(&items)?, [4]);
        assert_eq!(kept(&mut pair)?, [("Show/b".into(), Reason::NameTaken)]);
        assert_eq!(pair.all()?["Show/b"], "two");
        assert_eq!(pair.all()?["Show/b-4"], "new");
        pair.reopen()?;
    }
    Ok(())
}

/// No new file downloads into such a folder either.
#[test]
fn a_file_never_moves_into_a_folder_with_an_unusable_name() -> io::Result<()> {
    let new = (5, 10, "x", Some(&b"new"[..]));
    for name in ["CON", "a:b", "ends."] {
        let mut pair = Pair::holds(&[SHOW, (2, 10, "a", Some(b"one"))])?;
        let before = pair.all()?;
        let listed = [(10, 0, name, None), (2, 10, "a", Some(&b"one"[..])), new];
        assert_eq!(pair.sees(&listed)?, [0; 0], "{name}");
        assert_eq!(kept(&mut pair)?, [("Show/a".into(), Reason::Unusable)]);
        assert_eq!(pair.all()?, before);
    }
    Ok(())
}

/// The new version of a deleted file arrived in another folder, which then gets the old name back.
#[test]
fn an_old_deletion_never_breaks_the_move_of_a_new_version() -> io::Result<()> {
    let first = [
        SHOW,
        (2, 10, "a", Some(&b"one"[..])),
        (3, 10, "b", Some(&b"two"[..])),
    ];
    let newer = (2, 10, "a", Some(&b"newer"[..]));
    let mut pair = Pair::holds(&first)?;
    fs::remove_file(pair.local.join("Show/a"))?;
    assert_eq!(pair.sees(&[SERIES, newer, first[2]])?, [2]);
    let listed = [SHOW, newer, first[2]];
    pair.sees(&listed)?;
    assert_eq!(fs::read(pair.local.join("Show/a"))?, b"newer");
    assert_eq!(fs::read(pair.local.join("Show/b"))?, b"two");
    assert_eq!(pair.offered()?, [0; 0]);
    pair.reopen()?;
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
    // Where put.io had each file. A new file replaces a deleted one there.
    let mut seen = BTreeMap::<u64, BTreeSet<(u64, String)>>::new();
    let (mut history, mut next) = (Vec::new(), 0);
    // Folders that the user deleted or moved, and new files in new folders that must arrive.
    let (mut left, mut fresh) = (BTreeSet::<String>::new(), Vec::<(u64, String)>::new());
    for step in 0..8 {
        let order = listing_of(&items).expect("a tree");
        for item in &items {
            let place = (item.parent, item.name.clone());
            seen.entry(item.id).or_default().insert(place);
        }
        let list = |item: &&Remote| {
            let bytes = item.bytes.as_deref().map(str::as_bytes);
            entry(item.id, item.parent, &item.name, bytes)
        };
        pair.catalog = complete(order.iter().map(list))?;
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
                for (id, places) in &seen {
                    let gone = items.iter().all(|item| item.id != *id);
                    if gone && places.contains(&(item.parent, item.name.clone())) {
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

        for (id, path) in fresh.drain(..) {
            let listed = items.iter().any(|item| item.id == id);
            let wanted = listed && path_of(&items, id) == path;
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
                        fresh.push((inside, path_of(&items, inside)));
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
