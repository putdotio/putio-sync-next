//! Proves with one put.io account that the daemon downloads, is interrupted and resumes.
//! Everything it changes on put.io is inside one folder that it creates and deletes.

mod remote;

use crate::library::Content;
use crate::{Daemon, during, host, launch, pair};
use putio_sdk::{File, FileId};
use remote::{LONG_LOOKS, LOOKS, Remote, Trouble};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs::{self, OpenOptions, Permissions};
use std::io::{self, Write};
use std::net::SocketAddr;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::panic::{self, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use sync_client::{Command, Snapshot};
use sync_daemon::Schedule;

/// Every run directory and every item on put.io starts with this.
pub const PREFIX: &str = "sync-live-";
/// Files at once and the time between checks, as in the shipped program.
pub const SCHEDULE: (usize, Duration) = (Schedule::SHIPPED.at_once, Schedule::SHIPPED.every);
const PAIR: &str = "live";
const RECORD: &str = "folder.json";
const LOG: &str = "daemon.log";
/// The daemon logs this before the reason when its connection for changes ends.
const UNHEARD: &str = "No messages about changes on put.io: ";
const SMALL: u64 = 64 * 1024;
/// The new version of the small file has another size.
const REPLACED: u64 = 96 * 1024;
/// How long the daemon must stay quiet after it followed a rename or a move.
const QUIET: Duration = Duration::from_secs(2);
const CLEANUP: Duration = Duration::from_secs(300);
/// How long an interruption can wait for the answer that names the new folder.
const CREATE: Duration = Duration::from_secs(120);
/// The daemon may pass a tenth of a second of bytes ahead of its speed limit.
const AHEAD: Duration = Duration::from_millis(250);

/// How a run ended.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum End {
    Passed,
    Failed,
    /// Nothing was changed on put.io.
    NotRun,
}

/// What a printed line is about.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Step {
    Start,
    CreateFolder,
    Upload,
    Uploaded,
    /// The daemon is dead and holds part of a file.
    Killed,
    /// The daemon is stopped and holds part of a file.
    Stopped,
    Resumed,
    Replace,
    /// put.io lists the new version.
    Replaced,
    Rename,
    /// put.io lists the new name.
    Renamed,
    Move,
    /// put.io lists the file in its new folder.
    Moved,
    /// A file is in the folder, and its bytes are not compared yet.
    Arrived,
    Checked,
    /// The run pauses before the last upload.
    Quiet,
    /// The run waits for the new file without sending a command.
    Unasked,
    /// The run saw a nonempty private file while waiting for arrival.
    Receiving,
    /// One file of the run goes to the Trash.
    Trash,
    Delete,
    Deleted,
    Problem,
    Summary,
    End,
}

/// Prints one line at a time.
pub type Say<'a> = dyn FnMut(Step, &str) + 'a;

/// Which put.io to use, and how much to transfer.
pub struct Live {
    /// The commit of the daemon, for the summary.
    pub revision: String,
    /// The `lab-daemon` executable.
    pub program: PathBuf,
    /// Address and certificate of a stand-in. `None` is put.io itself.
    pub stand_in: Option<(SocketAddr, Vec<u8>)>,
    /// Bytes in the file whose download is killed.
    pub killed: u64,
    /// Bytes in the file whose download is stopped.
    pub stopped: u64,
    /// Download speed limit of the daemon.
    pub kib: u32,
    /// Time for the daemon to download the new version of the small file, and to follow each other change.
    pub update: Duration,
    /// How long to watch for disconnects without changing anything on put.io.
    pub quiet: Duration,
    /// Report bounded daemon timings relative to the last upload.
    pub timeline: bool,
    /// Time for everything except the cleanup.
    pub limit: Duration,
    /// Set this to end the run early. It still cleans up.
    pub stop: Arc<AtomicBool>,
}

/// What the run knows about its folder.
#[derive(Clone, Copy, Deserialize, Serialize)]
enum Folder {
    /// put.io was never asked, or refused.
    None,
    /// put.io was asked, and the answer is not known.
    Unknown,
    Id(u64),
}

/// The one folder a run may delete.
#[derive(Deserialize, Serialize)]
struct Record {
    name: String,
    account: u64,
    folder: Folder,
}

impl Record {
    fn save(&self, home: &Path) -> io::Result<()> {
        let staged = home.join("folder.new");
        let mut file = fs::File::create(&staged)?;
        file.write_all(&serde_json::to_vec(self)?)?;
        file.sync_all()?;
        fs::rename(staged, home.join(RECORD))?;
        fs::File::open(home)?.sync_all()
    }

    fn load(home: &Path) -> io::Result<Self> {
        let record: Self = serde_json::from_slice(&fs::read(home.join(RECORD))?)?;
        if !record.name.starts_with(PREFIX) || matches!(record.folder, Folder::Id(0)) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(record)
    }

    /// The folder of the run, if `name` can belong only to this run. An overwrite deletes what has
    /// the same name, and can do so in the root folder when this folder is gone.
    fn owns(&self, name: &str) -> Option<FileId> {
        let rest = name.strip_prefix(&self.name)?.strip_prefix('-')?;
        match self.folder {
            Folder::Id(id) if id != 0 && self.name.len() > PREFIX.len() && !rest.is_empty() => {
                self.name.starts_with(PREFIX).then(|| FileId::new(id))
            }
            _ => None,
        }
    }
}

/// What the run does to a file that Sync downloaded, as a user does on put.io.
#[derive(Clone, Copy)]
enum Change {
    Rename,
    Move,
}

struct Sample {
    /// Its path in the folder of the run and in the local folder.
    name: String,
    content: Content,
    sha256: [u8; 32],
}

/// The unfinished copy of a file in the private profile.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Part {
    inode: u64,
    size: u64,
}

/// Keep each observed file open so a replacement cannot reuse its inode.
#[derive(Default)]
struct Observed(BTreeMap<(u64, u64), (fs::File, Duration)>);

impl Observed {
    fn record(&mut self, file: fs::File, start: Instant) -> io::Result<bool> {
        let meta = file.metadata()?;
        if meta.len() > 0
            && let std::collections::btree_map::Entry::Vacant(entry) =
                self.0.entry((meta.dev(), meta.ino()))
        {
            entry.insert((file, start.elapsed()));
            return Ok(true);
        }
        Ok(false)
    }

    fn first(&self, file: &fs::Metadata) -> Option<f64> {
        self.0
            .get(&(file.dev(), file.ino()))
            .map(|(_, elapsed)| elapsed.as_secs_f64())
    }
}

/// Requires new bytes behind the saved ones, sooner than the speed limit lets a daemon fetch the
/// saved ones again.
struct Proof {
    saved: Part,
    /// The least time to fetch the saved bytes again.
    again: Duration,
    /// The daemon had not asked for any byte at this time.
    since: Instant,
    grew: Option<Duration>,
}

