//! Generated edits, faults, stops and kills while the shipped daemon downloads, driven by Tear.

use crate::settled::{Files, MINE, Model, Remote, Settled, mine};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use std::{fs, io, thread};
use sync_client::Command;
use sync_lab::{ACCOUNT, Daemon, Fault, Lab, Library};
use tear_host::{
    Choice, CoverRequirement, ErasedTest, Failure, Host, HostCtx, Hosts, Sent, Test, TestInfo,
    World, expect_eq, g,
};

const PAIR: &str = "films";
const PLACES: [&str; 3] = ["", "Show", "Show/Extras"];
const NAMES: [&str; 3] = ["a.mkv", "b.mkv", "c.mkv"];
/// Two sizes fit in one block of the stand-in, so a hold does not stop them.
const SIZES: [u64; 4] = [0, 900, 100_000, 200_000];
const BLOCK: usize = 16 * 1024;
/// More than all files together, so held files never delay the others.
const AT_ONCE: usize = 12;
/// Other files wait behind these.
const FEW: usize = 2;
/// The run decides when the daemon looks at put.io.
const EVERY: Duration = Duration::from_secs(3600);
const STEPS: u32 = 16;
const POLL: Duration = Duration::from_millis(3);
const AGAIN: Duration = Duration::from_millis(400);
/// The longest time without a request from a daemon that still has to bring files.
const STALL: Duration = Duration::from_secs(9);

/// For one step. Tear ends a step a second later, without a reason.
fn limit() -> Duration {
    let tear = std::env::var("TEAR_CALL_TIMEOUT_MS").ok();
    let tear = tear.and_then(|text| text.parse().ok()).unwrap_or(10_000);
    Duration::from_millis(tear).saturating_sub(Duration::from_secs(1))
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
enum Break {
    LostReply,
    CutReply,
    Unavailable,
    Blocked,
    Limited,
    ShortListing,
}

impl Break {
    /// Whether a transfer with this fault ends at once, also while files are held.
    fn refuses(self) -> bool {
        !matches!(self, Self::CutReply | Self::ShortListing)
    }

    fn fault(self) -> Fault {
        match self {
            Self::LostReply => Fault::LostReply,
            Self::CutReply => Fault::CutReply,
            Self::Unavailable => Fault::Unavailable,
            Self::Blocked => Fault::Blocked,
            Self::Limited => Fault::Limited(1),
            Self::ShortListing => Fault::ShortListing,
        }
    }
}

/// What happens while the daemon looks at put.io and downloads.
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
enum During {
    /// Kill the daemon, and maybe delete a file before it starts again.
    Kill {
        delete: Option<usize>,
    },
    Stop,
    Write {
        item: usize,
    },
    Delete {
        item: usize,
    },
}

/// The moment when something happens during a look.
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
enum When {
    /// After this many requests.
    Requests(usize),
    /// While the bytes of a large file are on their way. If there is none, this file gets a new
    /// version first.
    Transfer(usize),
    /// Once the folder changes where such a file arrives.
    Publish(usize),
}

/// Requests are counted from the start of the look.
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
struct Look {
    /// Keep every file above one block unfinished.
    hold: bool,
    fault: Option<(usize, Break)>,
    /// Let the daemon recover from the fault by itself. Otherwise the user asks for a retry.
    patient: bool,
    during: Option<(When, During)>,
}

impl Look {
    fn aim(&self) -> Option<usize> {
        match self.during {
            Some((When::Transfer(item) | When::Publish(item), _)) => Some(item),
            _ => None,
        }
    }
}

const PLAIN: Look = Look {
    hold: false,
    fault: None,
    patient: false,
    during: None,
};

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
enum Edit {
    SameSize,
    Longer,
    /// Save a new file under the old name, as many programs do.
    Replace,
}

/// Items are picked by position, so a shrunk run still names something real.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[rustfmt::skip]
enum Step {
    Add { place: usize, name: usize, size: usize },
    NewVersion { item: usize, size: usize },
    Remove { item: usize },
    RemoveFolder { place: usize },
    Write { place: usize, name: usize },
    Edit { item: usize, how: Edit },
    Delete { item: usize },
    DeleteFolder { place: usize },
    /// The next daemon downloads all files at once, or only a few.
    Kill { few: bool },
    Stop,
    Start(Look),
    /// Ask the daemon to look at put.io, or start it after a kill.
    Look(Look),
    Finish,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Seen {
    arrived: bool,
    updated: bool,
    kept: bool,
    deleted: bool,
    folder_deleted: bool,
    held: bool,
    faulted: bool,
    /// What happened while a transfer was open.
    hit: Option<Hit>,
    /// A kill came after an old version left and before the new one arrived.
    split: bool,
    /// A kill came when the new version just had its name.
    landed: bool,
    /// A version arrived that put.io had already removed.
    late: bool,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
enum Hit {
    Kill,
    Stop,
    Write,
    Delete,
}

#[derive(Debug, Serialize, Deserialize)]
enum Reply {
    Done,
    /// The step had nothing to act on.
    Skipped,
    /// The daemon did nothing, because Sync is stopped.
    Quiet,
    Looked(Seen),
}

fn broken(step: &str) -> impl Fn(io::Error) -> Failure {
    move |error| match error.kind() {
        io::ErrorKind::InvalidData => Failure::assert("user-bytes-are-kept", error.to_string()),
        _ => Failure::assert(step, error.to_string()),
    }
}

fn pick<T: Clone>(items: impl Iterator<Item = T>, at: usize) -> Option<T> {
    let items: Vec<_> = items.collect();
    items.get(at % items.len().max(1)).cloned()
}

fn marker(name: &str) -> bool {
    name.starts_with('~')
}

/// Every file below `root`. A file that moves away during the walk is skipped.
fn walk(root: &Path, private: bool) -> io::Result<Files> {
    let (mut found, mut pending) = (Files::new(), vec![root.to_owned()]);
    let gone = |error: &io::Error| error.kind() == io::ErrorKind::NotFound;
    while let Some(folder) = pending.pop() {
        let entries = match fs::read_dir(&folder) {
            Err(error) if gone(&error) => continue,
            entries => entries?,
        };
        for entry in entries {
            let entry = entry?;
            let hidden = entry.file_name().to_string_lossy().starts_with(".putio");
            if hidden && !private {
                continue;
            }
            let path = entry.path();
            match entry.file_type() {
                Err(error) if gone(&error) => continue,
                kind if kind.as_ref().is_ok_and(fs::FileType::is_dir) => pending.push(path),
                kind if kind.as_ref().is_ok_and(fs::FileType::is_file) => {
                    let bytes = match fs::read(&path) {
                        Err(error) if gone(&error) => continue,
                        bytes => bytes?,
                    };
                    let name = path.strip_prefix(root).map_err(io::Error::other)?;
                    found.insert(name.to_owned(), bytes);
                }
                kind => drop(kind?),
            }
        }
    }
    Ok(found)
}

struct App {
    daemon: Option<Daemon>,
    lab: Lab,
    remote: u64,
    local: PathBuf,
    /// Where files go that the user deletes. A move shows exactly which bytes left the folder.
    trash: PathBuf,
    model: Model,
    /// The files that this look brings.
    arriving: Files,
    /// Old versions that an interrupted update can put back.
    replaced: Files,
    /// Files that arrived in this look before the daemon answered.
    confirmed: BTreeSet<PathBuf>,
    /// Versions in the last listing that waited behind a file of the user. Sync can hold all their
    /// bytes already. Until it knows a newer listing, it may publish one without a request, although
    /// put.io no longer has it.
    offered: Remote,
    few: bool,
    stopped: bool,
    held: bool,
    /// The daemon has no unfinished work.
    rested: bool,
    /// Files whose bytes were requested since the daemon last started.
    started: BTreeSet<u64>,
    counter: usize,
    /// The requests since the start of the look.
    requested: usize,
    /// The request that ends without any bytes, counted the same way.
    failing: Option<usize>,
    deadline: Instant,
    marker: (PathBuf, u64),
    /// The IDs of all markers. The daemon can still ask for an old one.
    markers: BTreeSet<u64>,
}

/// The progress of one look.
struct Progress {
    settled: Settled,
    wanted: BTreeSet<u64>,
    sent: Vec<u64>,
    late: bool,
    /// A new version that was in its place when a kill came.
    landed: Option<(PathBuf, Option<Place>)>,
}

/// The inode and the time of its last rename, which a move away and back changes.
type Place = (u64, i64, i64);

fn place(path: &Path) -> Option<Place> {
    let found = fs::symlink_metadata(path).ok()?;
    Some((found.ino(), found.ctime(), found.ctime_nsec()))
}

fn stayed(local: &Path, path: &Path, before: Option<Place>) -> Result<(), Failure> {
    if place(&local.join(path)) != before {
        let text = format!("{} was in its place and left it", path.display());
        return Err(Failure::assert("arrived-files-stay", text));
    }
    Ok(())
}

#[test]
fn a_replacement_with_identical_bytes_did_not_stay() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let name = Path::new("film.mkv");
    let file = dir.path().join(name);
    fs::write(&file, b"film")?;
    let original = fs::File::open(&file)?;
    let before = place(&file).expect("the original file");
    let check = || stayed(dir.path(), name, Some(before));
    assert_eq!(check(), Ok(()));
    fs::remove_file(&file)?;
    fs::write(&file, b"film")?;
    assert_ne!(original.metadata()?.ino(), file.metadata()?.ino());
    assert_eq!(
        check().unwrap_err().name.as_deref(),
        Some("arrived-files-stay")
    );
    Ok(())
}

#[test]
fn a_file_moved_away_and_back_did_not_stay() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let name = Path::new("film.mkv");
    let file = dir.path().join(name);
    let away = dir.path().join("away");
    fs::write(&file, b"film")?;
    let original = fs::File::open(&file)?;
    let before = place(&file).expect("the original file");
    let ctime = |meta: &fs::Metadata| (meta.ctime(), meta.ctime_nsec());
    let initial = ctime(&original.metadata()?);
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        fs::rename(&file, &away)?;
        fs::rename(&away, &file)?;
        if ctime(&original.metadata()?) != initial {
            break;
        }
        assert!(Instant::now() < deadline, "rename did not change ctime");
        thread::sleep(POLL);
    }
    assert_eq!(original.metadata()?.ino(), file.metadata()?.ino());
    let failure = stayed(dir.path(), name, Some(before)).unwrap_err();
    assert_eq!(failure.name.as_deref(), Some("arrived-files-stay"));
    Ok(())
}

