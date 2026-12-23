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
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use sync_client::{Command, Snapshot};

/// Every run directory and every item on put.io starts with this.
pub const PREFIX: &str = "sync-live-";
/// Files at once and the time between checks, as decided for the shipped program.
pub const SCHEDULE: (usize, Duration) = (4, Duration::from_secs(900));
const PAIR: &str = "live";
const RECORD: &str = "folder.json";
const LOG: &str = "daemon.log";
const SMALL: u64 = 64 * 1024;
const CLEANUP: Duration = Duration::from_secs(300);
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
    /// A file is in the folder, and its bytes are not compared yet.
    Arrived,
    Checked,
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
    /// Time for everything except the cleanup.
    pub limit: Duration,
}

/// The one folder a run may delete.
#[derive(Deserialize, Serialize)]
struct Record {
    name: String,
    account: u64,
    folder: Option<u64>,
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
        if !record.name.starts_with(PREFIX) || record.folder == Some(0) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(record)
    }
}

struct Sample {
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
            limit: Duration::from_secs(600),
        }
    }

    fn connect(&self, token: &str) -> io::Result<Remote> {
        let client = match &self.stand_in {
            Some((address, certificate)) => host::client(*address, certificate)?,
            None => reqwest::Client::builder(),
        };
        Remote::new(client, token, Instant::now() + self.limit)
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
                folder: None,
            };
            record.save(home.path())?;
            io::Result::Ok((remote, home, record))
        };
        let (mut remote, home, record) = match begin() {
            Ok(ready) => ready,
            Err(error) => {
                say(Step::End, &format!("Not run. {error}"));
                return End::NotRun;
            }
        };
        let directory = home
            .path()
            .file_name()
            .unwrap_or_default()
            .to_string_lossy();
        say(
            Step::Start,
            &format!("Private run directory in the temporary directory: {directory}"),
        );
        let mut run = Run {
            live: self,
            token,
            home: home.path(),
            remote: &mut remote,
            record,
            say,
            until: start + self.limit,
            samples: Vec::new(),
            summary: Vec::new(),
        };
        let journey = run.journey();
        let (record, summary) = (run.record, run.summary);
        if let Err(error) = &journey {
            say(Step::Problem, &format!("Failed: {error}"));
        }
        remote.until = Instant::now() + CLEANUP;
        let cleanup = clean(&mut remote, &record, say);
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
        let _ = home.keep();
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
        let done = clean(&mut remote, &record, say).and_then(|()| {
            fs::remove_dir_all(home).map_err(|e| during("remove the run directory", e))
        });
        match done {
            Ok(()) => {
                say(Step::End, "Passed. Nothing is left of this run.");
                End::Passed
            }
            Err(error) => {
                say(Step::End, &format!("Cleanup failed: {error}"));
                End::Failed
            }
        }
    }
}

