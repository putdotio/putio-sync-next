//! Measures many small downloads, and whether each one costs more in a larger library.

use crate::bench::Trace;
use crate::time::range;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use std::{env, fs, io, thread};
use sync_lab::{Lab, Library};

const FILES: [u64; 3] = [300, 1_000, 3_000];
/// The most files in one folder. The second layout keeps every folder small.
const LAYOUTS: [u64; 2] = [u64::MAX, 100];
const AT_ONCE: usize = 4;
const HOUR: Duration = Duration::from_secs(3600);
const STALLED: Duration = Duration::from_secs(60);
const QUIET: Duration = Duration::from_millis(500);
/// SQLite deletes its journal once for each transaction that wrote something.
const JOURNAL: &str = "runtime.sqlite-journal";

struct Sample {
    /// Milliseconds per file: whole run, first fifth and last fifth.
    wall: [f64; 3],
    cpu: f64,
    counts: Vec<(String, f64)>,
}

fn library(files: u64, folder: u64) -> (Library, u64) {
    let mut library = Library::new(19);
    let films = library.folder(0, "Films");
    let mut parent = films;
    for index in 0..files {
        if folder < files && index % folder == 0 {
            parent = library.folder(films, format!("Folder {:03}", index / folder));
        }
        library.file(
            parent,
            format!("Clip {index:06}.mkv"),
            9_000 + index % 2_000,
        );
    }
    (library, films)
}

/// User and system time of the process in milliseconds, with threads that ended.
fn cpu(pid: u32) -> io::Result<f64> {
    let text = fs::read_to_string(format!("/proc/{pid}/stat"))?;
    let fields = text.rsplit_once(')').map_or("", |(_, rest)| rest);
    let ticks = fields.split_whitespace().skip(11).take(2);
    let ticks: Result<Vec<u64>, _> = ticks.map(str::parse).collect();
    Ok(ticks.map_err(io::Error::other)?.iter().sum::<u64>() as f64 * 10.0)
}

/// When each file got its final name, in milliseconds since 1970.
fn arrivals(local: &Path) -> io::Result<Vec<f64>> {
    let (mut found, mut pending) = (Vec::new(), vec![local.to_owned()]);
    while let Some(folder) = pending.pop() {
        for entry in fs::read_dir(folder)? {
            let entry = entry?;
            let meta = entry.metadata()?;
            if meta.is_dir() {
                pending.push(entry.path());
            } else if !entry.file_name().to_string_lossy().starts_with('.') {
                found.push(meta.ctime() as f64 * 1e3 + meta.ctime_nsec() as f64 / 1e6);
            }
        }
    }
    found.sort_by(f64::total_cmp);
    Ok(found)
}

fn sample(files: u64, folder: u64, daemon: &Path, traced: bool) -> io::Result<Sample> {
    let trace = traced.then(|| Trace::new(daemon)).transpose()?;
    let program = trace.as_ref().map_or(daemon.to_owned(), Trace::program);
    let (library, films) = library(files, folder);
    let mut lab = Lab::new(program, library)?;
    lab.downloads = Some((AT_ONCE, HOUR));
    let local = lab.local("films")?;
    let daemon = lab.headless(&lab.cloud.token())?;
    let totals = || -> io::Result<Vec<(String, u64)>> {
        let Some(trace) = &trace else {
            return Ok(Vec::new());
        };
        let mut counts: Vec<_> = trace.counts()?.into_iter().collect();
        counts.push(("transactions".into(), trace.deleted(JOURNAL)?));
        Ok(counts)
    };
    daemon.pair("films", &local, films)?;
    lab.cloud.take_requests();
    let (before, spent) = (totals()?, cpu(daemon.id())?);
    let start = SystemTime::now().duration_since(UNIX_EPOCH);
    let start = start.map_err(io::Error::other)?.as_secs_f64() * 1e3;
    let (mut last, mut since) = (0, Instant::now());
    let arrived = loop {
        thread::sleep(QUIET);
        let arrived = arrivals(&local)?;
        if arrived.len() as u64 == files {
            break arrived;
        }
        if arrived.len() != last {
            (last, since) = (arrived.len(), Instant::now());
        }
        if since.elapsed() > STALLED {
            return Err(io::Error::other(format!("Stopped at {last} files.")));
        }
    };
    thread::sleep(QUIET);
    let per_file = |total: f64| total / files as f64;
    let spent = per_file(cpu(daemon.id())? - spent);
    let before = before.into_iter().map(|(_, count)| count);
    let mut counts: Vec<_> = totals()?
        .into_iter()
        .zip(before)
        .map(|((name, after), before)| (name, per_file((after - before) as f64)))
        .collect();
    let requests = lab.cloud.take_requests().len();
    counts.push(("requests".into(), per_file(requests as f64)));
    if lab.cloud.take_refused() > 0 {
        return Err(io::Error::other("The downloads reached the request limit."));
    }
    let unexpected = lab.cloud.take_unexpected();
    if !unexpected.is_empty() {
        return Err(io::Error::other(format!("Unexpected: {unexpected:?}")));
    }
    let fifth = arrived.len() / 5;
    let pace = |from: usize, to: usize| (arrived[to] - arrived[from]) / (to - from) as f64;
    let end = arrived.len() - 1;
    Ok(Sample {
        wall: [
            per_file(arrived[end] - start),
            pace(0, fifth),
            pace(end - fifth, end),
        ],
        cpu: spent,
        counts,
    })
}

/// Time every size in turns, in the order up, down, up. Then count the calls of one run each,
/// because strace slows the daemon down.
pub fn measure(rounds: usize) -> io::Result<bool> {
    let daemon = env::current_exe()?.with_file_name("lab-daemon");
    let cases: Vec<_> = LAYOUTS
        .iter()
        .flat_map(|folder| FILES.map(|files| (*folder, files)))
        .collect();
    let mut found = vec![Vec::new(); cases.len()];
    let mut order: Vec<_> = (0..cases.len()).collect();
    for _ in 0..rounds {
        for &case in &order {
            let (folder, files) = cases[case];
            let sample = sample(files, folder, &daemon, false)?;
            eprintln!("{files} files: {:.1} ms per file", sample.wall[0]);
            found[case].push((sample.wall, sample.cpu));
        }
        order.reverse();
    }
    for ((folder, files), samples) in cases.into_iter().zip(found) {
        let layout = match folder {
            u64::MAX => "in one folder".into(),
            _ => format!("in folders of {folder}"),
        };
        println!("\n{files} files {layout}, {rounds} runs, ms per file: median (range)");
        for (at, name) in ["wall", "first fifth", "last fifth"].iter().enumerate() {
            println!("  {name}: {}", range(samples.iter().map(|s| s.0[at])));
        }
        println!("  CPU: {}", range(samples.iter().map(|s| s.1)));
        let traced = sample(files, folder, &daemon, true)?;
        for (name, count) in traced.counts {
            println!("  {name} per file: {count:.2}");
        }
    }
    Ok(true)
}
