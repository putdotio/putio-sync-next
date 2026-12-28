use super::{Boundary, EARLIER, NEWER};
use crate::profile::Profile;
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const FIRST: &str = "0123456789abcdef0123456789abcdef";
const SECOND: &str = "123456789abcdef0123456789abcdef0";

fn profile() -> io::Result<tempfile::TempDir> {
    let dir = tempfile::tempdir()?;
    fs::write(dir.path().join("config.toml"), "download_limit_kib = 100\n")?;
    drop(Profile::open(dir.path())?);
    fs::write(dir.path().join(format!("{FIRST}.stage")), "partial")?;
    Ok(dir)
}

fn database(dir: &Path) -> Connection {
    Connection::open(dir.join("runtime.sqlite")).unwrap()
}

fn files(dir: &Path) -> io::Result<BTreeMap<OsString, (Vec<u8>, SystemTime)>> {
    fs::read_dir(dir)?
        .map(|entry| {
            let entry = entry?;
            let saved = (fs::read(entry.path())?, entry.metadata()?.modified()?);
            Ok((entry.file_name(), saved))
        })
        .collect()
}

fn refusal(dir: &Path) -> io::Result<String> {
    let before = files(dir)?;
    let error = Profile::open_with(dir, |step| {
        assert_ne!(step, Boundary::Migrating);
        Ok(())
    })
    .err()
    .expect("refused profile");
    assert_eq!(files(dir)?, before, "{error}");
    let text = error.to_string();
    if [EARLIER, NEWER].contains(&text.as_str()) {
        assert!(crate::profile::refusal(dir, &error).stays, "{text}");
    }
    Ok(text)
}

fn receipt() -> Value {
    json!({"identity": 9, "content": {"size": 3, "sha256": vec![7; 32]}})
}

/// A record as the first builds saved it.
fn earlier(id: &str, outcome: &Value) -> Value {
    json!({
        "id": id,
        "directory": {"account": 7, "pair": "films", "root_marker": "marker", "parent": 1},
        "mapping": {"id": 2, "remote": "fixture.bin", "local": "fixture.bin"},
        "outcome": outcome,
        "retry": null,
        "identity": [1, 2, 3],
        "revision": 2,
        "baseline": 0,
        "local": vec![4; 32],
        "remote": vec![5; 32],
        "content": {"size": 3, "sha256": vec![7; 32]},
        "change": "Create",
    })
}

/// A record as the last build before the listed checksum saved it.
fn later(id: &str, outcome: &Value) -> Value {
    let mut record = earlier(id, outcome);
    record["download"] = json!("Rescan");
    record["subfolder"] = Value::Null;
    record["streamed"] = json!(true);
    record
}

fn insert(db: &Connection, id: &str, record: &Value, data: &[u8]) {
    let directory = r#"{"account":7,"pair":"films","root_marker":"marker","parent":1}"#;
    let scope = format!("[{directory},{}]", record["identity"]).into_bytes();
    let claimed = record["outcome"].get("Ambiguous").is_some();
    db.execute(
        "INSERT INTO operations SELECT ?1,?2,?3,?4,0,'7',COUNT(*)+1 FROM operations",
        params![id, scope, data, claimed],
    )
    .unwrap();
}

fn downgrade(db: &Connection, version: u32) {
    if version < 3 {
        db.execute_batch("DROP TABLE digests").unwrap();
    }
    if version < 6 {
        db.execute_batch("DROP TABLE restores").unwrap();
    }
    db.execute_batch(&format!("PRAGMA user_version={version}"))
        .unwrap();
}

fn version(dir: &Path) -> u32 {
    database(dir)
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap()
}

#[test]
fn records_from_earlier_test_builds_are_refused_and_kept() -> io::Result<()> {
    let outcomes = [
        json!("Intent"),
        json!("Cancelled"),
        json!({"Allocated": receipt()}),
        json!({"Ambiguous": receipt()}),
        json!({"Committed": receipt()}),
        json!({"CleanupPending": {"file": receipt(), "partial": true}}),
    ];
    for version in [1, 2, 3, 4] {
        for outcome in &outcomes {
            for shape in [earlier, later] {
                let dir = profile()?;
                let db = database(dir.path());
                downgrade(&db, version);
                for id in [FIRST, SECOND] {
                    let record = shape(id, outcome);
                    insert(&db, id, &record, &serde_json::to_vec(&record)?);
                }
                drop(db);
                assert_eq!(refusal(dir.path())?, EARLIER, "{version} {outcome}");
                assert_eq!(refusal(dir.path())?, EARLIER, "{version} {outcome}");
            }
        }
    }
    Ok(())
}

