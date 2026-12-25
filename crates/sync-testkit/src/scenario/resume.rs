use super::{
    FIRST, INITIAL, Process, binary, cli, compare, home, isolated, legacy, owner, require, wait,
};
use nix::libc;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::time::{Duration, Instant};
use std::{fs, io, thread};
use sync_testkit::api::{DOWNLOAD_URL, FOLDER, Fixture, LIST, NAME, RANGE, ROOT, VALIDATE};
use sync_testkit::scratch::Scratch;

struct Sample {
    launch: Instant,
    elapsed: u128,
    daemon: Option<DaemonTiming>,
    user: u128,
    system: u128,
    rss: u128,
}

struct DaemonTiming {
    visible: u128,
    status: u128,
    teardown: u128,
}

fn reap(mut child: Process, start: Instant) -> io::Result<(ExitStatus, Sample)> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some((status, usage)) = child.try_usage()? {
            let micros = |t: libc::timeval| t.tv_sec as u128 * 1_000_000 + t.tv_usec as u128;
            return Ok((
                status,
                Sample {
                    launch: start,
                    elapsed: start.elapsed().as_micros(),
                    daemon: None,
                    user: micros(usage.ru_utime),
                    system: micros(usage.ru_stime),
                    rss: usage.ru_maxrss as u128 * if cfg!(target_os = "linux") { 1024 } else { 1 },
                },
            ));
        }
        if Instant::now() >= deadline {
            return Err(io::ErrorKind::TimedOut.into());
        }
        thread::sleep(Duration::from_micros(100));
    }
}

struct Job {
    profile: Scratch,
    files: Scratch,
    fixture: Fixture,
    target: PathBuf,
    seed: u64,
    go: Option<PathBuf>,
}

impl Job {
    fn prepare(seed: u64, tools: Option<&Path>) -> io::Result<Self> {
        let profile = home()?;
        let files = home()?;
        let fixture = Fixture::interrupted_download(seed)?;
        let library = files.path().canonicalize()?.join("library");
        fs::create_dir(&library)?;
        let go = tools.map(|path| path.join("legacy-sync"));
        let job = Job {
            profile,
            files,
            fixture,
            target: library.join(NAME),
            seed,
            go,
        };
        let root = job.profile.path();
        if let Some(tools) = tools {
            legacy::probe(root, tools)?;
            fs::write(
                root.join("config.toml"),
                format!("once = true\nlocaldir = {library:?}\n"),
            )?;
            let (status, _) = job.go_once()?;
            require(!status.success(), "Go missed the interrupted response.")?;
        } else {
            fs::write(root.join("config.toml"), INITIAL)?;
            fs::write(root.join("endpoint"), &job.fixture.address)?;
            fs::write(root.join("credential"), &job.fixture.token)?;
            fs::write(
                root.join("replica.json"),
                serde_json::to_vec(&[(2, NAME, seed.to_be_bytes())])?,
            )?;
            fs::write(root.join("range-download"), [])?;
            fs::write(root.join("clock-ms"), "100000")?;
            let daemon = owner(root, FIRST)?;
            compare::pair(root, &library, "download")?;
            let result = cli(root, &["operation", "rescan", "7", "2", "films"])?.output()?;
            require(
                !result.status.success(),
                "Rust missed the interrupted response.",
            )?;
            drop(daemon);
            fs::write(root.join("clock-ms"), "110000")?;
            fs::write(root.join("resume-downloads"), [])?;
        }
        require(
            !job.target.try_exists()?,
            "Partial download became visible.",
        )?;
        Ok(job)
    }

    fn go_once(&self) -> io::Result<(ExitStatus, Sample)> {
        let program = self
            .go
            .as_ref()
            .ok_or_else(|| io::Error::other("Missing Go binary."))?;
        let mut command = isolated(self.profile.path(), program);
        command
            .args(["-config", "config.toml"])
            .env("FIXTURE_ENDPOINT", &self.fixture.address)
            .env("PUTIO_PASSWORD", format!("token/{}", self.fixture.token))
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let start = Instant::now();
        reap(Process::spawn(&mut command)?, start)
    }

