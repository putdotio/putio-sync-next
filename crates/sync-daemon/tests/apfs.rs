#![cfg(all(feature = "fixture", target_os = "macos"))]

use std::collections::BTreeMap;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Child, Command as Process, Stdio};
use std::time::{Duration, Instant};
use std::{env, fs, io, thread};
use sync_client::{Action, Command, Mode, Plan, PlanItem, Preview, call};
use sync_testkit::api::{Fixture, VALIDATE};

const FILMS: &str = "drive/Films";
const MARKER: &str = "drive/Films/.putio-sync-root";
const FILE: &str = "drive/Films/Northbound.mkv";

fn mount(action: &str) -> io::Result<String> {
    let output = Process::new(env::var_os("APFS_PYTHON").expect("hosted driver"))
        .args([
            "-I",
            concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../testing/environments/apfs.py"
            ),
            action,
        ])
        .stderr(Stdio::inherit())
        .output()?;
    assert!(output.status.success(), "APFS {action} failed");
    let uuid = String::from_utf8(output.stdout).map_err(io::Error::other)?;
    let uuid = uuid.trim();
    if action == "unplug" {
        assert!(!Path::new("drive").try_exists()?);
        assert!(!Path::new("Music/nested").try_exists()?);
    } else if action == "nested" {
        assert_ne!(
            fs::metadata("Music/nested")?.dev(),
            fs::metadata("Music")?.dev()
        );
    } else {
        assert_eq!(uuid.len(), 36);
        assert_ne!(fs::metadata("drive")?.dev(), fs::metadata(".")?.dev());
    }
    eprintln!("APFS: {action}");
    Ok(uuid.to_owned())
}

struct Daemon(Child);

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn start(profile: &Path) -> io::Result<Daemon> {
    let mut daemon = Daemon(
        Process::new(env!("CARGO_BIN_EXE_sync-daemon"))
            .env_clear()
            .env("HOME", profile.canonicalize()?)
            .env("FIXTURE_SUPERVISED", "1")
            .stdin(Stdio::piped())
            .current_dir(profile)
            .arg(".")
            .spawn()?,
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match call(profile, Command::Snapshot) {
            Ok(_) => return Ok(daemon),
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                ) && Instant::now() < deadline
                    && daemon.0.try_wait()?.is_none() =>
            {
                thread::sleep(Duration::from_millis(10));
            }
            Err(e) => return Err(e),
        }
    }
}

fn preview(profile: &Path, revision: u64, limit: u32) -> io::Result<Preview> {
    let base = env::current_dir()?;
    let config = format!(
        "download_limit_kib = 100\n\
         [folders.7.pairs.films]\nlocal = {:?}\nremote = 1\nmode = 'download'\n\
         [folders.7.pairs.music]\nlocal = {:?}\nremote = 3\nmode = 'two-way'\n\
         download_limit_kib = {limit}\n",
        base.join(FILMS),
        base.join("Music")
    );
    let request = Command::Preview {
        account: 7,
        revision,
        config,
    };
    Ok(call(profile, request)?.folders.unwrap().preview.unwrap())
}

fn edit(profile: &Path, revision: u64, limit: u32) -> io::Result<()> {
    let plan = preview(profile, revision, limit)?;
    assert!(plan.removed.is_empty());
    if revision > 1 {
        assert_eq!(plan.pairs.len(), 1);
        assert_eq!(plan.pairs[0].name, "music");
        assert!(plan.observations.iter().all(|item| item.pair == "music"));
    }
    assert!(
        plan.observations
            .iter()
            .any(|item| item.remote_id == Some(4))
    );
    assert!(
        plan.observations
            .iter()
            .any(|item| item.path == Path::new("song.flac") && item.remote_id.is_none())
    );
    let result = call(profile, Command::Apply { token: plan.token })?;
    assert_eq!(result.revision, revision + 1);
    Ok(())
}

fn pause(revision: u64, paused: bool) -> Command {
    Command::Pause {
        account: 7,
        revision,
        name: "films".into(),
        paused,
    }
}

