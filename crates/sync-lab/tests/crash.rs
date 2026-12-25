#![cfg(any(target_os = "macos", target_os = "linux"))]

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};
use sync_client::{Command, Reason, State};
use sync_lab::{ACCOUNT, Daemon, Lab, Library};

const DAEMON: &str = env!("CARGO_BIN_EXE_lab-daemon");
const HOUR: Duration = Duration::from_secs(3600);
const DEADLINE: Duration = Duration::from_secs(20);
const SEED: u64 = 1900;
const FILES: usize = 16;

type Files = BTreeMap<PathBuf, Vec<u8>>;
/// The old and staged versions in private storage, by file name.
type Stored = BTreeMap<String, Vec<u8>>;

/// The numbers of one round depend only on the seed and the round. The files that they pick can
/// differ between runs, because the machine decides which file a kill interrupts.
struct Draw(u64);

impl Draw {
    fn new(seed: u64, round: usize) -> Self {
        let mut draw = Self(seed ^ ((round as u64) << 32));
        Self(draw.below(u64::MAX))
    }

    fn below(&mut self, end: u64) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        (z ^ (z >> 31)) % end
    }

    fn pick(&mut self, from: &[usize]) -> Option<usize> {
        let draw = self.below(1 << 32) as usize;
        from.get(draw.checked_rem(from.len())?).copied()
    }
}

/// How long a run goes on. While it still needs a return or an edit, the next file that is away
/// gets it, so a slow machine needs few hits.
#[derive(Clone, Copy)]
struct Length {
    rounds: usize,
    /// A slow machine may stop after this time with fewer rounds.
    time: Duration,
    /// The run adds rounds until it has this many kills with a file away from its name.
    between: usize,
    /// It also needs this many rounds that prove the return of an old file.
    returned: usize,
    /// And this many user edits under the name of a file that is away.
    edited: usize,
    /// The run fails when it still has too few of them.
    limit: Duration,
}

#[derive(Clone, Copy, Debug)]
enum Moment {
    /// This long after an old file left its name.
    Gone(Duration),
    /// As soon as the new file has the name, often before the daemon records it.
    Installed,
    /// As soon as the file of the last kill is back under its name.
    Back,
    /// After every such file is back, while put.io sends no file bytes.
    Returned,
    /// This long after the start.
    Any(Duration),
}

struct Entry {
    path: PathBuf,
    id: u64,
    /// The bytes that had this name after the last kill, or before the file left it.
    last: Vec<u8>,
    /// The backup with these bytes, while the file is away from its name.
    backup: Option<String>,
    /// The update that brought these bytes. Nothing shows whether the daemon recorded it.
    update: Option<Update>,
    mine: bool,
}

struct Update {
    /// The private file with the old version.
    backup: String,
    old: Vec<u8>,
}

impl Update {
    /// Whether the daemon took this update back: the old version left private storage, or the new
    /// one is staged again.
    fn undone(&self, new: &[u8], stored: &Stored) -> bool {
        let stage = self.backup.replace(".previous", ".stage");
        !stored.contains_key(&self.backup) || stored.get(&stage).is_some_and(|bytes| bytes == new)
    }
}

impl Entry {
    /// Compare this file with its state after the last kill. `name` has the bytes under its name.
    /// Returns whether an update was undone. Sync keeps old backups, so a backup only counts when
    /// it is new since the last kill or belongs to the interrupted update.
    fn judge(
        &mut self,
        name: Option<Vec<u8>>,
        listed: &[u8],
        before: &Stored,
        stored: &Stored,
    ) -> Result<bool, &'static str> {
        if self.mine {
            return match name {
                Some(bytes) if bytes == self.last => Ok(false),
                Some(_) => Err("lost the edit of the user"),
                None => Err("lost the file of the user"),
            };
        }
        let saved = |bytes: &Vec<u8>, known: Option<&String>| {
            let mut found = stored.iter().filter(|(name, saved)| {
                let new = before.get(*name) != Some(*saved);
                name.ends_with(".previous") && *saved == bytes && (new || known == Some(*name))
            });
            found.next().map(|(name, _)| name.clone())
        };
        if name.as_ref() == Some(&self.last) {
            self.backup = None;
            if let Some(update) = &mut self.update
                && let Some(backup) = saved(&update.old, Some(&update.backup))
            {
                update.backup = backup;
            }
            return Ok(false);
        }
        let update = self.update.take();
        let undone = update.filter(|update| update.undone(&self.last, stored));
        let current = saved(&self.last, self.backup.as_ref());
        let older = undone
            .as_ref()
            .and_then(|update| saved(&update.old, Some(&update.backup)));
        self.backup = None;
        match (name, current, older, undone) {
            (Some(bytes), _, _, Some(update)) if bytes == update.old => {
                self.last = bytes;
                Ok(true)
            }
            (Some(bytes), current, older, undone) if bytes == listed => {
                let old = std::mem::replace(&mut self.last, bytes);
                let taken_back = current.is_none() && older.is_some();
                self.update = match (current, older, undone) {
                    (Some(backup), ..) => Some(Update { backup, old }),
                    (None, Some(backup), Some(Update { old, .. })) => Some(Update { backup, old }),
                    _ => None,
                };
                Ok(taken_back)
            }
            (Some(_), ..) => Err("has bytes of no expected version"),
            (None, Some(backup), ..) => {
                self.backup = Some(backup);
                Ok(false)
            }
            (None, None, Some(backup), Some(update)) => {
                (self.last, self.backup) = (update.old, Some(backup));
                Ok(true)
            }
            (None, ..) => Err("lost its old bytes"),
        }
    }
}

