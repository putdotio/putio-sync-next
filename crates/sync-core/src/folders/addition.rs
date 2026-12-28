//! One new download-only folder pair: its settings, what it would do, and why it is refused.

use super::catalog::Below;
use super::plan::{PairHistory, PlanItem, Poll, Request};
use super::tally::linked_here;
use super::{Catalog, FileId, Filters, Preview, Reason, Root, Settings, accounts};
use crate::filenames::{Directory, key};
use crate::planner::{Action, Baseline, Side};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io;
use std::path::{Component, Path, PathBuf};
use unicode_normalization::{UnicodeNormalization, char::is_combining_mark};

/// Why a folder pair cannot be added.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Forbidden {
    Path,
    WholeDrive,
    /// The path has characters that the settings cannot store.
    Characters,
    NotFolder(PathBuf),
    NotWritable(PathBuf),
    Profile,
    /// The other pair of this name.
    LocalOverlap(String),
    RemoteOverlap(String),
    OtherAccount,
    Waiting(PathBuf, &'static str),
    Contents(String),
    /// Downloads to a drive with this format fail.
    Drive(&'static str),
    /// This link or special file is in the local folder.
    Link(PathBuf),
    /// This folder below the local folder was the root of a pair.
    Nested(PathBuf),
    /// This private folder came with a copy of a paired folder.
    Copied(PathBuf),
    /// Another pair has a problem.
    OtherPair(String, String),
    /// Sync knows the files of this folder under the name of another pair.
    NameTaken(String),
    SettingsChanged,
    /// No pair has the first name. The others exist.
    NoPair(String, Vec<String>),
}

/// Keeps the text and the kind of the error, and the folder pair that it is about.
#[derive(Debug)]
struct Reasoned(Forbidden, io::Error, Option<String>);

impl std::fmt::Display for Reasoned {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.1.fmt(f)
    }
}

impl std::error::Error for Reasoned {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.1)
    }
}

/// Give an error its reason, unless it has one.
pub(crate) fn forbid(reason: Forbidden, error: io::Error) -> io::Error {
    if forbidden(&error).is_some() {
        return error;
    }
    io::Error::new(error.kind(), Reasoned(reason, error, None))
}

/// Put the name of a folder pair before an error.
pub fn named(name: &str, error: &io::Error) -> io::Error {
    let text = io::Error::new(error.kind(), format!("{name}: {error}"));
    match forbidden(error) {
        Some(reason) => about(name, reason.clone(), text),
        None => text,
    }
}

/// Give an error its reason and its folder pair.
pub(crate) fn about(name: &str, reason: Forbidden, error: io::Error) -> io::Error {
    let kind = error.kind();
    io::Error::new(kind, Reasoned(reason, error, Some(name.to_owned())))
}

/// The folder pair that this refusal is about, if it is known.
pub fn refused_pair(error: &io::Error) -> Option<&str> {
    let refused = error.get_ref()?.downcast_ref::<Reasoned>()?;
    refused.2.as_deref()
}

pub fn forbidden(error: &io::Error) -> Option<&Forbidden> {
    let refused = error.get_ref()?.downcast_ref::<Reasoned>()?;
    Some(&refused.0)
}

/// The reason in the error of a folder that cannot become the root of a new pair.
pub(super) fn unusable(path: &Path, error: io::Error) -> io::Error {
    if let Some(advice) = super::advice(&error, path) {
        return forbid(Forbidden::Contents(advice), error);
    }
    let path = path.to_owned();
    let reason = match error.kind() {
        io::ErrorKind::NotADirectory => Forbidden::NotFolder(path),
        io::ErrorKind::PermissionDenied | io::ErrorKind::ReadOnlyFilesystem => {
            Forbidden::NotWritable(path)
        }
        _ => Forbidden::Contents(error.to_string()),
    };
    forbid(reason, error)
}

/// The marker and the identity of a local folder that Sync used before.
pub(crate) fn known(local: &Path, profile: &Path) -> io::Result<Option<(String, Vec<u8>, File)>> {
    let (root, dir) = match Root::inspect(local, profile, None) {
        Err(error) if super::is_waiting(&error) => return Err(error),
        Err(_) => return Ok(None),
        Ok(found) => found,
    };
    let key = root.key().ok();
    Ok(root.marker.zip(key).map(|(marker, key)| (marker, key, dir)))
}

