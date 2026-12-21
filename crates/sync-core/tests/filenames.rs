use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Component, Path};
use sync_core::filenames::{Blocked, Directory, NameMap};
use tempfile::tempdir;
use unicode_normalization::UnicodeNormalization;

fn directory() -> Directory {
    Directory {
        account: 42,
        pair: "media".into(),
        root_marker: "a".repeat(32),
        parent: 0,
    }
}

fn empty() -> NameMap {
    NameMap::new(directory()).unwrap()
}

fn reopen(map: &NameMap) -> NameMap {
    NameMap::reopen(directory(), &map.checkpoint().unwrap()).unwrap()
}

fn check_leaf(leaf: &str, limit: usize) {
    assert!(leaf.len() <= limit && leaf.encode_utf16().count() <= limit);
    assert!(!leaf.ends_with(['.', ' ']));
    assert!(!leaf.chars().any(char::is_control));
    assert!(!leaf.contains(['<', '>', ':', '"', '/', '\\', '|', '?', '*']));
    assert_eq!(
        Path::new(leaf).components().collect::<Vec<_>>(),
        [Component::Normal(leaf.as_ref())]
    );
}

#[test]
fn root_marker_is_reserved_even_without_unowned_files() {
    let input = [(7, ".putio-sync-root")];
    let plan = empty().plan(input, [], 255);
    assert!(plan.blocked.is_empty());
    assert_eq!(plan.proposed.get(7).unwrap().local, ".putio-sync-root-7");
    let map = reopen(&plan.proposed);
    assert_eq!(
        map.reverse(".putio-sync-root-7").unwrap().remote,
        ".putio-sync-root"
    );
    assert_eq!(map.plan(input, [], 255), plan);
}

#[test]
fn round_trip_real_siblings_and_resume_without_renumbering() {
    let scratch = tempdir().unwrap();
    let root = scratch.path().join("root");
    fs::create_dir(&root).unwrap();
    let state = scratch.path().join("names.json");
    let outside = scratch.path().join("outside");
    fs::write(&outside, "untouched").unwrap();
    let protected = [".putio-sync-root", "taken", "movie-2.mp4", "movie-2-1.mp4"];
    for name in protected {
        fs::write(root.join(name), "existing").unwrap();
    }
    let long = format!("{}.mkv", "🎞".repeat(150));
    let corpus = [
        "movie.mp4",
        "movie.mp4",
        "MOVIE.mp4",
        "movie-2.mp4",
        "café",
        "cafe\u{301}",
        "Straße",
        "STRASSE",
        "Σ",
        "ς",
        "i",
        "ı",
        "K",
        "K",
        "Å",
        "a\u{30a}",
        "a:b",
        "a_b",
        r#"<>:"/\|?*"#,
        "x0.txt",
        "0.mp4",
        "text.txt",
        "NUL",
        "cOn.txt",
        "AUX .mp3",
        "COM1",
        "LPT².exe",
        "PRN.",
        "CONOUT$",
        "taken",
        "TAKEN. ",
        "trailing. .",
        "trailing",
        ".PUTIO-SYNC-ROOT",
        "../outside",
        r"..\outside",
        "/absolute",
        r"C:\outside",
        r"\\host\share",
        ".",
        "..",
        " ",
        "\0\n",
        "a\u{200d}b",
        "ab",
        &long,
        &long,
    ];
    let input = || {
        corpus
            .iter()
            .enumerate()
            .map(|(i, &name)| (i as u64 + 1, name))
    };
    let plan = empty().plan(input().rev(), protected, 255);
    assert!(plan.blocked.is_empty());
    assert_eq!(plan, empty().plan(input(), protected, 255));
    fs::write(&state, plan.proposed.checkpoint().unwrap()).unwrap();
    for (id, _) in input() {
        let leaf = &plan.proposed.get(id).unwrap().local;
        check_leaf(leaf, 255);
        let mut file = File::create_new(root.join(leaf)).unwrap();
        file.write_all(&id.to_le_bytes()).unwrap();
    }
    let map = NameMap::reopen(directory(), &fs::read(state).unwrap()).unwrap();
    assert_eq!(map.plan(input(), protected, 255), plan);
    let mut seen = BTreeSet::new();
    for f in fs::read_dir(&root).unwrap() {
        let f = f.unwrap();
        let name = f.file_name().into_string().unwrap();
        if protected.contains(&name.as_str()) {
            assert_eq!(fs::read(f.path()).unwrap(), b"existing");
            continue;
        }
        let entry = map.reverse(&name).unwrap();
        assert!(seen.insert(entry.id));
        assert_eq!(entry.remote, corpus[entry.id as usize - 1]);
        assert_eq!(fs::read(f.path()).unwrap(), entry.id.to_le_bytes());
    }
    assert_eq!(seen.len(), corpus.len());
    assert_eq!(fs::read(outside).unwrap(), b"untouched");
    assert_eq!(map.get(1).unwrap().local, "movie.mp4");
    assert_eq!(map.get(2).unwrap().local, "movie-2-2.mp4");
    for name in ["text.txt", "0.mp4", "x0.txt", "a_b"] {
        assert!(map.reverse(name).is_some());
    }
    assert_eq!(map.reverse("a_b").unwrap().remote, "a:b");
    for denied in [
        "MOVIE.mp4",
        "cafe\u{301}",
        "STRASSE",
        "ς",
        "ı",
        "K",
        "a\u{30a}",
        ".PUTIO-SYNC-ROOT",
        "NUL",
        "cOn.txt",
        "AUX .mp3",
        "COM1",
        "LPT².exe",
        "PRN",
        "CONOUT$",
    ] {
        assert!(map.reverse(denied).is_none(), "{denied}");
    }
    assert!(
        map.get(corpus.len() as u64)
            .unwrap()
            .local
            .ends_with(".mkv")
    );
}