/// The file whose bytes this request asks for.
fn asked(line: &str) -> Option<u64> {
    let media = line.strip_prefix("GET https://s1.put.io/download/");
    let api = line.strip_prefix("GET /v2/files/");
    let id = match media {
        Some(rest) => rest.split(' ').next(),
        None => api?.split_once("/download").map(|(id, _)| id),
    };
    id?.parse().ok()
}

impl App {
    fn open() -> io::Result<Self> {
        let mut library = Library::new(19);
        let remote = library.folder(0, "Films");
        library.file(0, "Outside.mkv", 5);
        library.file(remote, "a.mkv", SIZES[1]);
        let show = library.folder(remote, "Show");
        library.file(show, "a.mkv", SIZES[1]);
        let extras = library.folder(show, "Extras");
        library.file(extras, "a.mkv", SIZES[2]);
        let program = std::env::current_exe()?.with_file_name("lab-daemon");
        let mut lab = Lab::new(program, library)?;
        lab.downloads = Some((AT_ONCE, EVERY));
        let (local, trash) = (lab.local(PAIR)?, lab.local("trash")?);
        let daemon = lab.headless(&lab.cloud.token())?;
        daemon.pair(PAIR, &local, remote)?;
        lab.cloud.set_page(3);
        Ok(Self {
            daemon: Some(daemon),
            lab,
            remote,
            local,
            trash,
            model: Model::default(),
            arriving: Files::new(),
            replaced: Files::new(),
            confirmed: BTreeSet::new(),
            offered: Remote::new(),
            few: false,
            stopped: false,
            held: false,
            rested: false,
            started: BTreeSet::new(),
            counter: 0,
            requested: 0,
            failing: None,
            deadline: Instant::now() + limit(),
            marker: Default::default(),
            markers: BTreeSet::new(),
        })
    }

    fn next(&mut self) -> usize {
        self.counter += 1;
        self.counter
    }