#[derive(Debug, Default)]
struct Tally {
    kills: usize,
    /// Kills with a file newly away from its name. Most hit an update between its two renames.
    /// Some hit the undo of an installed file, before the old version is back.
    between: usize,
    /// Kills right after a file came back.
    back: usize,
    /// Rounds in which every such file had to return without any new bytes from put.io.
    returned: usize,
    /// Updates taken back, although the new version had its name already.
    undone: usize,
    /// New versions and user edits for a file that was away at that time.
    renewed: usize,
    edited: usize,
}

struct Run {
    lab: Lab,
    local: PathBuf,
    remote: u64,
    entries: Vec<Entry>,
    stored: Stored,
    seed: u64,
    length: Length,
    draw: Draw,
    tally: Tally,
    /// What happened in each round.
    history: Vec<String>,
}

impl Run {
    fn new(seed: u64, length: Length) -> io::Result<(Self, Daemon)> {
        let mut library = Library::new(seed);
        let remote = library.folder(0, "Films");
        let show = library.folder(remote, "Show");
        let mut entries = Vec::new();
        for index in 0..FILES {
            let (parent, folder) = [(remote, ""), (show, "Show")][index % 2];
            let name = format!("{index:02}.mkv");
            let id = library.file(parent, &name, 1_000);
            entries.push(Entry {
                path: Path::new(folder).join(name),
                id,
                last: library.bytes(id)?,
                backup: None,
                update: None,
                mine: false,
            });
        }
        let mut lab = Lab::new(DAEMON, library)?;
        lab.downloads = Some((4, HOUR));
        let local = lab.local("films")?;
        let run = Self {
            lab,
            local,
            remote,
            entries,
            stored: Stored::new(),
            seed,
            length,
            draw: Draw::new(seed, 0),
            tally: Tally::default(),
            history: Vec::new(),
        };
        let daemon = run.start()?;
        daemon.pair("films", &run.local, run.remote)?;
        run.settled(&daemon)?;
        Ok((run, daemon))
    }

    fn start(&self) -> io::Result<Daemon> {
        self.lab.headless(&self.lab.cloud.token())
    }

    fn listed(&self, entry: &Entry) -> io::Result<Vec<u8>> {
        self.lab.cloud.library(|library| library.bytes(entry.id))
    }

    /// The files without an edit by the user.
    fn synced(&self) -> Vec<usize> {
        let synced = |index: &usize| !self.entries[*index].mine;
        (0..FILES).filter(synced).collect()
    }

    fn away(&self) -> io::Result<Vec<usize>> {
        let mut away = Vec::new();
        for (index, entry) in self.entries.iter().enumerate() {
            if !self.local.join(&entry.path).try_exists()? {
                away.push(index);
            }
        }
        Ok(away)
    }

    fn expected(&self) -> io::Result<Files> {
        let entries = self.entries.iter().map(|entry| {
            let bytes = if entry.mine {
                entry.last.clone()
            } else {
                self.listed(entry)?
            };
            Ok((entry.path.clone(), bytes))
        });
        entries.collect()
    }

    fn note(&mut self, text: &str) {
        if let Some(line) = self.history.last_mut() {
            line.push_str(text);
        }
    }