/// Follow the links in a path that the user typed. The end of the path can be missing.
pub fn place(path: &Path) -> io::Result<PathBuf> {
    super::door::open(path, place_now)
}

fn place_now(path: &Path) -> io::Result<PathBuf> {
    let invalid = |reason| forbid(reason, io::Error::other("Choose another folder path."));
    let usable = |path: &Path| {
        path.to_str()
            .is_some_and(|text| !text.chars().any(char::is_control))
    };
    if !path.is_absolute() || path.components().any(|part| part == Component::ParentDir) {
        return Err(invalid(Forbidden::Path));
    }
    if !usable(path) {
        return Err(invalid(Forbidden::Characters));
    }
    let mut missing = Vec::new();
    for above in path.ancestors() {
        match fs::symlink_metadata(above) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                missing.extend(above.file_name());
            }
            Err(error) => return Err(unusable(above, error)),
            Ok(_) => {
                let mut found = above
                    .canonicalize()
                    .map_err(|error| forbid(Forbidden::NotFolder(above.to_owned()), error))?;
                if !found.is_dir() {
                    let error = io::ErrorKind::NotADirectory.into();
                    return Err(unusable(above, error));
                }
                found.extend(missing.iter().rev());
                return match found.parent() {
                    None => Err(invalid(Forbidden::WholeDrive)),
                    Some(_) if !usable(&found) => Err(invalid(Forbidden::Characters)),
                    Some(_) => Ok(found),
                };
            }
        }
    }
    Err(invalid(Forbidden::Path))
}

/// The folder itself, or the closest one above it that exists.
pub(crate) fn nearest(local: &Path) -> io::Result<File> {
    for folder in local.ancestors() {
        match super::door::open(folder, |folder| File::open(folder)) {
            Err(error) if super::is_waiting(&error) => return Err(error),
            Err(_) => (),
            found => return found,
        }
    }
    Err(io::ErrorKind::NotFound.into())
}

/// Refuse a drive that cannot hold unfinished downloads: its file numbers change, or it has no
/// rename that keeps an existing file.
pub(crate) fn check_drive(dir: &File) -> io::Result<()> {
    let found = rustix::fs::fstatfs(dir)?;
    #[cfg(target_os = "macos")]
    let format = {
        let name = found.f_fstypename.map(|c| c.cast_unsigned());
        match name.split(|c| *c == 0).next() {
            Some(b"exfat") => "ExFAT",
            Some(b"msdos") => "FAT",
            _ => return Ok(()),
        }
    };
    #[cfg(target_os = "linux")]
    let format = match found.f_type {
        0x2011_bab0 => "ExFAT",
        0x4d44 => "FAT",
        _ => return Ok(()),
    };
    let error = io::Error::other(format!(
        "Sync cannot download to this drive yet, because its format is {format}. Choose a folder on another drive."
    ));
    Err(forbid(Forbidden::Drive(format), error))
}

/// A readable name for the settings that is not in `taken`.
pub(crate) fn pair_name(folder: &str, id: u64, taken: &BTreeSet<String>) -> String {
    let mut name = String::new();
    for c in folder.nfkd() {
        if c.is_ascii_alphanumeric() || c == '_' {
            name.push(c);
        } else if !is_combining_mark(c) && !matches!(c, '\'' | '’') && !name.ends_with('-') {
            name.push('-');
        }
    }
    name.truncate(56);
    let name = match name.trim_matches('-') {
        "" if id == FileId::ROOT.get() => "putio".into(),
        "" => format!("folder-{id}"),
        name => name.to_owned(),
    };
    let taken = |name: &str| {
        let mut names = taken.iter();
        names.any(|other| other.eq_ignore_ascii_case(name))
    };
    let later = (2_u32..).map(|n| format!("{name}-{n}"));
    let mut names = std::iter::once(name.clone()).chain(later);
    names.find(|name| !taken(name)).unwrap_or(name)
}

/// Add the pair after everything else, so that no other byte of the settings changes.
pub(crate) fn with_pair(text: &str, account: u64, name: &str, local: &str, remote: u64) -> String {
    let local = local.replace('\\', r"\\").replace('"', "\\\"");
    let end = if text.ends_with('\n') { "" } else { "\n" };
    format!(
        "{text}{end}\n[folders.{account}.pairs.{name}]\nlocal = \"{local}\"\nremote = {remote}\nmode = \"download\"\n"
    )
}

