//! A parent can be visible by ID while put.io refuses to list its children.
#![cfg(any(target_os = "macos", target_os = "linux"))]

use std::path::Path;
use std::time::{Duration, Instant};
use std::{fs, io, thread};
use sync_client::{Command, Reason};
use sync_lab::{ACCOUNT, Lab, Library};

#[test]
fn a_refused_parent_list_at_startup_does_not_stop_music() -> io::Result<()> {
    restart(usize::MAX)
}

#[test]
fn music_arrives_when_the_parent_list_succeeds() -> io::Result<()> {
    restart(0)
}

#[test]
fn music_recovers_after_one_parent_list_refusal() -> io::Result<()> {
    restart(1)
}

fn restart(refusals: usize) -> io::Result<()> {
    let mut library = Library::new(227);
    let parent = library.folder(0, "Video");
    let films = library.folder(parent, "Films");
    let music = library.folder(0, "Music");
    let mut lab = Lab::new(env!("CARGO_BIN_EXE_lab-daemon"), library)?;
    lab.downloads = Some((2, Duration::from_secs(1)));
    let cloud = &lab.cloud;
    let daemon = lab.headless(&cloud.token())?;
    let local = lab.local("Music")?;
    let video = lab.local("Films")?;
    let current = daemon.call(Command::Snapshot)?;
    let config = format!(
        "download_limit_kib = {}\n\
         [folders.{ACCOUNT}.pairs.Films]\nlocal = {video:?}\nremote = {films}\nmode = 'download'\n\
         [folders.{ACCOUNT}.pairs.Music]\nlocal = {local:?}\nremote = {music}\nmode = 'download'\n",
        current.download_limit_kib,
    );
    let preview = daemon.call(Command::Preview {
        account: ACCOUNT,
        revision: current.revision,
        config,
    })?;
    let token = preview.folders.unwrap().preview.unwrap().token;
    daemon.call(Command::Apply { token })?;
    daemon.kill()?;
    let (bytes, movie) = cloud.library(|library| {
        let id = library.file(music, "new.flac", 500);
        let film = library.file(films, "new.mkv", 600);
        io::Result::Ok((library.bytes(id)?, library.bytes(film)?))
    })?;
    let file = local.join("new.flac");
    let film = video.join("new.mkv");
    assert!(!file.exists());
    cloud.take_requests();
    cloud.deny_listings(parent, refusals);
    let (reached, release) = cloud.hold_listing(parent);
    let daemon = lab.signing_in(&cloud.token())?;
    let video_list = format!("GET /v2/files/list?parent_id={parent}&");
    let deadline = Instant::now() + Duration::from_secs(30);
    reached
        .recv_timeout(Duration::from_secs(5))
        .expect("Video list");
    let requests = cloud.take_requests();
    let lists = |r: &String| r.starts_with(&video_list);
    let first = requests.iter().position(lists).expect("Video list");
    assert!(requests[..first].contains(&format!("GET /v2/files/{parent}")));
    assert_eq!(requests.iter().filter(|r| lists(r)).count(), 1);
    release.send(()).expect("release Video list");
    while !file.exists() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(file.exists(), "Music did not receive new.flac");
    assert_eq!(fs::read(file)?, bytes);
    if refusals == usize::MAX {
        let snapshot = daemon.call(Command::Problems { account: ACCOUNT })?;
        let folders = snapshot.folders.unwrap();
        let waiting = folders.pairs.iter().find(|p| p.name == "Films").unwrap();
        assert_eq!(
            waiting.remote_path.as_deref(),
            Some(Path::new("/Video/Films"))
        );
        let problems = folders.problems.unwrap();
        assert_eq!(problems.total, 1, "{problems:?}");
        let problem = &problems.items[0];
        assert_eq!(problem.pair.as_deref(), Some("Films"));
        assert_eq!(problem.reason, Reason::CannotCheck);
        assert!(problem.text.contains("HTTP 403"), "{problem:?}");
        assert!(problem.again.is_some());
        assert!(!film.exists());
        cloud.deny_listings(parent, 0);
    }
    while !film.exists() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(fs::read(film)?, movie);
    let snapshot = daemon.call(Command::Problems { account: ACCOUNT })?;
    assert_eq!(snapshot.folders.unwrap().problems.unwrap().total, 0);
    let later = cloud.take_requests();
    if refusals == 1 {
        assert!(later.iter().any(lists), "expected a retry");
    }
    assert!(
        !requests
            .iter()
            .chain(&later)
            .any(|r| r.contains("parent_id=-1"))
    );
    Ok(())
}