    fn moment(&mut self, away: &[usize]) -> Moment {
        let (kind, delay) = (self.draw.below(10), self.draw.below(20_000));
        if !away.is_empty() && self.tally.returned < self.length.returned {
            return Moment::Returned;
        }
        match kind {
            0..3 => Moment::Gone(Duration::ZERO),
            3 => Moment::Gone(Duration::from_micros(delay)),
            4 => Moment::Installed,
            5..7 if !away.is_empty() => Moment::Returned,
            7..9 if !away.is_empty() => Moment::Back,
            9 => Moment::Any(Duration::from_micros(15 * delay)),
            _ => Moment::Gone(Duration::ZERO),
        }
    }

    /// The daemon must return each old file by itself, before it asks for a newer version.
    fn returned(&mut self, away: &[usize]) -> io::Result<()> {
        let deadline = Instant::now() + DEADLINE;
        let mut requests = Vec::new();
        for index in away {
            let entry = &self.entries[*index];
            let (path, download) = (&entry.path, format!("/files/{}/download", entry.id));
            loop {
                requests.append(&mut self.lab.cloud.take_requests());
                let wrong = match fs::read(self.local.join(path)) {
                    Ok(bytes) if bytes == entry.last => break,
                    Ok(_) => "came back with other bytes",
                    Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
                    Err(_) if requests.iter().any(|line| line.contains(&download)) => {
                        "is downloaded again instead of returned"
                    }
                    Err(_) if Instant::now() > deadline => "is not returned",
                    Err(_) => continue,
                };
                let text = format!("{} {wrong}", path.display());
                return Err(io::Error::other(text));
            }
        }
        self.tally.returned += 1;
        Ok(())
    }

    /// Wait for the moment to kill. Without any file left to replace, that is now.
    fn watch(&mut self, moment: Moment, before: &[usize]) -> io::Result<()> {
        let deadline = Instant::now() + DEADLINE;
        let late = |away: &[usize]| {
            let paths: Vec<_> = away
                .iter()
                .map(|index| &self.entries[*index].path)
                .collect();
            io::Error::other(format!("still away after a restart: {paths:?}"))
        };
        let delay = match moment {
            Moment::Any(delay) => {
                thread::sleep(delay);
                return Ok(());
            }
            Moment::Returned => return self.returned(before),
            Moment::Back => {
                loop {
                    let away = self.away()?;
                    if before.iter().any(|index| !away.contains(index)) {
                        break;
                    }
                    if Instant::now() > deadline {
                        return Err(late(&away));
                    }
                }
                self.tally.back += 1;
                return Ok(());
            }
            Moment::Installed => Duration::ZERO,
            Moment::Gone(delay) => delay,
        };
        loop {
            let away = self.away()?;
            if before.iter().all(|index| !away.contains(index)) {
                break;
            }
            if Instant::now() > deadline {
                return Err(late(&away));
            }
        }
        let expected = self.expected()?;
        let mut compare = Instant::now() + Duration::from_millis(200);
        while self.away()?.is_empty() {
            if Instant::now() > compare {
                if files(&self.local)? == expected {
                    return Ok(());
                }
                compare = Instant::now() + Duration::from_millis(200);
            }
            if Instant::now() > deadline {
                return Err(io::Error::other("no file is replaced"));
            }
        }
        while matches!(moment, Moment::Installed) && !self.away()?.is_empty() {
            if Instant::now() > deadline {
                return Err(io::Error::other("no new file takes the name"));
            }
        }
        thread::sleep(delay);
        Ok(())
    }

    /// Each file is whole under its name, or its old bytes are in private storage.
    fn check(&mut self) -> io::Result<Vec<usize>> {
        let (mut found, away) = (files(&self.local)?, self.away()?);
        let stored = stored(&self.lab.profile())?;
        for index in 0..FILES {
            let listed = self.listed(&self.entries[index])?;
            let entry = &mut self.entries[index];
            let name = found.remove(&entry.path);
            match entry.judge(name, &listed, &self.stored, &stored) {
                Ok(undone) => self.tally.undone += usize::from(undone),
                Err(wrong) => {
                    let path = entry.path.display();
                    return Err(io::Error::other(format!("{path} {wrong}")));
                }
            }
        }
        self.stored = stored;
        if let Some(path) = found.keys().next() {
            return Err(io::Error::other(format!("unexpected {}", path.display())));
        }
        Ok(away)
    }

    fn renew(&mut self, index: usize) -> io::Result<()> {
        let size = match self.draw.below(2) {
            0 => 1_000,
            _ => 1 + self.draw.below(3_000),
        };
        let entry = &self.entries[index];
        let (id, text) = (entry.id, format!(", new {:?} of {size}", entry.path));
        self.note(&text);
        self.lab.cloud.library(|library| library.rewrite(id, size))
    }