impl Proof {
    fn new(saved: Part, kib: u32) -> Self {
        let rate = f64::from(kib) * 1024.0;
        Self {
            saved,
            again: Duration::from_secs_f64(saved.size as f64 / rate).saturating_sub(AHEAD),
            since: Instant::now(),
            grew: None,
        }
    }

    /// The daemon still had nothing to download when it was asked at `now`.
    fn idle(&mut self, now: Instant) {
        self.since = now;
    }

    /// Judge the unfinished file as it was just before `now`.
    fn see(&mut self, part: Option<Part>, now: Instant) -> io::Result<()> {
        let lost = |part: Part| part.inode != self.saved.inode || part.size < self.saved.size;
        if part.is_some_and(lost) {
            return Err(fault(
                "The daemon threw away the saved bytes and started over.",
            ));
        }
        if self.grew.is_some() {
            return Ok(());
        }
        let time = now.saturating_duration_since(self.since);
        if time >= self.again {
            return Err(fault(format!(
                "No new bytes within {:.1} s, so nothing proves that the daemon resumed.",
                self.again.as_secs_f64()
            )));
        }
        if part.is_some_and(|part| part.size > self.saved.size) {
            self.grew = Some(time);
        }
        Ok(())
    }
}

fn fault(text: impl Into<String>) -> io::Error {
    io::Error::other(text.into())
}

fn random() -> io::Result<u64> {
    let mut bytes = [0; 8];
    getrandom::fill(&mut bytes).map_err(|_| fault("Cannot get random bytes."))?;
    Ok(u64::from_le_bytes(bytes))
}

fn digest(content: &Content) -> [u8; 32] {
    let (mut hash, mut offset, mut buf) = (Sha256::new(), 0, [0; 8192]);
    loop {
        let count = content.read_at(offset, &mut buf);
        if count == 0 {
            return hash.finalize().into();
        }
        hash.update(&buf[..count]);
        offset += count as u64;
    }
}

fn mib(bytes: u64) -> String {
    format!("{:.2} MiB", bytes as f64 / f64::from(1 << 20))
}

impl Live {
    /// 16 MiB at 512 KiB/s, so a kill after 6 MiB leaves 12 seconds to tell a resumed download
    /// from one that starts over.
    pub fn new(program: PathBuf, revision: String) -> Self {
        Self {
            revision,
            program,
            stand_in: None,
            killed: 16 << 20,
            stopped: 12 << 20,
            kib: 512,
            update: Duration::from_secs(120),
            quiet: Duration::from_secs(180),
            timeline: false,
            limit: Duration::from_secs(900),
            stop: Arc::default(),
        }
    }

    fn connect(&self, token: &str) -> io::Result<Remote> {
        let client = match &self.stand_in {
            Some((address, certificate)) => host::client(*address, certificate)?,
            None => sync_daemon::client(),
        };
        let until = Instant::now() + self.limit;
        Remote::new(client, token, until, self.stop.clone())
    }

    /// Run the whole check with a private directory below `base`.
    pub fn run(&self, base: &Path, token: &str, say: &mut Say) -> End {
        let start = Instant::now();
        let begin = || {
            let mut remote = self.connect(token)?;
            let account = remote.account()?;
            let time = SystemTime::now().duration_since(UNIX_EPOCH);
            let name = format!(
                "{PREFIX}{}-{:016x}",
                time.unwrap_or_default().as_secs(),
                random()?
            );
            let home = tempfile::Builder::new()
                .prefix(PREFIX)
                .permissions(Permissions::from_mode(0o700))
                .tempdir_in(base)
                .map_err(|error| io::Error::from(error.kind()))?;
            let record = Record {
                name,
                account,
                folder: Folder::None,
            };
            record.save(home.path())?;
            io::Result::Ok((remote, home.keep(), record))
        };
        let (mut remote, home, record) = match begin() {
            Ok(ready) => ready,
            Err(error) => {
                say(Step::End, &format!("Not run. {error}"));
                return End::NotRun;
            }
        };
        let directory = home.file_name().unwrap_or_default().to_string_lossy();
        say(
            Step::Start,
            &format!("Private run directory in the temporary directory: {directory}"),
        );
        let mut run = Run {
            live: self,
            token,
            home: &home,
            remote: &mut remote,
            record,
            say,
            inner: None,
            samples: Vec::new(),
            summary: Vec::new(),
        };
        let daemon = match run.prepare() {
            Ok(daemon) => daemon,
            Err(error) => {
                let text = format!("Not run. {error} The run directory {directory} is kept.");
                say(Step::End, &text);
                return End::NotRun;
            }
        };
        let journey = panic::catch_unwind(AssertUnwindSafe(|| run.journey(daemon)))
            .unwrap_or_else(|_| Err(fault("The check itself crashed.")));
        let (record, summary) = (run.record, run.summary);
        if let Err(error) = &journey {
            say(Step::Problem, &format!("Failed: {error}"));
        }
        let cleanup = clean(&mut remote, &record, say).and_then(|()| match &journey {
            Ok(()) => remove(&home),
            Err(_) => Ok(()),
        });
        if let Err(error) = &cleanup {
            say(Step::Problem, &format!("Cleanup failed: {error}"));
        }
        let time = start.elapsed().as_secs();
        say(Step::Summary, "Summary:");
        say(Step::Summary, &format!("  Revision {}", self.revision));
        for line in &summary {
            say(Step::Summary, &format!("  {line}"));
        }
        if journey.is_ok() && cleanup.is_ok() {
            say(Step::End, &format!("Passed in {time} s."));
            return End::Passed;
        }
        say(
            Step::End,
            &format!("Failed after {time} s. The run directory {directory} is kept."),
        );
        End::Failed
    }

    /// Delete the folder that an interrupted run left behind.
    pub fn clean(&self, home: &Path, token: &str, say: &mut Say) -> End {
        let ours = home
            .file_name()
            .is_some_and(|name| name.to_string_lossy().starts_with(PREFIX));
        let begin = || {
            let record = Record::load(home).ok().filter(|_| ours);
            let record = record.ok_or_else(|| fault("This is not a run directory."))?;
            let mut remote = self.connect(token)?;
            if remote.account()? != record.account {
                return Err(fault("The token belongs to another account than the run."));
            }
            Ok((remote, record))
        };
        let (mut remote, record) = match begin() {
            Ok(ready) => ready,
            Err(error) => {
                say(Step::End, &format!("Not run. {error}"));
                return End::NotRun;
            }
        };
        let done = clean(&mut remote, &record, say).and_then(|()| remove(home));
        match done {
            Ok(()) => {
                say(Step::End, "Passed. The run directory is removed.");
                End::Passed
            }
            Err(error) => {
                say(Step::End, &format!("Cleanup failed: {error}"));
                End::Failed
            }
        }
    }
}

fn remove(home: &Path) -> io::Result<()> {
    fs::remove_dir_all(home).map_err(|error| during("remove the run directory", error))
}