#[test]
fn an_earlier_profile_without_records_still_opens() -> io::Result<()> {
    for earlier in [1, 2, 3, 4, 5, 6, 7] {
        let dir = profile()?;
        let db = database(dir.path());
        downgrade(&db, earlier);
        drop(db);
        drop(Profile::open(dir.path())?);
        assert_eq!(version(dir.path()), 8);
        let count =
            database(dir.path()).query_row("SELECT COUNT(*) FROM restores", [], |row| row.get(0));
        assert_eq!(count, Ok(0), "{earlier}");
    }
    Ok(())
}

fn saved_intent(mut record: Value) -> io::Result<tempfile::TempDir> {
    let dir = profile()?;
    record["content"] = json!({"size": 3, "crc32": 1});
    let db = database(dir.path());
    insert(&db, FIRST, &record, &serde_json::to_vec(&record)?);
    Ok(dir)
}

#[test]
fn only_a_saved_rescan_allows_automatic_resume_after_reopening() -> io::Result<()> {
    let mut explicit = later(FIRST, &json!("Intent"));
    explicit["download"] = json!("Explicit");
    for (record, automatic) in [
        (earlier(FIRST, &json!("Intent")), false),
        (explicit, false),
        (later(FIRST, &json!("Intent")), true),
    ] {
        let tag = record["download"].clone();
        let dir = saved_intent(record)?;
        let saved = || {
            database(dir.path())
                .query_row("SELECT data FROM operations WHERE id=?1", [FIRST], |row| {
                    row.get::<_, Vec<u8>>(0)
                })
                .unwrap()
        };
        let before = saved();
        let open = Profile::open(dir.path())?;
        let op = open.operation(7, FIRST)?;
        let key = op.pair_key()?;
        assert!(open.journal.is_pending(&key, op.mapping.id));
        assert_eq!(op.automatic(), automatic, "{tag}");
        assert_eq!(open.journal.can_resume(&key), automatic, "{tag}");
        drop(open);
        assert_eq!(saved(), before, "{tag}");
        let stage = dir.path().join(format!("{FIRST}.stage"));
        assert_eq!(fs::read(stage)?, b"partial");
    }
    Ok(())
}

#[test]
fn an_unknown_download_tag_is_refused_and_kept() -> io::Result<()> {
    let mut record = later(FIRST, &json!("Intent"));
    record["download"] = json!("Unknown");
    let dir = saved_intent(record)?;
    let error = refusal(dir.path())?;
    assert!(![EARLIER, NEWER].contains(&error.as_str()), "{error}");
    Ok(())
}

#[test]
fn a_version_three_profile_keeps_its_records_even_after_a_crash() -> io::Result<()> {
    let dir = profile()?;
    let mut record = later(FIRST, &json!("Intent"));
    record["content"] = json!({"size": 3, "crc32": 1});
    let data = serde_json::to_vec(&record)?;
    let db = database(dir.path());
    insert(&db, FIRST, &record, &data);
    db.execute(
        "INSERT INTO digests VALUES (?1,9,3,1,2,1,?2)",
        params![vec![1_u8], vec![7_u8; 32]],
    )
    .unwrap();
    downgrade(&db, 3);
    drop(db);
    let saved = || {
        let db = database(dir.path());
        let count = "SELECT count(*) FROM digests WHERE inode=9";
        let digests: u32 = db.query_row(count, [], |row| row.get(0)).unwrap();
        let records = "SELECT data FROM operations";
        let record: Vec<u8> = db.query_row(records, [], |row| row.get(0)).unwrap();
        (version(dir.path()), digests, record)
    };
    let crashed = Profile::open_with(dir.path(), |step| match step {
        Boundary::Migrating => Err(io::Error::other("crash")),
        _ => Ok(()),
    });
    assert_eq!(
        crashed.err().map(|error| error.to_string()),
        Some("crash".into())
    );
    assert_eq!(saved(), (3, 1, data.clone()));
    let open = Profile::open(dir.path())?;
    assert_eq!(open.operation(7, FIRST)?.id, FIRST);
    drop(open);
    let (version, _, record) = saved();
    assert_eq!((version, record), (8, data));
    let again = Profile::open_with(dir.path(), |step| {
        assert_ne!(step, Boundary::Migrating);
        Ok(())
    });
    again.map(drop)
}

