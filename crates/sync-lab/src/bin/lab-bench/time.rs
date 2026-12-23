//! Times two builds of the daemon in turns, so that both meet the same noise.

use crate::bench::{WORKLOADS, Workload, check_plan, prepare};
use std::path::Path;
use std::time::Instant;
use std::{fs, io, thread};
use sync_lab::Lab;

/// Counted rounds. One more runs first to warm the caches.
const ROUNDS: usize = 20;
/// By chance, equal builds reach this in about 1 of 5,000 comparisons.
const LOSSES: usize = 18;
const WORSE: f64 = 1.03;
const MEASURES: [&str; 3] = ["scan time, ms", "scan CPU, ms", "peak memory, MiB"];

type Sample = [f64; MEASURES.len()];

#[derive(Debug, PartialEq, Eq)]
enum Verdict {
    Same,
    Better,
    Worse,
}

fn median(values: impl Iterator<Item = f64>) -> f64 {
    let mut values: Vec<_> = values.collect();
    values.sort_by(f64::total_cmp);
    let half = values.len() / 2;
    if values.len().is_multiple_of(2) {
        f64::midpoint(values[half - 1], values[half])
    } else {
        values[half]
    }
}

/// Compare the two values of each round. The ratio is the median of new over old.
fn judge(pairs: &[(f64, f64)]) -> (f64, Verdict) {
    let ratio = median(pairs.iter().map(|(old, new)| new / old));
    let slower = pairs.iter().filter(|(old, new)| new > old).count();
    let faster = pairs.iter().filter(|(old, new)| new < old).count();
    let verdict = if slower >= LOSSES && ratio > WORSE {
        Verdict::Worse
    } else if faster >= LOSSES && ratio < 1.0 / WORSE {
        Verdict::Better
    } else {
        Verdict::Same
    };
    (ratio, verdict)
}

/// The CPU time of every thread, in milliseconds.
fn cpu(pid: u32) -> io::Result<f64> {
    let mut total = 0;
    for task in fs::read_dir(format!("/proc/{pid}/task"))? {
        let text = fs::read_to_string(task?.path().join("schedstat"))?;
        let spent = text.split_whitespace().next().unwrap_or_default();
        total += spent.parse::<u64>().map_err(io::Error::other)?;
    }
    Ok(total as f64 / 1e6)
}

/// The most memory the process has held, in MiB.
fn peak(pid: u32) -> io::Result<f64> {
    let status = fs::read_to_string(format!("/proc/{pid}/status"))?;
    let line = status.lines().find_map(|line| line.strip_prefix("VmHWM:"));
    let kib = line.and_then(|line| line.trim().strip_suffix(" kB"));
    let kib = kib.ok_or_else(|| io::Error::other("Cannot read peak memory."))?;
    Ok(kib.trim().parse::<f64>().map_err(io::Error::other)? / 1024.0)
}

/// Pair a folder in a new process, then keep the fastest of several scans. Other work on the
/// machine can only slow a scan down.
fn sample(workload: &Workload, program: &Path) -> io::Result<Sample> {
    let (library, films) = prepare(workload);
    let expected = library.tree(films).len();
    let lab = Lab::new(program, library)?;
    let local = lab.local("films")?;
    let daemon = lab.headless(&lab.cloud.token())?;
    daemon.pair("films", &local, films)?;
    let (mut wall, mut spent) = (f64::INFINITY, f64::INFINITY);
    for _ in 0..workload.scans {
        thread::sleep(workload.pause);
        let (before, start) = (cpu(daemon.id())?, Instant::now());
        let items = daemon.plan("films")?.len();
        wall = wall.min(start.elapsed().as_secs_f64() * 1e3);
        let used = cpu(daemon.id())? - before;
        if used <= 0.0 {
            return Err(io::Error::other("Cannot read the CPU time of the daemon."));
        }
        spent = spent.min(used);
        check_plan(items, expected)?;
    }
    if lab.cloud.take_refused() > 0 {
        return Err(io::Error::other("The scans reached the request limit."));
    }
    Ok([wall, spent, peak(daemon.id())?])
}

pub fn range(values: impl Iterator<Item = f64> + Clone) -> String {
    let low = values.clone().fold(f64::INFINITY, f64::min);
    let high = values.clone().fold(0.0, f64::max);
    format!("{:.1} ({low:.1} to {high:.1})", median(values))
}

/// Returns whether the new build is no worse.
pub fn compare(old: &Path, new: &Path) -> io::Result<bool> {
    let mut passed = true;
    for workload in &WORKLOADS {
        println!("\n{}, {ROUNDS} rounds: median (range)", workload.name);
        let mut rounds: Vec<(Sample, Sample)> = Vec::new();
        for round in 0..=ROUNDS {
            let pair = if round % 2 == 0 {
                let old = sample(workload, old)?;
                (old, sample(workload, new)?)
            } else {
                let new = sample(workload, new)?;
                (sample(workload, old)?, new)
            };
            if round > 0 {
                rounds.push(pair);
            }
        }
        for (at, measure) in MEASURES.iter().enumerate() {
            let pairs: Vec<_> = rounds.iter().map(|(old, new)| (old[at], new[at])).collect();
            let (ratio, verdict) = judge(&pairs);
            let lost = pairs.iter().filter(|(old, new)| new > old).count();
            println!(
                "  {measure}: {} -> {}, {:+.1}%, worse in {lost}, {verdict:?}",
                range(pairs.iter().map(|pair| pair.0)),
                range(pairs.iter().map(|pair| pair.1)),
                (ratio - 1.0) * 100.0
            );
            passed &= verdict != Verdict::Worse;
        }
    }
    Ok(passed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pairs(worse: usize, by: f64) -> Vec<(f64, f64)> {
        (0..ROUNDS)
            .map(|round| (100.0, if round < worse { 100.0 * by } else { 99.0 }))
            .collect()
    }

    #[test]
    fn worse_needs_both_enough_rounds_and_enough_difference() {
        assert_eq!(judge(&pairs(18, 1.05)).1, Verdict::Worse);
        assert_eq!(judge(&pairs(17, 1.05)).1, Verdict::Same);
        assert_eq!(judge(&pairs(20, 1.02)).1, Verdict::Same);
        assert_eq!(judge(&pairs(20, 0.90)).1, Verdict::Better);
    }

    #[test]
    fn the_median_of_an_even_count_is_between_the_middle_values() {
        assert!((median([4.0, 1.0, 2.0, 9.0].into_iter()) - 3.0).abs() < 1e-9);
        assert!((median([5.0, 1.0, 2.0].into_iter()) - 2.0).abs() < 1e-9);
    }
}