    /// Save as an editor does: into the same file, or as a new file that takes the name.
    fn edit(&mut self, index: usize, round: usize) -> io::Result<()> {
        let entry = &mut self.entries[index];
        let mut mine = format!("mine {round}").into_bytes();
        if self.draw.below(2) == 0 {
            mine.resize(entry.last.len().max(mine.len()), b'#');
        }
        let path = self.local.join(&entry.path);
        let text = format!(", edit {:?} to {} bytes", entry.path, mine.len());
        if self.draw.below(2) == 0 {
            fs::write(path, &mine)?;
        } else {
            let draft = self.local.with_file_name("draft");
            fs::write(&draft, &mine)?;
            fs::rename(draft, path)?;
        }
        (entry.last, entry.mine) = (mine, true);
        self.note(&text);
        Ok(())
    }

    /// Change put.io and the local folder while no daemon runs. Before a round that proves a
    /// return, every file that is away gets a new version, so its staged copy is of no use.
    fn change(&mut self, away: &[usize], round: usize, moment: Moment) -> io::Result<()> {
        let returns = matches!(moment, Moment::Returned);
        let (renews, picked) = (self.draw.below(3) == 0, self.draw.pick(away));
        let renewed = if returns { away } else { picked.as_slice() };
        if returns || renews {
            renewed.iter().try_for_each(|index| self.renew(*index))?;
            self.tally.renewed += renewed.len();
        }
        for _ in 0..1 + self.draw.below(2) {
            let synced = self.synced();
            if let Some(index) = self.draw.pick(&synced) {
                self.renew(index)?;
            }
        }
        let (edits, first) = (self.draw.below(4) == 0, self.draw.below(3) > 0);
        let synced = self.synced();
        let left = synced.len();
        let present: Vec<_> = synced.into_iter().filter(|i| !away.contains(i)).collect();
        let other = self.draw.pick(&present).filter(|_| left > FILES * 3 / 4);
        let short = self.tally.edited < self.length.edited;
        let picked = picked.filter(|_| (first || short) && !returns && left > FILES / 2);
        let wanted = |_: &usize| edits || (short && picked.is_some());
        if let Some(index) = picked.or(other).filter(wanted) {
            self.edit(index, round)?;
            self.tally.edited += usize::from(away.contains(&index));
        }
        Ok(())
    }

    /// Whether the daemon has nothing to do, and reports only files with an edit.
    fn is_done(&self, daemon: &Daemon) -> io::Result<bool> {
        let account = ACCOUNT;
        let folders = daemon.call(Command::Problems { account })?.folders;
        let Some(folders) = folders else {
            return Ok(false);
        };
        let done = [State::UpToDate, State::UpToDateWithProblems].map(Some);
        let problems = folders.problems.into_iter().flat_map(|list| list.items);
        let mut problems = problems.map(|problem| (problem.reason, problem.path));
        let edited = |path: Option<PathBuf>| {
            let mut mine = self.entries.iter().filter(|entry| entry.mine);
            mine.any(|entry| Some(&entry.path) == path.as_ref())
        };
        Ok(done.contains(&folders.pairs[0].state)
            && problems.all(|(reason, path)| {
                matches!(reason, Reason::Edited | Reason::OwnVersion) && edited(path)
            }))
    }

    /// The folder matches put.io, edits are kept, and the daemon has nothing else to report.
    fn settled(&self, daemon: &Daemon) -> io::Result<()> {
        let (expected, mut last) = (self.expected()?, Files::new());
        let mut deadline = Instant::now() + 2 * DEADLINE;
        loop {
            let found = files(&self.local)?;
            if found != last {
                last.clone_from(&found);
                deadline = Instant::now() + 2 * DEADLINE;
            }
            if found == expected && self.is_done(daemon)? {
                break;
            }
            let status = daemon.call(Command::Problems { account: ACCOUNT })?.folders;
            if Instant::now() > deadline {
                let wrong = expected
                    .iter()
                    .filter(|(path, bytes)| found.get(*path) != Some(*bytes));
                let wrong: Vec<_> = wrong.map(|(path, _)| path).collect();
                return Err(io::Error::other(format!(
                    "stuck: {wrong:?}, status {status:?}"
                )));
            }
            thread::sleep(Duration::from_millis(20));
        }
        let plan = daemon.settled_plan("films")?;
        let mut open: Vec<_> = plan.iter().map(|item| PathBuf::from(&item.path)).collect();
        let mine = self.entries.iter().filter(|entry| entry.mine);
        let mut mine: Vec<_> = mine.map(|entry| entry.path.clone()).collect();
        open.sort();
        mine.sort();
        if open != mine {
            return Err(io::Error::other(format!("still planned: {plan:?}")));
        }
        Ok(())
    }