#[test]
fn a_damaged_database_is_not_called_an_earlier_one() -> io::Result<()> {
    let good = earlier(FIRST, &json!("Intent"));
    let other = earlier(SECOND, &json!("Intent"));
    let bytes = serde_json::to_vec(&other)?;
    let mut current = other.clone();
    current["content"] = json!({"size": 3, "crc32": 1});
    let mut moved = other.clone();
    moved["identity"] = json!([3, 2, 1]);
    let mut unknown = other.clone();
    unknown["content"] = json!({"size": 3});
    for (case, data) in [
        ("truncated", bytes[..bytes.len() / 2].to_vec()),
        ("empty", Vec::new()),
        ("other request", serde_json::to_vec(&good)?),
        ("current", serde_json::to_vec(&current)?),
        ("other folder", serde_json::to_vec(&moved)?),
        ("no digest", serde_json::to_vec(&unknown)?),
    ] {
        for damaged_first in [false, true] {
            let dir = profile()?;
            let db = database(dir.path());
            let mut records = [
                (FIRST, &good, serde_json::to_vec(&good)?),
                (SECOND, &other, data.clone()),
            ];
            if damaged_first {
                records.reverse();
            }
            for (id, record, data) in &records {
                insert(&db, id, record, data);
            }
            drop(db);
            let error = refusal(dir.path())?;
            assert!(![EARLIER, NEWER].contains(&error.as_str()), "{case}");
        }
    }

    let dir = profile()?;
    fs::write(dir.path().join("runtime.sqlite"), [b'x'; 8192])?;
    let error = refusal(dir.path())?;
    assert!(![EARLIER, NEWER].contains(&error.as_str()), "{error}");

    let dir = profile()?;
    database(dir.path())
        .execute_batch("PRAGMA user_version=-1")
        .unwrap();
    assert_eq!(refusal(dir.path())?, super::invalid().to_string());
    Ok(())
}

#[test]
fn a_profile_from_a_newer_build_asks_for_an_update() -> io::Result<()> {
    for version in [9, 99] {
        let dir = profile()?;
        let db = database(dir.path());
        db.execute_batch(&format!("PRAGMA user_version={version}"))
            .unwrap();
        insert(&db, FIRST, &earlier(FIRST, &json!("Intent")), b"unreadable");
        drop(db);
        assert_eq!(refusal(dir.path())?, NEWER);
    }
    Ok(())
}

impl super::Journal {
    /// Compare what memory knows with what a restart would load, and the reserved space of the
    /// pending requests with every row of the table. Return that space with the outcome of every
    /// saved request.
    pub(in crate::profile) fn audit(&self) -> io::Result<(u64, Vec<super::Outcome>)> {
        assert_eq!(
            self.downloads,
            super::verify_checkpoints(&*self.db.lock()?)?
        );
        let pending = self
            .reservations(self.pending_requests().map(String::as_str))?
            .into_iter();
        let pending: BTreeMap<_, _> = pending.map(|(op, size)| (op.id, size)).collect();
        let rows: Vec<(String, u64)> = {
            let db = self.db.lock()?;
            let mut select = db.prepare("SELECT id,reserved FROM operations").unwrap();
            let rows = select.query_map([], |row| Ok((row.get(0)?, row.get(1)?)));
            rows.unwrap().collect::<Result<_, _>>().unwrap()
        };
        let mut outcomes = Vec::new();
        for (id, _) in &rows {
            outcomes.push(self.get(id)?.expect("a saved request").outcome);
        }
        let saved: BTreeMap<_, _> = rows.into_iter().filter(|(_, size)| *size > 0).collect();
        assert_eq!(pending, saved, "{outcomes:?}");
        Ok((saved.values().sum(), outcomes))
    }
}

/// Makes SQLite fail to sync a directory on this thread. It has deleted the rollback journal by
/// then, so the transaction is final although the commit returns an error.
pub(in crate::profile) mod directory_sync {
    use rusqlite::ffi;
    use std::cell::Cell;
    use std::ffi::{c_char, c_int};
    use std::os::fd::IntoRawFd;
    use std::sync::{Once, OnceLock};

    type Open = unsafe extern "C" fn(*const c_char, *mut c_int) -> c_int;

    static ORIGINAL: OnceLock<Open> = OnceLock::new();
    static INSTALLED: Once = Once::new();
    thread_local!(static BROKEN: Cell<bool> = const { Cell::new(false) });

    unsafe extern "C" fn open(path: *const c_char, fd: *mut c_int) -> c_int {
        if !BROKEN.get() {
            // SAFETY: SQLite passes the arguments that its own function expects.
            return unsafe { ORIGINAL.get().expect("the original call")(path, fd) };
        }
        let Ok((pipe, _)) = std::io::pipe() else {
            return ffi::SQLITE_NOMEM;
        };
        // SAFETY: SQLite passes a valid pointer and closes the descriptor. A pipe cannot sync.
        unsafe { *fd = pipe.into_raw_fd() };
        ffi::SQLITE_OK
    }

