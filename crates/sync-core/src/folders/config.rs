use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use std::collections::BTreeMap;
use std::io;
use std::path::{Component, Path, PathBuf};
use toml_edit::{Item, Table};

pub type Accounts = BTreeMap<u64, Settings>;

#[derive(Clone, Default, Debug, PartialEq, Eq)]
pub struct Settings {
    pub exclude: Vec<String>,
    pub pairs: BTreeMap<String, Pair>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pair {
    pub local: PathBuf,
    pub remote: u64,
    pub mode: Mode,
    pub download_limit_kib: Option<u32>,
    pub exclude: Vec<String>,
}

impl Pair {
    /// Whether only limits and patterns differ. Those need no question.
    pub(crate) fn is_same(&self, other: &Self) -> bool {
        (&self.local, self.remote, self.mode) == (&other.local, other.remote, other.mode)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Download,
    TwoWay,
}

fn patterns(table: &Table) -> io::Result<Vec<String>> {
    let Some(item) = table.get("exclude") else {
        return Ok(Vec::new());
    };
    let invalid = || io::Error::other("Set exclude to an array of relative glob patterns.");
    let mut rules = Vec::new();
    for value in item.as_array().ok_or_else(invalid)? {
        let rule = value.as_str().ok_or_else(invalid)?;
        if rule.is_empty()
            || rule.contains(['\\', '\0'])
            || rule.chars().any(char::is_control)
            || rule.split('/').any(|s| matches!(s, "" | "." | ".."))
        {
            return Err(invalid());
        }
        rules.push(rule.to_owned());
    }
    Filters::new(&rules, &[])?;
    Ok(rules)
}

#[derive(Clone)]
pub struct Filters {
    paths: GlobSet,
    subtrees: GlobSet,
}

impl Filters {
    pub fn new(global: &[String], pair: &[String]) -> io::Result<Self> {
        let mut builder = GlobSetBuilder::new();
        let mut subtrees = GlobSetBuilder::new();
        for rule in global.iter().chain(pair) {
            let pattern = if rule.contains('/') {
                rule.clone()
            } else {
                format!("**/{rule}")
            };
            let compile = |pattern: &str| {
                GlobBuilder::new(pattern)
                    .literal_separator(true)
                    .build()
                    .map_err(|_| io::Error::other(format!("Fix exclude pattern {rule:?}.")))
            };
            builder.add(compile(&pattern)?);
            if let Some(parent) = pattern.strip_suffix("/**") {
                subtrees.add(compile(parent)?);
            }
        }
        let invalid = |_| io::Error::other("Simplify exclude patterns.");
        Ok(Self {
            paths: builder.build().map_err(invalid)?,
            subtrees: subtrees.build().map_err(invalid)?,
        })
    }

    pub fn excluded(&self, relative: &Path) -> bool {
        relative.ancestors().any(|path| self.matches(path, false))
    }

    /// Whether a rule names this item itself, not a folder above it.
    pub(super) fn matches(&self, path: &Path, directory: bool) -> bool {
        path.file_name().is_some_and(|name| {
            [
                ".DS_Store",
                "Thumbs.db",
                "desktop.ini",
                super::local::MARKER,
            ]
            .iter()
            .any(|item| name.eq_ignore_ascii_case(item))
                || super::local::staging_name(name)
                || self.paths.is_match(path)
        }) || (directory && self.subtrees.is_match(path))
    }

    pub fn excluded_directory(&self, relative: &Path) -> bool {
        self.excluded(relative) || self.subtrees.is_match(relative)
    }
}

fn pair(table: &Table) -> io::Result<Pair> {
    let known = ["local", "remote", "mode", "download_limit_kib", "exclude"];
    if let Some((key, _)) = table.iter().find(|(key, _)| !known.contains(key)) {
        return Err(io::Error::other(format!("{key:?} is not a setting.")));
    }
    let local = table
        .get("local")
        .and_then(Item::as_str)
        .map(PathBuf::from)
        .filter(|p| {
            p.is_absolute()
                && p.parent().is_some()
                && !p.components().any(|c| c == Component::ParentDir)
                && !p.to_string_lossy().chars().any(char::is_control)
        })
        .ok_or_else(|| io::Error::other("Set local to an absolute folder path without '..'."))?;
    let remote = table
        .get("remote")
        .and_then(Item::as_integer)
        .and_then(|n| n.try_into().ok())
        .ok_or_else(|| io::Error::other("Set remote to a nonnegative folder ID."))?;
    let mode = match table.get("mode").and_then(Item::as_str) {
        Some("download") => Mode::Download,
        Some("two-way") => Mode::TwoWay,
        _ => return Err(io::Error::other("Choose mode = 'download' or 'two-way'.")),
    };
    let download_limit_kib = table
        .get("download_limit_kib")
        .map(|field| {
            field
                .as_integer()
                .and_then(|n| u32::try_from(n).ok())
                .filter(|n| (1..=1_048_576).contains(n))
                .ok_or_else(|| io::Error::other("Set download_limit_kib to 1–1048576."))
        })
        .transpose()?;
    Ok(Pair {
        local,
        remote,
        mode,
        download_limit_kib,
        exclude: patterns(table)?,
    })
}

pub(crate) fn accounts(doc: &Table) -> io::Result<Accounts> {
    let mut accounts = Accounts::new();
    let Some(folders) = doc.get("folders") else {
        return Ok(accounts);
    };
    let invalid =
        || io::Error::other("Use [folders.ACCOUNT.pairs.NAME] with a positive account ID.");
    for (id, entry) in folders.as_table().ok_or_else(invalid)? {
        let account = id
            .parse::<u64>()
            .ok()
            .filter(|n| *n != 0 && n.to_string() == id)
            .ok_or_else(invalid)?;
        let table = entry.as_table().ok_or_else(invalid)?;
        if table.iter().any(|(k, _)| !matches!(k, "pairs" | "exclude")) {
            return Err(invalid());
        }
        let mut settings = Settings {
            exclude: patterns(table)?,
            ..Settings::default()
        };
        if let Some(entries) = table.get("pairs") {
            for (name, item) in entries.as_table().ok_or_else(invalid)? {
                if name.is_empty()
                    || name.len() > 64
                    || !name
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
                {
                    return Err(io::Error::other(
                        "Use 1–64 letters, digits, '-' or '_' for the pair name.",
                    ));
                }
                let spec = pair(item.as_table().ok_or_else(invalid)?)
                    .map_err(|e| io::Error::other(format!("{name}: {e}")))?;
                settings.pairs.insert(name.to_owned(), spec);
            }
        }
        accounts.insert(account, settings);
    }
    Ok(accounts)
}