#[test]
fn negative_control_late_collision_refuses_overwrite_and_replans() {
    let root = tempdir().unwrap();
    let input = [(1, "movie.mp4")];
    let stale = empty().plan(input, [], 255);
    let destination = root.path().join(&stale.proposed.get(1).unwrap().local);
    let arrival = if cfg!(windows) {
        "MOVIE.MP4"
    } else {
        "movie.mp4"
    };
    let existing = root.path().join(arrival);
    fs::write(&existing, "local").unwrap();
    assert_eq!(
        File::create_new(&destination).unwrap_err().kind(),
        std::io::ErrorKind::AlreadyExists
    );
    let retry = empty().plan(input, [arrival], 255);
    let safe = root.path().join(&retry.proposed.get(1).unwrap().local);
    File::create_new(&safe)
        .unwrap()
        .write_all(b"remote")
        .unwrap();
    assert_eq!(fs::read(existing).unwrap(), b"local");
    assert_eq!(fs::read(safe).unwrap(), b"remote");
    assert_eq!(reopen(&retry.proposed).plan(input, [arrival], 255), retry);
}

#[test]
fn equivalent_renames_keep_their_disambiguator_and_fit_a_tight_path() {
    let original = empty().plan([(1, "film"), (2, "film"), (3, "long name")], [], 6);
    let renamed = original
        .proposed
        .plan([(2, "FILM"), (3, "long title")], [], 6);
    assert!(renamed.blocked.is_empty());
    let after = reopen(&renamed.proposed);
    assert_eq!(after.reverse("film-2").unwrap().remote, "FILM");
    assert_eq!(after.reverse("long-3").unwrap().remote, "long title");
}

#[cfg(any(unix, windows))]
#[test]
fn links_and_late_arrivals_are_never_adopted() {
    #[cfg(unix)]
    use std::os::unix::fs::symlink;
    #[cfg(windows)]
    use std::os::windows::fs::symlink_file as symlink;
    let scratch = tempdir().unwrap();
    let root = scratch.path().join("root");
    fs::create_dir(&root).unwrap();
    let outside = scratch.path().join("outside");
    fs::write(&outside, "original").unwrap();
    let link = |path: &Path| {
        symlink(&outside, path).unwrap_or_else(|error| {
            #[cfg(windows)]
            if error.raw_os_error() == Some(1314) {
                panic!(
                    "File links require Windows Developer Mode or a runner with symlink privileges."
                );
            }
            panic!("Cannot create fixture link: {error}");
        });
    };
    let links = || {
        fs::read_dir(&root)
            .unwrap()
            .map(|entry| {
                let entry = entry.unwrap();
                assert!(entry.file_type().unwrap().is_symlink());
                entry.file_name().into_string().unwrap()
            })
            .collect::<Vec<_>>()
    };
    link(&root.join("link"));
    let input = [(1, "LINK"), (2, "late")];
    let plan = empty().plan(input, links().iter().map(String::as_str), 255);
    assert_eq!(plan.proposed.get(1).unwrap().local, "LINK-1");
    let destination = root.join(&plan.proposed.get(2).unwrap().local);
    link(&destination);
    assert!(destination.is_symlink());
    assert_eq!(
        File::create_new(&destination).unwrap_err().kind(),
        std::io::ErrorKind::AlreadyExists
    );
    let retry = reopen(&plan.proposed).plan(input, links().iter().map(String::as_str), 255);
    assert_eq!(retry.blocked[&2], Blocked::Occupied);
    assert_eq!(retry.proposed.get(1), plan.proposed.get(1));
    assert!(destination.is_symlink());
    assert_eq!(
        destination.canonicalize().unwrap(),
        outside.canonicalize().unwrap()
    );
    assert_eq!(fs::read(outside).unwrap(), b"original");
}

