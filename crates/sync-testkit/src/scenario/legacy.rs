use super::process::{Process, home, isolated};
use std::{fs, io, path::Path};
use sync_testkit::api::{FOLDER, Fixture, LIST, NAME, ROOT, VALIDATE};

pub fn reproduce(seed: u64) -> io::Result<()> {
    let tools = Path::new("target/legacy").canonicalize()?;
    let fixture = Fixture::start(seed)?;
    let dir = home()?;
    let root = dir.path();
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
    let local = root.join("library");
    fs::create_dir(&local)?;
    let local_bytes = (!seed).to_be_bytes();
    fs::write(local.join(NAME), local_bytes)?;
    fs::write(
        root.join("config.toml"),
        "once = true\nlocaldir = 'library'\n",
    )?;
    let expected = format!("synced 2 8 {:08x}\n", crc32fast::hash(&seed.to_be_bytes()));
    for attempt in 1..=2 {
        let run = Process::spawn(
            isolated(root, &tools.join("legacy-sync"))
                .args(["-config", "config.toml"])
                .env("FIXTURE_ENDPOINT", &fixture.address)
                .env("PUTIO_PASSWORD", format!("token/{}", fixture.token))
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null()),
        )?
        .output()?;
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
        if !state.status.success()
            || state.stdout != expected.as_bytes()
            || fs::read(local.join(NAME))? != local_bytes
        {
            return Err(io::Error::other(
                "Expected legacy false synced record was not observed.",
            ));
        }
    }
    let record = fixture.finish()?;
    if record.requests != [VALIDATE, ROOT, FOLDER, LIST].repeat(2) {
        return Err(io::Error::other("Unexpected legacy requests."));
    }
    dir.close()?;
    println!(
        "Go v2.1.4 seed {seed}: reproduced false synced state twice; local {:016x}, remote {seed:016x}, expected unsynced, observed {}requests: {:?}",
        !seed, expected, record.requests
    );
    Ok(())
}
