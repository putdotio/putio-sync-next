use super::operation::{Operation, Outcome};
use crate::filenames::Directory;
use crate::planner::Baseline;
use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Boundary {
    Migrating,
    SchemaCommitted,
    Migrated,
    Intent,
    Created,
    Allocated,
    StageWritten,
    Staged,
    Verified,
    Deferred,
    Ambiguous,
    BeforeBackup,
    Backup,
    Publishing,
    BeforeInstall,
    Installed,
    Recording,
    Committed,
    RollingBack,
    BeforeRetract,
    Retracted,
    BeforeRestore,
    Restored,
    RolledBack,
    CleanupPending,
    Cleaned,
    Cancelled,
}

struct Database {
    connection: Mutex<Connection>,
    ownership: Ownership,
}

struct Ownership {
    owner: File,
    directory: File,
}

impl Drop for Ownership {
    fn drop(&mut self) {
        let _ = self.directory.unlock();
        let _ = self.owner.unlock();
    }
}

pub(super) struct Journal(Arc<Database>);

#[derive(Clone)]
pub struct Deadlines(Arc<Database>);

#[test]
fn inherited_descriptors_do_not_extend_database_ownership() -> io::Result<()> {
    let root = tempfile::tempdir()?;
    std::fs::write(
        root.path().join("config.toml"),
        "download_limit_kib = 100\n",
    )?;
    let profile = super::Profile::open(root.path())?;
    let deadlines = profile.deadlines();
    let owner = deadlines.0.ownership.owner.try_clone()?;
    let directory = deadlines.0.ownership.directory.try_clone()?;
    drop(profile);
    assert!(super::Profile::open(root.path()).is_err());
    drop(deadlines);
    let next = super::Profile::open(root.path())?;
    drop((owner, directory));
    assert!(super::Profile::open(root.path()).is_err());
    drop(next);
    Ok(())
}

impl Database {
    fn lock(&self) -> io::Result<MutexGuard<'_, Connection>> {
        self.connection
            .lock()
            .map_err(|_| io::Error::other("Restart the profile owner."))
    }
}

fn invalid() -> io::Error {
    io::Error::other("Check the profile journal and owner identity before restarting.")
}

fn sql(error: rusqlite::Error) -> io::Error {
    io::Error::other(error)
}

pub(super) fn scope(directory: &Directory, identity: &[u8]) -> io::Result<Vec<u8>> {
    Ok(serde_json::to_vec(&(directory, identity))?)
}

fn decode(id: &str, data: &[u8], key: &[u8], ambiguous: bool) -> io::Result<Operation> {
    let op: Operation = serde_json::from_slice(data)?;
    op.validate(id)?;
    if scope(&op.directory, &op.identity)? != key || ambiguous != op.claimed() {
        return Err(invalid());
    }
    Ok(op)
}

fn verify_checkpoints(db: &Connection) -> io::Result<()> {
    let mut expected = BTreeMap::new();
    let mut claims = BTreeSet::new();
    let mut operations = db
        .prepare("SELECT id,data,scope,ambiguous FROM operations ORDER BY updated")
        .map_err(sql)?;
    let mut rows = operations.query([]).map_err(sql)?;
    while let Some(row) = rows.next().map_err(sql)? {
        let key: Vec<u8> = row.get(2).map_err(sql)?;
        let op = decode(
            &row.get::<_, String>(0).map_err(sql)?,
            &row.get::<_, Vec<u8>>(1).map_err(sql)?,
            &key,
            row.get(3).map_err(sql)?,
        )?;
        if op.claimed()
            && op
                .resources()
                .into_iter()
                .any(|resource| !claims.insert((key.clone(), resource)))
        {
            return Err(invalid());
        }
        if let Outcome::Committed(file) | Outcome::Recovered(file) = op.outcome {
            let (revision, _, names, files) = expected
                .entry(key)
                .or_insert_with(|| (0, op.directory, BTreeMap::new(), BTreeMap::new()));
            if op.baseline != *revision {
                return Err(invalid());
            }
            *revision += 1;
            files.insert(op.mapping.id, file);
            names.insert(op.mapping.id, op.mapping);
        }
    }
    let mut directories = db
        .prepare("SELECT scope,revision,names,files FROM directories")
        .map_err(sql)?;
    let mut rows = directories.query([]).map_err(sql)?;
    while let Some(row) = rows.next().map_err(sql)? {
        let key: Vec<u8> = row.get(0).map_err(sql)?;
        let (revision, directory, names, files) = expected.remove(&key).ok_or_else(invalid)?;
        let saved = Baseline::reopen(
            directory,
            row.get(1).map_err(sql)?,
            &row.get::<_, Vec<u8>>(2).map_err(sql)?,
            serde_json::from_slice(&row.get::<_, Vec<u8>>(3).map_err(sql)?)?,
        )?;
        if saved.revision != revision || saved.names.entries() != &names || saved.files != files {
            return Err(invalid());
        }
    }
    if !expected.is_empty() {
        return Err(invalid());
    }
    Ok(())
}

