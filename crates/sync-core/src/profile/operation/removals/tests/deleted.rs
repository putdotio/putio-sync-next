//! A deleted folder that put.io renames or moves. Its records stay at the old place.

use super::renewed::{complete, entry};
use super::*;
use crate::planner::Action;
use std::fs;

type Item = (u64, u64, &'static str, Option<&'static [u8]>);

/// The files that `plan` would download, those that it lists as deleted, and those that arrived.
type Seen = (Vec<u64>, Vec<u64>, Vec<u64>);

const SHOW: Item = (10, 0, "Show", None);
const ONE: Item = (11, 10, "S1", None);
const A: Item = (2, 11, "a", Some(b"one"));
const B: Item = (3, 10, "b", Some(b"two"));
const NEW: Item = (5, 10, "x", Some(b"new"));

impl Pair {
    /// Plan, then survey and download until nothing is left.
    fn meets(&mut self, items: &[Item]) -> io::Result<Seen> {
        let items = items.iter();
        self.catalog = complete(
            items
                .clone()
                .map(|&(id, at, name, b)| entry(id, at, name, b)),
        )?;
        let plan = self.profile.plan_pages(&self.catalog, "films".into())?;
        let (changes, deleted) = plan.items.split_at(plan.changes);
        let offered = changes
            .iter()
            .filter(|item| item.action == Action::Download);
        let deleted = deleted
            .iter()
            .filter(|item| item.action != Action::Download);
        let is_file = |id: &u64| self.catalog.version(*id).is_some();
        let offered = offered.filter_map(|item| item.remote).filter(is_file);
        let offered: Vec<_> = offered.collect();
        let deleted: Vec<_> = deleted.filter_map(|item| item.remote).collect();
        let mut arrived = Vec::new();
        for _ in 0..4 {
            for next in self.survey()? {
                let Next::Download(id) = next else {
                    panic!("{next:?}");
                };
                let (.., bytes) = items.clone().find(|item| item.0 == id).expect("a file");
                let request = self.request(id)?;
                self.complete(&request, bytes.expect("a file"))?;
                arrived.push(id);
            }
            self.profile.reads.wait_idle();
        }
        self.profile.journal.audit()?;
        Ok((offered, deleted, arrived))
    }

    /// Sync downloaded these items, then the user deleted this folder.
    fn without(items: &[Item], folder: &str, recorded: bool) -> io::Result<Self> {
        let mut pair = Self::new(&[])?;
        pair.meets(items)?;
        fs::remove_dir_all(pair.local.join(folder))?;
        if recorded {
            pair.meets(items)?;
        }
        Ok(pair)
    }
}

fn each(check: impl Fn(bool, bool) -> io::Result<()>) -> io::Result<()> {
    for recorded in [false, true] {
        for reopen in [false, true] {
            check(recorded, reopen)?;
        }
    }
    Ok(())
}

#[test]
fn a_new_folder_around_a_deleted_one_downloads() -> io::Result<()> {
    each(|recorded, reopen| {
        let pair = Pair::without(&[SHOW, ONE, A, B], "Show", recorded)?;
        let mut pair = pair.again(reopen)?;
        let listed = [
            (20, 0, "Archive", None),
            (10, 20, "Show", None),
            ONE,
            A,
            B,
            (6, 20, "x", Some(&b"new"[..])),
        ];
        assert_eq!(pair.meets(&listed)?, (vec![6], vec![2, 3], vec![6]));
        assert!(pair.local.join("Archive/x").exists());
        assert!(!pair.local.join("Archive/Show").exists());
        Ok(())
    })
}

#[test]
fn a_file_leaves_a_deleted_folder_while_another_part_gets_a_new_name() -> io::Result<()> {
    each(|recorded, reopen| {
        let outer = (10, 0, "A", None);
        let inner = (12, 11, "E", None);
        let file = (4, 12, "ef", Some(&b"three"[..]));
        let old = [outer, (11, 10, "B", None), inner, A, B, file];
        let mut pair = Pair::without(&old, "A", recorded)?.again(reopen)?;
        let listed = [
            outer,
            (11, 10, "New", None),
            (20, 0, "C", None),
            (12, 20, "E", None),
            A,
            B,
            (4, 12, "ef", Some(&b"newer"[..])),
        ];
        assert_eq!(pair.meets(&listed)?, (vec![4], vec![2, 3], vec![4]));
        assert_eq!(pair.meets(&listed)?, (vec![], vec![2, 3], vec![]));
        Ok(())
    })
}

#[test]
fn a_new_file_in_a_deleted_folder_after_its_only_downloads_left() -> io::Result<()> {
    each(|recorded, reopen| {
        let mut pair = Pair::without(&[SHOW, ONE, A], "Show", recorded)?.again(reopen)?;
        let listed = [SHOW, (20, 0, "Other", None), (11, 20, "S1", None), A, NEW];
        for _ in 0..2 {
            assert_eq!(pair.meets(&listed)?, (vec![], vec![2, 5], vec![]));
        }
        Ok(())
    })
}

#[test]
fn a_plan_and_a_survey_agree_on_a_renamed_deleted_folder() -> io::Result<()> {
    each(|recorded, reopen| {
        let mut pair = Pair::without(&[SHOW, ONE, A, B], "Show", recorded)?.again(reopen)?;
        let series = (10, 0, "Series", None);
        let inner = (7, 11, "y", Some(&b"inner"[..]));
        let seen = pair.meets(&[series, ONE, A, B, NEW])?;
        assert_eq!(seen, (vec![5], vec![2, 3], vec![5]));
        let seen = pair.meets(&[series, ONE, A, B, NEW, inner])?;
        assert_eq!(seen, (vec![7], vec![2, 3], vec![7]));
        let newer = (2, 11, "a", Some(&b"newer"[..]));
        let seen = pair.meets(&[series, ONE, newer, B, NEW, inner])?;
        assert_eq!(seen, (vec![2], vec![3], vec![2]));
        Ok(())
    })
}

#[test]
fn a_deleted_folder_at_its_place_stays_deleted() -> io::Result<()> {
    each(|recorded, reopen| {
        let mut pair = Pair::without(&[SHOW, ONE, A, B], "Show", recorded)?.again(reopen)?;
        let newer = (2, 11, "a", Some(&b"newer"[..]));
        let seen = pair.meets(&[SHOW, ONE, newer, B, NEW])?;
        assert_eq!(seen, (vec![], vec![2, 3, 5], vec![]));
        assert!(!pair.local.join("Show").exists());
        Ok(())
    })
}

/// Not the deleted folder but the one around it gets another name.
#[test]
fn a_deleted_folder_inside_a_renamed_one() -> io::Result<()> {
    each(|recorded, reopen| {
        let mut pair = Pair::without(&[SHOW, ONE, A, B], "Show/S1", recorded)?.again(reopen)?;
        let series = (10, 0, "Series", None);
        let seen = pair.meets(&[series, ONE, A, B, NEW])?;
        assert_eq!(seen, (vec![5], vec![2], vec![5]));
        let newer = (2, 11, "a", Some(&b"newer"[..]));
        let inner = (7, 11, "y", Some(&b"inner"[..]));
        let seen = pair.meets(&[series, ONE, newer, B, NEW, inner])?;
        assert_eq!(seen, (vec![], vec![2, 7], vec![]));
        assert!(!pair.local.join("Series/S1").exists());
        Ok(())
    })
}
