#![cfg(any(target_os = "macos", target_os = "linux"))]

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};
use sync_client::Command;
use sync_lab::{Daemon, Lab, Library};

const DAEMON: &str = env!("CARGO_BIN_EXE_lab-daemon");
const HOUR: Duration = Duration::from_secs(3600);
const DEADLINE: Duration = Duration::from_secs(20);
const SEED: u64 = 1900;
const FILES: usize = 16;

type Files = BTreeMap<PathBuf, Vec<u8>>;

/// Repeats the choices of a run. The moment of each kill also depends on the machine.
struct Draw(u64);

impl Draw {
    fn below(&mut self, end: u64) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        (z ^ (z >> 31)) % end
    }

    fn pick(&mut self, from: &[usize]) -> Option<usize> {
        let end = u64::try_from(from.len()).ok().filter(|end| *end > 0)?;
        from.get(usize::try_from(self.below(end)).ok()?).copied()
    }
}

/// How long a run goes on.
struct Length {
    rounds: usize,
    /// A slow machine may stop after this time with fewer rounds.
    time: Duration,
    /// Kills between the two renames that a run needs. It adds rounds until it has them.
    between: usize,
    /// The run fails when it still has too few of them.
    limit: Duration,
}

#[derive(Clone, Copy, Debug)]
enum Moment {
    /// This long after an old file left its name.
    Gone(Duration),
    /// As soon as the file of the last kill is back under its name.
    Back,
    /// This long after the start.
    Any(Duration),
}

struct Entry {
    path: PathBuf,
    id: u64,
    /// The bytes that had this name after the last kill, or before the file left it.
    last: Vec<u8>,
    /// The version before `last`. It returns when a kill comes before the new one is recorded.
    older: Option<Vec<u8>>,
    mine: bool,
}

#[derive(Debug, Default)]
struct Tally {
    kills: usize,
    /// Kills between the two renames: the old file had just left its name, and nothing replaced it.
    between: usize,
    /// Kills right after a file came back.
    back: usize,
    /// Kills after which the old version returned, although the new one had its name already.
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
    draw: Draw,
    tally: Tally,
}

