//! Only the caller that received the syscall reply can acknowledge a reservation.
//! Neither a restart nor finding the expected inode proves that the request ended.

use super::{
    Boundary, Deadlines, Digest, Downloads, Journal, NEWER, Operation, invalid, scope, sql,
};
use crate::filenames::Directory;
use crate::folders::{Bindings, Subfolder};
use crate::planner::Receipt;
use rusqlite::{Connection, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::profile) struct Reservation {
    pub attempt: String,
    pub root: Directory,
    pub identity: Vec<u8>,
    pub revision: u64,
    pub from: PathBuf,
    pub to: PathBuf,
    pub parents: [Vec<u8>; 2],
    pub file: u64,
    pub expected: Receipt,
    pub records: Vec<Operation>,
    #[serde(skip)]
    pub returned: bool,
}

/// The owner's single-use token for this submission. Never reconstructed on open.
pub(in crate::profile) struct Armed(String);

impl Reservation {
    fn holds(&self, dir: &Directory, identity: &[u8]) -> bool {
        let held = |key: &[u8]| self.identity == key || self.parents.iter().any(|id| id == key);
        if dir.account == self.root.account && dir.pair == self.root.pair {
            return true;
        }
        if let Ok((sub, parent)) = serde_json::from_slice::<(Subfolder, Vec<u8>)>(identity) {
            held(&sub.root_identity) || held(&parent)
        } else {
            held(identity)
        }
    }

    fn competes(&self, op: &Operation) -> bool {
        if !self.holds(&op.directory, &op.identity) {
            return false;
        }
        if !op.automatic()
            || op.claimed()
            || self.records.iter().any(|r| r.mapping.id == op.mapping.id)
        {
            return true;
        }
        let resources = op.resources();
        [&self.from, &self.to].into_iter().any(|path| {
            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default();
            resources.contains(&format!("name:{}", crate::filenames::key(name)))
        })
    }

    fn validate(&self, downloads: &BTreeMap<Vec<u8>, Downloads>) -> io::Result<()> {
        let key = scope(&self.root, &self.identity)?;
        let known = downloads
            .get(&key)
            .and_then(|pair| pair.files.get(&self.file))
            .ok_or_else(invalid)?;
        let target = self.records.last().ok_or_else(invalid)?;
        for (op, parent) in [known, target].into_iter().zip(&self.parents) {
            let identity = match &op.subfolder {
                Some(folder) => folder.key_of(parent.clone())?,
                None => parent.clone(),
            };
            if op.identity != identity {
                return Err(invalid());
            }
        }
        for op in &self.records {
            op.validate(&op.id)?;
            if op.pair_key()? != key || op.revision != self.revision {
                return Err(invalid());
            }
        }
        if self.records.len() > 2
            || target.mapping.id != self.file
            || target.local_path() != self.to
            || target.follows() != Some((self.file, self.expected))
            || target.receipt() != Some(self.expected)
            || super::successors::removed(target)
            || (self.records.len() == 2 && !super::successors::removed(&self.records[0]))
        {
            return Err(invalid());
        }
        if self.attempt.len() != 32
            || !self.attempt.bytes().all(|b| b.is_ascii_hexdigit())
            || self.parents.iter().any(Vec::is_empty)
            || [&self.from, &self.to].iter().any(|path| {
                path.file_name().is_none()
                    || path
                        .components()
                        .any(|c| !matches!(c, std::path::Component::Normal(_)))
            })
            || self.from == self.to
            || super::successors::removed(known)
            || known.receipt() != Some(self.expected)
            || known.local_path() != self.from
        {
            return Err(invalid());
        }
        Ok(())
    }
}

fn waiting() -> io::Error {
    io::Error::other("Sync cannot confirm a file move. Both names stay reserved.")
}

// Schema 8 readers must refuse the profile until the last outstanding move ends.
// Switch the version and the contents together, including on a failed commit.
pub(super) fn present(db: &Connection) -> io::Result<bool> {
    db.table_exists(None, "scheduled_moves").map_err(sql)
}

pub(super) fn stopped_move(db: &Connection) -> io::Result<bool> {
    let version: i64 = db
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .map_err(sql)?;
    let found = pending(db)?;
    match (version, found) {
        (0..=8, false) | (9, true) => Ok(found),
        _ => Err(invalid()),
    }
}

fn pending(db: &Connection) -> io::Result<bool> {
    if !present(db)? {
        return Ok(false);
    }
    db.query_row("SELECT EXISTS(SELECT 1 FROM scheduled_moves)", [], |row| {
        row.get(0)
    })
    .map_err(sql)
}

