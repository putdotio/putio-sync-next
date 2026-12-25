//! Runs fixed workloads on the shipped daemon and counts the work of each step.

use crate::budget::{ALLOCATIONS, Budget, Counts, compare};
use crate::{downloads, time};
use std::collections::BTreeMap;
use std::fs::{self, Permissions};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command as Process, ExitCode};
use std::time::{Duration, Instant};
use std::{env, io, thread};
use sync_client::{Action, Command};
use sync_lab::meter;
use sync_lab::{Daemon, Lab, Library, WINDOW};
use tempfile::TempDir;

const SAVED: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/budget.json");
const QUIET: Duration = Duration::from_millis(400);
const DEADLINE: Duration = Duration::from_secs(60);
const IDLE: Duration = Duration::from_secs(5);
/// Tokio may wake once more for a timer that ended, at the latest after 4,096 ms.
const LAST_TIMER: Duration = Duration::from_secs(5);
const BLOCKED: u8 = 3;

const OPENS: &str = "file opens";
const SYNCS: &str = "disk syncs";
const RENAMES: &str = "renames";
const DELETES: &str = "deletes";
const WRITES: &str = "database writes";
const FOLDERS: &str = "new folders";
const CUTS: &str = "truncations";
/// Varies while the daemon works, so only the idle step keeps it.
const WAKEUPS: &str = "wakeups";
/// The C library reads this when it returns memory, which depends on thread timing.
const ALLOCATOR: &str = "\"/proc/sys/vm/overcommit_memory\"";
const IDLE_STEP: &str = "9 idle";
const CALLS: [(&str, &str); 16] = [
    ("openat", OPENS),
    ("fsync", SYNCS),
    ("fdatasync", SYNCS),
    ("rename", RENAMES),
    ("renameat", RENAMES),
    ("renameat2", RENAMES),
    ("unlink", DELETES),
    ("unlinkat", DELETES),
    ("pwrite64", WRITES),
    ("mkdir", FOLDERS),
    ("mkdirat", FOLDERS),
    ("ftruncate", CUTS),
    ("epoll_wait", WAKEUPS),
    ("epoll_pwait", WAKEUPS),
    ("clock_nanosleep", WAKEUPS),
    ("futex", WAKEUPS),
];

pub struct Workload {
    pub name: &'static str,
    folders: u64,
    files: u64,
    local: u64,
    /// put.io files that already have a local copy. The daemon saves what it read once a second, so
    /// even a slow machine must read all of them in less.
    copies: usize,
    /// Timed scans per process, and the pause before each one. The small library stays below the
    /// request limit. The large one pauses until the limit resets.
    pub scans: usize,
    pub pause: Duration,
}

pub const WORKLOADS: [Workload; 2] = [
    Workload {
        name: "5,000 files",
        folders: 40,
        files: 5_000,
        local: 1_000,
        copies: 2,
        scans: 15,
        pause: Duration::ZERO,
    },
    Workload {
        name: "near the item limit",
        folders: 700,
        files: 32_000,
        local: 0,
        copies: 0,
        scans: 3,
        pause: WINDOW,
    },
];

/// Starts the daemon under strace, which writes one line per call.
pub struct Trace {
    dir: TempDir,
}

impl Trace {
    pub fn new(daemon: &Path) -> io::Result<Self> {
        let trace = Self {
            dir: TempDir::new()?,
        };
        let calls = CALLS.map(|(call, _)| call).join(",");
        let script = format!(
            "#!/bin/sh\nexec strace -D -f -qq --seccomp-bpf -o {:?} -e trace={calls} {daemon:?} \"$@\"\n",
            trace.log()
        );
        fs::write(trace.program(), script)?;
        fs::set_permissions(trace.program(), Permissions::from_mode(0o700))?;
        Ok(trace)
    }

    pub fn program(&self) -> PathBuf {
        self.dir.path().join("daemon")
    }

    fn log(&self) -> PathBuf {
        self.dir.path().join("calls")
    }

    /// How many calls deleted a file whose name ends with `name`.
    pub fn deleted(&self, name: &str) -> io::Result<u64> {
        let end = format!("{name}\"");
        let log = fs::read_to_string(self.log())?;
        let deleted = |line: &&str| line.contains("unlink") && line.contains(&end);
        Ok(log.lines().filter(deleted).count() as u64)
    }