fn pair_plan(profile: &Path, name: &str) -> io::Result<Plan> {
    let db = profile.join("sync.db");
    let config = profile.join("config.toml");
    let state = fs::read(&db)?;
    let settings = fs::read(&config)?;
    let result = call(
        profile,
        Command::Plan {
            account: 7,
            name: name.into(),
        },
    );
    assert!(fs::read(db)? == state, "plan changed sync.db");
    assert!(fs::read(config)? == settings, "plan changed config.toml");
    let plan = result?.folders.unwrap().plan.unwrap();
    assert_eq!(plan.name, name);
    Ok(plan)
}

fn check_original_plan(profile: &Path) -> io::Result<()> {
    let before = manifest()?;
    let expected = [
        (5, "Extras"),
        (6, "Extras/cache"),
        (8, "Extras/cache/preview.jpg"),
        (7, "Extras/cache/preview.tmp"),
        (2, "Northbound (2019).mkv"),
    ]
    .map(|(id, path)| PlanItem {
        path: path.into(),
        remote: Some(id),
        action: Action::Download,
    });
    assert_eq!(pair_plan(profile, "films")?.items, expected);
    assert_eq!(pair_plan(profile, "films")?.items, expected);
    no_clobber(&before)?;
    eprintln!("Films plan repeated on verified original; tree and profile unchanged");
    Ok(())
}

fn check(
    profile: &Path,
    revision: u64,
    limit: u32,
    paused: bool,
    problem: Option<&str>,
) -> io::Result<()> {
    let snapshot = call(profile, Command::Folders)?;
    assert_eq!(snapshot.revision, revision);
    assert_eq!(snapshot.warning, None);
    let folders = snapshot.folders.unwrap();
    assert_eq!(folders.account, 7);
    let [films, music] = folders.pairs.as_slice() else {
        panic!("expected two pairs")
    };
    assert_eq!(
        (films.name.as_str(), films.remote, &films.mode, films.paused),
        ("films", 1, &Mode::Download, paused)
    );
    assert_eq!(films.local, env::current_dir()?.join(FILMS));
    assert_eq!(
        (music.name.as_str(), music.remote, &music.mode, music.paused),
        ("music", 3, &Mode::TwoWay, false)
    );
    assert_eq!(music.unavailable, None);
    assert_eq!(music.local, env::current_dir()?.join("Music"));
    assert_eq!(music.download_limit_kib, Some(limit));
    if let Some(problem) = problem {
        let reason = films
            .unavailable
            .as_deref()
            .expect("unsafe Films root accepted");
        assert!(reason.contains(problem), "{reason}");
        assert_eq!(pair_plan(profile, "films").unwrap_err().to_string(), reason);
        eprintln!("Films plan rejected: {reason}");
        assert_eq!(
            call(profile, pause(revision, false))
                .unwrap_err()
                .to_string(),
            reason
        );
        assert_eq!(
            preview(profile, revision, limit).unwrap_err().to_string(),
            format!("films: {reason}")
        );
    } else {
        assert_eq!(films.unavailable, None);
    }
    eprintln!(
        "revision {revision}: Films {problem:?}, paused={paused}; Music available, limit={limit}"
    );
    Ok(())
}

#[derive(PartialEq)]
struct Entry {
    inode: u64,
    modified: std::time::SystemTime,
    changed: (i64, i64),
    bytes: Vec<u8>,
}

fn manifest() -> io::Result<BTreeMap<PathBuf, Entry>> {
    tree(FILMS)
}

fn tree(root: &str) -> io::Result<BTreeMap<PathBuf, Entry>> {
    let device = fs::metadata(root)?.dev();
    let mut paths = vec![PathBuf::from(root)];
    let mut entries = BTreeMap::new();
    while let Some(path) = paths.pop() {
        let meta = path.symlink_metadata()?;
        let bytes = if meta.is_dir() {
            if meta.dev() == device {
                for entry in path.read_dir()? {
                    paths.push(entry?.path());
                }
            }
            Vec::new()
        } else {
            assert!(meta.is_file());
            fs::read(&path)?
        };
        entries.insert(
            path,
            Entry {
                inode: meta.ino(),
                modified: meta.modified()?,
                changed: (meta.ctime(), meta.ctime_nsec()),
                bytes,
            },
        );
    }
    Ok(entries)
}