impl Journal {
    pub(super) fn open(
        root: &Path,
        mut owner: File,
        mut observe: impl FnMut(Boundary) -> io::Result<()>,
    ) -> io::Result<Self> {
        let mut expected = String::new();
        if owner.metadata()?.nlink() != 1 || owner.metadata()?.len() > 32 {
            return Err(invalid());
        }
        owner.read_to_string(&mut expected)?;
        let directory = File::open(root)?;
        directory.try_lock().map_err(|error| match error {
            std::fs::TryLockError::WouldBlock => {
                io::Error::other("Profile already owned. Use status.")
            }
            std::fs::TryLockError::Error(error) => error,
        })?;
        let location = crate::folders::directory_key(&directory)?;
        let path = root.canonicalize()?.join("runtime.sqlite");
        let meta = OpenOptions::new()
            .read(true)
            .write(true)
            .create(expected.is_empty())
            .truncate(false)
            .mode(0o600)
            .custom_flags(
                (rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK)
                    .bits()
                    .cast_signed(),
            )
            .open(&path)?
            .metadata()?;
        if !meta.is_file() || meta.nlink() != 1 || meta.mode() & 0o077 != 0 {
            return Err(invalid());
        }
        let mut db = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .map_err(sql)?;
        db.busy_timeout(Duration::ZERO).map_err(sql)?;
        db.execute_batch(
            "PRAGMA trusted_schema=OFF; PRAGMA synchronous=EXTRA; PRAGMA fullfsync=ON;",
        )
        .map_err(sql)?;
        let tx = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql)?;
        let version: i64 = tx
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .map_err(sql)?;
        match version {
            0 if expected.is_empty() => {
                tx.execute_batch(
                    "CREATE TABLE runtime (id TEXT PRIMARY KEY, location BLOB NOT NULL, cursor INTEGER NOT NULL, stopped INTEGER NOT NULL) STRICT;
                     CREATE TABLE operations (id TEXT PRIMARY KEY, scope BLOB NOT NULL, data BLOB NOT NULL,
                        ambiguous INTEGER NOT NULL, reserved INTEGER NOT NULL CHECK (reserved >= 0),
                        account TEXT NOT NULL, updated INTEGER NOT NULL) STRICT;
                     CREATE INDEX committing ON operations(scope) WHERE ambiguous=1;
                     CREATE UNIQUE INDEX sequence ON operations(updated);
                     CREATE INDEX recent ON operations(account,updated DESC);
                     CREATE TABLE directories (scope BLOB PRIMARY KEY, revision INTEGER NOT NULL, names BLOB NOT NULL, files BLOB NOT NULL) STRICT;
                     CREATE TABLE deadlines (scope TEXT PRIMARY KEY, seconds INTEGER NOT NULL, nanos INTEGER NOT NULL) STRICT;
                     PRAGMA user_version=2;"
                ).map_err(sql)?;
                tx.execute(
                    "INSERT INTO runtime VALUES (?1,?2,0,0)",
                    params![crate::folders::nonce()?, location],
                )
                .map_err(sql)?;
                observe(Boundary::Migrating)?;
            }
            1 => {
                tx.execute_batch(
                    "DROP INDEX committing;
                     CREATE INDEX committing ON operations(scope) WHERE ambiguous=1;
                     PRAGMA user_version=2;",
                )
                .map_err(sql)?;
                observe(Boundary::Migrating)?;
            }
            2 => (),
            _ => return Err(invalid()),
        }
        let id: String = tx
            .query_row(
                "SELECT id FROM runtime WHERE location=?1",
                [location],
                |row| row.get(0),
            )
            .optional()
            .map_err(sql)?
            .ok_or_else(invalid)?;
        if id.len() != 32 || (!expected.is_empty() && expected != id) {
            return Err(invalid());
        }
        verify_checkpoints(&tx)?;
        tx.commit().map_err(sql)?;
        if expected.is_empty() {
            observe(Boundary::SchemaCommitted)?;
            owner.write_all(id.as_bytes())?;
            owner.sync_all()?;
            directory.sync_all()?;
            observe(Boundary::Migrated)?;
        }
        Ok(Self(Arc::new(Database {
            connection: Mutex::new(db),
            ownership: Ownership { owner, directory },
        })))
    }

    pub(super) fn scratch(&self, root: &Path) -> io::Result<File> {
        let directory = &self.0.ownership.directory;
        if crate::folders::directory_key(&File::open(root)?)?
            != crate::folders::directory_key(directory)?
        {
            return Err(invalid());
        }
        directory.try_clone()
    }

    pub(super) fn deadlines(&self) -> Deadlines {
        Deadlines(self.0.clone())
    }

    pub(super) fn runtime(&self) -> io::Result<(u64, bool)> {
        self.0
            .lock()?
            .query_row("SELECT cursor,stopped FROM runtime", [], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .map_err(sql)
    }

    pub(super) fn stop(&self, stopped: bool) -> io::Result<()> {
        self.0
            .lock()?
            .execute(
                "UPDATE runtime SET stopped=?1,cursor=cursor+1 WHERE stopped<>?1",
                [stopped],
            )
            .map_err(sql)?;
        Ok(())
    }

    pub(super) fn baseline(&self, directory: Directory, identity: &[u8]) -> io::Result<Baseline> {
        let key = scope(&directory, identity)?;
        let saved = self
            .0
            .lock()?
            .query_row(
                "SELECT revision,names,files FROM directories WHERE scope=?1",
                [&key],
                |r| Ok((r.get(0)?, r.get::<_, Vec<u8>>(1)?, r.get::<_, Vec<u8>>(2)?)),
            )
            .optional()
            .map_err(sql)?;
        match saved {
            Some((revision, names, files)) => {
                Baseline::reopen(directory, revision, &names, serde_json::from_slice(&files)?)
            }
            None => Baseline::empty(directory),
        }
    }

    pub(super) fn get(&self, id: &str) -> io::Result<Option<Operation>> {
        let saved: Option<(Vec<u8>, Vec<u8>, bool)> = self
            .0
            .lock()?
            .query_row(
                "SELECT data,scope,ambiguous FROM operations WHERE id=?1",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()
            .map_err(sql)?;
        let Some((data, key, ambiguous)) = saved else {
            return Ok(None);
        };
        decode(id, &data, &key, ambiguous).map(Some)
    }

    pub(super) fn latest(&self, account: u64) -> io::Result<Option<String>> {
        self.0
            .lock()?
            .query_row(
                "SELECT id FROM operations WHERE account=?1 ORDER BY updated DESC LIMIT 1",
                [account.to_string()],
                |row| row.get(0),
            )
            .optional()
            .map_err(sql)
    }

    pub(super) fn check_space(
        &self,
        op: &Operation,
        scratch: &File,
        prefix: u64,
    ) -> io::Result<()> {
        let others: u64 = self
            .0
            .lock()?
            .query_row(
                "SELECT coalesce(sum(reserved),0) FROM operations WHERE id<>?1 AND reserved>0",
                [&op.id],
                |row| row.get(0),
            )
            .map_err(sql)?;
        let volume = rustix::fs::fstatvfs(scratch)?;
        let free = volume.f_bavail.saturating_mul(volume.f_frsize);
        let required = op.reserved().checked_sub(prefix).ok_or_else(invalid)?;
        if required > free.saturating_sub(others) {
            return Err(io::Error::new(
                io::ErrorKind::StorageFull,
                "Free space on the staging volume or cancel another pending operation.",
            ));
        }
        Ok(())
    }

    pub(super) fn insert(&self, op: &Operation) -> io::Result<()> {
        self.write(op, true, None, |_| Ok(()))
    }

    pub(super) fn save(
        &self,
        op: &Operation,
        commit: Option<Baseline>,
        observe: impl FnMut(Boundary) -> io::Result<()>,
    ) -> io::Result<()> {
        self.write(op, false, commit, observe)
    }

    fn write(
        &self,
        op: &Operation,
        insert: bool,
        commit: Option<Baseline>,
        mut observe: impl FnMut(Boundary) -> io::Result<()>,
    ) -> io::Result<()> {
        op.validate(&op.id)?;
        if commit.is_some() != matches!(op.outcome, Outcome::Committed(_) | Outcome::Recovered(_)) {
            return Err(invalid());
        }
        let key = scope(&op.directory, &op.identity)?;
        let mut db = self.0.lock()?;
        let tx = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql)?;
        if op.claimed() {
            let resources = op.resources();
            let mut claims = tx
                .prepare("SELECT id,data FROM operations WHERE scope=?1 AND ambiguous=1 AND id<>?2")
                .map_err(sql)?;
            let mut rows = claims.query(params![key, op.id]).map_err(sql)?;
            while let Some(row) = rows.next().map_err(sql)? {
                let id: String = row.get(0).map_err(sql)?;
                let pending = decode(&id, &row.get::<_, Vec<u8>>(1).map_err(sql)?, &key, true)?;
                if pending
                    .resources()
                    .iter()
                    .any(|resource| resources.contains(resource))
                {
                    return Err(io::Error::other(format!(
                        "File already reserved. Inspect request {id} before retrying."
                    )));
                }
            }
        }
        if let Some(mut baseline) = commit {
            if baseline.directory != op.directory || baseline.revision != op.baseline {
                return Err(invalid());
            }
            let receipt = op.receipt().ok_or_else(invalid)?;
            baseline.files.insert(op.mapping.id, receipt);
            let names = baseline.names.promote(op.mapping.clone())?.checkpoint()?;
            let files = serde_json::to_vec(&baseline.files)?;
            Baseline::reopen(
                op.directory.clone(),
                baseline.revision,
                &names,
                baseline.files,
            )?;
            if tx.execute(
                "INSERT INTO directories VALUES (?1,?2+1,?3,?4)
                 ON CONFLICT(scope) DO UPDATE SET revision=excluded.revision,names=excluded.names,files=excluded.files
                 WHERE revision=?2",
                params![key, baseline.revision, names, files],
            ).map_err(sql)? != 1 {
                return Err(invalid());
            }
            observe(Boundary::Recording)?;
        }
        let data = serde_json::to_vec(op)?;
        let statement = if insert {
            "INSERT INTO operations SELECT ?1,?2,?3,?4,?5,?6,cursor+1 FROM runtime"
        } else {
            "UPDATE operations SET data=?3,ambiguous=?4,reserved=?5,updated=(SELECT cursor+1 FROM runtime)
             WHERE id=?1 AND scope=?2 AND account=?6"
        };
        let changed = tx
            .execute(
                statement,
                params![
                    op.id,
                    key,
                    data,
                    op.claimed(),
                    op.reserved(),
                    op.directory.account.to_string()
                ],
            )
            .map_err(sql)?;
        if changed != 1 {
            return Err(invalid());
        }
        tx.execute("UPDATE runtime SET cursor=cursor+1", [])
            .map_err(sql)?;
        tx.commit().map_err(sql)
    }
}

impl Deadlines {
    pub fn record_api(&self, deadline: SystemTime) -> io::Result<()> {
        let delay = deadline
            .duration_since(UNIX_EPOCH)
            .map_err(io::Error::other)?;
        self.0
            .lock()?
            .execute(
                "INSERT INTO deadlines VALUES ('api',?1,?2) ON CONFLICT(scope) DO UPDATE
             SET seconds=?1,nanos=?2 WHERE (seconds,nanos)<(?1,?2)",
                params![delay.as_secs(), delay.subsec_nanos()],
            )
            .map_err(sql)?;
        Ok(())
    }

    pub fn api(&self) -> io::Result<Option<SystemTime>> {
        self.0
            .lock()?
            .query_row(
                "SELECT seconds,nanos FROM deadlines WHERE scope='api'",
                [],
                |row| Ok((row.get::<_, u64>(0)?, row.get::<_, u32>(1)?)),
            )
            .optional()
            .map_err(sql)?
            .map(|(s, n)| {
                if n >= 1_000_000_000 {
                    return Err(invalid());
                }
                UNIX_EPOCH
                    .checked_add(Duration::new(s, n))
                    .ok_or_else(invalid)
            })
            .transpose()
    }
}