pub(super) fn load(
    db: &Connection,
    version: i64,
    downloads: &BTreeMap<Vec<u8>, Downloads>,
) -> io::Result<BTreeMap<String, Reservation>> {
    let mut moves = BTreeMap::new();
    if !present(db)? {
        return Ok(moves);
    }
    let mut query = db
        .prepare("SELECT attempt,data,returned FROM scheduled_moves")
        .map_err(sql)?;
    let mut rows = query.query([]).map_err(sql)?;
    while let Some(row) = rows.next().map_err(sql)? {
        let id: String = row.get(0).map_err(sql)?;
        let data: Vec<u8> = row.get(1).map_err(sql)?;
        let mut claim: Reservation = serde_json::from_slice(&data)?;
        claim.returned = row.get(2).map_err(sql)?;
        claim.validate(downloads)?;
        if claim.attempt != id || moves.insert(id, claim).is_some() {
            return Err(invalid());
        }
    }
    if version == 9 && moves.is_empty() {
        return Err(crate::profile::lasting(NEWER));
    }
    if version != 9 && !moves.is_empty() {
        return Err(invalid());
    }
    Ok(moves)
}

// The owner can die during SQLite's durable commit. Only a complete, private
// reply for this attempt can restore the acknowledgement. Losing this file
// during a power failure is safe: the durable reservation remains in force.
fn reply_path(root: &Path, attempt: &str) -> PathBuf {
    root.join(format!("move-{attempt}.reply"))
}

pub(super) fn restore_replies(
    root: &Path,
    db: &Connection,
    moves: &mut BTreeMap<String, Reservation>,
) -> io::Result<Vec<PathBuf>> {
    let mut restored = Vec::new();
    for (id, claim) in moves {
        let path = reply_path(root, id);
        let Ok(file) = crate::profile::open_regular(&path) else {
            continue;
        };
        let mut data = Vec::new();
        if file
            .metadata()
            .and_then(|m| super::check_file(&path, &m))
            .is_err()
            || file.take(33).read_to_end(&mut data).is_err()
            || data != id.as_bytes()
        {
            continue;
        }
        if !claim.returned {
            if db
                .execute(
                    "UPDATE scheduled_moves SET returned=1 WHERE attempt=?1 AND returned=0",
                    [id],
                )
                .map_err(sql)?
                != 1
            {
                return Err(invalid());
            }
            claim.returned = true;
        }
        restored.push(path);
    }
    Ok(restored)
}

impl Journal {
    pub(in crate::profile) fn reserved_move(
        &self,
        account: u64,
        pair: &str,
    ) -> Option<&Reservation> {
        self.moves
            .values()
            .find(|claim| claim.root.account == account && claim.root.pair == pair)
    }

    pub(in crate::profile) fn release_unmoved(&mut self, Armed(attempt): Armed) -> io::Result<()> {
        let mut db = self.db.lock()?;
        let tx = db.transaction().map_err(sql)?;
        self.release_move(&tx, &attempt, false)?;
        tx.commit().map_err(sql)?;
        self.moves.remove(&attempt);
        Ok(())
    }

    pub(in crate::profile) fn acknowledge_move(
        &mut self,
        root: &Path,
        Armed(attempt): Armed,
        #[cfg(test)] observe: &mut impl FnMut(Boundary) -> io::Result<()>,
    ) -> io::Result<()> {
        let claim = self.moves.get_mut(&attempt).ok_or_else(invalid)?;
        let mut db = self.db.lock()?;
        let tx = db.transaction().map_err(sql)?;
        let changed = tx
            .execute(
                "UPDATE scheduled_moves SET returned=1 WHERE attempt=?1 AND returned=0",
                [&attempt],
            )
            .map_err(sql)?;
        if changed != 1 {
            return Err(invalid());
        }
        let path = reply_path(root, &attempt);
        let created = crate::profile::create_new(&path)
            .is_ok_and(|mut file| file.write_all(attempt.as_bytes()).is_ok());
        #[cfg(test)]
        observe(Boundary::MoveReply)?;
        tx.commit().map_err(sql)?;
        claim.returned = true;
        if created {
            let _ = std::fs::remove_file(path);
        }
        Ok(())
    }

    pub(in crate::profile) fn check_bindings(
        &self,
        revision: u64,
        bindings: &Bindings,
    ) -> io::Result<()> {
        for claim in self.moves.values() {
            let root = bindings
                .active(claim.root.account, &claim.root.pair)
                .ok_or_else(invalid)?;
            if claim.revision > revision
                || root.key()? != claim.identity
                || root.marker.as_ref() != Some(&claim.root.root_marker)
            {
                return Err(invalid());
            }
        }
        Ok(())
    }