    fn restart(&self) -> io::Result<Sample> {
        if self.go.is_some() {
            let (status, sample) = self.go_once()?;
            require(status.success(), "Go recovery failed.")?;
            return Ok(sample);
        }
        let mut command = isolated(self.profile.path(), &binary("sync-daemon")?);
        command
            .arg(".")
            .env("FIXTURE_SUPERVISED", "1")
            .stdin(Stdio::piped());
        let start = Instant::now();
        let mut daemon = Process::spawn(&mut command)?;
        wait("download recovery", || {
            require(daemon.0.try_wait()?.is_none(), "Recovery daemon exited.")?;
            self.target.try_exists()
        })?;
        let visible = start.elapsed().as_micros();
        let snapshot = compare::command(self.profile.path(), &["snapshot"])?;
        require(
            snapshot.contains(" | Committed | "),
            "Missing commit receipt.",
        )?;
        let elapsed = start.elapsed().as_micros();
        daemon.0.kill()?;
        let (_, mut sample) = reap(daemon, start)?;
        sample.daemon = Some(DaemonTiming {
            visible,
            status: elapsed - visible,
            teardown: sample.elapsed - elapsed,
        });
        sample.elapsed = elapsed;
        Ok(sample)
    }

    fn verify(self) -> io::Result<Value> {
        let library = self
            .target
            .parent()
            .ok_or_else(|| io::Error::other("Missing library."))?;
        if self.go.is_some() {
            compare::check_library(library, &[NAME], Some(".putio-sync-tmp"))?;
        } else {
            compare::check_library(library, &[NAME, ".putio-sync-root"], None)?;
        }
        require(
            fs::read(&self.target)? == self.seed.to_be_bytes(),
            "Wrong recovered bytes.",
        )?;
        let record = self.fixture.finish()?;
        let expected = if self.go.is_some() {
            [VALIDATE, ROOT, FOLDER, LIST, DOWNLOAD_URL, RANGE].repeat(2)
        } else {
            vec![VALIDATE, RANGE, VALIDATE, RANGE]
        };
        require(
            record.requests == expected && record.uploaded.is_empty(),
            &format!("Unexpected recovery requests: {:?}", record.requests),
        )?;
        require(
            record.range_starts == [0, 4] && record.range_sent == [4, 4],
            &format!(
                "Unexpected offsets {:?} and bytes {:?}",
                record.range_starts, record.range_sent
            ),
        )?;
        self.profile.close()?;
        self.files.close()?;
        Ok(
            json!({"range_offsets":record.range_starts,"body_bytes":record.range_sent,
            "refetched_bytes":record.range_sent.iter().sum::<usize>() - 8,
            "requests":record.requests.len(),"verified_bytes":8}),
        )
    }
}

struct Recovery {
    wait: u128,
    process: Sample,
}

impl Recovery {
    fn completion(&self) -> u128 {
        self.wait + self.process.elapsed
    }

    fn finish(&self) -> u128 {
        self.completion() + self.process.daemon.as_ref().map_or(0, |d| d.teardown)
    }
}

fn batch(
    seed: u64,
    tools: Option<&Path>,
    workers: usize,
) -> io::Result<(Value, u128, Vec<Recovery>)> {
    let jobs = (0..4)
        .map(|n| Job::prepare(seed.wrapping_add(n), tools))
        .collect::<io::Result<Vec<_>>>()?;
    let mut samples = Vec::new();
    let start = Instant::now();
    let mut previous_finish = 0;
    for chunk in jobs.chunks(workers) {
        let earliest_launch = previous_finish;
        thread::scope(|scope| -> io::Result<()> {
            let threads = chunk
                .iter()
                .map(|job| scope.spawn(|| job.restart()))
                .collect::<Vec<_>>();
            for handle in threads {
                let process = handle
                    .join()
                    .map_err(|_| io::Error::other("Recovery worker panicked."))??;
                let wait = process.launch.duration_since(start).as_micros();
                require(wait >= earliest_launch, "Recovery groups overlapped.")?;
                let recovery = Recovery { wait, process };
                previous_finish = previous_finish.max(recovery.finish());
                samples.push(recovery);
            }
            Ok(())
        })?;
    }
    let wall = start.elapsed().as_micros();
    require(previous_finish <= wall, "Recovery exceeded batch time.")?;
    let outcomes = jobs
        .into_iter()
        .map(Job::verify)
        .collect::<io::Result<Vec<_>>>()?;
    Ok((json!(outcomes), wall, samples))
}