/// Require that the root folder holds exactly the folder of the run, and that this folder holds
/// exactly these items under their names.
fn holds(
    remote: &mut Remote,
    unique: &str,
    folder: FileId,
    expected: &[(FileId, &str, bool)],
) -> io::Result<()> {
    let root = remote.named(FileId::ROOT, unique)?;
    let ours = |file: &File| file.folder && file.id == folder && file.name == unique;
    if root.len() != 1 || !root.iter().all(ours) {
        return Err(fault("The root folder does not hold exactly this folder."));
    }
    let listed = remote.list(folder)?;
    for &(id, name, directory) in expected {
        let mut inside = listed.iter().filter(|file| file.name.starts_with(name));
        let same = |file: &File| {
            file.folder == directory
                && file.id == id
                && file.name == name
                && file.parent == Some(folder)
        };
        if !inside.next().is_some_and(same) || inside.next().is_some() {
            return Err(fault("The folder does not hold exactly this file."));
        }
    }
    Ok(())
}

/// The items in the folder of the run and in the folder inside it.
fn tree(remote: &mut Remote, folder: FileId, inner: Option<&File>) -> io::Result<Vec<File>> {
    let mut files = remote.list(folder)?;
    if let Some(inner) = inner {
        files.extend(remote.list(inner.id)?);
    }
    Ok(files)
}

/// Every listed file except the one with this ID.
fn others(files: &[File], id: FileId) -> BTreeMap<u64, File> {
    let files = files.iter().filter(|file| !file.folder && file.id != id);
    files.map(|file| (file.id.get(), file.clone())).collect()
}

/// Delete exactly the recorded folder, once, and confirm that it is gone. An interruption does
/// not end this.
fn clean(remote: &mut Remote, record: &Record, say: &mut Say) -> io::Result<()> {
    remote.until = Instant::now() + CLEANUP;
    remote.stop = None;
    let name = &record.name;
    let id = match record.folder {
        Folder::Id(id) => id,
        Folder::None => {
            say(Step::Checked, "The run created no folder on put.io.");
            return Ok(());
        }
        Folder::Unknown => {
            return Err(fault(format!(
                "The ID of the folder is unknown. Look for {name} in the root folder by hand."
            )));
        }
    };
    let by_hand = |why: &str| fault(format!("{why} Check by hand: folder {name}, ID {id}."));
    let lost = |error: io::Error| by_hand(&error.to_string());
    if let Some(found) = remote.find(id).map_err(lost)? {
        if !found.folder || found.name != *name || found.parent != Some(FileId::ROOT) {
            return Err(by_hand(
                "The recorded ID is another item. Nothing was deleted.",
            ));
        }
        say(Step::Delete, &format!("Deleting folder {name}, ID {id}."));
        match remote.delete(id) {
            Ok(()) => (),
            Err(Trouble::Refused(why)) => return Err(by_hand(&why)),
            Err(Trouble::Unclear(why)) => say(
                Step::Problem,
                &format!("No clear answer to the delete: {why} Looking, without sending it again."),
            ),
        }
    }
    let gone = remote
        .look(LOOKS, |remote| {
            let left = remote.named(FileId::ROOT, name)?;
            Ok((!left.iter().any(|file| file.id.get() == id)).then_some(left))
        })
        .map_err(lost)?;
    let Some(left) = gone else {
        return Err(by_hand("The folder is still there."));
    };
    if let Some(stray) = left.first() {
        return Err(fault(format!(
            "An item of this run is in the root folder. Check by hand: {}, ID {}.",
            stray.name,
            stray.id.get()
        )));
    }
    say(
        Step::Deleted,
        "The folder is gone from put.io. It can still be in the Trash.",
    );
    Ok(())
}

struct Run<'a, 'b> {
    live: &'a Live,
    token: &'a str,
    home: &'a Path,
    remote: &'a mut Remote,
    record: Record,
    say: &'a mut Say<'b>,
    /// The folder inside the folder of the run.
    inner: Option<File>,
    samples: Vec<Sample>,
    summary: Vec<String>,
}

impl Run<'_, '_> {
    /// Everything that can fail on this computer before put.io changes.
    fn prepare(&self) -> io::Result<Daemon> {
        for name in ["p", "local"] {
            fs::create_dir(self.home.join(name))?;
            fs::set_permissions(self.home.join(name), Permissions::from_mode(0o700))?;
        }
        if let Some((_, certificate)) = &self.live.stand_in {
            fs::write(self.home.join("ca.der"), certificate)?;
        }
        let daemon = self.start()?;
        let current = self.call(&daemon, Command::Snapshot)?;
        if current.account != Some(self.record.account) {
            return Err(self.private("sign in", &fault(format!("{:?}", current.warning))));
        }
        let (revision, kib) = (current.revision, self.live.kib);
        self.call(&daemon, Command::SetLimit { revision, kib })?;
        Ok(daemon)
    }

    fn journey(&mut self, daemon: Daemon) -> io::Result<()> {
        let folder = self.create_folder()?;
        self.upload(folder, "killed.bin", self.live.killed)?;
        self.upload(folder, "small.bin", SMALL)?;
        let listed = self.listed(folder)?;

        let start = Instant::now();
        let local = self.home.canonicalize()?.join("local");
        pair(
            |command| self.call(&daemon, command),
            self.record.account,
            PAIR,
            &local,
            folder.get(),
        )?;
        self.part_of(0)?;
        daemon.kill()?;
        let part = self
            .part()?
            .ok_or_else(|| fault("The saved bytes are gone."))?;
        let size = self.live.killed;
        let text = format!("Killed the daemon at {} of {}.", mib(part.size), mib(size));
        (self.say)(Step::Killed, &text);
        let proof = Proof::new(part, self.live.kib);
        let mut daemon = self.start()?;
        if self.call(&daemon, Command::Snapshot)?.download_limit_kib != self.live.kib {
            return Err(fault("The daemon lost its speed limit."));
        }
        self.resumed(&daemon, 0, proof)?;
        self.compare(start)?;
        self.unchanged(folder, &listed)?;

        self.upload(folder, "stopped.bin", self.live.stopped)?;
        let start = Instant::now();
        self.call(
            &daemon,
            Command::Retry {
                account: self.record.account,
                name: PAIR.into(),
            },
        )?;
        self.part_of(2)?;
        self.call(&daemon, Command::Stop)?;
        let part = self.settled()?;
        let size = self.live.stopped;
        let text = format!("Stopped Sync at {} of {}.", mib(part.size), mib(size));
        (self.say)(Step::Stopped, &text);
        // put.io can take longer to list the checksum than the daemon needs for the file.
        let listed = self.listed(folder)?;
        let proof = Proof::new(part, self.live.kib);
        self.call(&daemon, Command::Start)?;
        self.resumed(&daemon, 2, proof)?;
        self.compare(start)?;
        self.unchanged(folder, &listed)?;

        let before = self.identities()?;
        let listed = self.replace(1, REPLACED, &listed)?;
        let start = Instant::now();
        self.call(
            &daemon,
            Command::Retry {
                account: self.record.account,
                name: PAIR.into(),
            },
        )?;
        self.updated(&daemon, 1)?;
        self.compare(start)?;
        let mut after = self.identities()?;
        after.insert(self.samples[1].name.clone(), before[&self.samples[1].name]);
        if after != before {
            return Err(fault("The daemon wrote another file again."));
        }
        let text = "Only the replaced file was written again. No second copy exists.";
        (self.say)(Step::Checked, text);
        self.unchanged(folder, &listed)?;

        let listed = self.changed(&daemon, folder, Change::Rename, &listed)?;
        self.create_inner(folder)?;
        self.changed(&daemon, folder, Change::Move, &listed)?;

        let quiet = Instant::now();
        let disconnects = self.stay_quiet(&mut daemon)?;
        self.notice(folder, disconnects, &daemon, quiet)?;
        let listed = self.listed(folder)?;
        daemon.kill()?;
        self.trash(3, &listed)
    }

