//! A parent can be visible by ID while put.io refuses to list its children.
#![cfg(any(target_os = "macos", target_os = "linux"))]

use std::time::{Duration, Instant};
use std::{fs, io, thread};
use sync_client::Command;
use sync_lab::{ACCOUNT, Lab, Library, Link};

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
    let bytes = cloud.library(|library| {
        let id = library.file(music, "new.flac", 500);
        library.bytes(id)
    })?;
    let file = local.join("new.flac");
    assert!(!file.exists());
    cloud.take_requests();
    // Leave time to change access while the independent Music lookup is in flight.
    cloud.set_link(Link {
        delay: Duration::from_millis(150),
        pace: Duration::ZERO,
    });
    let daemon = lab.signing_in(&cloud.token())?;
    let lookups = [parent, music].map(|id| format!("GET /v2/files/{id}"));
    let video_list = format!("GET /v2/files/list?parent_id={parent}&");
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut requests = Vec::new();
    let mut listed = 0;
    while !file.exists() && Instant::now() < deadline {
        let batch = cloud.take_requests();
        requests.extend(batch);
        if requests.ends_with(&lookups) {
            // A lookup of Music after Video proves Video's metadata was returned.
            let (reached, release) = cloud.hold_listing(parent);
            let refuse = listed < refusals;
            if refuse {
                cloud.refuse_folder(parent, Some((403, "AccessDenied")));
            }
            requests.extend(cloud.take_requests());
            assert!(
                !requests.iter().any(|r| r.starts_with(&video_list)),
                "{requests:?}"
            );
            reached
                .recv_timeout(Duration::from_secs(5))
                .expect("Video list");
            // The stand-in has selected the reply. Let the next lookup succeed too.
            cloud.refuse_folder(parent, None);
            requests.extend(cloud.take_requests());
            assert!(requests.iter().any(|r| r.starts_with(&video_list)));
            listed += 1;
            eprintln!("scan {listed}, refused={refuse}: {requests:?}");
            requests.clear();
            release.send(()).expect("release Video list");
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert!(listed > 0, "{requests:?}");
    if refusals == 1 {
        assert!(listed >= 2, "expected a retry");
    }
    let snapshot = daemon.call(Command::Snapshot)?;
    eprintln!(
        "lists={listed}, remaining={requests:?}, warning={:?}, folders={:?}",
        snapshot.warning, snapshot.folders
    );
    assert!(file.exists(), "Music did not receive new.flac");
    assert_eq!(fs::read(file)?, bytes);
    Ok(())
}