impl Run {
    fn new(seed: u64) -> io::Result<(Self, Daemon)> {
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
                older: None,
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
            draw: Draw(seed),
            tally: Tally::default(),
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

    fn moment(&mut self) -> Moment {
        match self.draw.below(10) {
            0..5 => Moment::Gone(Duration::ZERO),
            5..7 => Moment::Gone(Duration::from_micros(self.draw.below(20_000))),
            7..9 => Moment::Back,
            _ => Moment::Any(Duration::from_millis(self.draw.below(300))),
        }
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
            Moment::Back if !before.is_empty() => {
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
            Moment::Back => Duration::ZERO,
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
        thread::sleep(delay);
        Ok(())
    }

    /// Each file is whole under its name, or its old bytes are in private storage.
    fn check(&mut self) -> io::Result<Vec<usize>> {
        let (mut found, away) = (files(&self.local)?, self.away()?);
        let saved = saved(&self.lab.profile())?;
        for index in 0..FILES {
            let listed = self.listed(&self.entries[index])?;
            let entry = &mut self.entries[index];
            let older = entry.older.as_ref();
            let wrong = match found.remove(&entry.path) {
                Some(bytes) if bytes == entry.last => None,
                Some(_) if entry.mine => Some("lost the edit of the user"),
                Some(bytes) if bytes == listed => {
                    entry.older = Some(std::mem::replace(&mut entry.last, bytes));
                    None
                }
                Some(bytes) if older == Some(&bytes) => {
                    (entry.last, entry.older) = (bytes, None);
                    self.tally.undone += 1;
                    None
                }
                Some(_) => Some("has bytes of no expected version"),
                None if entry.mine => Some("lost the file of the user"),
                None if saved.contains(&entry.last) => None,
                None if older.is_some_and(|older| saved.contains(older)) => {
                    entry.last = entry.older.take().unwrap_or_default();
                    self.tally.undone += 1;
                    None
                }
                None => Some("lost its old bytes"),
            };
            if let Some(wrong) = wrong {
                let path = entry.path.display();
                return Err(io::Error::other(format!("{path} {wrong}")));
            }
        }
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
        let id = self.entries[index].id;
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
        if self.draw.below(2) == 0 {
            fs::write(path, &mine)?;
        } else {
            let draft = self.local.with_file_name("draft");
            fs::write(&draft, &mine)?;
            fs::rename(draft, path)?;
        }
        (entry.last, entry.mine) = (mine, true);
        Ok(())
    }

    /// Change put.io and the local folder while no daemon runs.
    fn change(&mut self, away: &[usize], round: usize) -> io::Result<()> {
        if self.draw.below(3) == 0
            && let Some(index) = self.draw.pick(away)
        {
            self.renew(index)?;
            self.tally.renewed += 1;
        }
        for _ in 0..1 + self.draw.below(2) {
            let synced = self.synced();
            if let Some(index) = self.draw.pick(&synced) {
                self.renew(index)?;
            }
        }
        let synced = self.synced();
        if synced.len() > FILES / 2 && self.draw.below(5) == 0 {
            let index = match self.draw.pick(away) {
                Some(index) if self.draw.below(3) > 0 => Some(index),
                _ => self.draw.pick(&synced),
            };
            if let Some(index) = index {
                self.edit(index, round)?;
                self.tally.edited += usize::from(away.contains(&index));
            }
        }
        Ok(())
    }

    /// The folder matches put.io, edits are kept, and the daemon has nothing to report.
    fn settled(&self, daemon: &Daemon) -> io::Result<()> {
        let (expected, mut last) = (self.expected()?, Files::new());
        let mut deadline = Instant::now() + 2 * DEADLINE;
        loop {
            let found = files(&self.local)?;
            if found != last {
                last.clone_from(&found);
                deadline = Instant::now() + 2 * DEADLINE;
            }
            let warning = daemon.call(Command::Snapshot)?.warning;
            if found == expected && warning.is_none() {
                break;
            }
            if Instant::now() > deadline {
                let wrong = expected
                    .iter()
                    .filter(|(path, bytes)| found.get(*path) != Some(*bytes));
                let wrong: Vec<_> = wrong.map(|(path, _)| path).collect();
                return Err(io::Error::other(format!(
                    "stuck: {wrong:?}, warning {warning:?}"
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

    fn rounds(&mut self, daemon: Daemon, length: &Length) -> io::Result<()> {
        daemon.kill()?;
        let (mut away, start) = (Vec::new(), Instant::now());
        for round in 0.. {
            let enough = self.tally.between >= length.between;
            if enough && (round >= length.rounds || start.elapsed() > length.time) {
                break;
            }
            if start.elapsed() > length.limit {
                let text = format!("too few kills between the renames: {:?}", self.tally);
                return Err(io::Error::other(text));
            }
            self.change(&away, round)?;
            let daemon = self.start()?;
            let moment = self.moment();
            let step = |error| io::Error::other(format!("round {round}, {moment:?}: {error}"));
            self.watch(moment, &away).map_err(step)?;
            daemon.kill()?;
            let before = std::mem::replace(&mut away, self.check().map_err(step)?);
            let waited = !matches!(moment, Moment::Any(_));
            let new = away.iter().any(|index| waited || !before.contains(index));
            self.tally.kills += 1;
            self.tally.between += usize::from(new);
        }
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

/// Every old version in private storage.
fn saved(profile: &Path) -> io::Result<Vec<Vec<u8>>> {
    let (mut found, mut pending) = (Vec::new(), vec![profile.to_owned()]);
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(dir)? {
            let (kind, path) = entry.map(|entry| (entry.file_type(), entry.path()))?;
            if kind?.is_dir() {
                pending.push(path);
            } else if path.extension().is_some_and(|end| end == "previous") {
                found.push(fs::read(path)?);
            }
        }
    }
    Ok(found)
}

fn crash(seed: u64, length: &Length) -> io::Result<()> {
    let failed = |error| io::Error::other(format!("seed {seed}: {error}"));
    let (mut run, daemon) = Run::new(seed).map_err(failed)?;
    run.rounds(daemon, length).map_err(failed)?;
    println!("seed {seed}: {:?}", run.tally);
    Ok(())
}

#[test]
fn killed_updates_keep_every_file_and_finish() -> io::Result<()> {
    let length = Length {
        rounds: 25,
        time: Duration::from_secs(15),
        between: 6,
        limit: Duration::from_secs(120),
    };
    crash(SEED, &length)
}

#[test]
#[ignore = "takes several minutes"]
fn many_killed_updates_keep_every_file_and_finish() -> io::Result<()> {
    let length = Length {
        rounds: 100,
        time: Duration::from_secs(120),
        between: 25,
        limit: Duration::from_secs(600),
    };
    (SEED + 1..=SEED + 20).try_for_each(|seed| crash(seed, &length))
}