    /// Why the daemon lost its connection for changes, in its own fixed words.
    fn unheard(&self) -> io::Result<Vec<String>> {
        let log = fs::read(self.home.join(LOG))?;
        let log = String::from_utf8_lossy(&log);
        let reasons = log.lines().filter_map(|line| {
            let (reason, _) = line.strip_prefix(UNHEARD)?.split_once(" Sync connects")?;
            Some(reason.to_owned())
        });
        Ok(reasons.collect())
    }

    fn stay_quiet(&mut self, daemon: &mut Daemon) -> io::Result<usize> {
        let time = self.live.quiet.as_secs();
        let text = format!("Changing nothing on put.io for {time} s.");
        let before = self.unheard()?;
        if let Some(reason) = before.last() {
            let note =
                format!("The connection for changes had ended before the quiet time: {reason}");
            (self.say)(Step::Checked, &note);
            self.summary.push(note);
        }
        (self.say)(Step::Quiet, &text);
        self.remote.sleep(self.live.quiet)?;
        daemon.check_running()?;
        let after = self.unheard()?;
        let text = match after.get(before.len()) {
            Some(reason) => {
                format!("The connection for changes ended in {time} quiet seconds: {reason}")
            }
            None if !before.is_empty() => "This run cannot tell if put.io answers pings.".into(),
            None => format!("The daemon logged no disconnect in {time} quiet seconds."),
        };
        (self.say)(Step::Checked, &text);
        self.summary.push(text);
        Ok(after.len())
    }

    /// Upload one file, and require that it arrives although nobody asks the daemon to look. The
    /// next check on schedule is later than `update`.
    fn notice(
        &mut self,
        folder: FileId,
        disconnects: usize,
        daemon: &Daemon,
        quiet: Instant,
    ) -> io::Result<()> {
        let sample = self.samples.len();
        let uploading = Instant::now();
        self.upload(folder, "noticed.bin", SMALL)?;
        let start = Instant::now();
        (self.say)(Step::Unasked, "Waiting for Sync, without a command.");
        let arrival = self.wait_for_file(sample, start);
        let log = self.unheard();
        if let Ok(reasons) = &log
            && let Some(reason) = reasons.get(disconnects)
        {
            let note = format!(
                "The daemon logged a disconnect after the quiet period: {reason} A reconnect can also trigger a check."
            );
            (self.say)(Step::Checked, &note);
            self.summary.push(note);
        }
        let arrived = arrival.as_ref().ok().map(|&(_, elapsed)| elapsed);
        let checked = arrival.and_then(|times| {
            log?;
            self.compare(start)?;
            Ok(times)
        });
        if self.live.timeline {
            let trace = crate::timeline::report(daemon, quiet, uploading, start, arrived);
            (self.say)(
                Step::Checked,
                &trace.unwrap_or_else(|_| "Timeline unavailable.".into()),
            );
        }
        let (staged, elapsed) = checked?;
        let first = match staged {
            Some(at) => format!("in private storage after {at:.3} s"),
            None => format!("at its final path after {elapsed:.3} s"),
        };
        let text = format!(
            "First saw bytes of the new file {first}. The new file arrived without a command after {elapsed:.3} s. The shortest regular interval between full checks is {} s.",
            SCHEDULE.1.as_secs()
        );
        (self.say)(Step::Checked, &text);
        self.summary.push(text);
        Ok(())
    }

    fn wait_for_file(&mut self, sample: usize, start: Instant) -> io::Result<(Option<f64>, f64)> {
        let path = self.home.join("local").join(&self.samples[sample].name);
        let mut seen = Observed::default();
        loop {
            match fs::metadata(&path) {
                Ok(file) => return Ok((seen.first(&file), start.elapsed().as_secs_f64())),
                Err(error) if error.kind() == io::ErrorKind::NotFound => (),
                Err(error) => return Err(error),
            }
            for entry in self.stages()? {
                let file = match fs::File::open(entry?.path()) {
                    Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                    file => file?,
                };
                if seen.record(file, start)? {
                    (self.say)(Step::Receiving, "Saw bytes in private storage.");
                }
            }
            if start.elapsed() >= self.live.update {
                return Err(fault(format!(
                    "Sync did not notice the new file within {} s.",
                    self.live.update.as_secs()
                )));
            }
            self.late()?;
            thread::sleep(Duration::from_millis(20));
        }
    }

    /// Delete one file of this run by its ID, as a user does, and say what put.io answers about it
    /// then.
    fn trash(&mut self, sample: usize, before: &[File]) -> io::Result<()> {
        let name = self.samples[sample].name.clone();
        let refuse = |why: &str| fault(format!("{why} {name} was not deleted."));
        let folder = self
            .record
            .owns(&name)
            .ok_or_else(|| refuse("The name or the folder is not of this run."))?;
        let file = before.iter().find(|file| file.name == name);
        let id = file.ok_or_else(|| refuse("The file is not listed."))?.id;
        (self.say)(Step::Trash, &format!("Deleting {name}."));
        holds(
            self.remote,
            &self.record.name,
            folder,
            &[(id, &name, false)],
        )
        .map_err(|error| refuse(&error.to_string()))?;
        match self.remote.delete(id.get()) {
            Ok(()) => (),
            Err(Trouble::Refused(why)) => return Err(fault(why)),
            Err(Trouble::Unclear(why)) => {
                let text = format!("No clear answer: {why} Looking, without sending it again.");
                (self.say)(Step::Problem, &text);
            }
        }
        let gone = self.remote.look(LOOKS, |remote| {
            Ok(remote.named(folder, &name)?.is_empty().then_some(()))
        })?;
        gone.ok_or_else(|| fault("put.io still lists the deleted file."))?;
        self.ask(id, folder, "deleted")
    }

    /// Say what put.io answers about the ID of a file that is no longer listed.
    fn ask(&mut self, id: FileId, folder: FileId, what: &str) -> io::Result<()> {
        let answer = self.remote.answer(id, folder)?;
        let text = format!("Asked for the ID of the {what} file, put.io answers: {answer}.");
        (self.say)(Step::Checked, &text);
        self.summary.push(text);
        Ok(())
    }