/// Delete exactly the recorded folder, once, and confirm that it is gone.
fn clean(remote: &mut Remote, record: &Record, say: &mut Say) -> io::Result<()> {
    let name = &record.name;
    let Some(id) = record.folder else {
        return Err(fault(format!(
            "The ID of the folder is unknown. Look for {name} in the root folder by hand."
        )));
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
    say(Step::Deleted, "The folder is gone from put.io.");
    Ok(())
}

struct Run<'a, 'b> {
    live: &'a Live,
    token: &'a str,
    home: &'a Path,
    remote: &'a mut Remote,
    record: Record,
    say: &'a mut Say<'b>,
    until: Instant,
    samples: Vec<Sample>,
    summary: Vec<String>,
}

impl Run<'_, '_> {
    fn journey(&mut self) -> io::Result<()> {
        for name in ["p", "local"] {
            fs::create_dir(self.home.join(name))?;
            fs::set_permissions(self.home.join(name), Permissions::from_mode(0o700))?;
        }
        if let Some((_, certificate)) = &self.live.stand_in {
            fs::write(self.home.join("ca.der"), certificate)?;
        }
        let folder = self.create_folder()?;
        self.upload(folder, "killed.bin", self.live.killed)?;
        self.upload(folder, "small.bin", SMALL)?;
        let listed = self.listed(folder)?;

        let start = Instant::now();
        let daemon = self.start()?;
        let revision = self.call(&daemon, Command::Snapshot)?.revision;
        let kib = self.live.kib;
        self.call(&daemon, Command::SetLimit { revision, kib })?;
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
        let restart = Instant::now();
        let daemon = self.start()?;
        if self.call(&daemon, Command::Snapshot)?.download_limit_kib != kib {
            return Err(fault("The daemon lost its speed limit."));
        }
        self.resumed(0, part, restart)?;
        self.compare(start)?;
        self.unchanged(folder, &listed)?;

        self.upload(folder, "stopped.bin", self.live.stopped)?;
        let listed = self.listed(folder)?;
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
        let restart = Instant::now();
        self.call(&daemon, Command::Start)?;
        self.resumed(2, part, restart)?;
        self.compare(start)?;
        self.unchanged(folder, &listed)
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
            log.into(),
            &["--token-stdin"],
        )?
        .authorize(self.token)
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
        let left = self.until.saturating_duration_since(Instant::now());
        reply
            .recv_timeout(left)
            .unwrap_or_else(|_| Err(io::ErrorKind::TimedOut.into()))
            .map_err(|error| self.private(name, &error))
    }

    fn create_folder(&mut self) -> io::Result<FileId> {
        let name = self.record.name.clone();
        (self.say)(
            Step::CreateFolder,
            &format!("Creating folder {name} in the root folder."),
        );
        let created = match self.remote.create_folder(&name) {
            Ok(folder) => Some(folder),
            Err(Trouble::Refused(why)) => return Err(fault(why)),
            Err(Trouble::Unclear(why)) => {
                let text = format!("No clear answer: {why} Looking, without sending it again.");
                (self.say)(Step::Problem, &text);
                self.remote.look(LOOKS, |remote| {
                    let mut found = remote.named(FileId::ROOT, &name)?;
                    Ok(found.pop().filter(|_| found.is_empty()))
                })?
            }
        };
        let Some(folder) = created.filter(|folder| folder.folder && folder.name == name) else {
            return Err(fault("It is unclear if put.io created the folder."));
        };
        self.record.folder = Some(folder.id.get());
        self.record.save(self.home)?;
        Ok(folder.id)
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
                    .look(LOOKS, |remote| Ok(remote.named(folder, &name)?.pop()))?;
                if found.is_none() {
                    return Err(fault(format!(
                        "It is unclear if put.io saved {name}. Look for it in the root folder later."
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

    /// The folder once put.io lists every upload with its size and checksum.
    fn listed(&mut self, folder: FileId) -> io::Result<Vec<File>> {
        let expected: BTreeMap<_, _> = self
            .samples
            .iter()
            .map(|sample| (sample.name.clone(), sample.content.version()))
            .collect();
        let listed = self.remote.look(LONG_LOOKS, |remote| {
            let files = remote.list(folder)?;
            let known = files.iter().all(|file| file.crc32.is_some());
            Ok((known && files.len() == expected.len()).then_some(files))
        })?;
        let listed = listed.ok_or_else(|| fault("put.io does not list every upload."))?;
        let found: BTreeMap<_, _> = listed
            .iter()
            .map(|file| {
                (
                    file.name.clone(),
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
        let after = self.remote.list(folder)?;
        let sorted = |files: &[File]| {
            let files = files.iter().map(|file| (file.id.get(), file.clone()));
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
        if Instant::now() >= self.until {
            return Err(fault(format!(
                "Out of time. See {LOG} in the run directory."
            )));
        }
        Ok(())
    }

    /// The largest unfinished file. The daemon keeps it in the profile until it is complete.
    fn part(&self) -> io::Result<Option<Part>> {
        let mut found: Option<Part> = None;
        for entry in fs::read_dir(self.home.join("p"))? {
            let entry = entry?;
            if entry.path().extension().is_none_or(|kind| kind != "stage") {
                continue;
            }
            let meta = match entry.metadata() {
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

    /// Require new bytes behind the saved ones, sooner than the speed limit lets a daemon fetch
    /// the saved ones again. Then wait for the file.
    fn resumed(&mut self, sample: usize, saved: Part, since: Instant) -> io::Result<()> {
        let rate = f64::from(self.live.kib) * 1024.0;
        let again = Duration::from_secs_f64(saved.size as f64 / rate).saturating_sub(AHEAD);
        let mut grew = None;
        while !self.arrived(sample)? {
            if let Some(part) = self.part()? {
                if part.inode != saved.inode || part.size < saved.size {
                    return Err(fault(
                        "The daemon threw away the saved bytes and started over.",
                    ));
                }
                if part.size > saved.size && grew.is_none() {
                    grew = Some(since.elapsed());
                }
            }
            if grew.is_none() && since.elapsed() >= again {
                return Err(fault(format!(
                    "No new bytes within {:.1} s, so nothing proves that the daemon resumed.",
                    again.as_secs_f64()
                )));
            }
            self.late()?;
            thread::sleep(Duration::from_millis(20));
        }
        let grew = grew.ok_or_else(|| fault("The file arrived without a visible resume."))?;
        let text = format!(
            "Resumed at {} of {} after {:.2} s. Fetching the saved bytes again takes at least {:.1} s.",
            mib(saved.size),
            mib(self.samples[sample].content.size()),
            grew.as_secs_f64(),
            again.as_secs_f64()
        );
        (self.say)(Step::Resumed, &text);
        self.summary.push(text);
        Ok(())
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
        for entry in fs::read_dir(self.home.join("local"))? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if !name.starts_with(".putio-sync") {
                found.insert(
                    name,
                    <[u8; 32]>::from(Sha256::digest(fs::read(entry.path())?)),
                );
            }
        }
        let expected = self.samples.iter().map(|s| (s.name.clone(), s.sha256));
        if found != expected.collect::<BTreeMap<_, _>>() {
            return Err(fault("The local files differ from the uploaded ones."));
        }
        (self.say)(Step::Checked, "SHA-256 matches for every file.");
        Ok(())
    }
}