    fn listed(&self) -> io::Result<Remote> {
        self.lab.cloud.library(|library| {
            let items = library.items(self.remote);
            let folders: BTreeSet<_> = items.iter().filter(|i| i.folder).map(|i| i.id).collect();
            let tree = library.tree(self.remote).into_iter();
            let files = tree.filter(|(_, id)| !folders.contains(id));
            let files = files.map(|(path, id)| Ok((path, (id, library.bytes(id)?))));
            files.collect()
        })
    }

    /// The files on put.io without the marker.
    fn remote(&self) -> io::Result<Remote> {
        let mut files = self.listed()?;
        files.retain(|path, _| !path.to_str().is_some_and(marker));
        Ok(files)
    }

    fn edit_remote(&mut self, step: &Step) -> io::Result<Reply> {
        let (films, files) = (self.remote, self.remote()?);
        let chosen = |item| pick(files.iter(), item).map(|(path, (id, _))| (path.clone(), *id));
        let place = |library: &Library, place: usize| {
            let place = Path::new(PLACES[place]);
            library.tree(films).get(place).copied()
        };
        self.lab.cloud.library(|library| {
            match *step {
                Step::Add {
                    place: at,
                    name,
                    size,
                } => {
                    if files.contains_key(&Path::new(PLACES[at]).join(NAMES[name])) {
                        return Ok(Reply::Skipped);
                    }
                    let mut parent = films;
                    let mut path = PathBuf::new();
                    for part in Path::new(PLACES[at]) {
                        path.push(part);
                        let known = library.tree(films).get(&path).copied();
                        let part = part.to_string_lossy();
                        parent = known.unwrap_or_else(|| library.folder(parent, part));
                    }
                    library.file(parent, NAMES[name], SIZES[size]);
                }
                Step::NewVersion { item, size } => match chosen(item) {
                    Some((_, id)) => drop(library.overwrite(id, SIZES[size])?),
                    None => return Ok(Reply::Skipped),
                },
                Step::Remove { item } => match chosen(item) {
                    Some((_, id)) => library.remove(id)?,
                    None => return Ok(Reply::Skipped),
                },
                Step::RemoveFolder { place: at } => match place(library, at) {
                    Some(id) => library.remove(id)?,
                    None => return Ok(Reply::Skipped),
                },
                _ => return Ok(Reply::Skipped),
            }
            Ok(Reply::Done)
        })
    }

