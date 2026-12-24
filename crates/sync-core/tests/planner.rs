#![cfg(any(target_os = "macos", target_os = "linux"))]

use std::collections::BTreeMap;
use sync_core::filenames::{Blocked, Directory, NameMap};
use sync_core::folders::Mode;
use sync_core::planner::{
    Action, Baseline, Change, Generation, Interruption, Kind, Local, Observation, Pause, Plan,
    Receipt, Remote, Side, Verified, Version,
};

const NAME: &str = "Northbound (2019).mkv";
const ORIGINAL: Verified = Verified {
    version: Version { size: 8, crc32: 3 },
    sha256: [3; 32],
};

const fn content(id: u8) -> Verified {
    Verified {
        version: Version {
            size: 8,
            crc32: id as u32,
        },
        sha256: [id; 32],
    }
}

fn generation() -> Generation {
    Generation {
        directory: Directory {
            account: 7,
            pair: "films".into(),
            root_marker: "a".repeat(32),
            parent: 1,
        },
        revision: 2,
        baseline: 0,
        mode: Mode::TwoWay,
        local: 9,
        remote: 12,
    }
}

fn saved(name: &str) -> (Generation, Vec<u8>, Baseline) {
    let mut g = generation();
    g.baseline = 23;
    let names = NameMap::new(g.directory.clone())
        .unwrap()
        .plan([(2, name)], [], 255)
        .proposed;
    let checkpoint = names.checkpoint().unwrap();
    let files = BTreeMap::from([(
        2,
        Receipt {
            identity: 55,
            content: ORIGINAL,
        },
    )]);
    let baseline = Baseline::reopen(g.directory.clone(), g.baseline, &checkpoint, files).unwrap();
    (g, checkpoint, baseline)
}

fn local(name: &str, kind: Kind<Verified>) -> Local {
    Local {
        name: name.into(),
        kind,
        identity: Some(55),
    }
}

fn remote(id: u64, name: &str, kind: Kind<Verified>) -> Remote {
    Remote {
        id,
        name: name.into(),
        kind: match kind {
            Kind::File(content) => Kind::File(content.map(|content| content.version)),
            Kind::Directory => Kind::Directory,
            Kind::Unread => Kind::Unread,
            Kind::Reserved => Kind::Reserved,
        },
    }
}

fn preview(g: &Generation, baseline: &Baseline, left: Vec<Local>, right: Vec<Remote>) -> Plan {
    let local = Observation::Complete(g.clone(), left);
    let remote = Observation::Complete(g.clone(), right);
    let once = baseline.plan(g, &local, &remote, 255).unwrap();
    assert_eq!(baseline.plan(g, &local, &remote, 255).unwrap(), once);
    once
}

fn change(local: &str, remote: Option<u64>, action: Action) -> Change {
    Change {
        local: local.into(),
        remote,
        action,
    }
}

#[test]
fn go_v214_seed_42_preserves_different_eight_byte_files() {
    let g = generation();
    let baseline = Baseline::empty(g.directory.clone()).unwrap();
    let digest = |hex: &str| Verified {
        version: Version {
            size: 8,
            crc32: u32::from_str_radix(&hex[..8], 16).unwrap(),
        },
        sha256: std::array::from_fn(|i| u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).unwrap()),
    };
    let left = digest("bb116f71880ae230b0459b43beca422bcafc422c5baecfc7e7e1accbf9be6038");
    let right = digest("a6bb133cb1e3638ad7b8a3ff0539668e9e56f9b850ef1b2a810f5422eaa6c323");
    for (a, b, expected) in [
        (Some(left), Some(right), Action::Conflict),
        (None, None, Action::Conflict),
        (Some(left), None, Action::Conflict),
        (Some(right), Some(right), Action::Matched),
    ] {
        let plan = preview(
            &g,
            &baseline,
            vec![local(NAME, Kind::File(a))],
            vec![remote(2, NAME, Kind::File(b))],
        );
        assert_eq!(plan.changes, [change(NAME, Some(2), expected)]);
        assert!(plan.proposed.get(2).is_none());
    }
    let file = Kind::File(None);
    assert_eq!(
        preview(&g, &baseline, vec![local(NAME, file)], vec![]).changes,
        [change(NAME, None, Action::Upload)]
    );
    assert_eq!(
        preview(&g, &baseline, vec![], vec![remote(2, NAME, file)]).changes,
        [change(NAME, Some(2), Action::Download)]
    );
}