#[cfg(windows)]
#[test]
fn sharing_violation_preserves_the_checkpoint_until_rename_can_resume() -> std::io::Result<()> {
    use std::fs::OpenOptions;
    use std::os::windows::fs::OpenOptionsExt;

    const FILE_SHARE_READ: u32 = 1;
    const ERROR_SHARING_VIOLATION: i32 = 32;

    let scratch = tempdir()?;
    let root = scratch.path();
    let saved = root.join("names.json");
    let original = empty().plan([(1, "original.mkv")], [], 255).proposed;
    fs::write(&saved, original.checkpoint()?)?;
    let source = root.join("original.mkv");
    fs::write(&source, b"original bytes")?;
    let input = [(1, "movie.mkv")];
    let plan = original.plan(input, [], 255);
    let target = root.join(&plan.proposed.get(1).unwrap().local);
    assert_eq!(target, root.join("movie.mkv"));

    let reader = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .open(&source)?;
    let denied = fs::rename(&source, &target).unwrap_err();
    assert_eq!(denied.raw_os_error(), Some(ERROR_SHARING_VIOLATION));
    assert_eq!(fs::read(&source)?, b"original bytes");
    assert!(!target.try_exists()?);
    let restored = NameMap::reopen(directory(), &fs::read(&saved)?)?;
    assert_eq!(restored, original);
    assert_eq!(restored.plan(input, [], 255), plan);
    drop(reader);

    let _shared = File::open(&source)?;
    fs::rename(&source, &target)?;
    assert!(!source.try_exists()?);
    assert_eq!(fs::read(&target)?, b"original bytes");
    fs::write(&saved, plan.proposed.checkpoint()?)?;
    let resumed = NameMap::reopen(directory(), &fs::read(saved)?)?;
    assert_eq!(resumed.plan(input, [], 255), plan);
    Ok(())
}

#[test]
fn rename_replays_from_old_or_new_checkpoint_without_reusing_a_source() {
    let root = tempdir().unwrap();
    let before = empty()
        .plan([(1, "test"), (2, "text.txt")], [], 255)
        .proposed;
    for id in [1, 2] {
        fs::write(root.path().join(&before.get(id).unwrap().local), [id as u8]).unwrap();
    }
    let input = [(1, "text.txt"), (2, "test")];
    let plan = before.plan(input, [], 255);
    assert_eq!(reopen(&before).plan(input, [], 255), plan);
    let after = reopen(&plan.proposed);
    for (id, _) in input {
        let from = root.path().join(&before.get(id).unwrap().local);
        let to = root.path().join(&after.get(id).unwrap().local);
        fs::hard_link(&from, &to).unwrap();
        assert!(File::create_new(&to).is_err());
        fs::remove_file(from).unwrap();
        assert_eq!(fs::read(to).unwrap(), [id as u8]);
    }
    assert_eq!(after.plan(input, [], 255), plan);
    let mut next = after.clone();
    next.forget(2);
    let same = next.plan([(1, "text.txt")], [], 255);
    assert_eq!(same.proposed.get(1), after.get(1));
    let case = empty().plan([(7, "Test")], [], 255).proposed;
    let changed = case.plan([(7, "TEST")], [], 255);
    assert_eq!(changed.proposed.reverse("Test").unwrap().remote, "TEST");
    assert_eq!(
        reopen(&changed.proposed).plan([(7, "TEST")], [], 255),
        changed
    );
}

