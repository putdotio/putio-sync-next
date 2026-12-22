use super::process::{Process, home, isolated};
use std::{fs, io, path::Path, time::Instant};
use sync_testkit::api::{FOLDER, Fixture, LIST, NAME, ROOT, VALIDATE};

pub fn reproduce(seed: u64) -> io::Result<()> {
    let result = observe(seed, (!seed).to_be_bytes())?;
    println!(
        "Go v2.1.4 seed {seed}: reproduced false synced state twice; local {:016x}, remote {seed:016x}, expected unsynced, observed {}requests: {:?}",
        !seed, result.observations[0], result.requests
    );
    Ok(())
}

pub(super) fn observe(seed: u64, local_bytes: [u8; 8]) -> io::Result<super::compare::Run> {
    let tools = Path::new("target/legacy").canonicalize()?;
    let fixture = Fixture::start(seed)?;
    let dir = home()?;
    let root = dir.path();
    probe(root, &tools)?;
    run(seed, local_bytes, &tools, fixture, dir)
}

pub(super) fn probe(root: &Path, tools: &Path) -> io::Result<()> {
    let version = Process::spawn(
        isolated(root, &tools.join("legacy-sync"))
            .env("FIXTURE_PROBE", "1")
            .arg("-version"),
    )?
    .output()?;
    if !version.status.success()
        || !version.stdout.starts_with(b"2.1.4 (1d3581a) ")
        || version.stderr != b"loopback-only\n"
    {
        return Err(io::Error::other(
            "Build Go v2.1.4 as described in testing/legacy.",
        ));
    }
    Ok(())
}

fn run(
    seed: u64,
    local_bytes: [u8; 8],
    tools: &Path,
    fixture: Fixture,
    dir: sync_testkit::scratch::Scratch,
) -> io::Result<super::compare::Run> {
    let root = dir.path();
    let local = root.join("library");
    fs::create_dir(&local)?;
    fs::write(local.join(NAME), local_bytes)?;
    fs::write(
        root.join("config.toml"),
        "once = true\nlocaldir = 'library'\n",
    )?;
    let expected = format!("synced 2 8 {:08x}\n", crc32fast::hash(&seed.to_be_bytes()));
    let mut observations = Vec::new();
    let mut local_after = Vec::new();
    let mut durations = Vec::new();
    for attempt in 1..=2 {
        let started = Instant::now();
        let child = Process::spawn(
            isolated(root, &tools.join("legacy-sync"))
                .args(["-config", "config.toml"])
                .env("FIXTURE_ENDPOINT", &fixture.address)
                .env("PUTIO_PASSWORD", format!("token/{}", fixture.token))
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null()),
        )?;
        let (run, elapsed) = super::compare::measured(child, started)?;
        durations.push(elapsed);
        if !run.status.success() {
            let trace = fixture.finish()?.requests;
            return Err(io::Error::other(format!(
                "Legacy run {attempt} failed: {} {trace:?}",
                run.status
            )));
        }
        let state = Process::spawn(
            isolated(root, &tools.join("inspect")).args(["putio-sync/sync.db", NAME]),
        )?
        .output()?;
        super::compare::check_library(&local, &[NAME], Some(".putio-sync-tmp"))?;
        let bytes = fs::read(local.join(NAME))?;
        if !state.status.success() || state.stdout != expected.as_bytes() || bytes != local_bytes {
            return Err(io::Error::other(
                "Unexpected legacy record or changed local bytes.",
            ));
        }
        local_after.push(bytes);
        observations.push(String::from_utf8(state.stdout).map_err(io::Error::other)?);
    }
    let record = fixture.finish()?;
    if record.requests != [VALIDATE, ROOT, FOLDER, LIST].repeat(2) {
        return Err(io::Error::other("Unexpected legacy requests."));
    }
    dir.close()?;
    Ok(super::compare::Run {
        observations,
        local_after,
        durations,
        requests: record.requests,
    })
}