    /// Change the place of the first file on put.io, and require that Sync only moves its local
    /// file. Return the items as put.io lists them then.
    fn changed(
        &mut self,
        daemon: &Daemon,
        folder: FileId,
        change: Change,
        listed: &[File],
    ) -> io::Result<Vec<File>> {
        let mut expected = self.identities()?;
        let old = self.samples[0].name.clone();
        let saved = self.part()?;
        let listed = self.relocate(0, change, listed)?;
        let start = Instant::now();
        self.call(
            daemon,
            Command::Retry {
                account: self.record.account,
                name: PAIR.into(),
            },
        )?;
        let (word, done) = match change {
            Change::Rename => ("rename", "renamed"),
            Change::Move => ("move", "moved"),
        };
        self.followed(daemon, 0, &old, saved, word)?;
        self.compare(start)?;
        if let Some(identity) = expected.remove(&old) {
            expected.insert(self.samples[0].name.clone(), identity);
        }
        if self.identities()? != expected {
            return Err(fault(format!(
                "The daemon wrote a file again after the {word}."
            )));
        }
        let text = format!(
            "Sync {done} the same local file, received no bytes for it and wrote no other file."
        );
        (self.say)(Step::Checked, &text);
        self.summary.push(text);
        self.unchanged(folder, &listed)?;
        Ok(listed)
    }

