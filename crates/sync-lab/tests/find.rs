#![cfg(any(target_os = "macos", target_os = "linux"))]

use std::io;
use std::path::PathBuf;
use sync_client::{Answer, Command, Found};
use sync_lab::{Daemon, Lab, Library};

const DAEMON: &str = env!("CARGO_BIN_EXE_lab-daemon");

fn find(daemon: &Daemon, path: &str) -> io::Result<Found> {
    match daemon.call(Command::Find { path: path.into() })?.answer {
        Some(Answer::Found(found)) => Ok(found),
        other => Err(io::Error::other(format!("{other:?}"))),
    }
}

#[test]
fn a_path_finds_its_folder_with_one_request_for_each_level() -> io::Result<()> {
    let mut library = Library::new(22);
    let movies = library.folder(0, "Movies");
    let old = library.folder(movies, "Old ones");
    library.file(movies, "a.mkv", 3);
    library.folder(0, "Twice");
    library.folder(0, "Twice");
    let accents = library.folder(0, "Se\u{301}ries");
    let composed = library.folder(0, "\u{c9}t\u{e9}");
    library.folder(0, "E\u{301}t\u{e9}");
    let odd = library.folder(0, "AC/DC");
    let bell = library.folder(0, "Be\u{7}l");
    let lab = Lab::new(DAEMON, library)?;
    let daemon = lab.headless(&lab.cloud.token())?;
    lab.cloud.take_requests();

    let path = PathBuf::from("/Movies/Old ones");
    let expected = Found::Folder { id: old, path };
    assert_eq!(find(&daemon, "/Movies/Old ones")?, expected);
    let requests = lab.cloud.take_requests();
    assert_eq!(requests.len(), 2, "{requests:?}");
    for (request, parent) in requests.iter().zip([0, movies]) {
        let list = format!("GET /v2/files/list?parent_id={parent}&");
        assert!(request.starts_with(&list), "{request}");
    }
    assert_eq!(find(&daemon, "Movies//Old ones/")?, expected);
    let root = Found::Folder {
        id: 0,
        path: "/".into(),
    };
    assert_eq!(find(&daemon, "/")?, root);

    // Exact first. Then the form of the accents does not matter, unless two items match.
    for (path, id) in [
        ("/S\u{e9}ries", accents),
        ("/Se\u{301}ries", accents),
        ("/\u{c9}t\u{e9}", composed),
    ] {
        let path = PathBuf::from(path);
        let found = find(&daemon, path.to_str().expect("a path"))?;
        assert_eq!(found, Found::Folder { id, path });
    }
    let path = PathBuf::from("/E\u{301}te\u{301}");
    let found = find(&daemon, "/E\u{301}te\u{301}")?;
    assert_eq!(found, Found::Ambiguous { path });

    let missing = |path: &str, near: &[&str]| Found::Missing {
        path: path.into(),
        near: near.iter().map(ToString::to_string).collect(),
    };
    for (path, expected) in [
        ("/Moveis", missing("/Moveis", &["Movies"])),
        ("/movies/Old ones", missing("/movies", &["Movies"])),
        ("/Movies/New/x", missing("/Movies/New", &[])),
        ("/Movies/..", missing("/Movies/..", &[])),
        (
            "/Movies/a.mkv",
            Found::File {
                path: "/Movies/a.mkv".into(),
            },
        ),
        (
            "/Twice/x",
            Found::Ambiguous {
                path: "/Twice".into(),
            },
        ),
    ] {
        assert_eq!(find(&daemon, path)?, expected);
    }
    let shown = format!("AC_DC-{odd}");
    let path = PathBuf::from(format!("/{shown}"));
    assert_eq!(find(&daemon, &shown)?, Found::Folder { id: odd, path });
    let bell = format!("Be_l-{bell}");
    for (path, expected) in [("/AC_DC", &shown), ("/Be_l", &bell)] {
        assert_eq!(find(&daemon, path)?, missing(path, &[expected]));
        let found = find(&daemon, &format!("/{expected}"))?;
        assert!(matches!(found, Found::Folder { .. }), "{found:?}");
    }
    let requests = lab.cloud.take_requests();
    assert!(!requests.iter().any(|line| line.contains("parent_id=-1")));
    Ok(())
}