    pub fn counts(&self) -> io::Result<Counts> {
        let mut counts: Counts = CALLS
            .iter()
            .map(|(_, count)| ((*count).to_owned(), 0))
            .collect();
        for line in fs::read_to_string(self.log())?.lines() {
            if line.contains(ALLOCATOR) {
                continue;
            }
            let call = line.split_whitespace().nth(1).unwrap_or_default();
            let name = call.split_once('(').map(|(name, _)| name);
            let known = CALLS.iter().find(|(call, _)| Some(*call) == name);
            if let Some((_, count)) = known {
                *counts.entry((*count).to_owned()).or_default() += 1;
            }
        }
        Ok(counts)
    }
}

/// Splits the running totals into steps.
struct Steps<'a> {
    lab: &'a Lab,
    trace: &'a Trace,
    before: Counts,
    found: BTreeMap<String, Counts>,
    peak: u64,
}

impl Steps<'_> {
    /// Wait until the daemon stops working, then charge everything since the last step to `name`.
    /// An idle daemon has nothing to wait for.
    fn end(&mut self, name: &str) -> io::Result<()> {
        let deadline = Instant::now() + DEADLINE;
        let mut last = self.totals()?;
        loop {
            if name == IDLE_STEP {
                break;
            }
            thread::sleep(QUIET);
            let next = self.totals()?;
            if next == last {
                break;
            }
            if Instant::now() >= deadline {
                return Err(io::Error::other(format!("{name} did not settle.")));
            }
            last = next;
        }
        let before = |count: &String| self.before.get(count).copied().unwrap_or_default();
        let mut counts: Counts = last
            .iter()
            .map(|(count, total)| (count.clone(), total - before(count)))
            .collect();
        let requests = self.lab.cloud.take_requests().len() as u64;
        counts.insert("requests".into(), requests);
        if name != IDLE_STEP {
            counts.remove(WAKEUPS);
        }
        self.found.insert(name.into(), counts);
        self.before = last;
        Ok(())
    }

    fn totals(&mut self) -> io::Result<Counts> {
        let mut totals = self.trace.counts()?;
        let memory = meter::read(&self.lab.meter())?;
        self.peak = self.peak.max(memory.peak);
        totals.insert(ALLOCATIONS.into(), memory.allocations);
        Ok(totals)
    }
}

/// A status call costs less during the startup scan than after it, so nothing calls the daemon
/// before it is quiet.
fn launch(lab: &Lab) -> io::Result<Daemon> {
    let mut daemon = lab.signing_in(&lab.cloud.token())?;
    let deadline = Instant::now() + DEADLINE;
    while !lab.cloud.was_asked() {
        daemon.check_running()?;
        if Instant::now() >= deadline {
            return Err(io::Error::other("The daemon did not sign in."));
        }
        thread::sleep(Duration::from_millis(5));
    }
    Ok(daemon)
}

pub fn prepare(workload: &Workload) -> (Library, u64) {
    let mut library = Library::new(218);
    let films = library.folder(0, "Films");
    library.grow(films, workload.folders, workload.files);
    (library, films)
}

pub fn check_plan(found: usize, expected: usize) -> io::Result<()> {
    if found == expected {
        return Ok(());
    }
    Err(io::Error::other(format!(
        "The plan has {found} items, expected {expected}."
    )))
}

fn measure(workload: &Workload, daemon: &Path) -> io::Result<(BTreeMap<String, Counts>, u64)> {
    let (library, films) = prepare(workload);
    let tree = library.tree(films);
    let expected = tree.len();
    let copies = tree
        .iter()
        .filter_map(|(path, id)| Some((path.clone(), library.bytes(*id).ok()?)))
        .take(workload.copies)
        .collect::<Vec<_>>();
    let trace = Trace::new(daemon)?;
    let lab = Lab::new(trace.program(), library)?;
    lab.cloud.close_connections();
    let local = lab.local("films")?;
    let mut steps = Steps {
        lab: &lab,
        trace: &trace,
        before: Counts::new(),
        found: BTreeMap::new(),
        peak: 0,
    };
    let daemon = launch(&lab)?;
    steps.end("1 start")?;
    daemon.pair("films", &local, films)?;
    steps.end("2 pair, two scans")?;
    check_plan(daemon.plan("films")?.len(), expected)?;
    steps.end("3 scan")?;
    daemon.kill()?;
    thread::sleep(QUIET);
    steps.before.clear();
    let daemon = launch(&lab)?;
    steps.end("4 restart")?;
    daemon.call(Command::Snapshot)?;
    steps.end("5 status")?;
    if workload.local > 0 {
        for index in 0..workload.local {
            let folder = local.join(format!("Local {}", index % 20));
            fs::create_dir_all(&folder)?;
            fs::write(folder.join(format!("{index}.txt")), index.to_string())?;
        }
        daemon.plan("films")?;
        steps.end("6 scan local files")?;
    }
    if !copies.is_empty() {
        for (path, bytes) in &copies {
            let path = local.join(path);
            fs::create_dir_all(path.parent().ok_or(io::ErrorKind::InvalidInput)?)?;
            fs::write(path, bytes)?;
        }
        thread::sleep(QUIET);
        daemon.plan("films")?;
        steps.end("7 read existing files")?;
        let checking = |item: &sync_client::PlanItem| item.action == Action::Checking;
        if daemon.plan("films")?.iter().any(checking) {
            return Err(io::Error::other("A file was not read, or was read twice."));
        }
        steps.end("8 scan read files")?;
    }
    thread::sleep(LAST_TIMER);
    let wakeups = steps.totals()?.remove(WAKEUPS).unwrap_or_default();
    steps.before.insert(WAKEUPS.into(), wakeups);
    thread::sleep(IDLE);
    steps.end(IDLE_STEP)?;
    let unexpected = lab.cloud.take_unexpected();
    if !unexpected.is_empty() {
        return Err(io::Error::other(format!("Unexpected: {unexpected:?}")));
    }
    Ok((steps.found, steps.peak))
}