    pub(in crate::profile) fn fail<T>(work: impl FnOnce() -> T) -> T {
        set_broken(true);
        let result = work();
        set_broken(false);
        result
    }

    pub(in crate::profile) fn set_broken(broken: bool) {
        let name = c"openDirectory".as_ptr();
        INSTALLED.call_once(|| {
            // SAFETY: The default VFS lives as long as the process, and `Open` is the signature
            // that SQLite documents for this call. Other threads can use the new call at once,
            // so the original is stored first.
            unsafe {
                let vfs = ffi::sqlite3_vfs_find(std::ptr::null());
                let get = (*vfs).xGetSystemCall.expect("system calls");
                let original = get(vfs, name).expect("openDirectory");
                let original = std::mem::transmute::<unsafe extern "C" fn(), Open>(original);
                ORIGINAL.set(original).expect("one installation");
                let set = (*vfs).xSetSystemCall.expect("system calls");
                let new = std::mem::transmute::<Open, unsafe extern "C" fn()>(open);
                assert_eq!(set(vfs, name, Some(new)), ffi::SQLITE_OK);
            }
        });
        BROKEN.set(broken);
    }

    /// The error of a commit that was final.
    pub(in crate::profile) fn failed(error: &std::io::Error) -> bool {
        let error = error.get_ref().and_then(|error| error.downcast_ref());
        matches!(error, Some(rusqlite::Error::SqliteFailure(error, _))
            if error.extended_code.get() == ffi::SQLITE_IOERR_DIR_FSYNC)
    }
}

#[test]
fn a_saved_wait_ends_within_one_hour_also_after_a_clock_change() -> io::Result<()> {
    let hour = Duration::from_secs(3600);
    let start = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    for far in [1_700_003_601, 1_700_000_600_000, i64::MAX] {
        let dir = profile()?;
        for scope in ["api", "media"] {
            database(dir.path())
                .execute(
                    "INSERT INTO deadlines VALUES (?1,?2,999999999)",
                    params![scope, far],
                )
                .unwrap();
        }
        let expect = |now, until| -> io::Result<()> {
            let limits = Profile::open(dir.path())?.deadlines();
            assert_eq!(limits.api(now)?, Some(until));
            assert_eq!(limits.media(now)?, Some(until));
            Ok(())
        };
        expect(start, start + hour)?;
        expect(start + hour / 2, start + hour)?;
        expect(start + hour, start + hour)?;

        let back = start - 9_000 * hour;
        expect(back, back + hour)?;
        expect(back + hour / 2, back + hour)?;

        let limits = Profile::open(dir.path())?.deadlines();
        let again = back + hour;
        let far = UNIX_EPOCH + Duration::from_secs(u64::try_from(far).unwrap());
        limits.record_api(far, again)?;
        limits.record_media(far, again)?;
        drop(limits);
        expect(again, again + hour)?;
    }
    Ok(())
}