#[test]
fn generated_edits_match_the_three_way_decision_table() {
    use Action::{Conflict as C, Download as D, Matched as M, ReviewMissing, Upload as U};
    let (mut g, _, baseline) = saved(NAME);
    let states = [
        Some(Kind::File(Some(ORIGINAL))),
        Some(Kind::File(Some(content(4)))),
        Some(Kind::File(Some(content(5)))),
        Some(Kind::File(None)),
        None,
    ];
    let expected = [
        [M, D, D, C, ReviewMissing(Side::Remote)],
        [U, M, C, C, C],
        [U, C, M, C, C],
        [C, C, C, C, C],
        [ReviewMissing(Side::Local), C, C, C, C],
    ];
    for (i, left) in states.into_iter().enumerate() {
        for (j, right) in states.into_iter().enumerate() {
            let plan = preview(
                &g,
                &baseline,
                left.map(|kind| local(NAME, kind)).into_iter().collect(),
                right
                    .map(|kind| remote(2, NAME, kind))
                    .into_iter()
                    .collect(),
            );
            if left.is_none() && right.is_none() {
                assert!(plan.changes.is_empty());
            } else {
                assert_eq!(
                    plan.changes,
                    [change(NAME, Some(2), expected[i][j])],
                    "{i}, {j}"
                );
            }
        }
    }
    g.mode = Mode::Download;
    let plan = preview(
        &g,
        &baseline,
        vec![
            local(NAME, states[1].unwrap()),
            Local {
                identity: Some(56),
                ..local("new", Kind::File(None))
            },
        ],
        vec![remote(2, NAME, states[0].unwrap())],
    );
    assert_eq!(plan.changes, [change(NAME, Some(2), C)]);
}

#[test]
fn failed_or_interrupted_scans_never_become_removals() {
    use Interruption::*;
    use Observation::*;
    let (mut g, _, baseline) = saved(NAME);
    let mut left = Complete(g.clone(), vec![]);
    let right = Complete(g.clone(), vec![remote(2, NAME, Kind::File(Some(ORIGINAL)))]);
    let complete = baseline.plan(&g, &left, &right, 255).unwrap();
    assert_eq!(
        complete.changes,
        [change(NAME, Some(2), Action::ReviewMissing(Side::Local))]
    );
    assert_eq!(
        baseline.plan(&g, &Unavailable, &right, 255),
        Err(Pause::Unavailable(Side::Local))
    );
    assert_eq!(
        baseline.plan(&g, &left, &Unavailable, 255),
        Err(Pause::Unavailable(Side::Remote))
    );
    for why in [Truncated, Inaccessible, Changed, Overflow, Poll] {
        assert_eq!(
            baseline.plan(&g, &left, &Incomplete(why), 255),
            Err(Pause::Incomplete(Side::Remote, why))
        );
    }
    for why in [Overflow, Changed, Poll] {
        let late = left.clone();
        g.invalidate_local(&mut left, why).unwrap();
        assert_eq!(
            baseline.plan(&g, &left, &right, 255),
            Err(Pause::Incomplete(Side::Local, why))
        );
        assert_eq!(baseline.plan(&g, &late, &right, 255), Err(Pause::Stale));
        assert_eq!(complete.revalidate(&g, &left, &right), Err(Pause::Stale));
        left = Complete(g.clone(), vec![local(NAME, Kind::File(Some(ORIGINAL)))]);
        assert_eq!(baseline.plan(&g, &left, &right, 255), Err(Pause::Stale));
    }
    let current = Complete(g.clone(), vec![remote(2, NAME, Kind::File(Some(ORIGINAL)))]);
    let rescanned = baseline.plan(&g, &left, &current, 255).unwrap();
    assert_eq!(rescanned.changes, [change(NAME, Some(2), Action::Matched)]);
    assert_eq!(rescanned.revalidate(&g, &left, &current), Ok(()));
    assert_eq!(
        rescanned.revalidate(&g, &Unavailable, &current),
        Err(Pause::Unavailable(Side::Local))
    );
    assert_eq!(
        rescanned.revalidate(&g, &left, &Incomplete(Truncated)),
        Err(Pause::Incomplete(Side::Remote, Truncated))
    );
    for mutate in [
        |g: &mut Generation| g.directory.account += 1,
        |g: &mut Generation| g.directory.parent += 1,
        |g: &mut Generation| g.directory.pair.push('2'),
        |g: &mut Generation| g.directory.root_marker.push('b'),
        |g: &mut Generation| g.remote += 1,
        |g: &mut Generation| g.revision += 1,
        |g: &mut Generation| g.baseline += 1,
        |g: &mut Generation| g.mode = Mode::Download,
    ] {
        let mut changed = g.clone();
        mutate(&mut changed);
        assert_eq!(
            rescanned.revalidate(&changed, &left, &current),
            Err(Pause::Stale)
        );
        assert_eq!(
            baseline.plan(&changed, &left, &current, 255),
            Err(Pause::Stale)
        );
    }
}