/// Cut one pair out. Comments above and below it stay.
pub(crate) fn without_pair(text: &str, account: u64, name: &str) -> io::Result<String> {
    let by_hand = || {
        io::Error::other(format!(
            "Remove {name} from config.toml in a text editor, then preview the change."
        ))
    };
    let (_, _, doc) = crate::limit::parse(text)?;
    let table = doc
        .get("folders")
        .and_then(|item| item.get(account.to_string()))
        .and_then(|item| item.get("pairs"))
        .and_then(|item| item.get(name))
        .and_then(toml_edit::Item::as_table)
        .ok_or_else(by_hand)?;
    let header = table.span().ok_or_else(by_hand)?;
    let values = table.iter().filter_map(|(_, item)| item.span());
    let last = values.map(|span| span.end).fold(header.end, usize::max);
    let end = text[last..]
        .find('\n')
        .map_or(text.len(), |at| last + at + 1);
    let (above, below) = (&text[..header.start], &text[end..]);
    let above = match above.strip_suffix('\n') {
        Some(rest) if rest.ends_with('\n') && (below.is_empty() || below.starts_with('\n')) => rest,
        _ => above,
    };
    let next = format!("{above}{below}");
    let mut expected = accounts(doc.as_table())?;
    if let Some(settings) = expected.get_mut(&account) {
        settings.pairs.remove(name);
    }
    let mut found = accounts(
        crate::limit::parse(&next)
            .map_err(|_| by_hand())?
            .2
            .as_table(),
    )?;
    for accounts in [&mut expected, &mut found] {
        accounts.retain(|_, settings| *settings != Settings::default());
    }
    if found != expected {
        return Err(by_hand());
    }
    Ok(next)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Amount {
    pub files: u64,
    pub bytes: u64,
}

impl Amount {
    fn add(&mut self, bytes: u64) {
        self.files += 1;
        self.bytes = self.bytes.saturating_add(bytes);
    }
}

/// Why a file does not arrive.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Skipped {
    Conflict,
    Name,
    NoChecksum,
    Deleted,
    CancelledUpdate,
    Excluded,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Totals {
    pub total: Amount,
    pub present: Amount,
    pub download: Amount,
    pub skipped: BTreeMap<Skipped, u64>,
}

impl Preview {
    /// Compare the folders of a new pair as its first plan will do.
    pub(crate) fn poll<'h>(
        &self,
        profile: &Path,
        request: Request<'_>,
        load: impl Fn(Directory, &[u8]) -> io::Result<Baseline>,
        history: impl FnOnce(&Directory, &[u8]) -> io::Result<PairHistory<'h>>,
    ) -> io::Result<Poll> {
        let name = request.name;
        let incomplete = || io::Error::other("Folder changed. Preview again.");
        let account = self.account();
        let binding = self.bindings.0.get(&account).and_then(|m| m.get(name));
        let binding = binding.ok_or_else(incomplete)?;
        let local = &self.settings.pairs[name].local;
        // A folder that does not exist yet compares as an empty one.
        let empty = profile.join("preview.empty");
        if binding.root.is_new() && !empty.exists() {
            fs::create_dir(&empty)?;
        }
        let inspect = || {
            let (mut root, dir) = Root::expect(local, profile)?;
            if !binding.root.matches(&root) {
                return Err(incomplete());
            }
            root.marker.get_or_insert_with(|| "new".into());
            Ok((root, dir.map_or_else(|| File::open(&empty), Ok)?))
        };
        let poll = self
            .settings
            .poll(&self.catalog, request, inspect, None, load, history);
        if binding.root.is_new() {
            fs::remove_dir(&empty)?;
        }
        poll
    }

    pub(crate) fn totals(&self, name: &str, poll: &Poll) -> io::Result<Totals> {
        let pair = &self.settings.pairs[name];
        let filters = Filters::new(&self.settings.exclude, &pair.exclude)?;
        let items = poll.items.iter();
        let actions: BTreeMap<_, _> = items
            .filter_map(|item| Some((item.remote?, item.action)))
            .collect();
        let restorable: BTreeMap<_, _> = poll
            .restorable
            .iter()
            .filter_map(|item| Some((item.remote?, item.action)))
            .collect();
        let moving = poll.moves.ready.iter();
        let moving: BTreeMap<_, _> = moving.map(|next| (next.id, next.file)).collect();
        let listed = self
            .catalog
            .below(pair.remote, pair.remote, true, &filters)?;
        let linked = poll.moves.kept.iter();
        let linked = linked.filter(|kept| kept.reason == Reason::Linked);
        let linked: BTreeSet<_> = linked.filter_map(|kept| kept.remote).collect();
        let own = poll
            .items
            .iter()
            .filter_map(|item| Some((item.remote?, item)));
        let own: BTreeMap<_, _> = own.collect();
        let has_links = |id| {
            own.get(&id)
                .is_some_and(|item| linked_here(poll, &self.catalog, item, id))
        };
        // Whether the file here had the listed version when it arrived.
        let is_listed = |item: &Below<'_>| {
            let own = poll.tracked.get(&item.id).map(|own| own.file);
            let own = own.or_else(|| Some(poll.away.get(&item.id)?.file));
            own.is_some_and(|file| Some(file.content.version) == item.node.version)
        };
        let places = poll.moves.ready.iter();
        let places = places.map(|next| (next.folder.as_path(), key(&next.mapping.local)));
        let places: BTreeSet<_> = places.collect();
        // A file that moves first takes the name of a new folder.
        let loses_name = |item: &PlanItem| {
            let mut above = item.path.ancestors().skip(1);
            above.any(|path| {
                let name = path.file_name().and_then(|name| name.to_str());
                let place = path.parent().zip(name.map(key));
                place.is_some_and(|place| places.contains(&place))
            })
        };
        let mut totals = Totals::default();
        for item in listed.iter().filter(|item| !item.node.directory) {
            let size = item.node.version.map_or(0, |version| version.size);
            totals.total.add(size);
            let blocked = || {
                let mut above = self.catalog.folders_above(pair.remote, item.id);
                above.find_map(|(id, _)| match actions.get(&id)? {
                    Action::Matched | Action::Download => None,
                    Action::Blocked(_) => Some(Skipped::Name),
                    _ => Some(Skipped::Conflict),
                })
            };
            let reason = match actions.get(&item.id) {
                _ if item.excluded => Some(Skipped::Excluded),
                _ if restorable.get(&item.id) == Some(&Action::CancelledUpdate) => {
                    Some(Skipped::CancelledUpdate)
                }
                _ if restorable.contains_key(&item.id) => Some(Skipped::Deleted),
                Some(Action::Unlisted) => Some(Skipped::NoChecksum),
                Some(Action::Download)
                    if !places.is_empty()
                        && own.get(&item.id).is_some_and(|item| loses_name(item)) =>
                {
                    Some(Skipped::Name)
                }
                Some(Action::Download) => {
                    totals.download.add(size);
                    continue;
                }
                // The user moved the file, so nothing arrives.
                _ if poll.away.contains_key(&item.id) => {
                    (!is_listed(item)).then_some(Skipped::Conflict)
                }
                // The user deleted the old version, and this one is new.
                Some(Action::ReviewMissing(Side::Local)) => {
                    totals.download.add(size);
                    continue;
                }
                Some(Action::Checking | Action::Matched | Action::RenameLocal) => None,
                // The folder of this file has a new name.
                _ if let Some(file) = moving.get(&item.id) => {
                    if Some(file.content.version) != item.node.version {
                        totals.download.add(size);
                        continue;
                    }
                    None
                }
                Some(Action::FolderName | Action::Blocked(_)) => Some(Skipped::Name),
                // The file is here, perhaps under its old name.
                _ if is_listed(item) && (linked.contains(&item.id) || has_links(item.id)) => None,
                Some(_) => Some(Skipped::Conflict),
                None => blocked(),
            };
            match reason {
                Some(reason) => *totals.skipped.entry(reason).or_default() += 1,
                None => totals.present.add(size),
            }
        }
        Ok(totals)
    }

    /// Whether this pair gets a new local folder.
    pub(crate) fn creates(&self, name: &str) -> bool {
        let pairs = self.bindings.0.get(&self.account());
        pairs
            .and_then(|pairs| pairs.get(name))
            .is_some_and(|binding| binding.root.is_new())
    }
}