#[test]
fn opening_a_profile_starts_the_last_hour_of_both_saved_waits() -> io::Result<()> {
    let dir = profile()?;
    let seconds = || {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
        i64::try_from(now.as_secs()).unwrap()
    };
    for scope in ["api", "media"] {
        database(dir.path())
            .execute(
                "INSERT INTO deadlines VALUES (?1,?2,0)",
                params![scope, seconds() + 365 * 24 * 3600],
            )
            .unwrap();
    }
    let before = seconds();
    drop(Profile::open(dir.path())?);
    let hour = before + 3600..=seconds() + 3600;
    for scope in ["api", "media"] {
        let until: i64 = database(dir.path())
            .query_row(
                "SELECT seconds FROM deadlines WHERE scope=?1",
                [scope],
                |row| row.get(0),
            )
            .unwrap();
        assert!(hour.contains(&until), "{scope}: {until} not in {hour:?}");
    }
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn a_profile_that_saved_a_device_number_is_called_an_earlier_one() -> io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    let dir = profile()?;
    let meta = fs::metadata(dir.path())?;
    let saved = format!(r#"{{"device":{},"inode":{}}}"#, meta.dev(), meta.ino());
    let id: Value = serde_json::from_str(&saved)?;
    let root = json!({"id": id, "parents": [id], "marker": FIRST});
    let checkpoint = json!({
        "active": "download_limit_kib = 100\n",
        "bindings": {"7": {"films": {"root": root, "paused": false}}},
        "prepared": null,
    });
    fs::write(dir.path().join("sync.db"), format!("1\n\0{checkpoint}"))?;
    let change = "UPDATE runtime SET location=?1";
    let db = database(dir.path());
    db.execute(change, [saved.into_bytes()]).unwrap();
    assert_eq!(refusal(dir.path())?, EARLIER);
    Ok(())
}

#[test]
fn a_folder_that_is_not_recognized_can_be_the_right_one_later() -> io::Result<()> {
    let dir = profile()?;
    let db = database(dir.path());
    let saved: Vec<u8> = db
        .query_row("SELECT location FROM runtime", [], |row| row.get(0))
        .unwrap();
    let change = "UPDATE runtime SET location=?1";
    db.execute(change, [vec![1_u8]]).unwrap();
    let error = Profile::open(dir.path()).err().expect("refused profile");
    let refusal = crate::profile::refusal(dir.path(), &error);
    assert!(
        refusal.text.contains("does not recognize"),
        "{}",
        refusal.text
    );
    assert!(!refusal.stays);
    db.execute(change, [saved]).unwrap();
    drop(Profile::open(dir.path())?);
    Ok(())
}

#[cfg(target_os = "macos")]
fn claim_lock_of(path: &Path) -> io::Result<libc::flock> {
    use std::ffi::CString;
    use std::mem::MaybeUninit;
    use std::os::unix::ffi::OsStrExt;
    let path = CString::new(path.as_os_str().as_bytes())?;
    let mut pipe = [0; 2];
    // SAFETY: pipe receives two new descriptors.
    if unsafe { libc::pipe(pipe.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the child only calls async-signal-safe descriptor operations.
    let child = unsafe { libc::fork() };
    if child < 0 {
        let error = io::Error::last_os_error();
        // SAFETY: both descriptors came from pipe above.
        unsafe {
            libc::close(pipe[0]);
            libc::close(pipe[1]);
        }
        return Err(error);
    }
    if child == 0 {
        // SAFETY: the child uses only the preallocated path and descriptors.
        unsafe {
            libc::close(pipe[0]);
            let fd = libc::open(path.as_ptr(), libc::O_RDONLY);
            let mut lock = std::mem::zeroed::<libc::flock>();
            lock.l_type = libc::F_WRLCK as libc::c_short;
            lock.l_whence = libc::SEEK_SET as libc::c_short;
            let result = if fd >= 0 {
                let result = libc::fcntl(fd, libc::F_GETLK, &mut lock);
                libc::close(fd);
                result
            } else {
                -1
            };
            if result == 0 {
                let bytes = std::slice::from_raw_parts(
                    (&lock as *const libc::flock).cast::<u8>(),
                    std::mem::size_of::<libc::flock>(),
                );
                let mut written = 0;
                while written < bytes.len() {
                    let count = libc::write(
                        pipe[1],
                        bytes[written..].as_ptr().cast(),
                        bytes.len() - written,
                    );
                    if count <= 0 {
                        break;
                    }
                    written += count as usize;
                }
            }
            libc::close(pipe[1]);
            libc::_exit(if result == 0 { 0 } else { 1 });
        }
    }
    // SAFETY: the parent reads the fixed-size lock result and waits for its child.
    unsafe {
        libc::close(pipe[1]);
    }
    let mut lock = MaybeUninit::<libc::flock>::uninit();
    let bytes = unsafe {
        std::slice::from_raw_parts_mut(
            lock.as_mut_ptr().cast::<u8>(),
            std::mem::size_of::<libc::flock>(),
        )
    };
    let mut got = 0;
    while got < bytes.len() {
        let count =
            unsafe { libc::read(pipe[0], bytes[got..].as_mut_ptr().cast(), bytes.len() - got) };
        if count <= 0 {
            break;
        }
        got += count as usize;
    }
    unsafe {
        libc::close(pipe[0]);
    }
    let mut status = 0;
    let waited = unsafe { libc::waitpid(child, &mut status, 0) };
    assert_eq!(waited, child);
    assert!(
        libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0,
        "claim probe failed"
    );
    assert_eq!(got, bytes.len());
    // SAFETY: the child wrote a complete libc::flock value.
    Ok(unsafe { lock.assume_init() })
}

#[cfg(target_os = "macos")]
#[test]
fn a_macos_profile_holds_a_posix_claim_lock_for_its_lifetime() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    fs::write(dir.path().join("config.toml"), "download_limit_kib = 100\n")?;
    let profile = Profile::open(dir.path())?;
    let claim = dir.path().join("owner.claim");
    let lock = claim_lock_of(&claim)?;
    assert_eq!(lock.l_type, libc::F_WRLCK as libc::c_short);
    assert_eq!(lock.l_pid, std::process::id() as i32);
    profile.stop(true)?;
    profile.stop(false)?;
    let _ = profile.runtime()?;
    let again = claim_lock_of(&claim)?;
    assert_eq!(again.l_type, libc::F_WRLCK as libc::c_short);
    assert_eq!(again.l_pid, std::process::id() as i32);
    drop(profile);
    let gone = claim_lock_of(&claim)?;
    assert_eq!(gone.l_type, libc::F_UNLCK as libc::c_short);
    Ok(())
}

#[test]
fn mark_stop_holds_exclusive_ownership_while_it_marks() -> io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    use std::sync::mpsc;
    use std::thread;
    let dir = tempfile::tempdir()?;
    fs::write(dir.path().join("config.toml"), "download_limit_kib = 100\n")?;
    drop(Profile::open(dir.path())?);
    let profile_meta = fs::metadata(dir.path())?;
    let lock_meta = fs::metadata(dir.path().join("owner.lock"))?;
    let expected = crate::profile::MarkStop {
        peer: 0,
        peer_start: None,
        #[cfg(target_os = "macos")]
        token: [0; 8],
        profile_dev: profile_meta.dev(),
        profile_ino: profile_meta.ino(),
        lock_dev: lock_meta.dev(),
        lock_ino: lock_meta.ino(),
    };
    let root = dir.path().to_owned();
    let (paused_tx, paused_rx) = mpsc::channel();
    let (go_tx, go_rx) = mpsc::channel();
    let handle = thread::spawn(move || {
        super::mark_stop_until(
            &root,
            expected,
            move || {
                paused_tx
                    .send(())
                    .map_err(|_| io::Error::other("pause receiver closed"))?;
                go_rx
                    .recv()
                    .map_err(|_| io::Error::other("resume sender closed"))?;
                Ok(())
            },
            || Ok(()),
        )
    });
    assert!(
        paused_rx.recv_timeout(Duration::from_secs(10)).is_ok(),
        "mark_stop did not reach the identity boundary"
    );
    let replacement = Profile::open(dir.path());
    assert_eq!(
        replacement
            .err()
            .expect("a second owner opened the profile")
            .kind(),
        io::ErrorKind::ResourceBusy
    );
    go_tx.send(()).map_err(io::Error::other)?;
    handle.join().unwrap()?;
    assert_eq!(
        fs::metadata(dir.path().join("owner.lock"))?.len(),
        33,
        "the pending Stop marker was not written"
    );
    let reopened = Profile::open(dir.path())?;
    assert!(
        reopened.runtime()?.1,
        "the pending marker did not save Stop"
    );
    Ok(())
}

#[test]
fn a_pinned_emergency_stop_reports_moves_even_when_sqlite_says_running() -> io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    let dir = profile()?;
    let root = dir.path();
    let lock = root.join("owner.lock");
    let folder = fs::metadata(root)?;
    let owner = fs::metadata(&lock)?;
    let pin = crate::profile::ProfilePin {
        profile_dev: folder.dev(),
        profile_ino: folder.ino(),
        lock_dev: owner.dev(),
        lock_ino: owner.ino(),
    };
    assert_eq!(owner.len(), 32);
    fs::OpenOptions::new().write(true).open(lock)?.set_len(33)?;
    let db = database(root);
    assert!(!super::stopped(&db)?);
    // Offline status only checks for a row. It must not decode paths.
    db.execute_batch(
        "DROP TABLE IF EXISTS scheduled_moves;
         CREATE TABLE scheduled_moves AS SELECT 1;
         PRAGMA user_version=9;",
    )
    .unwrap();
    let saved = super::saved_stop_pinned(root, pin, None)?;
    assert!(saved.stopped && saved.pending_move?);
    db.execute_batch("DROP TABLE scheduled_moves").unwrap();
    let damaged = super::saved_stop_pinned(root, pin, None)?;
    assert!(damaged.stopped && damaged.pending_move.is_err());
    Ok(())
}

