//! Portable leaf names for one verified directory. Store the checkpoint with
//! the daemon's baseline. A proposal is not evidence of ownership: recheck identities
//! and use exclusive, directory-relative operations before committing a receipt.

use caseless::Caseless;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use unicode_normalization::UnicodeNormalization;

const MARKER: &str = ".putio-sync-root";
pub(crate) const MAX_BYTES: usize = 255;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Directory {
    pub account: u64,
    pub pair: String,
    pub root_marker: String,
    pub parent: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Mapping {
    pub id: u64,
    pub remote: String,
    pub local: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NameMap {
    directory: Directory,
    entries: BTreeMap<u64, Mapping>,
    by_local: BTreeMap<String, u64>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Checkpoint {
    version: u8,
    directory: Directory,
    entries: Vec<Mapping>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Blocked {
    InvalidEntry,
    Occupied,
    PathLimit,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Plan {
    /// Includes previous reservations for absent and blocked IDs.
    pub proposed: NameMap,
    pub blocked: BTreeMap<u64, Blocked>,
}

fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "Invalid filename checkpoint or directory identity",
    )
}

impl NameMap {
    pub fn new(directory: Directory) -> io::Result<Self> {
        if directory.account == 0 || directory.pair.is_empty() || directory.root_marker.is_empty() {
            return Err(invalid());
        }
        Ok(Self {
            directory,
            entries: BTreeMap::new(),
            by_local: BTreeMap::new(),
        })
    }

    pub fn checkpoint(&self) -> io::Result<Vec<u8>> {
        Ok(serde_json::to_vec(&Checkpoint {
            version: 1,
            directory: self.directory.clone(),
            entries: self.entries.values().cloned().collect(),
        })?)
    }

    pub fn reopen(expected: Directory, bytes: &[u8]) -> io::Result<Self> {
        let saved: Checkpoint = serde_json::from_slice(bytes)?;
        if saved.version != 1 || saved.directory != expected {
            return Err(invalid());
        }
        let mut map = Self::new(expected)?;
        let mut taken = BTreeSet::from([key(MARKER)]);
        for entry in saved.entries {
            if !map.valid_id(entry.id)
                || map.entries.contains_key(&entry.id)
                || entry.remote.is_empty()
                || entry.local.len() > MAX_BYTES
                || sanitize(&entry.local) != entry.local
                || !taken.insert(key(&entry.local))
            {
                return Err(invalid());
            }
            map.insert(entry);
        }
        Ok(map)
    }

    fn valid_id(&self, id: u64) -> bool {
        id != 0 && id != self.directory.parent
    }

    pub fn get(&self, id: u64) -> Option<&Mapping> {
        self.entries.get(&id)
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    pub(crate) fn entries(&self) -> &BTreeMap<u64, Mapping> {
        &self.entries
    }

    /// Exact spelling only. A folded match could belong to a different local file.
    pub fn reverse(&self, local: &str) -> Option<&Mapping> {
        self.by_local.get(local).and_then(|id| self.get(*id))
    }

    /// Release only after a verified removal or move out of this directory.
    pub fn forget(&mut self, id: u64) {
        if let Some(previous) = self.entries.remove(&id) {
            self.by_local.remove(&previous.local);
        }
    }

    pub(crate) fn insert(&mut self, entry: Mapping) {
        self.forget(entry.id);
        self.by_local.insert(entry.local.clone(), entry.id);
        self.entries.insert(entry.id, entry);
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    pub(crate) fn promote(&self, entry: Mapping) -> io::Result<Self> {
        let mut next = self.clone();
        next.insert(entry);
        Self::reopen(self.directory.clone(), &next.checkpoint()?)
    }

    /// Plan siblings in ID order. Include every local leaf without verified
    /// ownership in `unowned`, including links and excluded files. `remaining`
    /// is the path budget after the parent, separator and terminator. UTF-8
    /// bytes also bound UTF-16 code units. Keep the old map until commit.
    pub fn plan<'a>(
        &self,
        siblings: impl IntoIterator<Item = (u64, &'a str)>,
        unowned: impl IntoIterator<Item = &'a str>,
        remaining: usize,
    ) -> Plan {
        self.plan_first(|_| false, siblings, unowned, remaining)
    }

    /// Plan like `plan`, but let some siblings choose their names before the others.
    pub(crate) fn plan_first<'a>(
        &self,
        first: impl Fn(u64) -> bool,
        siblings: impl IntoIterator<Item = (u64, &'a str)>,
        unowned: impl IntoIterator<Item = &'a str>,
        remaining: usize,
    ) -> Plan {
        let mut proposed = self.clone();
        let mut blocked = BTreeMap::new();
        let mut names = BTreeMap::new();
        for (id, name) in siblings {
            if !self.valid_id(id) || name.is_empty() || names.insert(id, name).is_some() {
                blocked.insert(id, Blocked::InvalidEntry);
            }
        }
        let occupied: BTreeSet<_> = unowned.into_iter().map(key).collect();
        let mut taken = occupied.clone();
        taken.insert(key(MARKER));
        taken.extend(self.by_local.keys().map(|s| key(s)));
        let limit = remaining.min(MAX_BYTES);
        let mut names: Vec<_> = names.into_iter().collect();
        names.sort_by_key(|(id, _)| !first(*id));
        for (id, remote) in names {
            if blocked.contains_key(&id) {
                continue;
            }
            let previous = self.get(id);
            if previous.is_some_and(|old| occupied.contains(&key(&old.local))) {
                blocked.insert(id, Blocked::Occupied);
                continue;
            }
            let local = match previous {
                Some(old) if keeps_name(&old.remote, remote) => {
                    (old.local.len() <= limit).then(|| old.local.clone())
                }
                _ => allocate(remote, id, limit, previous, &mut taken),
            };
            if let Some(local) = local {
                proposed.insert(Mapping {
                    id,
                    remote: remote.to_owned(),
                    local,
                });
            } else {
                blocked.insert(id, Blocked::PathLimit);
            }
        }
        Plan { proposed, blocked }
    }
}

pub(crate) fn key(name: &str) -> String {
    let name = name.trim_end_matches(['.', ' ']);
    if name.is_ascii() {
        return name.to_ascii_uppercase();
    }
    folded(name)
}

fn folded(name: &str) -> String {
    name.nfd()
        .default_case_fold()
        .flat_map(char::to_uppercase)
        .nfd()
        .collect()
}

/// Whether two names differ at most in how their accents are stored.
pub fn same_text(a: &str, b: &str) -> bool {
    a.nfd().eq(b.nfd())
}

/// Whether a file keeps its local name when its name on put.io changes like this.
pub(crate) fn keeps_name(old: &str, new: &str) -> bool {
    old == new || key(&sanitize(old)) == key(&sanitize(new))
}

/// The local name of a file that no other file stands in the way of.
pub(crate) fn local_name(remote: &str) -> Option<String> {
    let name = sanitize(remote);
    (name.len() <= MAX_BYTES && key(&name) != key(MARKER)).then_some(name)
}

fn device(name: &str) -> bool {
    let stem = name
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end_matches(' ')
        .to_ascii_uppercase();
    matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CLOCK$" | "CONIN$" | "CONOUT$"
    ) || stem
        .strip_prefix("COM")
        .or_else(|| stem.strip_prefix("LPT"))
        .is_some_and(|n| {
            matches!(
                n,
                "0" | "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
}

fn sanitize(name: &str) -> String {
    let mut leaf = name
        .trim_end_matches(['.', ' '])
        .replace(|c: char| c.is_control() || r#"<>:"/\|?*"#.contains(c), "_");
    if leaf.is_empty() || device(&leaf) {
        leaf.insert(0, '_');
    }
    leaf
}

fn allocate(
    remote: &str,
    id: u64,
    limit: usize,
    previous: Option<&Mapping>,
    taken: &mut BTreeSet<String>,
) -> Option<String> {
    let reuse = previous
        .filter(|old| old.local.len() <= limit)
        .map(|old| (key(&old.local), &old.local));
    let reserve = |candidate: &str, taken: &mut BTreeSet<String>| {
        let folded = key(candidate);
        if let Some((old, name)) = &reuse
            && *old == folded
        {
            return Some(name.to_string());
        }
        taken.insert(folded).then(|| candidate.to_owned())
    };
    let leaf = sanitize(remote);
    if leaf.len() <= limit
        && let Some(name) = reserve(&leaf, taken)
    {
        return Some(name);
    }
    let extension = leaf.rfind('.').filter(|&i| i > 0 && leaf.len() - i <= 16);
    let (stem, ext) = leaf.split_at(extension.unwrap_or(leaf.len()));
    for attempt in 0..=taken.len() {
        let suffix = if attempt == 0 {
            format!("-{id}")
        } else {
            format!("-{id}-{attempt}")
        };
        let available = limit.checked_sub(suffix.len())?;
        let ext = if ext.len() <= available { ext } else { "" };
        let end = stem.floor_char_boundary(available - ext.len());
        let candidate = format!("{}{suffix}{ext}", &stem[..end]);
        if let Some(name) = reserve(&candidate, taken) {
            return Some(name);
        }
    }
    None
}

#[test]
fn an_ascii_name_has_the_key_that_the_full_folding_gives_it() {
    let all: String = (0..=127_u8).map(char::from).collect();
    let mut names = vec![String::new(), all.clone()];
    for a in all.chars() {
        names.push(a.into());
        names.extend(all.chars().map(|b| format!("{a}{b}")));
        names.extend(
            ["x{}", "{}x", "{}. .", "{} . "].map(|form| form.replace("{}", &a.to_string())),
        );
    }
    let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
    for length in (1..=255).cycle().take(5_000) {
        let next = |_| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            char::from((seed >> 32) as u8 & 127)
        };
        let name: String = (0..length).map(next).collect();
        names.push(name + [".", " ", ". .", ""][length % 4]);
    }
    for name in names {
        assert_eq!(
            key(&name),
            folded(name.trim_end_matches(['.', ' '])),
            "{name:?}"
        );
    }
    for (ascii, other) in [
        ("s", "\u{17f}"),
        ("K", "\u{212a}"),
        ("ss", "\u{df}"),
        ("I", "\u{131}"),
        ("Straße", "STRASSE. "),
    ] {
        assert_eq!(key(ascii), key(other), "{other}");
    }
}