fn check_nested_volume(profile: &Path, original: &str) -> io::Result<()> {
    let expected = [
        PlanItem {
            path: "Static Bloom – Main Theme.flac".into(),
            remote: Some(4),
            action: Action::Download,
        },
        PlanItem {
            path: "song.flac".into(),
            remote: None,
            action: Action::Upload,
        },
    ];
    assert_eq!(pair_plan(profile, "music")?.items, expected);
    assert_eq!(mount("nested")?, original);
    let before = tree("Music")?;
    let mounted = tree("Music/nested/Films")?;
    let error = pair_plan(profile, "music").expect_err("Music plan crossed a nested volume");
    assert_eq!(error.to_string(), "Select nested volumes separately.");
    assert!(tree("Music")? == before);
    assert!(tree("Music/nested/Films")? == mounted);
    mount("unplug")?;
    let detached = tree("Music")?;
    assert_eq!(pair_plan(profile, "music")?.items, expected);
    assert!(tree("Music")? == detached);
    eprintln!("Music: {error} No partial plan or writes; rescan after detach succeeded");
    Ok(())
}

fn no_clobber(before: &BTreeMap<PathBuf, Entry>) -> io::Result<()> {
    let after = manifest()?;
    assert_eq!(
        before[Path::new(FILE)].bytes,
        after[Path::new(FILE)].bytes,
        "no-clobber: replacement bytes changed"
    );
    assert!(before == &after, "replacement tree or metadata changed");
    Ok(())
}

fn matching_folders() -> io::Result<(String, String, PathBuf)> {
    let other = mount("other")?;
    let mut slots = BTreeMap::new();
    for i in 0..64 {
        let slot = PathBuf::from(format!("drive/slot-{i}"));
        fs::create_dir(&slot)?;
        slots.insert(slot.metadata()?.ino(), slot);
    }
    let original = mount("original")?;
    assert_ne!(original, other);
    for i in 0..64 {
        let slot = PathBuf::from(format!("drive/slot-{i}"));
        fs::create_dir(&slot)?;
        if let Some(twin) = slots.remove(&slot.metadata()?.ino()) {
            fs::rename(slot, FILMS)?;
            return Ok((original, other, twin));
        }
    }
    Err(io::Error::other("Could not exercise APFS inode reuse"))
}

fn legacy_checkpoint(profile: &Path) -> io::Result<()> {
    let path = profile.join("sync.db");
    let text = fs::read_to_string(&path)?;
    let (revision, json) = text.split_once("\n\0").unwrap();
    let mut checkpoint: serde_json::Value = serde_json::from_str(json)?;
    for (name, local) in [("films", FILMS), ("music", "Music")] {
        let root = &mut checkpoint["bindings"]["7"][name]["root"];
        let directory = env::current_dir()?.join(local);
        let legacy = |path: &Path| -> io::Result<serde_json::Value> {
            let meta = path.metadata()?;
            Ok(serde_json::json!({"device": meta.dev(), "inode": meta.ino()}))
        };
        assert!(root["id"]["volume_uuid"].is_array());
        root["id"] = legacy(&directory)?;
        let mut parents = directory
            .ancestors()
            .skip(1)
            .map(legacy)
            .collect::<io::Result<Vec<_>>>()?;
        parents.reverse();
        root["parents"] = parents.into();
    }
    fs::write(path, format!("{revision}\n\0{checkpoint}"))
}