    /// Wait until the daemon saved that this file arrived. It publishes and saves in one step, so
    /// an answer after the file was seen shows that. Return what is there, and whether it is saved.
    fn saved(&mut self, path: &Path) -> io::Result<Option<(u64, bool)>> {
        let target = self.local.join(path);
        let inode = || match fs::symlink_metadata(&target) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            found => found.map(|found| Some(found.ino())),
        };
        let mut seen = inode()?;
        while self.daemon.is_some() && seen.is_some() {
            let answer = self.command(|| Command::Snapshot);
            answer.map_err(|error| io::Error::other(error.message))??;
            let now = inode()?;
            if now == seen {
                return Ok(seen.map(|inode| (inode, true)));
            }
            seen = now;
        }
        Ok(seen.map(|inode| (inode, false)))
    }

    /// What is at this path must hold every byte that the user saved there.
    fn intact(&self, path: &Path, found: &Files) -> io::Result<()> {
        let mut files = self.model.files.iter();
        let lost = files.find(|(at, bytes)| {
            at.starts_with(path) && mine(bytes) && found.get(*at) != Some(*bytes)
        });
        match lost {
            Some((path, _)) => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{path:?} lost the bytes of the user"),
            )),
            None => Ok(()),
        }
    }

    /// Move a file or folder out of the folder pair, and learn what it was.
    fn take(&mut self, path: &Path) -> io::Result<bool> {
        let Some((inode, saved)) = self.saved(path)? else {
            self.intact(path, &Files::new())?;
            return Ok(false);
        };
        let count = self.next();
        let trash = self.trash.join(count.to_string());
        match fs::rename(self.local.join(path), &trash) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
            moved => moved?,
        }
        if trash.is_file() {
            let bytes = fs::read(&trash)?;
            self.intact(path, &[(path.to_owned(), bytes.clone())].into())?;
            let saved = saved && fs::metadata(&trash)?.ino() == inode;
            let old = self.model.files.get(path).cloned();
            self.model.put(path, &bytes);
            self.model.files.remove(path);
            // The one exception: a kill can come before Sync saves that this version arrived. Then only
            // this version may come back.
            let saved = saved || self.confirmed.contains(path);
            if !saved && self.arriving.get(path) == Some(&bytes) {
                self.model.unsaved(path, bytes);
                self.replaced.extend(old.map(|old| (path.to_owned(), old)));
            }
        } else {
            let inside = walk(&trash, false)?.into_iter();
            let inside: Files = inside
                .map(|(name, bytes)| (path.join(name), bytes))
                .collect();
            self.intact(path, &inside)?;
            for (path, bytes) in &inside {
                self.model.put(path, bytes);
            }
            self.model.delete_folder(path);
        }
        Ok(true)
    }

    fn text(&mut self) -> Vec<u8> {
        let count = self.next();
        [MINE, format!("{count:06}").as_bytes()].concat()
    }

    /// Save a file of the user under this name, and never write over bytes that nobody looked at.
    fn write(&mut self, path: &Path) -> io::Result<()> {
        let text = self.text();
        let (new, target) = (self.trash.join("new"), self.local.join(path));
        fs::write(&new, &text)?;
        loop {
            self.take(path)?;
            fs::create_dir_all(target.parent().ok_or(io::ErrorKind::NotFound)?)?;
            match fs::hard_link(&new, &target) {
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => (),
                linked => break linked?,
            }
        }
        fs::remove_file(new)?;
        self.model.put(path, &text);
        Ok(())
    }

    fn edit_local(&mut self, step: &Step) -> io::Result<Reply> {
        let done = match *step {
            Step::Write { place, name } => {
                self.write(&Path::new(PLACES[place]).join(NAMES[name]))?;
                true
            }
            Step::Edit { item, how } => {
                let Some(path) = pick(self.model.files.keys().cloned(), item) else {
                    return Ok(Reply::Skipped);
                };
                let target = self.local.join(&path);
                let mut bytes = match fs::read(&target) {
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {
                        self.intact(&path, &Files::new())?;
                        return Ok(Reply::Skipped);
                    }
                    bytes => bytes?,
                };
                self.intact(&path, &[(path.clone(), bytes.clone())].into())?;
                self.model.put(&path, &bytes);
                let text = self.text();
                match how {
                    Edit::Replace => self.write(&path)?,
                    Edit::Longer => bytes.extend(b"longer"),
                    Edit::SameSize => (),
                }
                if !matches!(how, Edit::Replace) {
                    if bytes.len() < text.len() {
                        bytes.resize(text.len(), 0);
                    }
                    bytes[..text.len()].copy_from_slice(&text);
                    fs::write(target, &bytes)?;
                    self.model.put(&path, &bytes);
                }
                true
            }
            Step::Delete { item } => match pick(self.model.files.keys().cloned(), item) {
                Some(path) => self.take(&path)?,
                None => false,
            },
            Step::DeleteFolder { place } => self.take(Path::new(PLACES[place]))?,
            _ => false,
        };
        Ok(if done { Reply::Done } else { Reply::Skipped })
    }

    fn daemon(&self) -> Result<&Daemon, Failure> {
        let daemon = self.daemon.as_ref();
        daemon.ok_or_else(|| Failure::assert("daemon-runs", "The daemon is not running."))
    }

    /// Take the new requests. They only read put.io, and none asks for file bytes during a stop.
    fn requests(&mut self) -> Result<Vec<String>, Failure> {
        let lines = self.lab.cloud.take_requests();
        for line in &lines {
            let fails = self.failing == Some(self.requested);
            self.requested += 1;
            if !line.starts_with("GET ") && !line.starts_with("POST /v2/files/list/continue?") {
                return Err(Failure::assert("put-io-is-only-read", line));
            }
            if self.stopped && asked(line).is_some() {
                return Err(Failure::assert("stop-holds", line));
            }
            if line.starts_with("GET https://s1.put.io/") && !fails {
                self.started.extend(asked(line));
            }
        }
        Ok(lines)
    }

    /// Send one command. A daemon that just started may not listen yet.
    fn command(&mut self, command: impl Fn() -> Command) -> Result<io::Result<()>, Failure> {
        let deadline = self.deadline;
        loop {
            let result = self.daemon()?.call(command());
            let Err(error) = &result else {
                return Ok(Ok(()));
            };
            let starting = matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
            );
            if !starting || Instant::now() > deadline {
                return Ok(result.map(drop));
            }
            let running = self.daemon.as_mut().map(Daemon::check_running);
            running.transpose().map_err(broken("daemon-runs"))?;
            thread::sleep(POLL);
        }
    }

    /// Wait until put.io answers nothing any more.
    fn hush(&mut self) -> Result<(), Failure> {
        self.lab.cloud.release();
        self.held = false;
        let (mut idle, deadline) = (0, self.deadline);
        while idle < 4 {
            if self.lab.cloud.open() > 0 {
                idle = 0;
            } else {
                idle += 1;
            }
            if Instant::now() > deadline {
                return Err(Failure::assert("transfers-end", "A transfer continues."));
            }
            thread::sleep(POLL);
        }
        self.started.clear();
        self.offered.clear();
        self.rested = false;
        Ok(())
    }

    fn launch(&mut self) -> Result<(), Failure> {
        self.started.clear();
        let daemon = self.lab.signing_in(&self.lab.cloud.token());
        self.daemon = Some(daemon.map_err(broken("daemon-restarts"))?);
        Ok(())
    }

    fn kill(&mut self) -> Result<(), Failure> {
        if let Some(daemon) = self.daemon.take() {
            daemon.kill().map_err(broken("daemon-ends"))?;
        }
        self.hush()
    }

    fn stop(&mut self) -> Result<(), Failure> {
        let stopped = self.command(|| Command::Stop)?;
        stopped.map_err(broken("stop-answers"))?;
        // Each answer gives the main loop a turn, which ends the workers.
        for _ in 0..3 {
            let answer = self.command(|| Command::Snapshot)?;
            answer.map_err(broken("status-answers"))?;
        }
        let before = self.files()?;
        self.hush()?;
        self.requests()?;
        self.started.clear();
        self.stopped = true;
        self.quiet(&before)
    }

    fn files(&self) -> Result<Files, Failure> {
        walk(&self.local, false).map_err(broken("local-readable"))
    }

    /// Nothing may happen, so only time can show it.
    fn quiet(&mut self, before: &Files) -> Result<(), Failure> {
        for _ in 0..6 {
            let answer = self.command(|| Command::Snapshot)?;
            answer.map_err(broken("status-answers"))?;
            self.requests()?;
            thread::sleep(Duration::from_millis(10));
        }
        let after = self.files()?;
        self.keeps_mine(&after)?;
        let mut paths = before.keys().chain(after.keys());
        match paths.find(|path| before.get(*path) != after.get(*path)) {
            Some(path) => Err(Failure::assert("stop-holds", format!("{path:?} changed"))),
            None => Ok(()),
        }
    }

    fn retry() -> Command {
        Command::Retry {
            account: ACCOUNT,
            name: PAIR.into(),
        }
    }

    /// Whether every file of the user has its bytes, or a copy of them that Sync keeps.
    fn keeps_mine(&self, found: &Files) -> Result<(), Failure> {
        let files = self.model.files.iter();
        let lost = files.filter(|(path, bytes)| mine(bytes) && found.get(*path) != Some(*bytes));
        let lost: Vec<_> = lost.collect();
        if lost.is_empty() {
            return Ok(());
        }
        let mut saved: Vec<Vec<u8>> = Vec::new();
        for root in [&self.local, &self.lab.profile()] {
            saved.extend(
                walk(root, true)
                    .map_err(broken("local-readable"))?
                    .into_values(),
            );
        }
        match lost.iter().find(|(_, bytes)| !saved.contains(bytes)) {
            Some((path, _)) => Err(Failure::assert("user-bytes-are-kept", format!("{path:?}"))),
            None => Ok(()),
        }
    }

    /// Every file is as it was, or as it must be in the end.
    fn check_files(&self, found: &Files, settled: &Settled) -> Result<(), Failure> {
        self.keeps_mine(found)?;
        for (path, bytes) in found {
            let expected = [&self.model.files, &settled.model.files];
            if marker(&path.to_string_lossy())
                || expected.iter().any(|files| files.get(path) == Some(bytes))
            {
                continue;
            }
            let text = format!("{path:?} has {} bytes", bytes.len());
            let name = match settled.model.files.get(path) {
                None => "deleted-files-stay-deleted",
                Some(_) => "files-are-exact",
            };
            return Err(Failure::assert(name, text));
        }
        Ok(())
    }

    /// What is still missing, or nothing when the folder is as expected.
    fn missing(&self, found: &Files, settled: &Settled) -> Option<String> {
        let (marker, _) = &self.marker;
        if !found.contains_key(marker) {
            return Some("the newest file on put.io".into());
        }
        let ready = |(path, bytes): &(&PathBuf, &Vec<u8>)| {
            let started = || {
                let id = settled.arrives.get(*path);
                bytes.len() > BLOCK && id.is_some_and(|id| self.started.contains(id))
            };
            found.get(*path) == Some(bytes) || (self.held && started())
        };
        let missing = settled.model.files.iter().find(|file| !ready(file));
        missing.map(|(path, bytes)| format!("{path:?} with {} bytes", bytes.len()))
    }

    /// Put a new small file on put.io. Its name sorts last, so its arrival shows that the daemon
    /// saw this listing and decided about every other file.
    fn mark(&mut self) -> io::Result<()> {
        let name = format!("~{}", self.next());
        let old = std::mem::take(&mut self.marker);
        let films = self.remote;
        let id = self.lab.cloud.library(|library| {
            if old.1 != 0 {
                library.remove(old.1)?;
            }
            io::Result::Ok(library.file(films, &name, 5))
        })?;
        self.marker = (name.into(), id);
        self.markers.insert(id);
        Ok(())
    }

    fn expect(&mut self) -> Result<Settled, Failure> {
        let remote = self.remote().map_err(broken("lab-reads-put-io"))?;
        let settled = self.model.settle(&remote);
        let files = settled.model.files.iter();
        let arriving = files.filter(|(path, _)| settled.arrives.contains_key(*path));
        self.arriving = arriving
            .map(|(path, bytes)| (path.clone(), bytes.clone()))
            .collect();
        Ok(settled)
    }

    /// A deleted version that Sync could not save as arrived is requested again.
    fn comes_back(&mut self, id: u64, progress: &mut Progress) -> Result<(), Failure> {
        let remote = self.remote().map_err(broken("lab-reads-put-io"))?;
        let file = remote.iter().find(|(_, (other, _))| *other == id);
        if let Some((path, (_, bytes))) = file
            && self.model.may_return(path, bytes)
        {
            self.model.returns(path);
            progress.settled = self.expect()?;
            progress.wanted.insert(id);
        }
        Ok(())
    }

    /// Such a version is in the folder again, or the one before it.
    fn is_back(&mut self, found: &Files, progress: &mut Progress) -> Result<(), Failure> {
        for (path, bytes) in found {
            // Nothing may come back over a file of the user.
            if self.model.files.get(path).is_some_and(|here| mine(here)) {
                continue;
            }
            let old = self.replaced.get(path) == Some(bytes);
            let offered = self
                .offered
                .get(path)
                .is_some_and(|(_, offered)| offered == bytes);
            if old || offered || self.model.may_return(path, bytes) {
                progress.late |= offered;
                self.offered.remove(path);
                self.replaced.remove(path);
                self.model.put(path, bytes);
                progress.settled = self.expect()?;
                progress.wanted.extend(progress.settled.arrives.values());
            }
        }
        Ok(())
    }

    /// Check that the new requests ask only for files that arrive.
    fn check_requests(&mut self, progress: &mut Progress) -> Result<(), Failure> {
        for line in self.requests()? {
            let Some(id) = asked(&line) else { continue };
            self.comes_back(id, progress)?;
            if !self.markers.contains(&id) && !progress.wanted.contains(&id) {
                let text = format!("{line}, wanted {:?}", progress.wanted);
                return Err(Failure::assert("only-new-files-transfer", text));
            }
            if line.starts_with("GET https://") {
                progress.sent.push(id);
            }
        }
        Ok(())
    }

    fn watch(&mut self, progress: &mut Progress) -> Result<Files, Failure> {
        self.check_requests(progress)?;
        let found = self.files()?;
        let new = self.arriving.iter().filter(|(path, bytes)| {
            found.get(*path) == Some(*bytes) && !self.confirmed.contains(*path)
        });
        let new: Vec<_> = new.map(|(path, _)| path.clone()).collect();
        if !new.is_empty() {
            let answer = self.command(|| Command::Snapshot)?;
            answer.map_err(broken("status-answers"))?;
            self.confirmed.extend(new);
        }
        self.is_back(&found, progress)?;
        if found.contains_key(&self.marker.0) {
            self.offered.clear();
        }
        self.check_files(&found, &progress.settled)?;
        Ok(found)
    }

    /// Make sure that a large file arrives in the next look, if any file can.
    fn bring(&mut self, item: usize) -> io::Result<()> {
        let remote = self.remote()?;
        let arrives = self.model.settle(&remote).arrives;
        let large = |(path, (_, bytes)): (&PathBuf, &(u64, Vec<u8>))| {
            arrives.contains_key(path) && bytes.len() > BLOCK
        };
        if remote.iter().any(large) {
            return Ok(());
        }
        let open = remote.iter().filter(|(path, _)| self.model.accepts(path));
        if let Some(id) = pick(open.map(|(_, (id, _))| *id), item) {
            let size = SIZES[SIZES.len() - 1];
            self.lab
                .cloud
                .library(|library| library.overwrite(id, size))?;
        }
        Ok(())
    }

    /// The files whose bytes are on their way.
    fn open_transfers(&self, found: &Files, settled: &Settled) -> Vec<PathBuf> {
        let arrives = settled.arrives.iter().filter(|(path, id)| {
            let bytes = settled.model.files.get(*path);
            let large = bytes.is_some_and(|bytes| bytes.len() > BLOCK);
            large && self.started.contains(id) && found.get(*path) != bytes
        });
        arrives.map(|(path, _)| path.clone()).collect()
    }

    /// Let the transfers go on, and return as soon as something changes at this path.
    fn await_publish(&mut self, path: &Path) {
        let target = self.local.join(path);
        let inode = || fs::symlink_metadata(&target).ok().map(|found| found.ino());
        let (before, deadline) = (inode(), Instant::now() + AGAIN);
        self.lab.cloud.release();
        self.held = false;
        while inode() == before && Instant::now() < deadline {
            std::hint::spin_loop();
        }
    }

    /// Return what happened, and whether it was a kill in the middle of an update.
    fn interrupt(
        &mut self,
        during: During,
        open: &[PathBuf],
        progress: &mut Progress,
    ) -> Result<(Option<Hit>, bool), Failure> {
        let all: Vec<_> = progress.settled.model.files.keys().cloned().collect();
        let old = open
            .iter()
            .filter(|path| self.model.files.contains_key(*path));
        let old: Vec<_> = old.cloned().collect();
        // A file that is here, best one that gets a new version now.
        let here = if old.is_empty() {
            all.iter()
                .filter(|path| self.local.join(path).exists())
                .cloned()
                .collect()
        } else {
            old.clone()
        };
        let mut split = false;
        if !matches!(during, During::Kill { .. }) {
            // Only a look after this one shows what the daemon makes of it.
            self.mark().map_err(broken("remote-edit"))?;
        }
        let hit = match during {
            During::Kill { delete } => {
                self.kill()?;
                // These came before anything that the user does now.
                self.check_requests(progress)?;
                split = old.iter().any(|path| !self.local.join(path).exists());
                let files = &progress.settled.model.files;
                for path in open {
                    let file = self.local.join(path);
                    if fs::read(&file).is_ok_and(|bytes| files.get(path) == Some(&bytes)) {
                        progress.landed = Some((path.clone(), place(&file)));
                    }
                }
                self.mark().map_err(broken("remote-edit"))?;
                self.lab.cloud.take_unused();
                if let Some(path) = delete.and_then(|item| pick(here.into_iter(), item)) {
                    self.take(&path).map_err(broken("local-edit"))?;
                    progress.landed.take_if(|(landed, _)| *landed == path);
                }
                self.launch()?;
                Some(Hit::Kill)
            }
            During::Stop => {
                self.stop()?;
                self.stopped = false;
                let started = self.command(|| Command::Start)?;
                started.map_err(broken("start-answers"))?;
                Some(Hit::Stop)
            }
            During::Write { item } => match pick(
                if open.is_empty() { &all } else { open }.iter().cloned(),
                item,
            ) {
                Some(path) => {
                    self.write(&path).map_err(broken("local-edit"))?;
                    Some(Hit::Write)
                }
                None => None,
            },
            During::Delete { item } => match pick(here.into_iter(), item) {
                Some(path) => {
                    let gone = self.take(&path).map_err(broken("local-edit"))?;
                    gone.then_some(Hit::Delete)
                }
                None => None,
            },
        };
        progress.settled = self.expect()?;
        progress.wanted.extend(progress.settled.arrives.values());
        Ok((hit.filter(|_| !open.is_empty()), split))
    }

    /// Let the daemon look at put.io, and wait until the folder is as the history demands.
    fn look(&mut self, look: Look, start: bool) -> Result<Seen, Failure> {
        let aimed = look.aim().is_some();
        // Held files would fill the few places, and the others could not arrive.
        let hold = look.hold && !self.few;
        if self.held && (!hold || aimed) {
            // Running transfers end only after the daemon knows which of them are out of date.
            self.look(
                Look {
                    hold: true,
                    ..PLAIN
                },
                false,
            )?;
        }
        self.mark().map_err(broken("remote-edit"))?;
        self.requests()?;
        self.requested = 0;
        self.failing = look
            .fault
            .filter(|(_, kind)| kind.refuses())
            .map(|(skip, _)| skip);
        self.confirmed.clear();
        let remote = self.remote().map_err(broken("lab-reads-put-io"))?;
        self.offered.retain(|path, (id, _)| {
            let listed = remote.get(path).is_some_and(|(other, _)| other == id);
            !listed && !self.model.files.contains_key(path)
        });
        let settled = self.expect()?;
        let mut seen = Seen {
            arrived: !settled.arrives.is_empty(),
            updated: settled.updated,
            kept: settled.kept,
            deleted: settled.deleted,
            folder_deleted: settled.folder_deleted,
            held: hold && !settled.arrives.is_empty(),
            faulted: false,
            hit: None,
            split: false,
            landed: false,
            late: false,
        };
        let mut progress = Progress {
            wanted: settled.arrives.values().copied().collect(),
            settled,
            sent: Vec::new(),
            late: false,
            landed: None,
        };
        let clean = self.rested && look.fault.is_none() && look.during.is_none();
        if let Some((skip, fault)) = look.fault {
            self.lab.cloud.fail(skip, fault.fault());
        }
        self.held = hold || aimed;
        if self.held {
            self.lab.cloud.hold();
        } else {
            self.lab.cloud.release();
        }
        if self.daemon.is_none() {
            self.launch()?;
        } else {
            let command = || if start { Command::Start } else { Self::retry() };
            self.command(command)?.map_err(broken("look-answers"))?;
        }
        let (mut during, mut fault) = (look.during, look.fault);
        let deadline = self.deadline;
        let mut ask = None;
        let mut active = (self.requested, Instant::now());
        loop {
            let found = self.watch(&mut progress)?;
            if active.0 != self.requested {
                active = (self.requested, Instant::now());
            }
            let missing = self.missing(&found, &progress.settled);
            let mut open = self.open_transfers(&found, &progress.settled);
            let due = |when: &When| match when {
                When::Requests(count) => self.requested >= *count,
                When::Transfer(_) | When::Publish(_) => !open.is_empty(),
            };
            if let Some((when, what)) = during.take_if(|(at, _)| due(at) || missing.is_none()) {
                if matches!(when, When::Publish(_)) {
                    open.truncate(1);
                    open.iter().for_each(|path| self.await_publish(path));
                }
                (seen.hit, seen.split) = self.interrupt(what, &open, &mut progress)?;
                if self.held && !hold {
                    self.lab.cloud.release();
                    self.held = false;
                }
                if matches!(what, During::Write { .. } | During::Delete { .. }) {
                    ask = Some(Instant::now());
                }
                continue;
            }
            if let Some((_, kind)) = fault.take_if(|(skip, _)| self.requested > *skip) {
                seen.faulted = true;
                // A blocked file waits for more than a minute.
                if !look.patient || kind == Break::Blocked {
                    ask = Some(Instant::now());
                }
            }
            if missing.is_none() {
                break;
            }
            if ask.is_some_and(|at| at <= Instant::now()) {
                // The first one can come before the daemon notices the problem.
                let _ = self.command(Self::retry)?;
                ask = Some(Instant::now() + AGAIN);
            }
            if Instant::now() > deadline || active.1.elapsed() > STALL {
                let status = self.daemon()?.call(Command::Snapshot);
                let warning = status.map(|status| status.warning);
                let text = format!("{} is missing, {warning:?}", missing.unwrap_or_default());
                return Err(Failure::assert("sync-settles", text));
            }
            thread::sleep(POLL);
        }
        // The main loop records a file before it answers.
        let answer = self.command(|| Command::Snapshot)?;
        answer.map_err(broken("status-answers"))?;
        self.arriving.clear();
        self.confirmed.clear();
        self.lab.cloud.take_unused();
        let unexpected = self.lab.cloud.take_unexpected();
        expect_eq!("known-requests", unexpected, Vec::<String>::new());
        let found = self.watch(&mut progress)?;
        if let Some((path, before)) = &progress.landed {
            seen.landed = true;
            stayed(&self.local, path, *before)?;
        }
        progress.sent.sort_unstable();
        let total = progress.sent.len();
        progress.sent.dedup();
        if clean && progress.sent.len() != total {
            let text = format!("{total} requests for {:?}", progress.sent);
            return Err(Failure::assert("files-transfer-once", text));
        }
        for path in progress.settled.arrives.keys() {
            if let Some(bytes) = found.get(path)
                && progress.settled.model.files.get(path) == Some(bytes)
            {
                self.model.put(path, bytes);
            }
        }
        seen.late = progress.late;
        self.rested = !self.held;
        self.offered = self.remote().map_err(broken("lab-reads-put-io"))?;
        let model = &self.model;
        self.offered.retain(|path, (_, bytes)| {
            model.files.get(path).is_some_and(|here| mine(here)) && !model.arrived(path, bytes)
        });
        Ok(seen)
    }

    fn act(&mut self, step: &Step) -> Result<Reply, Failure> {
        self.deadline = Instant::now() + limit();
        let looks = match step {
            Step::Look(look) => (!self.stopped).then_some(look),
            Step::Start(look) => (self.stopped && self.daemon.is_some()).then_some(look),
            _ => None,
        };
        if let Some(item) = looks.and_then(Look::aim) {
            self.bring(item).map_err(broken("remote-edit"))?;
        }
        let local = self.files()?;
        let before = self.listed().map_err(broken("lab-reads-put-io"))?;
        let reply = match step {
            Step::Look(look) if !self.stopped => Reply::Looked(self.look(*look, false)?),
            Step::Start(look) if self.stopped && self.daemon.is_some() => {
                self.stopped = false;
                Reply::Looked(self.look(*look, true)?)
            }
            Step::Look(_) => {
                if self.daemon.is_none() {
                    self.launch()?;
                }
                // Refused or not, it must not end the stop.
                let _ = self.command(Self::retry)?;
                self.quiet(&local)?;
                Reply::Quiet
            }
            Step::Kill { few } if self.daemon.is_some() => {
                self.kill()?;
                self.few = *few;
                self.lab.downloads = Some((if *few { FEW } else { AT_ONCE }, EVERY));
                Reply::Done
            }
            Step::Stop if self.daemon.is_some() && !self.stopped => {
                self.stop()?;
                Reply::Done
            }
            Step::Kill { .. } | Step::Stop | Step::Start(_) => Reply::Skipped,
            Step::Finish => {
                self.finish(&local)?;
                Reply::Done
            }
            Step::Write { .. }
            | Step::Edit { .. }
            | Step::Delete { .. }
            | Step::DeleteFolder { .. } => self.edit_local(step).map_err(broken("local-edit"))?,
            _ => return self.edit_remote(step).map_err(broken("remote-edit")),
        };
        self.requests()?;
        let mut after = self.listed().map_err(broken("lab-reads-put-io"))?;
        let mut before = before;
        for files in [&mut before, &mut after] {
            files.retain(|path, _| !path.to_str().is_some_and(marker));
        }
        if before != after {
            let text = "Something changed the files on put.io.";
            return Err(Failure::assert("put-io-is-unchanged", text));
        }
        Ok(reply)
    }

    /// Without faults the folder settles. Nothing arrives in one more look, so any transfer fails it.
    fn finish(&mut self, local: &Files) -> Result<(), Failure> {
        if self.stopped {
            if self.daemon.is_none() {
                self.launch()?;
            }
            self.quiet(local)?;
            self.stopped = false;
            self.look(PLAIN, true)?;
        } else {
            self.look(PLAIN, false)?;
        }
        self.look(PLAIN, false)?;
        Ok(())
    }
}