#[test]
fn a_pinned_saved_stop_requires_the_database_identity() -> io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    let dir = profile()?;
    let profile_meta = fs::metadata(dir.path())?;
    let lock_meta = fs::metadata(dir.path().join("owner.lock"))?;
    let pin = crate::profile::ProfilePin {
        profile_dev: profile_meta.dev(),
        profile_ino: profile_meta.ino(),
        lock_dev: lock_meta.dev(),
        lock_ino: lock_meta.ino(),
    };
    assert!(!super::saved_stop_pinned(dir.path(), pin, None)?.stopped);
    super::saved_stop_pinned(dir.path(), pin, Some(true))?;
    assert!(super::saved_stop_pinned(dir.path(), pin, None)?.stopped);
    database(dir.path())
        .execute("UPDATE runtime SET id=?1", [SECOND])
        .unwrap();
    assert!(
        super::saved_stop_pinned(dir.path(), pin, None).is_err(),
        "a pinned profile accepted another database"
    );
    Ok(())
}

#[test]
fn a_pinned_open_refuses_a_replacement_folder_before_the_first_launch() -> io::Result<()> {
    use crate::profile::ProfilePin;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let base = tempfile::tempdir()?;
    let root = base.path().join("profile");
    fs::create_dir(&root)?;
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(root.join("owner.lock"))?;
    drop(lock);
    let profile_meta = fs::metadata(&root)?;
    let lock_meta = fs::metadata(root.join("owner.lock"))?;
    let pin = ProfilePin {
        profile_dev: profile_meta.dev(),
        profile_ino: profile_meta.ino(),
        lock_dev: lock_meta.dev(),
        lock_ino: lock_meta.ino(),
    };
    let moved = base.path().join("moved");
    fs::rename(&root, &moved)?;
    fs::create_dir(&root)?;
    fs::write(root.join("config.toml"), "keep me\n")?;
    fs::write(root.join("login.promised"), "replacement sentinel")?;
    let error = Profile::open_pinned(&root, pin)
        .err()
        .expect("open accepted a replacement folder");
    assert!(error.to_string().contains("moved or changed"), "{error}");
    assert_eq!(fs::read_to_string(root.join("config.toml"))?, "keep me\n");
    assert_eq!(
        fs::read_to_string(root.join("login.promised"))?,
        "replacement sentinel"
    );
    assert!(!root.join("owner.lock").try_exists()?);
    assert!(!root.join("sync.db").try_exists()?);
    assert!(!root.join("runtime.sqlite").try_exists()?);
    assert!(!moved.join("config.toml").try_exists()?);
    assert!(!moved.join("runtime.sqlite").try_exists()?);
    assert_eq!(fs::read(moved.join("owner.lock"))?, Vec::<u8>::new());
    Ok(())
}