fn reverify_legacy_pairs(profile: &Path) -> io::Result<()> {
    legacy_checkpoint(profile)?;
    let before = manifest()?;
    let _daemon = start(profile)?;
    let state = call(profile, Command::Folders)?;
    assert_eq!(state.revision, 11);
    let pairs = state.folders.unwrap().pairs;
    assert_eq!(pairs.len(), 2);
    for pair in pairs {
        assert!(pair.unavailable.unwrap().contains("No saved volume UUID"));
    }
    assert!(
        call(profile, pause(11, false))
            .unwrap_err()
            .to_string()
            .contains("No saved volume UUID")
    );
    assert!(
        preview(profile, 11, 47)
            .unwrap_err()
            .to_string()
            .contains("No saved volume UUID")
    );
    let removal = call(
        profile,
        Command::Preview {
            account: 7,
            revision: 11,
            config: "download_limit_kib = 100\n".into(),
        },
    )?
    .folders
    .unwrap()
    .preview
    .unwrap();
    assert_eq!(removal.removed, ["films", "music"]);
    let result = call(
        profile,
        Command::Apply {
            token: removal.token,
        },
    )?;
    assert!(result.folders.unwrap().pairs.is_empty());
    let addition = preview(profile, 12, 47)?;
    call(
        profile,
        Command::Apply {
            token: addition.token,
        },
    )?;
    check(profile, 13, 47, false, None)?;
    no_clobber(&before)?;
    eprintln!("Legacy device-only bindings required confirmed removal and addition");
    Ok(())
}