    pub(in crate::profile) fn has_moves(&self) -> bool {
        !self.moves.is_empty()
    }

    pub(in crate::profile) fn check_settings(
        &self,
        active: &str,
        proposed: &str,
    ) -> io::Result<()> {
        if self.has_moves() && active != proposed {
            let (limit, _, now) = crate::profile::parse(active)?;
            let (next, _, after) = crate::profile::parse(proposed)?;
            for claim in self.moves.values() {
                let [old, new] = [&now, &after].map(|all| {
                    let settings = all.get(&claim.root.account)?;
                    Some((&settings.exclude, settings.pairs.get(&claim.root.pair)?))
                });
                if limit != next || old.is_none() || old != new {
                    return Err(waiting());
                }
            }
        }
        Ok(())
    }

    pub(in crate::profile) fn check_pair(&self, account: u64, pair: &str) -> io::Result<()> {
        if self.reserved_move(account, pair).is_some() {
            return Err(waiting());
        }
        Ok(())
    }

    // A parent can be moved into another pair, or appear through another mount.
    pub(in crate::profile) fn check_parent(&self, identity: &[u8]) -> io::Result<()> {
        for claim in self.moves.values() {
            if claim.identity == identity || claim.parents.iter().any(|id| id == identity) {
                return Err(waiting());
            }
        }
        Ok(())
    }

    pub(in crate::profile) fn check_move(
        &self,
        dir: &Directory,
        identity: &[u8],
    ) -> io::Result<()> {
        if self.moves.values().any(|claim| claim.holds(dir, identity)) {
            return Err(waiting());
        }
        Ok(())
    }

    pub(in crate::profile) fn reserve_move(
        &mut self,
        claim: Reservation,
    ) -> io::Result<Option<Armed>> {
        claim.validate(&self.downloads)?;
        self.check_move(&claim.root, &claim.identity)?;
        for parent in &claim.parents {
            self.check_parent(parent)?;
        }
        for request in self.pending_requests() {
            let op = self.get(request)?.ok_or_else(invalid)?;
            if claim.competes(&op) {
                return Ok(None);
            }
        }
        let data = serde_json::to_vec(&claim)?;
        let mut db = self.db.lock()?;
        let tx = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql)?;
        Deadlines::check_running(&tx)?;
        tx.execute_batch("CREATE TABLE IF NOT EXISTS scheduled_moves (
            attempt TEXT PRIMARY KEY, data BLOB NOT NULL, returned INTEGER NOT NULL CHECK(returned IN (0,1))) STRICT;
            PRAGMA user_version=9;").map_err(sql)?;
        tx.execute(
            "INSERT INTO scheduled_moves VALUES (?1,?2,0)",
            params![claim.attempt, data],
        )
        .map_err(sql)?;
        // Fail closed even if SQLite reports an uncertain commit.
        let armed = Armed(claim.attempt.clone());
        self.moves.insert(claim.attempt.clone(), claim);
        tx.commit().map_err(sql)?;
        Ok(Some(armed))
    }

    pub(in crate::profile) fn finish_move(
        &mut self,
        digest: &Digest,
        attempt: &str,
        observe: impl FnMut(Boundary) -> io::Result<()>,
    ) -> io::Result<()> {
        let claim = self.moves.get(attempt).ok_or_else(invalid)?;
        if !claim.returned
            || digest.scope != claim.identity
            || digest.inode != claim.expected.identity
            || digest.content != claim.expected.content
        {
            return Err(invalid());
        }
        self.record_successors(
            claim.records.clone(),
            std::slice::from_ref(digest),
            Some(attempt),
            observe,
        )
    }

    pub(super) fn release_move(
        &self,
        db: &Connection,
        attempt: &str,
        returned: bool,
    ) -> io::Result<()> {
        let claim = self.moves.get(attempt).ok_or_else(invalid)?;
        let deleted = db
            .execute(
                "DELETE FROM scheduled_moves WHERE attempt=?1 AND data=?2 AND returned=?3",
                params![attempt, serde_json::to_vec(claim)?, returned],
            )
            .map_err(sql)?;
        if deleted != 1 {
            return Err(invalid());
        }
        if !pending(db)? {
            db.execute_batch("PRAGMA user_version=8;").map_err(sql)?;
        }
        Ok(())
    }
}