    fn round(&mut self, away: &[usize], round: usize) -> io::Result<Vec<usize>> {
        self.draw = Draw::new(self.seed, round);
        let moment = self.moment(away);
        self.history.push(format!("round {round}, {moment:?}"));
        self.change(away, round, moment)?;
        let returns = matches!(moment, Moment::Returned);
        self.lab.cloud.set_media_down(returns);
        self.lab.cloud.take_requests();
        let daemon = self.start()?;
        self.watch(moment, away)?;
        daemon.kill()?;
        self.lab.cloud.set_media_down(false);
        self.note(", killed");
        let now = self.check()?;
        let paths: Vec<_> = now.iter().map(|index| &self.entries[*index].path).collect();
        let text = format!(", away {paths:?}");
        self.note(&text);
        let waited = !matches!(moment, Moment::Any(_) | Moment::Back);
        let new = now.iter().any(|index| waited || !away.contains(index));
        self.tally.kills += 1;
        self.tally.between += usize::from(new);
        Ok(now)
    }

    fn rounds(&mut self, daemon: Daemon) -> io::Result<()> {
        daemon.kill()?;
        let (length, start) = (self.length, Instant::now());
        let mut away = Vec::new();
        for round in 0.. {
            let tally = &self.tally;
            let enough = tally.between >= length.between
                && tally.returned >= length.returned
                && tally.edited >= length.edited;
            if enough && (round >= length.rounds || start.elapsed() > length.time) {
                break;
            }
            if start.elapsed() > length.limit {
                return Err(io::Error::other(format!(
                    "no file was lost, but this machine was too slow to kill the daemon at the right moments: {tally:?}"
                )));
            }
            away = self.round(&away, round)?;
        }
        self.history.push("the end".into());
        let daemon = self.start()?;
        self.settled(&daemon)?;
        daemon.kill()?;
        for index in self.synced() {
            self.renew(index)?;
        }
        self.settled(&self.start()?)
    }
}

/// Every visible file below `root`.
fn files(root: &Path) -> io::Result<Files> {
    let (mut found, mut pending) = (Files::new(), vec![root.to_owned()]);
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(dir)? {
            let (entry, path) = entry.map(|entry| (entry.file_type(), entry.path()))?;
            let name = path.strip_prefix(root).map_err(io::Error::other)?;
            if name.to_string_lossy().starts_with(".putio-sync") {
                continue;
            }
            if entry?.is_dir() {
                pending.push(path);
                continue;
            }
            match fs::read(&path) {
                Ok(bytes) => drop(found.insert(name.to_owned(), bytes)),
                Err(error) if error.kind() == io::ErrorKind::NotFound => (),
                Err(error) => return Err(error),
            }
        }
    }
    Ok(found)
}

fn stored(profile: &Path) -> io::Result<Stored> {
    let (mut found, mut pending) = (Stored::new(), vec![profile.to_owned()]);
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if entry.file_type()?.is_dir() {
                pending.push(entry.path());
            } else if name.ends_with(".previous") || name.ends_with(".stage") {
                found.insert(name, fs::read(entry.path())?);
            }
        }
    }
    Ok(found)
}

fn crash(seed: u64, length: Length) -> io::Result<()> {
    let failed = |error| io::Error::other(format!("seed {seed}: {error}"));
    let (mut run, daemon) = Run::new(seed, length).map_err(failed)?;
    if let Err(error) = run.rounds(daemon) {
        let round = run.history.last().map_or("", String::as_str);
        let round = round.split(',').next().unwrap_or_default();
        eprintln!("seed {seed}\n{}", run.history.join("\n"));
        return Err(failed(io::Error::other(format!("{round}: {error}"))));
    }
    println!("seed {seed}: {:?}", run.tally);
    Ok(())
}

#[test]
fn killed_updates_keep_every_file_and_finish() -> io::Result<()> {
    let length = Length {
        rounds: 25,
        time: Duration::from_secs(15),
        between: 3,
        returned: 2,
        edited: 1,
        limit: Duration::from_secs(120),
    };
    crash(SEED, length)
}

#[test]
#[ignore = "takes several minutes"]
fn many_killed_updates_keep_every_file_and_finish() -> io::Result<()> {
    let length = Length {
        rounds: 100,
        time: Duration::from_secs(120),
        between: 25,
        returned: 5,
        edited: 1,
        limit: Duration::from_secs(600),
    };
    (SEED + 1..=SEED + 20).try_for_each(|seed| crash(seed, length))
}