#[derive(Default)]
struct Series {
    outcome: Option<Value>,
    wall: Vec<u128>,
    samples: Vec<Recovery>,
}

impl Series {
    fn report(self) -> Value {
        let mut report = json!({"profiles":self.outcome});
        if !self.wall.is_empty() {
            let stats = |field: fn(&Recovery) -> u128| {
                compare::summary(&self.samples.iter().map(field).collect::<Vec<_>>())
            };
            report["measured"] = json!({"batch_us":compare::summary(&self.wall),
                "launch_wait_us":stats(|s|s.wait),"completion_us":stats(Recovery::completion),
                "restart_us":stats(|s|s.process.elapsed),"user_cpu_us":stats(|s|s.process.user),
                "system_cpu_us":stats(|s|s.process.system),"peak_rss_bytes":stats(|s|s.process.rss)});
            let phases: Vec<_> = self
                .samples
                .iter()
                .filter_map(|s| s.process.daemon.as_ref())
                .collect();
            if !phases.is_empty() {
                let phase = |field: fn(&DaemonTiming) -> u128| {
                    compare::summary(&phases.iter().map(|p| field(p)).collect::<Vec<_>>())
                };
                let measured = &mut report["measured"];
                measured["target_visible_us"] = phase(|p| p.visible);
                measured["status_us"] = phase(|p| p.status);
                measured["teardown_us"] = phase(|p| p.teardown);
            }
        }
        report
    }
}

pub(super) fn run(seed: u64, samples: u8) -> io::Result<()> {
    require(
        samples == 0 || (2..=50).contains(&samples),
        "Invalid sample count.",
    )?;
    let tools = Path::new("target/legacy").canonicalize()?;
    let mut reference = Vec::new();
    if samples > 0 {
        let dir = home()?;
        for _ in 0..samples {
            let start = Instant::now();
            let (status, usage) = reap(
                Process::spawn(&mut isolated(dir.path(), Path::new("/usr/bin/true")))?,
                start,
            )?;
            require(status.success(), "RSS reference failed.")?;
            reference.push(usage.rss);
        }
        dir.close()?;
    }
    let mut results = Vec::new();
    for workers in [1, 2, 4] {
        let mut series = [Series::default(), Series::default()];
        for round in 0..=samples {
            for index in if round % 2 == 0 { [0, 1] } else { [1, 0] } {
                let (outcome, wall, measurements) =
                    batch(seed, (index == 0).then_some(tools.as_path()), workers).map_err(|e| {
                        io::Error::new(
                            e.kind(),
                            format!(
                                "{} workers={workers} round={round}: {e}",
                                ["Go", "Rust"][index]
                            ),
                        )
                    })?;
                let data = &mut series[index];
                if round == 0 {
                    data.outcome = Some(outcome);
                } else {
                    require(
                        data.outcome.as_ref() == Some(&outcome),
                        "Recovery outcome changed.",
                    )?;
                    data.wall.push(wall);
                    data.samples.extend(measurements);
                }
            }
        }
        let [go, rust] = series;
        results.push(json!({"workers":workers,"go":go.report(),"rust":rust.report()}));
    }
    let mut report = json!({"version":1,"seed":seed,
        "rust_build_directory":compare::build_directory()?,
        "rust_debug_assertions":cfg!(debug_assertions),
        "revision":sync_testkit::runner::revision()?,"case":"truncated-download",
        "scope":"Four independent profiles. CPU and peak RSS per restarted process. Go once exit vs Rust daemon receipt via CLI. No throughput comparison.",
        "results":results});
    if samples > 0 {
        report["true_peak_rss_bytes"] = compare::summary(&reference);
        report["os"] = json!(std::env::consts::OS);
        report["arch"] = json!(std::env::consts::ARCH);
    }
    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(())
}