struct LabHost;

impl Host for LabHost {
    type App = App;
    type Action = Step;
    type Reply = Reply;
    type Snap = Value;

    fn open(&self, _: &HostCtx) -> Result<App, Failure> {
        let mut app = App::open().map_err(broken("lab-starts"))?;
        app.look(PLAIN, false)?;
        Ok(app)
    }

    fn act(&self, app: &mut App, step: Step, _: &HostCtx) -> Result<Reply, Failure> {
        let result = app.act(&step);
        if result.is_err() {
            app.lab.cloud.take_unexpected();
        }
        result
    }

    fn observe(&self, app: &App, _: &HostCtx) -> Option<Value> {
        let files = app.remote().ok()?;
        Some(json!({"remote": files.keys().collect::<Vec<_>>(), "stopped": app.stopped}))
    }

    fn close(&self, app: App, _: &HostCtx) {
        app.lab.cloud.take_unexpected();
    }
}

/// What the choices need to know. It depends only on the earlier steps.
#[derive(Default, Serialize)]
struct State {
    steps: u32,
    stopped: bool,
    dead: bool,
    finished: bool,
    #[serde(skip)]
    reply: Option<Reply>,
}

struct Downloads;

pub fn test() -> Box<dyn ErasedTest> {
    Box::new(Downloads)
}

