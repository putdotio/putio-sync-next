//! The records of a folder follow it to the new name of its pair.

use super::{
    Journal, Operation, TransactionBehavior, decode, load_restores, params, scope, sql,
    verify_checkpoints,
};
use crate::filenames::Directory;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io;

/// Repeating this after a crash is safe, because it does nothing once no record has the old name.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub(in crate::profile) struct Carry {
    pub account: u64,
    pub from: String,
    pub to: String,
    pub marker: String,
    /// The identity of the local folder.
    pub root: Vec<u8>,
}

impl Carry {
    fn is(&self, name: &str, directory: &Directory, root: &[u8]) -> bool {
        self.account == directory.account
            && self.marker == directory.root_marker
            && self.root == root
            && name == directory.pair
    }

    /// Older records of the same folder under the new name. No pair can have this name.
    fn aside(&self, cursor: u64) -> String {
        format!("{}.{cursor}", self.to)
    }
}

impl Journal {
    /// Whether this change still has to happen.
    pub(in crate::profile) fn waits(&self, carry: &Carry) -> io::Result<bool> {
        for key in self.downloads.keys() {
            let (directory, root): (Directory, Vec<u8>) = serde_json::from_slice(key)?;
            if carry.is(&carry.from, &directory, &root) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Move the records in one transaction. `save` runs once they are checked, before they count.
    /// The inner error comes after `save`, so the same call has to follow.
    pub(in crate::profile) fn carry(
        &mut self,
        all: &[Carry],
        save: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<io::Result<()>> {
        let mut waiting = Vec::new();
        for carry in all {
            if self.waits(carry)? {
                waiting.push(carry);
            }
        }
        if waiting.is_empty() {
            return save().map(Ok);
        }
        let cursor = self.runtime()?.0;
        let mut db = self.db.lock()?;
        let tx = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql)?;
        for old in [true, false] {
            let mut moved = Vec::new();
            let mut pairs = BTreeMap::new();
            let mut directories = BTreeMap::new();
            let mut select = tx
                .prepare("SELECT id,data,scope,ambiguous FROM operations")
                .map_err(sql)?;
            let mut rows = select.query([]).map_err(sql)?;
            while let Some(row) = rows.next().map_err(sql)? {
                let id: String = row.get(0).map_err(sql)?;
                let data: Vec<u8> = row.get(1).map_err(sql)?;
                let key: Vec<u8> = row.get(2).map_err(sql)?;
                let mut op = decode(&id, &data, &key, row.get(3).map_err(sql)?)?;
                let Some(name) = target(&op, &waiting, old, cursor)? else {
                    continue;
                };
                let (pair, directory) = (op.pair_key()?, op.directory.clone());
                op.directory.pair.clone_from(&name);
                let next = scope(&op.directory, &op.identity)?;
                pairs.insert(pair, op.pair_key()?);
                moved.push((id, serde_json::to_vec(&op)?, next.clone()));
                directories.insert(key, (directory, name, next));
            }
            for (id, data, next) in moved {
                let update = "UPDATE operations SET data=?2,scope=?3 WHERE id=?1";
                tx.execute(update, params![id, data, next]).map_err(sql)?;
            }
            for (key, next) in pairs {
                let update = "UPDATE restores SET scope=?2 WHERE scope=?1";
                tx.execute(update, params![key, next]).map_err(sql)?;
            }
            for (key, (directory, name, next)) in directories {
                let names = Self::load_baseline(&tx, directory, &key)?.renamed(name);
                let names = names.names.checkpoint()?;
                let update = "UPDATE directories SET scope=?2,names=?3 WHERE scope=?1";
                tx.execute(update, params![key, next, names]).map_err(sql)?;
            }
        }
        let mut downloads = verify_checkpoints(&tx)?;
        load_restores(&tx, &mut downloads)?;
        save()?;
        let done = tx.commit().map_err(sql);
        drop(db);
        if done.is_ok() {
            self.downloads = downloads;
        }
        Ok(done)
    }
}

fn target(
    op: &Operation,
    waiting: &[&Carry],
    old: bool,
    cursor: u64,
) -> io::Result<Option<String>> {
    let (directory, root): (Directory, Vec<u8>) = serde_json::from_slice(&op.pair_key()?)?;
    let mut waiting = waiting.iter();
    Ok(if old {
        let found = waiting.find(|carry| carry.is(&carry.to, &directory, &root));
        found.map(|carry| carry.aside(cursor))
    } else {
        let found = waiting.find(|carry| carry.is(&carry.from, &directory, &root));
        found.map(|carry| carry.to.clone())
    })
}