#[test]
#[ignore = "requires the disposable macOS APFS driver"]
fn drive_replaced() -> io::Result<()> {
    let case = env::var("APFS_CASE").expect("run through testing/environments/apfs.py");
    assert!(matches!(case.as_str(), "candidate" | "overwrite"));
    let (original, other, twin) = matching_folders()?;
    let fixture = Fixture::start(42)?;
    let profile = Path::new("profile");
    fs::create_dir(profile)?;
    fs::set_permissions(profile, fs::Permissions::from_mode(0o700))?;
    fs::write(profile.join("endpoint"), &fixture.address)?;
    fs::write(profile.join("credential"), &fixture.token)?;
    fs::write(profile.join("config.toml"), "download_limit_kib = 100\n")?;
    fs::create_dir("Music")?;
    fs::write("Music/song.flac", "music")?;

    let identity = fs::metadata(FILMS)?;
    fs::write(FILE, "original")?;
    let daemon = start(profile)?;
    edit(profile, 1, 42)?;
    check(profile, 2, 42, false, None)?;
    let marker = fs::read(MARKER)?;
    let stale = preview(profile, 2, 42)?;
    mount("unplug")?;
    let missing = Some("Reconnect the original folder");
    check(profile, 2, 42, false, missing)?;
    assert!(
        call(profile, Command::Apply { token: stale.token })
            .unwrap_err()
            .to_string()
            .contains("Reconnect the original folder")
    );
    call(profile, pause(2, true))?;
    edit(profile, 3, 43)?;
    check(profile, 4, 43, true, missing)?;
    assert!(!Path::new("drive").try_exists()?);

    assert_eq!(mount("other")?, other);
    fs::create_dir(FILMS)?;
    assert_ne!(fs::metadata(FILMS)?.ino(), identity.ino());
    eprintln!("Distinct APFS UUIDs and folder inodes");
    fs::write(FILE, "preserve")?;
    let replaced = Some("Restore the original drive");
    let blank = manifest()?;
    check(profile, 4, 43, true, replaced)?;
    edit(profile, 4, 44)?;
    no_clobber(&blank)?;
    fs::write(MARKER, &marker)?;
    let copied = manifest()?;
    check(profile, 5, 44, true, replaced)?;
    edit(profile, 5, 45)?;
    drop(daemon);
    let daemon = start(profile)?;
    check(profile, 6, 45, true, replaced)?;
    no_clobber(&copied)?;
    if case == "overwrite" {
        fs::write(FILE, "replaced")?;
        eprintln!("Injected same-length overwrite");
        no_clobber(&copied)?;
        panic!("overwrite escaped the oracle");
    }

    assert_eq!(mount("renumbered")?, original);
    assert_ne!(fs::metadata(FILMS)?.dev(), identity.dev());
    eprintln!("Original APFS UUID returned on a different device number");
    check(profile, 6, 45, true, None)?;
    call(profile, pause(6, false))?;
    check(profile, 7, 45, false, None)?;
    check_original_plan(profile)?;
    check_nested_volume(profile, &original)?;
    assert_eq!(mount("readonly")?, original);
    check(profile, 7, 45, false, Some("Restore write access"))?;
    edit(profile, 7, 46)?;
    assert_eq!(mount("original")?, original);
    check(profile, 8, 46, false, None)?;
    fs::rename(MARKER, "drive/saved")?;
    check(profile, 8, 46, false, replaced)?;
    edit(profile, 8, 47)?;
    assert!(!Path::new(MARKER).try_exists()?);
    symlink("../saved", MARKER)?;
    check(profile, 9, 47, false, Some("without symlinks"))?;
    fs::remove_file(MARKER)?;
    fs::rename("drive/saved", MARKER)?;
    drop(daemon);
    let daemon = start(profile)?;
    check(profile, 9, 47, false, None)?;
    let plan = preview(profile, 9, 47)?;
    assert!(
        plan.observations
            .iter()
            .any(|o| o.pair == "films" && o.path == Path::new("Northbound.mkv") && !o.excluded)
    );
    assert_eq!(fs::read(MARKER)?, marker);
    assert_eq!(fs::read(FILE)?, b"original");
    assert_eq!(fs::read("Music/song.flac")?, b"music");
    eprintln!("Original recovered, markers and both files intact after restart");

    assert_eq!(mount("other")?, other);
    no_clobber(&copied)?;
    fs::rename(FILMS, "drive/first-replacement")?;
    fs::rename(twin, FILMS)?;
    let current = fs::metadata(FILMS)?;
    assert_eq!(current.ino(), identity.ino());
    assert_eq!(
        current.dev(),
        identity.dev(),
        "device number reuse required"
    );
    fs::write(FILE, "preserve")?;
    fs::write(MARKER, &marker)?;
    eprintln!("Distinct APFS UUIDs; same device number, folder inode and marker");
    let collision = manifest()?;
    let state = call(profile, Command::Folders)?.folders.unwrap();
    let review = preview(profile, 9, 47);
    let planning = pair_plan(profile, "films");
    let paused = call(profile, pause(9, true))?;
    let resume = call(profile, pause(paused.revision, false));
    no_clobber(&collision)?;
    let unavailable = state.pairs[0].unavailable.is_some();
    eprintln!(
        "Collision: unavailable={unavailable}, resume rejected={}, preview rejected={}, plan rejected={}, tree unchanged",
        resume.is_err(),
        review.is_err(),
        planning.is_err()
    );
    assert!(
        unavailable && resume.is_err() && review.is_err() && planning.is_err(),
        "unsafe Films root accepted"
    );
    check(profile, 10, 47, true, replaced)?;
    drop(daemon);
    let daemon = start(profile)?;
    check(profile, 10, 47, true, replaced)?;
    no_clobber(&collision)?;
    eprintln!("Copied marker after restart: Films plan rejected, replacement unchanged");
    drop(daemon);
    assert_eq!(mount("renumbered")?, original);
    assert_ne!(fs::metadata(FILMS)?.dev(), identity.dev());
    let daemon = start(profile)?;
    check(profile, 10, 47, true, None)?;
    call(profile, pause(10, false))?;
    check(profile, 11, 47, false, None)?;
    check_original_plan(profile)?;
    assert_eq!(fs::read(MARKER)?, marker);
    assert_eq!(fs::read(FILE)?, b"original");
    drop(daemon);
    reverify_legacy_pairs(profile)?;
    assert_eq!(fixture.finish()?.requests, [VALIDATE; 6]);
    eprintln!("Fixture: only six loopback validations");
    eprintln!("APFS recovery complete");
    Ok(())
}