#[test]
fn a_pinned_open_completes_a_failed_first_launch_only_on_the_pinned_folder() -> io::Result<()> {
    use crate::profile::ProfilePin;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let base = tempfile::tempdir()?;
    let root = base.path().join("profile");
    fs::create_dir(&root)?;
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(root.join("owner.lock"))?;
    drop(lock);
    let profile_meta = fs::metadata(&root)?;
    let lock_meta = fs::metadata(root.join("owner.lock"))?;
    let pin = ProfilePin {
        profile_dev: profile_meta.dev(),
        profile_ino: profile_meta.ino(),
        lock_dev: lock_meta.dev(),
        lock_ino: lock_meta.ino(),
    };
    let profile = Profile::open_pinned(&root, pin)?;
    assert!(!profile.runtime()?.1);
    drop(profile);
    assert!(root.join("config.toml").is_file());
    assert!(root.join("sync.db").is_file());
    assert!(root.join("runtime.sqlite").is_file());
    assert_eq!(fs::metadata(root.join("owner.lock"))?.len(), 32);
    Ok(())
}

#[test]
fn a_pinned_open_refuses_a_replaced_owner_lock_before_mutation() -> io::Result<()> {
    use crate::profile::ProfilePin;
    use std::os::unix::fs::MetadataExt;
    let dir = profile()?;
    let profile_meta = fs::metadata(dir.path())?;
    // The client holds the original open across the exchange and the final helper.
    // Without it the filesystem can immediately recycle the unlinked inode.
    let held = fs::File::open(dir.path().join("owner.lock"))?;
    let lock_meta = held.metadata()?;
    let pin = ProfilePin {
        profile_dev: profile_meta.dev(),
        profile_ino: profile_meta.ino(),
        lock_dev: lock_meta.dev(),
        lock_ino: lock_meta.ino(),
    };
    let owner = dir.path().join("owner.lock");
    fs::remove_file(&owner)?;
    fs::write(&owner, b"another lock")?;
    assert_ne!(owner.metadata()?.ino(), held.metadata()?.ino());
    let database_before = fs::read(dir.path().join("runtime.sqlite"))?;
    let error = Profile::open_pinned(dir.path(), pin)
        .err()
        .expect("open accepted a replacement owner lock");
    assert!(error.to_string().contains("moved or changed"), "{error}");
    assert_eq!(fs::read(&owner)?, b"another lock");
    assert_eq!(
        fs::read(dir.path().join("runtime.sqlite"))?,
        database_before
    );
    Ok(())
}