impl Test for Downloads {
    type State = State;
    type Action = Step;

    fn info(&self) -> TestInfo {
        let cover = |(label, min_percent): (&str, f64)| CoverRequirement {
            label: label.into(),
            min_percent,
        };
        TestInfo {
            id: "downloads".into(),
            description: Some("Downloads follow put.io and never harm local files".into()),
            max_steps: Some(STEPS),
            bug: None,
            services: None,
            hosts: vec!["lab".into()],
            concurrency: None,
            allow_pending: None,
            processes: None,
            cover: Some(
                [
                    ("a file arrived", 50.0),
                    ("a new version arrived", 10.0),
                    ("a file of the user stayed", 10.0),
                    ("a deleted file stayed away", 10.0),
                    ("a deleted folder stayed away", 3.0),
                    ("transfers were held", 10.0),
                    ("a request failed", 30.0),
                    ("a stop held", 10.0),
                    ("a kill during a transfer", 5.0),
                    ("a stop during a transfer", 5.0),
                    ("a write during a transfer", 5.0),
                    ("a delete during a transfer", 5.0),
                ]
                .map(cover)
                .into(),
            ),
        }
    }

    fn hosts(&self) -> Hosts {
        Hosts::new().host("lab", LabHost)
    }

    fn state(&self) -> State {
        State::default()
    }