/// Free bytes on the drive of this folder.
pub(crate) fn free(dir: &File) -> io::Result<u64> {
    let volume = rustix::fs::fstatvfs(dir)?;
    Ok(volume.f_bavail.saturating_mul(volume.f_frsize))
}

/// The remote folder's own name.
pub(crate) fn folder_name(catalog: &Catalog, id: u64) -> io::Result<String> {
    let path = &catalog.directory(id)?.path;
    let name = path.file_name().and_then(|name| name.to_str());
    Ok(name.unwrap_or_default().to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pair_name_is_readable_valid_and_unique() {
        let mut taken = BTreeSet::new();
        for (folder, id, expected) in [
            ("Movies", 1, "Movies"),
            ("movies", 2, "movies-2"),
            ("TV Shows (HD)", 3, "TV-Shows-HD"),
            ("Séries d’été", 4, "Series-dete"),
            ("映画", 5, "folder-5"),
            ("", 0, "putio"),
        ] {
            let name = pair_name(folder, id, &taken);
            assert_eq!(name, expected);
            let text = with_pair("download_limit_kib = 1\n", 7, &name, "/a", id);
            let doc = crate::limit::parse(&text).unwrap().2;
            assert_eq!(
                accounts(doc.as_table()).unwrap()[&7].pairs[&name].remote,
                id
            );
            taken.insert(name);
        }
        assert!(pair_name(&"x".repeat(300), 1, &taken).len() <= 64);
    }

    #[test]
    fn adding_and_removing_a_pair_keeps_every_other_byte() -> io::Result<()> {
        let first = "# Mine\r\ndownload_limit_kib = 5   # slow\n\n# Films\n[folders.7.pairs.films]\nlocal = '/f'\nremote = 1\nmode = 'download' # all\n\n# The end\n";
        for text in [first, first.trim_end(), "download_limit_kib = 1"] {
            let added = with_pair(text, 7, "TV", "/a \"b\"\\c", 9);
            assert!(added.starts_with(text));
            let doc = crate::limit::parse(&added)?.2;
            let pair = &accounts(doc.as_table())?[&7].pairs["TV"];
            assert_eq!((pair.local.to_str(), pair.remote), (Some("/a \"b\"\\c"), 9));
            assert_eq!(without_pair(&added, 7, "TV")?.trim_end(), text.trim_end());
        }
        let added = with_pair(first, 7, "TV", "/t", 9);
        let cut = without_pair(&added, 7, "films")?;
        for kept in [
            "# Mine\r\n",
            "# slow",
            "# Films\n",
            "# The end\n",
            "pairs.TV]",
        ] {
            assert!(cut.contains(kept), "{kept}: {cut}");
        }
        assert!(!cut.contains("pairs.films") && !cut.contains("'/f'"));
        assert!(without_pair(first, 7, "TV").is_err());
        assert!(without_pair(first, 8, "films").is_err());
        Ok(())
    }

    #[test]
    fn a_typed_path_loses_its_links_and_may_end_in_missing_folders() -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let base = temp.path().canonicalize()?;
        fs::create_dir(base.join("real"))?;
        fs::write(base.join("file"), "")?;
        std::os::unix::fs::symlink(base.join("real"), base.join("link"))?;
        std::os::unix::fs::symlink(base.join("gone"), base.join("dangling"))?;
        assert_eq!(place(&base.join("link/a/b"))?, base.join("real/a/b"));
        assert_eq!(place(&base.join("real/"))?, base.join("real"));
        for (path, reason) in [
            (PathBuf::from("Movies"), Forbidden::Path),
            (base.join("../x"), Forbidden::Path),
            (base.join("a\nb"), Forbidden::Characters),
            ("/".into(), Forbidden::WholeDrive),
            (base.join("file"), Forbidden::NotFolder(base.join("file"))),
            (
                base.join("file/a"),
                Forbidden::NotFolder(base.join("file/a")),
            ),
            (
                base.join("dangling/a"),
                Forbidden::NotFolder(base.join("dangling")),
            ),
        ] {
            assert_eq!(
                forbidden(&place(&path).unwrap_err()),
                Some(&reason),
                "{path:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn a_reason_survives_a_name_and_keeps_the_text() {
        let error = forbid(Forbidden::Profile, io::ErrorKind::PermissionDenied.into());
        let text = error.to_string();
        let error = named("films", &forbid(Forbidden::Contents(String::new()), error));
        assert_eq!(forbidden(&error), Some(&Forbidden::Profile));
        assert_eq!(error.to_string(), format!("films: {text}"));
    }
}