#[test]
fn a_pinned_open_checks_again_after_the_schema_boundary() -> io::Result<()> {
    use crate::profile::ProfilePin;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let base = tempfile::tempdir()?;
    let root = base.path().join("profile");
    fs::create_dir(&root)?;
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(root.join("owner.lock"))?;
    drop(lock);
    let profile_meta = fs::metadata(&root)?;
    let lock_meta = fs::metadata(root.join("owner.lock"))?;
    let pin = ProfilePin {
        profile_dev: profile_meta.dev(),
        profile_ino: profile_meta.ino(),
        lock_dev: lock_meta.dev(),
        lock_ino: lock_meta.ino(),
    };
    let moved = base.path().join("moved");
    let error = Profile::open_with_pinned(&root, pin, |step| {
        if step == Boundary::SchemaCommitted {
            fs::rename(&root, &moved)?;
            fs::create_dir(&root)?;
            fs::write(root.join("config.toml"), "keep me\n")?;
            fs::write(root.join("login.promised"), "replacement sentinel")?;
        }
        Ok(())
    })
    .err()
    .expect("pinned open accepted a replacement at the boundary");
    assert!(error.to_string().contains("moved or changed"), "{error}");
    assert_eq!(fs::read_to_string(root.join("config.toml"))?, "keep me\n");
    assert_eq!(
        fs::read_to_string(root.join("login.promised"))?,
        "replacement sentinel"
    );
    assert!(!root.join("owner.lock").try_exists()?);
    assert!(!root.join("runtime.sqlite").try_exists()?);
    assert_eq!(fs::read(moved.join("owner.lock"))?, Vec::<u8>::new());
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn mark_stop_marks_when_the_old_owner_exits_before_the_contention_check() -> io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    use std::process::Command;
    use std::sync::mpsc;
    use std::thread;
    let dir = tempfile::tempdir()?;
    fs::write(dir.path().join("config.toml"), "download_limit_kib = 100\n")?;
    drop(Profile::open(dir.path())?);
    let profile_meta = fs::metadata(dir.path())?;
    let lock_meta = fs::metadata(dir.path().join("owner.lock"))?;
    let holder = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(dir.path().join("owner.lock"))?;
    holder.lock()?;
    let mut owner = Command::new("sleep").arg("30").spawn()?;
    let pid = i32::try_from(owner.id()).map_err(io::Error::other)?;
    let stat = fs::read_to_string(format!("/proc/{pid}/stat"))?;
    let (_, fields) = stat.rsplit_once(')').ok_or(io::ErrorKind::InvalidData)?;
    let start = fields
        .split_whitespace()
        .nth(19)
        .and_then(|value| value.parse::<u64>().ok())
        .ok_or(io::ErrorKind::InvalidData)?;
    let expected = crate::profile::MarkStop {
        peer: pid,
        peer_start: Some(start),
        profile_dev: profile_meta.dev(),
        profile_ino: profile_meta.ino(),
        lock_dev: lock_meta.dev(),
        lock_ino: lock_meta.ino(),
    };
    let root = dir.path().to_owned();
    let (blocked_tx, blocked_rx) = mpsc::channel();
    let (go_tx, go_rx) = mpsc::channel();
    let handle = thread::spawn(move || {
        let mut holder = Some(holder);
        super::mark_stop_until(
            &root,
            expected,
            || Ok(()),
            move || {
                blocked_tx
                    .send(())
                    .map_err(|_| io::Error::other("blocked receiver closed"))?;
                go_rx
                    .recv()
                    .map_err(|_| io::Error::other("resume sender closed"))?;
                owner.kill()?;
                owner.wait()?;
                drop(holder.take());
                Ok(())
            },
        )
    });
    assert!(
        blocked_rx.recv_timeout(Duration::from_secs(10)).is_ok(),
        "mark_stop did not reach the contention boundary"
    );
    go_tx.send(()).map_err(io::Error::other)?;
    handle.join().unwrap()?;
    assert_eq!(
        fs::metadata(dir.path().join("owner.lock"))?.len(),
        33,
        "the old owner's normal exit was mistaken for a replacement"
    );
    let reopened = Profile::open(dir.path())?;
    assert!(
        reopened.runtime()?.1,
        "the pending marker did not save Stop"
    );
    Ok(())
}