    #[rustfmt::skip]
    fn choices(&self, w: &World<'_, State>) -> Vec<Choice<Step>> {
        if w.state.finished {
            return vec![];
        }
        if w.state.steps + 1 >= STEPS {
            return vec![Choice::exact(Step::Finish)];
        }
        let at = || g::int(0, 8);
        let name = || g::int(0, NAMES.len() as i64 - 1);
        let place = || g::int(0, PLACES.len() as i64 - 1);
        let folder = || g::int(1, PLACES.len() as i64 - 1);
        let size = || g::int(0, SIZES.len() as i64 - 1);
        let step = |tag: &'static str, fields: Vec<(&'static str, _)>| {
            Choice::generated(tag, g::object([(tag, g::object(fields))]))
        };
        let look = || {
            let kinds = ["LostReply", "CutReply", "Unavailable", "Blocked", "Limited", "ShortListing"];
            let item = |tag: &'static str| g::object([(tag, g::object([("item", at())]))]);
            let when = g::one_of([
                g::object([("Requests", g::int(0, 20))]),
                g::object([("Transfer", at())]),
                g::object([("Publish", at())]),
            ]);
            let during = [g::object([("Kill", g::object([("delete", g::option(at()))]))]), g::constant("Stop"), item("Write"), item("Delete")];
            vec![
                ("hold", g::boolean()),
                ("fault", g::option(g::tuple([g::int(0, 16), g::element(kinds)]))),
                ("patient", g::boolean()),
                ("during", g::option(g::tuple([when, g::one_of(during)]))),
            ]
        };
        let mut choices = vec![
            step("Add", vec![("place", place()), ("name", name()), ("size", size())]).weight(6),
            step("NewVersion", vec![("item", at()), ("size", size())]).weight(5),
            step("Remove", vec![("item", at())]).weight(2),
            step("RemoveFolder", vec![("place", folder())]).weight(1),
            step("Write", vec![("place", place()), ("name", name())]).weight(2),
            step("Edit", vec![("item", at()), ("how", g::element(["SameSize", "Longer", "Replace"]))]).weight(3),
            step("Delete", vec![("item", at())]).weight(4),
            step("DeleteFolder", vec![("place", folder())]).weight(2),
            step("Look", look()).weight(if w.state.stopped && !w.state.dead { 3 } else { 9 }),
        ];
        if !w.state.dead {
            choices.push(step("Kill", vec![("few", g::boolean())]).weight(2));
            if w.state.stopped {
                choices.push(step("Start", look()).weight(5));
            } else {
                choices.push(Choice::exact(Step::Stop).weight(3));
            }
        }
        choices
    }

    fn act(&self, w: &mut World<'_, State>, step: Step) -> Result<(), Failure> {
        w.state.steps += 1;
        match step {
            Step::Kill { .. } => w.state.dead = true,
            Step::Look(_) => w.state.dead = false,
            Step::Stop if !w.state.dead => w.state.stopped = true,
            Step::Start(_) if !w.state.dead => w.state.stopped = false,
            Step::Finish => w.state.finished = true,
            _ => (),
        }
        w.send("lab", step);
        Ok(())
    }

    fn reply(&self, w: &mut World<'_, State>, _: &Sent, reply: Value) -> Result<(), Failure> {
        let reply = serde_json::from_value(reply)
            .map_err(|error| Failure::assert("reply-decodes", error.to_string()))?;
        w.state.reply = Some(reply);
        Ok(())
    }

    fn check(&self, w: &World<'_, State>) -> Result<(), Failure> {
        let labels = match &w.state.reply {
            Some(Reply::Looked(seen)) => vec![
                (seen.arrived, "a file arrived"),
                (seen.updated, "a new version arrived"),
                (seen.kept, "a file of the user stayed"),
                (seen.deleted, "a deleted file stayed away"),
                (seen.folder_deleted, "a deleted folder stayed away"),
                (seen.held, "transfers were held"),
                (seen.faulted, "a request failed"),
                (
                    matches!(seen.hit, Some(Hit::Kill)),
                    "a kill during a transfer",
                ),
                (
                    matches!(seen.hit, Some(Hit::Stop)),
                    "a stop during a transfer",
                ),
                (
                    matches!(seen.hit, Some(Hit::Write)),
                    "a write during a transfer",
                ),
                (
                    matches!(seen.hit, Some(Hit::Delete)),
                    "a delete during a transfer",
                ),
                (seen.split, "a kill inside an update"),
                (seen.landed, "a kill right after a file got its name"),
                (seen.late, "a removed version arrived late"),
            ],
            Some(Reply::Quiet) => vec![(true, "a stop held")],
            Some(Reply::Skipped) => vec![(true, "skipped")],
            _ => vec![],
        };
        for (_, label) in labels.into_iter().filter(|(seen, _)| *seen) {
            w.collect(label);
        }
        Ok(())
    }
}