#[test]
fn blocked_leaves_keep_prior_reservations_and_do_not_stop_other_ids() {
    let old = empty().plan([(3, "older"), (4, "a")], [], 255).proposed;
    let input = [
        (0, "root"),
        (1, ""),
        (2, "b"),
        (2, "c"),
        (3, "older"),
        (4, "d"),
        (5, "x"),
        (6, "x"),
    ];
    let plan = old.plan(input, ["A."], 1);
    assert_eq!(plan.blocked.len(), 6);
    for id in 0..=2 {
        assert_eq!(plan.blocked[&id], Blocked::InvalidEntry);
    }
    assert_eq!(plan.blocked[&3], Blocked::PathLimit);
    assert_eq!(plan.blocked[&4], Blocked::Occupied);
    assert_eq!(plan.blocked[&6], Blocked::PathLimit);
    assert_eq!(plan.proposed.reverse("x").unwrap().id, 5);
    for id in [3, 4] {
        assert_eq!(plan.proposed.get(id), old.get(id));
    }
    let retry = reopen(&plan.proposed).plan(input, [], 255);
    assert_eq!(retry.proposed.reverse("d").unwrap().id, 4);
    assert_eq!(retry.proposed.reverse("x").unwrap().id, 5);
    assert_eq!(retry.proposed.reverse("x-6").unwrap().id, 6);
    assert_eq!(old.plan([], [], 0).proposed, old);
}

#[test]
fn checkpoint_rejects_stale_identity_corruption_traversal_and_aliases() {
    let map = empty().plan([(1, "café"), (2, "other")], [], 255).proposed;
    let bytes = map.checkpoint().unwrap();
    for changed in [
        Directory {
            account: 9,
            ..directory()
        },
        Directory {
            pair: "work".into(),
            ..directory()
        },
        Directory {
            root_marker: "b".repeat(32),
            ..directory()
        },
        Directory {
            parent: 3,
            ..directory()
        },
    ] {
        assert!(NameMap::reopen(changed, &bytes).is_err());
    }
    assert!(NameMap::reopen(directory(), &bytes[..bytes.len() - 1]).is_err());
    let mut json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    let invalid = |j: &serde_json::Value| {
        assert!(NameMap::reopen(directory(), &serde_json::to_vec(j).unwrap()).is_err());
    };
    json["version"] = 2.into();
    invalid(&json);
    json["version"] = 1.into();
    json["entries"][1]["id"] = 1.into();
    invalid(&json);
    json["entries"][1]["id"] = 2.into();
    for forged in [
        "",
        ".",
        "..",
        "../x",
        r"C:\x",
        "AUX",
        "LPT1.log",
        "x.",
        "x ",
        "x\0",
        "CAFE\u{301}",
        ".PUTIO-SYNC-ROOT",
        &"x".repeat(256),
    ] {
        json["entries"][1]["local"] = forged.into();
        invalid(&json);
    }
}

#[test]
fn every_budget_preserves_one_component_and_exact_remote_spelling() {
    let name = format!("{}.txt", "😀á".repeat(60));
    for remaining in 0..=260 {
        let input = [(1, name.as_str()), (2, &name), (3, "a")];
        let plan = empty().plan(input, [], remaining);
        let map = reopen(&plan.proposed);
        for (id, remote) in input {
            if let Some(entry) = map.get(id) {
                check_leaf(&entry.local, remaining.min(255));
                assert_eq!(map.reverse(&entry.local).unwrap().remote, remote);
            } else {
                assert!(remaining < 2);
                assert_eq!(plan.blocked[&id], Blocked::PathLimit);
            }
        }
        assert_eq!(map.plan(input, [], remaining), plan);
    }
}

#[test]
fn model_all_three_step_rename_and_restart_sequences() {
    let actions = ["a", "A", "a.", "á", "a\u{301}", "a-2"];
    for mut sequence in 0..(2 * actions.len()).pow(3) {
        let mut model = ["a", "a"];
        let mut map = empty().plan([(1, "a"), (2, "a")], [], 255).proposed;
        for _ in 0..3 {
            let i = sequence % 2;
            model[i] = actions[sequence / 2 % actions.len()];
            sequence /= 2 * actions.len();
            let input = [(1, model[0]), (2, model[1])];
            let plan = map.plan(input, [], 255);
            assert!(plan.blocked.is_empty());
            let next = reopen(&plan.proposed);
            let mut keys = BTreeSet::new();
            for (id, expected) in input {
                let row = next.get(id).unwrap();
                assert!(keys.insert(row.local.to_lowercase().nfd().collect::<String>()));
                assert_eq!(next.reverse(&row.local).unwrap().remote, expected);
                if map.get(id).unwrap().remote == expected {
                    assert_eq!(map.get(id), Some(row));
                }
            }
            assert_eq!(next.plan(input, [], 255), plan);
            map = next;
        }
    }
}