#[test]
fn a_move_or_duplicate_observation_cannot_authorize_a_transfer() {
    let (g, _, baseline) = saved(NAME);
    let kind = Kind::File(Some(ORIGINAL));
    let left = local("moved", kind);
    let right = remote(2, NAME, kind);
    let plan = preview(&g, &baseline, vec![left.clone()], vec![right.clone()]);
    assert_eq!(
        plan.changes,
        [
            change(NAME, Some(2), Action::Conflict),
            change("moved", None, Action::Conflict)
        ]
    );
    let a = Observation::Complete(g.clone(), vec![left.clone(), left]);
    let b = Observation::Complete(g.clone(), vec![right.clone(), right]);
    assert_eq!(
        baseline.plan(&g, &a, &b, 255),
        Err(Pause::Invalid(Side::Local))
    );
    assert_eq!(
        baseline.plan(&g, &Observation::Complete(g.clone(), vec![]), &b, 255),
        Err(Pause::Invalid(Side::Remote))
    );
}

#[test]
fn reopened_names_keep_reservations_through_renames_and_missing_ids() {
    let (g, bytes, baseline) = saved("Café.mkv");
    let kind = Kind::File(Some(ORIGINAL));
    let owned = local("Café.mkv", kind);
    for name in ["CAFÉ.mkv", "Cafe\u{301}.mkv", "moved.mkv"] {
        let plan = preview(
            &g,
            &baseline,
            vec![owned.clone()],
            vec![remote(2, name, kind)],
        );
        let renamed = name == "moved.mkv";
        let expected = if renamed { "moved.mkv" } else { "Café.mkv" };
        let action = if renamed {
            Action::RenameLocal
        } else {
            Action::Matched
        };
        assert_eq!(plan.changes, [change(expected, Some(2), action)]);
        assert_eq!(plan.proposed.reverse(expected).unwrap().remote, name);
    }
    let left = vec![
        owned.clone(),
        local("Hidden", Kind::Reserved),
        local("linked", Kind::Reserved),
        local(".DS_Store", Kind::Reserved),
    ];
    let mut right = vec![
        remote(4, "HIDDEN", kind),
        remote(3, "Café.mkv", kind),
        remote(5, "linked", kind),
        remote(6, ".DS_Store", kind),
    ];
    let plan = preview(&g, &baseline, left.clone(), right.clone());
    right.reverse();
    assert_eq!(preview(&g, &baseline, left, right), plan);
    assert_eq!(
        plan.changes,
        [
            change("Café-3.mkv", Some(3), Action::Download),
            change("HIDDEN-4", Some(4), Action::Download),
            change("linked-5", Some(5), Action::Download),
            change(".DS_Store-6", Some(6), Action::Download),
            change("Café.mkv", Some(2), Action::Conflict),
        ]
    );
    assert_eq!(plan.proposed.reverse("Café.mkv").unwrap().id, 2);
    let swapped = Local {
        identity: Some(99),
        ..owned
    };
    let blocked = preview(
        &g,
        &baseline,
        vec![swapped],
        vec![remote(2, "Café.mkv", kind)],
    );
    assert_eq!(
        blocked.changes,
        [change(
            "Café.mkv",
            Some(2),
            Action::Blocked(Blocked::Occupied)
        )]
    );
    assert_eq!(blocked.proposed.checkpoint().unwrap(), bytes);
}

#[test]
fn a_new_folder_never_changes_the_saved_name_of_a_file() {
    let (g, _, baseline) = saved("a_b");
    let kept = NameMap::reopen(g.directory.clone(), &saved("a_b").1).unwrap();
    let file = || remote(2, "a_b", Kind::File(Some(ORIGINAL)));
    for id in [3, 9] {
        for local_file in [Some(local("a_b", Kind::File(Some(ORIGINAL)))), None] {
            let folder = remote(id, "a_b", Kind::Directory);
            let present = local_file.is_some();
            let right = vec![folder, file()];
            let plan = preview(&g, &baseline, local_file.into_iter().collect(), right);
            assert_eq!(plan.proposed.get(2), kept.get(2));
            let folder = plan.changes.iter().find(|item| item.remote == Some(id));
            let folder = folder.map(|item| (item.local.clone(), item.action));
            assert_eq!(folder, Some((format!("a_b-{id}"), Action::Download)));
            let file = plan.changes.iter().find(|item| item.remote == Some(2));
            let expected = if present {
                Action::Matched
            } else {
                Action::ReviewMissing(Side::Local)
            };
            assert_eq!(file.map(|item| item.action), Some(expected));
        }
    }
}