fn run(daemon: &Path) -> io::Result<Budget> {
    let mut found = Budget::new();
    for workload in &WORKLOADS {
        let start = Instant::now();
        let (steps, peak) = measure(workload, daemon)?;
        eprintln!(
            "{}: {:.1} s, peak heap {:.1} MiB (not gated)",
            workload.name,
            start.elapsed().as_secs_f64(),
            peak as f64 / f64::from(1 << 20)
        );
        found.insert(workload.name.into(), steps);
    }
    Ok(found)
}

fn print(found: &Budget) {
    for (workload, steps) in found {
        println!("\n{workload}");
        for (step, counts) in steps {
            let counts: Vec<_> = counts
                .iter()
                .map(|(name, n)| format!("{name} {n}"))
                .collect();
            println!("  {step}: {}", counts.join(", "));
        }
    }
}

fn check_build() -> io::Result<()> {
    if cfg!(not(all(target_os = "linux", target_arch = "x86_64"))) || cfg!(debug_assertions) {
        return Err(io::Error::other(
            "Run a release build on x86-64 Linux. Budgets hold only there.",
        ));
    }
    Ok(())
}

fn bench(accept: bool) -> io::Result<bool> {
    if env::temp_dir() != Path::new("/tmp") {
        return Err(io::Error::other(
            "Unset TMPDIR. The daemon opens every folder above its own, so depth changes the counts.",
        ));
    }
    let strace = Process::new("strace").arg("--version").output();
    strace.map_err(|error| io::Error::other(format!("Install strace ({error}).")))?;
    let daemon = env::current_exe()?.with_file_name("lab-daemon");
    let (first, second) = (run(&daemon)?, run(&daemon)?);
    print(&first);
    let varies = compare(&first, &second);
    if !varies.is_empty() {
        println!("\nTwo runs disagree:\n  {}", varies.join("\n  "));
        return Ok(false);
    }
    if accept {
        let mut text = serde_json::to_string_pretty(&first)?;
        text.push('\n');
        fs::write(SAVED, text)?;
        println!("\nSaved {SAVED}");
        return Ok(true);
    }
    let saved: Budget = serde_json::from_str(&fs::read_to_string(SAVED)?)?;
    let differs = compare(&saved, &first);
    if differs.is_empty() {
        println!("\nWithin budget.");
    } else {
        println!("\nBudget -> found:\n  {}", differs.join("\n  "));
        println!("Fix the extra work. If the change is intended, run again with --accept.");
    }
    Ok(differs.is_empty())
}

pub fn main() -> ExitCode {
    let args: Vec<_> = env::args().skip(1).collect();
    let run = || match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        [] => bench(false),
        ["--accept"] => bench(true),
        ["--downloads", rounds] => {
            let rounds = rounds.parse().ok().filter(|rounds| *rounds > 0);
            downloads::measure(rounds.ok_or(io::ErrorKind::InvalidInput)?)
        }
        ["--time", old, new] => time::compare(Path::new(old), Path::new(new)),
        _ => Err(io::Error::other(
            "usage: lab-bench [--accept | --downloads ROUNDS | --time OLD NEW]",
        )),
    };
    match check_build().and_then(|()| run()) {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(error) => {
            eprintln!("{error}");
            BLOCKED.into()
        }
    }
}