    fn start(&self) -> io::Result<Daemon> {
        let log = OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.home.join(LOG))?;
        let stand_in = self.live.stand_in.as_ref();
        let route = stand_in.map_or(host::LIVE.into(), |(address, _)| address.to_string());
        launch(
            &self.live.program,
            self.home,
            &route,
            Some(SCHEDULE),
            None,
            Some((log, self.live.timeline)),
            &["--token-stdin"],
        )?
        .enter(self.token)
        .and_then(|daemon| daemon.ready_unless(crate::POLL, || self.remote.check().is_err()))
        .map_err(|error| self.private("start", &error))
    }

    /// Daemon messages can contain local paths, so they go only to the private log.
    fn private(&self, action: &str, error: &io::Error) -> io::Error {
        let log = OpenOptions::new().append(true).open(self.home.join(LOG));
        let _ = log.and_then(|mut log| writeln!(log, "Lab, {action}: {error}"));
        fault(format!(
            "The daemon did not {action}. See {LOG} in the run directory."
        ))
    }

    /// Send one command. The daemon can keep a client waiting, so give up when time is over.
    fn call(&self, daemon: &Daemon, command: Command) -> io::Result<Snapshot> {
        let name = match &command {
            Command::Snapshot => "report its state",
            Command::SetLimit { .. } => "set the speed limit",
            Command::Preview { .. } => "preview the folder pair",
            Command::Apply { .. } => "apply the folder pair",
            Command::Stop => "stop",
            Command::Start => "start again",
            _ => "look at put.io again",
        };
        let (sender, reply) = mpsc::channel();
        let profile = daemon.profile.clone();
        thread::spawn(move || sender.send(sync_client::call(&profile, command)).is_ok());
        loop {
            match reply.recv_timeout(Duration::from_millis(100)) {
                Ok(reply) => return reply.map_err(|error| self.private(name, &error)),
                Err(_) => self.remote.check()?,
            }
        }
    }

    fn create_folder(&mut self) -> io::Result<FileId> {
        let name = self.record.name.clone();
        (self.say)(
            Step::CreateFolder,
            &format!("Creating folder {name} in the root folder."),
        );
        self.remote.wait()?;
        self.record.folder = Folder::Unknown;
        if let Err(error) = self.record.save(self.home) {
            self.record.folder = Folder::None;
            return Err(during("save the run record", error));
        }
        let (stop, until) = (self.remote.stop.take(), self.remote.until);
        self.remote.until = until.min(Instant::now() + CREATE);
        let created = self.created(FileId::ROOT, &name);
        (self.remote.stop, self.remote.until) = (stop, until);
        let unclear =
            |why: &str| fault(format!("It is unclear if put.io created the folder. {why}"));
        let folder = match created {
            Ok(folder) => folder.filter(|folder| folder.folder && folder.name == name),
            Err(Trouble::Refused(why)) => {
                self.record.folder = Folder::None;
                self.record.save(self.home)?;
                return Err(fault(why));
            }
            Err(Trouble::Unclear(why)) => return Err(unclear(&why)),
        };
        let folder = folder.ok_or_else(|| unclear("It is not listed."))?;
        self.record.folder = Folder::Id(folder.id.get());
        self.record.save(self.home)?;
        Ok(folder.id)
    }

    /// Create one empty folder inside the folder of the run. The cleanup deletes it with that one.
    fn create_inner(&mut self, folder: FileId) -> io::Result<()> {
        let name = format!("{}-inner", self.record.name);
        (self.say)(
            Step::CreateFolder,
            &format!("Creating folder {name} in the folder of the run."),
        );
        let created = self.created(folder, &name).map_err(|error| match error {
            Trouble::Refused(why) | Trouble::Unclear(why) => fault(why),
        })?;
        let ours = |found: &File| found.folder && found.name == name;
        self.inner = created.filter(ours);
        let missing = || fault("It is unclear if put.io created the inner folder.");
        self.inner.as_ref().map(|_| ()).ok_or_else(missing)
    }

    /// Create one folder, and look for it after an unclear answer. An interruption of the first
    /// one waits for the answer, because only the answer names the folder to delete.
    fn created(&mut self, parent: FileId, name: &str) -> Result<Option<File>, Trouble> {
        match self.remote.create_folder(parent, name) {
            Ok(folder) => Ok(Some(folder)),
            Err(Trouble::Refused(why)) => Err(Trouble::Refused(why)),
            Err(Trouble::Unclear(why)) => {
                let text = format!("No clear answer: {why} Looking, without sending it again.");
                (self.say)(Step::Problem, &text);
                let found = self.remote.look(LOOKS, |remote| {
                    let mut found = remote.named(parent, name)?;
                    Ok(found.pop().filter(|_| found.is_empty()))
                });
                found.map_err(|error| Trouble::Unclear(error.to_string()))
            }
        }
    }

    /// Upload one new file. Its name is unique, because put.io saves a file in the root folder
    /// when its folder is gone.
    fn upload(&mut self, folder: FileId, name: &str, size: u64) -> io::Result<()> {
        let name = format!("{}-{name}", self.record.name);
        (self.say)(Step::Upload, &format!("Uploading {name}, {}.", mib(size)));
        let content = Content::Seeded {
            seed: random()?,
            size,
        };
        let mut bytes = vec![0; usize::try_from(size).map_err(io::Error::other)?];
        content.read_at(0, &mut bytes);
        match self.remote.upload(folder, &name, bytes) {
            Ok(()) => (),
            Err(Trouble::Refused(why)) => return Err(fault(why)),
            Err(Trouble::Unclear(why)) => {
                let text = format!("No clear answer: {why} Looking, without sending it again.");
                (self.say)(Step::Problem, &text);
                let found = self
                    .remote
                    .look(LOOKS, |remote| Ok(remote.named(folder, &name)?.pop()));
                let why = match found {
                    Ok(Some(_)) => None,
                    Ok(None) => Some("It is not listed.".into()),
                    Err(error) => Some(error.to_string()),
                };
                if let Some(why) = why {
                    return Err(fault(format!(
                        "{why} It is unclear if put.io saved {name}. Look for it in the root folder later."
                    )));
                }
            }
        }
        self.samples.push(Sample {
            sha256: digest(&content),
            name,
            content,
        });
        Ok(())
    }

    /// Upload other bytes over one file of this run, as a user does. Return the folder as put.io
    /// lists it then.
    fn replace(&mut self, sample: usize, size: u64, before: &[File]) -> io::Result<Vec<File>> {
        let name = self.samples[sample].name.clone();
        let refuse = |why: &str| fault(format!("{why} {name} was not replaced."));
        let folder = self
            .record
            .owns(&name)
            .ok_or_else(|| refuse("The name or the folder is not of this run."))?;
        let old = before.iter().find(|file| file.name == name);
        let old = old.ok_or_else(|| refuse("The file is not listed."))?.id;
        (self.say)(
            Step::Replace,
            &format!("Uploading a new version over {name}, {}.", mib(size)),
        );
        let content = Content::Seeded {
            seed: random()?,
            size,
        };
        let mut bytes = vec![0; usize::try_from(size).map_err(io::Error::other)?];
        content.read_at(0, &mut bytes);
        let unique = &self.record.name;
        let sent = self.remote.overwrite(folder, &name, bytes, |remote| {
            holds(remote, unique, folder, &[(old, &name, false)])
                .map_err(|error| refuse(&error.to_string()))
        });
        match sent {
            Ok(()) => (),
            Err(Trouble::Refused(why)) => return Err(fault(why)),
            Err(Trouble::Unclear(why)) => {
                let text = format!("No clear answer: {why} Looking, without sending it again.");
                (self.say)(Step::Problem, &text);
            }
        }
        let found = self.remote.look(LOOKS, |remote| {
            let mut found = remote.named(folder, &name)?;
            let new = found.pop().filter(|file| file.size == size);
            Ok(new.filter(|_| found.is_empty()))
        });
        let new = found
            .and_then(|new| new.ok_or_else(|| fault("put.io does not list only the new version.")))
            .map_err(|error| {
                fault(format!(
                    "{error} It is unclear if put.io replaced {name}. Look for it in the root folder later."
                ))
            })?;
        self.samples[sample] = Sample {
            sha256: digest(&content),
            name: name.clone(),
            content,
        };
        let listed = self.listed(folder)?;
        if others(before, old) != others(&listed, new.id) {
            return Err(fault("The overwrite changed another file on put.io."));
        }
        let (old, new) = (old.get(), new.id.get());
        let text = if old == new {
            format!(
                "put.io kept ID {new} for the new version, so this run cannot show that Sync follows a new ID. That is not a failure of Sync."
            )
        } else {
            format!("put.io replaced ID {old} with ID {new} for the new version.")
        };
        (self.say)(Step::Replaced, &text);
        self.summary.push(text);
        if old != new {
            self.ask(FileId::new(old), folder, "overwritten")?;
        }
        Ok(listed)
    }

    /// Rename one file of this run on put.io, or move it into the inner folder, as a user does.
    /// Return the items as put.io lists them then.
    fn relocate(
        &mut self,
        sample: usize,
        change: Change,
        before: &[File],
    ) -> io::Result<Vec<File>> {
        let name = self.samples[sample].name.clone();
        let done = match change {
            Change::Rename => "renamed",
            Change::Move => "moved",
        };
        let refuse = |why: &str| fault(format!("{why} {name} was not {done}."));
        let new = match change {
            Change::Rename => format!("{}-renamed.bin", self.record.name),
            Change::Move => name.clone(),
        };
        let folder = self
            .record
            .owns(&name)
            .filter(|_| self.record.owns(&new).is_some());
        let folder = folder.ok_or_else(|| refuse("The name or the folder is not of this run."))?;
        let old = before.iter().find(|file| file.name == name);
        let old = old.ok_or_else(|| refuse("The file is not listed."))?.id;
        let unique = &self.record.name;
        let check = |error: io::Error| refuse(&error.to_string());
        let (sent, target, path, step) = match change {
            Change::Rename => {
                (self.say)(Step::Rename, &format!("Renaming {name} to {new}."));
                let sent = self.remote.rename(old, &new, |remote| {
                    if !remote.named(folder, &new)?.is_empty() {
                        return Err(refuse("The new name is taken."));
                    }
                    holds(remote, unique, folder, &[(old, &name, false)]).map_err(check)
                });
                (sent, folder, new.clone(), Step::Renamed)
            }
            Change::Move => {
                let inner = self.inner.as_ref();
                let inner = inner.ok_or_else(|| refuse("There is no inner folder."))?;
                let text = format!("Moving {name} into {}.", inner.name);
                (self.say)(Step::Move, &text);
                let sent = self.remote.move_file(old, inner.id, |remote| {
                    if !remote.list(inner.id)?.is_empty() {
                        return Err(refuse("The inner folder is not empty."));
                    }
                    let expected = [(old, name.as_str(), false), (inner.id, &inner.name, true)];
                    holds(remote, unique, folder, &expected).map_err(check)
                });
                (sent, inner.id, format!("{}/{new}", inner.name), Step::Moved)
            }
        };
        match sent {
            Ok(()) => (),
            Err(Trouble::Refused(why)) => return Err(fault(why)),
            Err(Trouble::Unclear(why)) => {
                let text = format!("No clear answer: {why} Looking, without sending it again.");
                (self.say)(Step::Problem, &text);
            }
        }
        let found = self.remote.look(LOOKS, |remote| {
            let mut found = remote.named(target, &new)?;
            Ok(found.pop().filter(|_| found.is_empty()))
        });
        let found = found
            .and_then(|found| found.ok_or_else(|| fault("put.io does not list the new place.")))
            .map_err(|error| fault(format!("{error} It is unclear if put.io {done} {name}.")))?;
        if found.id != old {
            return Err(fault(format!(
                "put.io lists another ID for the {done} file."
            )));
        }
        self.samples[sample].name = path;
        let listed = self.listed(folder)?;
        if others(before, old) != others(&listed, old) {
            return Err(fault(format!(
                "Another file on put.io changed while {name} was {done}."
            )));
        }
        let text = format!("put.io kept ID {} for the {done} file.", old.get());
        (self.say)(step, &text);
        self.summary.push(text);
        Ok(listed)
    }

    /// The folder once put.io lists every upload with its size and checksum.
    fn listed(&mut self, folder: FileId) -> io::Result<Vec<File>> {
        let expected: BTreeMap<_, _> = self
            .samples
            .iter()
            .map(|sample| (sample.name.clone(), sample.content.version()))
            .collect();
        let inner = self.inner.as_ref();
        let ours = |file: &&File| inner.is_none_or(|inner| file.id != inner.id);
        let listed = self.remote.look(LONG_LOOKS, |remote| {
            let files = tree(remote, folder, inner)?;
            let mut uploads = files.iter().filter(ours);
            let known = uploads.all(|file| file.crc32.is_some());
            let count = expected.len() + usize::from(inner.is_some());
            Ok((known && files.len() == count).then_some(files))
        })?;
        let listed = listed.ok_or_else(|| fault("put.io does not list every upload."))?;
        let found: BTreeMap<_, _> = listed
            .iter()
            .filter(ours)
            .map(|file| {
                let inner = inner.filter(|inner| file.parent == Some(inner.id));
                let name = inner.map(|inner| format!("{}/{}", inner.name, file.name));
                (
                    name.unwrap_or_else(|| file.name.clone()),
                    (file.size, file.crc32.unwrap_or_default()),
                )
            })
            .collect();
        if found != expected {
            return Err(fault("put.io lists other files than the uploaded ones."));
        }
        let text = format!(
            "put.io lists {} files with the right checksums.",
            found.len()
        );
        (self.say)(Step::Uploaded, &text);
        Ok(listed)
    }

    fn unchanged(&mut self, folder: FileId, before: &[File]) -> io::Result<()> {
        let after = tree(self.remote, folder, self.inner.as_ref())?;
        // put.io may update the size and the time of a folder later.
        let sorted = |files: &[File]| {
            let files = files.iter().cloned().map(|mut file| {
                if file.folder {
                    (file.size, file.updated_at) = (0, None);
                }
                (file.id.get(), file)
            });
            files.collect::<BTreeMap<_, _>>()
        };
        let (before, after) = (sorted(before), sorted(&after));
        if before != after {
            let untimed = |files: BTreeMap<u64, File>| {
                let files = files.into_values().map(|file| File {
                    updated_at: None,
                    ..file
                });
                files.collect::<Vec<_>>()
            };
            return Err(fault(if untimed(before) == untimed(after) {
                "Only a modification time changed in the put.io folder."
            } else {
                "Something changed in the put.io folder."
            }));
        }
        let text = "The put.io folder is unchanged: IDs, names, sizes, checksums and times.";
        (self.say)(Step::Checked, text);
        Ok(())
    }

    fn late(&self) -> io::Result<()> {
        self.remote
            .check()
            .map_err(|error| fault(format!("{error} See {LOG} in the run directory.")))
    }

    fn stages(&self) -> io::Result<impl Iterator<Item = io::Result<fs::DirEntry>> + use<>> {
        let entries = fs::read_dir(self.home.join("p"))?;
        Ok(entries.filter(|entry| match entry {
            Ok(entry) => entry.path().extension().is_some_and(|kind| kind == "stage"),
            Err(_) => true,
        }))
    }

    /// The largest unfinished file. The daemon keeps it in the profile until it is complete.
    fn part(&self) -> io::Result<Option<Part>> {
        let mut found: Option<Part> = None;
        for entry in self.stages()? {
            let meta = match entry?.metadata() {
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                meta => meta?,
            };
            if found.is_none_or(|part| part.size < meta.len()) {
                found = Some(Part {
                    inode: meta.ino(),
                    size: meta.len(),
                });
            }
        }
        Ok(found)
    }

    fn arrived(&self, sample: usize) -> io::Result<bool> {
        self.home
            .join("local")
            .join(&self.samples[sample].name)
            .try_exists()
    }

    /// Wait until a good part of the file is on this computer.
    fn part_of(&self, sample: usize) -> io::Result<()> {
        let enough = self.samples[sample].content.size() / 8 * 3;
        while self.part()?.is_none_or(|part| part.size < enough) {
            if self.arrived(sample)? {
                return Err(fault("The file arrived before it could be interrupted."));
            }
            self.late()?;
            thread::sleep(Duration::from_millis(20));
        }
        Ok(())
    }

    /// The unfinished file once the stopped daemon writes no more.
    fn settled(&self) -> io::Result<Part> {
        let mut last = self.part()?;
        for _ in 0..10 {
            thread::sleep(Duration::from_millis(500));
            let part = self.part()?;
            if let Some(part) = part.filter(|_| part == last) {
                return Ok(part);
            }
            last = part;
        }
        Err(fault("Stop did not end the download."))
    }

    /// Whether the daemon has no file to download yet. It cannot have asked for bytes before that.
    fn idle(&self, daemon: &Daemon) -> io::Result<bool> {
        let folders = self.call(daemon, Command::Snapshot)?.folders;
        let mut pairs = folders.into_iter().flat_map(|folders| folders.pairs);
        Ok(pairs.all(|pair| pair.downloads.is_none()))
    }

    /// Wait for the proof, and then for the file.
    fn resumed(&mut self, daemon: &Daemon, sample: usize, mut proof: Proof) -> io::Result<()> {
        while !self.arrived(sample)? {
            if proof.grew.is_none() {
                let asked = Instant::now();
                if self.idle(daemon)? {
                    proof.idle(asked);
                }
            }
            let part = self.part()?;
            proof.see(part, Instant::now())?;
            self.late()?;
            thread::sleep(Duration::from_millis(20));
        }
        let grew = proof
            .grew
            .ok_or_else(|| fault("The file arrived without a visible resume."))?;
        let text = format!(
            "Resumed at {} of {} within {:.2} s. Fetching the saved bytes again takes at least {:.1} s.",
            mib(proof.saved.size),
            mib(self.samples[sample].content.size()),
            grew.as_secs_f64(),
            proof.again.as_secs_f64()
        );
        (self.say)(Step::Resumed, &text);
        self.summary.push(text);
        Ok(())
    }

    /// The files in the local folder by their path in it, without the private ones of Sync.
    fn local(&self) -> io::Result<BTreeMap<String, PathBuf>> {
        let root = self.home.join("local");
        let (mut found, mut folders) = (BTreeMap::new(), vec![root.clone()]);
        while let Some(folder) = folders.pop() {
            for entry in fs::read_dir(folder)? {
                let entry = entry?;
                let path = entry.path();
                if entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".putio-sync")
                {
                    continue;
                }
                if entry.file_type()?.is_dir() {
                    folders.push(path);
                } else {
                    let name = path.strip_prefix(&root).map_err(io::Error::other)?;
                    found.insert(name.to_string_lossy().into_owned(), path);
                }
            }
        }
        Ok(found)
    }

    /// What changes when a local file is written again.
    fn identities(&self) -> io::Result<BTreeMap<String, (u64, i64, i64)>> {
        let files = self.local()?.into_iter();
        files
            .map(|(name, path)| {
                let meta = fs::metadata(path)?;
                Ok((name, (meta.ino(), meta.mtime(), meta.mtime_nsec())))
            })
            .collect()
    }

    /// Wait until the daemon has the new version of a file and nothing else to download.
    fn updated(&self, daemon: &Daemon, sample: usize) -> io::Result<()> {
        let end = Instant::now() + self.live.update;
        let Sample {
            name,
            content,
            sha256,
        } = &self.samples[sample];
        loop {
            let local = self.local()?;
            let ours = |name: &String| self.samples.iter().any(|sample| sample.name == *name);
            if !local.keys().all(ours) {
                return Err(fault(
                    "An unexpected file is in the local folder. It can be a second copy.",
                ));
            }
            if self.part()?.is_some_and(|part| part.size > content.size()) {
                return Err(fault("The daemon downloads another file again."));
            }
            // The daemon can remove the old version just before the new one appears.
            let bytes = match local.get(name).map(fs::read) {
                Some(Err(error)) if error.kind() != io::ErrorKind::NotFound => return Err(error),
                Some(Ok(bytes)) => bytes,
                _ => Vec::new(),
            };
            if <[u8; 32]>::from(Sha256::digest(bytes)) == *sha256 && self.idle(daemon)? {
                return Ok(());
            }
            if Instant::now() >= end {
                return Err(fault(format!(
                    "The daemon did not finish the new version within {} s.",
                    self.live.update.as_secs()
                )));
            }
            self.late()?;
            thread::sleep(Duration::from_millis(20));
        }
    }

    /// Wait until the daemon moved the local file and then has nothing to download for a while.
    /// The file is large enough that the speed limit keeps a new download of it visible.
    fn followed(
        &self,
        daemon: &Daemon,
        sample: usize,
        old: &str,
        saved: Option<Part>,
        word: &str,
    ) -> io::Result<()> {
        let end = Instant::now() + self.live.update;
        let new = &self.samples[sample].name;
        let mut quiet = None;
        loop {
            if self
                .part()?
                .is_some_and(|part| part.size > 0 && Some(part) != saved)
            {
                return Err(fault(format!(
                    "The daemon downloads bytes after the {word}."
                )));
            }
            let local = self.local()?;
            if local.contains_key(new) && !local.contains_key(old) && self.idle(daemon)? {
                if quiet.get_or_insert_with(Instant::now).elapsed() >= QUIET {
                    return Ok(());
                }
            } else {
                quiet = None;
            }
            if Instant::now() >= end {
                return Err(fault(format!(
                    "The daemon did not follow the {word} within {} s.",
                    self.live.update.as_secs()
                )));
            }
            self.late()?;
            thread::sleep(Duration::from_millis(20));
        }
    }

    /// Require exactly the uploaded files, with the same bytes.
    fn compare(&mut self, since: Instant) -> io::Result<()> {
        while !(0..self.samples.len())
            .try_fold(true, |all, n| Ok::<_, io::Error>(all && self.arrived(n)?))?
        {
            self.late()?;
            thread::sleep(Duration::from_millis(20));
        }
        let time = since.elapsed().as_secs_f64();
        let count = self.samples.len();
        let text = format!("All {count} files are on this computer after {time:.1} s.");
        (self.say)(Step::Arrived, &text);
        self.summary.push(text);
        let mut found = BTreeMap::new();
        for (name, path) in self.local()? {
            found.insert(name, <[u8; 32]>::from(Sha256::digest(fs::read(path)?)));
        }
        let expected = self.samples.iter().map(|s| (s.name.clone(), s.sha256));
        if found != expected.collect::<BTreeMap<_, _>>() {
            return Err(fault("The local files differ from the uploaded ones."));
        }
        (self.say)(Step::Checked, "SHA-256 matches for every file.");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAVED: Part = Part {
        inode: 1,
        size: 4 << 20,
    };

    #[test]
    fn only_bytes_of_the_published_file_count_toward_arrival() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("download.stage");
        let start = Instant::now();
        let mut seen = Observed::default();
        fs::write(&path, [])?;
        assert!(!seen.record(fs::File::open(&path)?, start)?);
        assert_eq!(seen.first(&fs::metadata(&path)?), None);
        fs::write(&path, b"discarded")?;
        assert!(seen.record(fs::File::open(&path)?, start)?);
        fs::remove_file(&path)?;
        fs::write(&path, b"new")?;
        assert_eq!(seen.first(&fs::metadata(&path)?), None);
        assert!(seen.record(fs::File::open(&path)?, start)?);
        let first = seen.first(&fs::metadata(&path)?);
        assert!(first.is_some());
        assert!(!seen.record(fs::File::open(&path)?, start)?);
        let published = dir.path().join("new");
        fs::rename(path, &published)?;
        assert_eq!(seen.first(&fs::metadata(published)?), first);
        Ok(())
    }

    fn grown(size: u64) -> Option<Part> {
        Some(Part { size, ..SAVED })
    }

    fn proof() -> (Proof, Instant) {
        let proof = Proof::new(SAVED, 1024);
        assert_eq!(proof.again, Duration::from_millis(3750));
        let since = proof.since;
        (proof, since)
    }

    #[test]
    fn only_growth_before_the_limit_proves_a_resume() {
        for (millis, proves) in [(3749, true), (3750, false), (9000, false)] {
            let (mut proof, since) = proof();
            let now = since + Duration::from_millis(millis);
            let seen = proof.see(grown(SAVED.size + 1), now);
            assert_eq!(seen.is_ok(), proves, "{millis}");
            assert_eq!(proof.grew.is_some(), proves, "{millis}");
        }
    }

    #[test]
    fn the_clock_starts_when_the_daemon_has_something_to_download() -> io::Result<()> {
        let (mut proof, since) = proof();
        let later = since + Duration::from_secs(60);
        proof.idle(later);
        proof.see(Some(SAVED), later + Duration::from_secs(3))?;
        assert!(proof.grew.is_none());
        let late = later + proof.again;
        assert!(proof.see(grown(SAVED.size + 1), late).is_err());
        Ok(())
    }

    #[test]
    fn only_a_unique_name_in_the_recorded_folder_can_be_replaced() {
        let owns = |unique: &str, folder, name: &str| {
            let record = Record {
                name: unique.into(),
                account: 7,
                folder,
            };
            record.owns(name).map(FileId::get)
        };
        let (unique, ours) = ("sync-live-1-ab", Folder::Id(5));
        assert_eq!(owns(unique, ours, "sync-live-1-ab-small.bin"), Some(5));
        for name in [
            "small.bin",
            "sync-live-1-ab",
            "sync-live-1-ab-",
            "sync-live-1-abc",
            "",
        ] {
            assert_eq!(owns(unique, ours, name), None, "{name}");
        }
        for folder in [Folder::Id(0), Folder::None, Folder::Unknown] {
            assert_eq!(owns(unique, folder, "sync-live-1-ab-small.bin"), None);
        }
        for unique in ["", PREFIX, "films"] {
            assert_eq!(owns(unique, ours, &format!("{unique}-small.bin")), None);
        }
    }

    #[test]
    fn lost_bytes_fail_at_any_time() -> io::Result<()> {
        let (mut proof, since) = proof();
        proof.see(grown(SAVED.size + 1), since)?;
        let other = Some(Part { inode: 2, ..SAVED });
        for part in [grown(SAVED.size - 1), other] {
            assert!(proof.see(part, since).is_err());
        }
        Ok(())
    }
}
