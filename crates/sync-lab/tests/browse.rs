#![cfg(any(target_os = "macos", target_os = "linux"))]

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::{fs, io};
use sync_client::{Action, Command, PlanItem};
use sync_lab::{ACCOUNT, Lab, Library};

const DAEMON: &str = env!("CARGO_BIN_EXE_lab-daemon");
const MARKER: &str = ".putio-sync-root";
const EXPIRED: &str = "This list expired. Run the command again.";
const TOO_LARGE: &str = "The put.io folder /Films has more than 32,768 items.";

fn assert_downloads(items: &[PlanItem], expected: &BTreeMap<PathBuf, u64>) {
    let found: BTreeMap<_, _> = items
        .iter()
        .map(|item| (&item.path, (item.action, item.remote)))
        .collect();
    assert_eq!(found.len(), items.len(), "the plan repeats a path");
    let missing = expected
        .iter()
        .filter(|(path, id)| found.get(path) != Some(&(Action::Download, Some(**id))));
    let extra = found
        .iter()
        .filter(|(path, _)| !expected.contains_key(**path));
    let missing: Vec<_> = missing.take(5).collect();
    let extra: Vec<_> = extra.take(5).collect();
    assert!(
        missing.is_empty() && extra.is_empty(),
        "{} planned, {} expected; first missing {missing:?}; first extra {extra:?}",
        found.len(),
        expected.len(),
    );
}

fn assert_read_only(requests: &[String]) {
    assert!(!requests.is_empty());
    for line in requests {
        assert!(
            line.starts_with("GET ") || line.starts_with("POST /v2/files/list/continue?"),
            "download-only folder changed put.io: {line}"
        );
    }
}

#[test]
fn a_linked_device_plans_every_remote_file_and_resumes_after_a_kill() -> io::Result<()> {
    let mut library = Library::new(42);
    let films = library.folder(0, "Films");
    let season = library.folder(films, "TV");
    for index in 0..1_005 {
        library.file(season, format!("{index:04}.mkv"), index % 9);
    }
    library.grow(films, 5, 40);
    library.file(0, "Outside.mkv", 5);
    let lab = Lab::new(DAEMON, library)?;
    let local = lab.local("films")?;

    let daemon = lab.daemon()?;
    assert_eq!(daemon.call(Command::Snapshot)?.account, None);
    assert_eq!(daemon.sign_in(&lab.cloud)?.account, Some(ACCOUNT));
    let choices = daemon.call(Command::Folders)?.folders.unwrap().choices;
    assert_eq!(choices, [(0, "/".into()), (films, "/Films".into())]);
    daemon.pair("films", &local, films)?;

    let expected = lab.cloud.library(|library| library.tree(films));
    assert_eq!(expected.len(), 1_051);
    assert_downloads(&daemon.plan("films")?, &expected);

    daemon.kill()?;
    let daemon = lab.daemon()?;
    assert_eq!(daemon.call(Command::Snapshot)?.account, Some(ACCOUNT));
    assert_downloads(&daemon.plan("films")?, &expected);

    lab.cloud.library(|library| {
        library.rename(season, "TV 2")?;
        library.remove(*expected.values().next_back().unwrap())
    })?;
    let changed = lab.cloud.library(|library| library.tree(films));
    assert_ne!(changed, expected);
    assert_downloads(&daemon.plan("films")?, &changed);

    let written: Vec<_> = fs::read_dir(&local)?
        .map(|entry| entry.map(|entry| entry.file_name()))
        .collect::<io::Result<_>>()?;
    assert_eq!(written, [MARKER]);
    assert_read_only(&lab.cloud.take_requests());
    assert_eq!(lab.cloud.take_unexpected(), [""; 0]);
    Ok(())
}

#[test]
fn a_large_folder_plans_in_full_until_the_scan_limit() -> io::Result<()> {
    let mut library = Library::new(220);
    let films = library.folder(0, "Films");
    library.grow(films, 100, 30_000);
    let mut lab = Lab::new(DAEMON, library)?;
    lab.limits = Some([32_768, 4_096, 32_768, 4_096]);
    let local = lab.local("films")?;
    let daemon = lab.headless(&lab.cloud.token())?;
    daemon.pair("films", &local, films)?;
    let expected = lab.cloud.library(|library| library.tree(films));
    assert_downloads(&daemon.plan("films")?, &expected);

    let first = daemon.call(Command::Plan {
        account: ACCOUNT,
        name: "films".into(),
    })?;
    let first = first.folders.and_then(|folders| folders.plan).unwrap();
    assert_eq!(first.total, expected.len() as u64);
    let more = || Command::More {
        token: first.token.clone(),
        after: first.next.unwrap(),
    };
    lab.cloud.take_requests();
    assert!(daemon.call(more()).is_ok());
    assert_eq!(lab.cloud.take_requests(), [""; 0]);

    lab.cloud.library(|library| library.grow(films, 0, 2_768));
    assert_eq!(daemon.plan("films").unwrap_err().to_string(), TOO_LARGE);
    assert_eq!(daemon.call(more()).unwrap_err().to_string(), EXPIRED);
    Ok(())
}

#[test]
fn a_list_expires_when_settings_change_or_the_next_scan_fails() -> io::Result<()> {
    let mut library = Library::new(223);
    let films = library.folder(0, "Films");
    library.grow(films, 0, 1_500);
    let lab = Lab::new(DAEMON, library)?;
    let local = lab.local("films")?;
    let daemon = lab.headless(&lab.cloud.token())?;
    daemon.pair("films", &local, films)?;
    let config = lab.profile().join("config.toml");
    let saved = fs::read_to_string(&config)?;
    let plan = || Command::Plan {
        account: ACCOUNT,
        name: "films".into(),
    };
    let preview = || -> io::Result<Command> {
        Ok(Command::Preview {
            account: ACCOUNT,
            revision: daemon.call(Command::Snapshot)?.revision,
            config: saved.replace("mode = 'download'", "mode = 'two-way'"),
        })
    };
    let more = |command| -> io::Result<Command> {
        let folders = daemon.call(command)?.folders.unwrap();
        let plan = folders.plan.map(|plan| (plan.token, plan.next));
        let preview = folders.preview.map(|list| (list.token, list.next));
        let (token, after) = plan.or(preview).unwrap();
        Ok(Command::More {
            token,
            after: after.unwrap(),
        })
    };
    let expired = |command| {
        let error = daemon.call(command).unwrap_err();
        assert_eq!(error.to_string(), EXPIRED);
    };

    for previews in [false, true] {
        let next = more(if previews { preview()? } else { plan() })?;
        fs::write(&config, format!("{saved}exclude = ['*.mkv']\n"))?;
        expired(next);
        fs::write(&config, &saved)?;
    }

    let next = more(plan())?;
    let away = local.with_extension("away");
    fs::rename(&local, &away)?;
    assert!(daemon.call(plan()).is_err());
    fs::rename(&away, &local)?;
    expired(next);

    assert!(daemon.call(more(plan())?).is_ok());
    assert!(daemon.call(more(preview()?)?).is_ok());
    Ok(())
}

#[test]
fn a_preview_lists_every_item_across_its_pages() -> io::Result<()> {
    let mut library = Library::new(231);
    let films = library.folder(0, "Films");
    library.grow(films, 5, 3_000);
    let lab = Lab::new(DAEMON, library)?;
    let local = lab.local("films")?;
    let daemon = lab.headless(&lab.cloud.token())?;
    daemon.pair("films", &local, films)?;
    let config = fs::read_to_string(lab.profile().join("config.toml"))?;
    let page = |command| -> io::Result<_> {
        let folders = daemon.call(command)?.folders.unwrap();
        Ok(folders.preview.unwrap())
    };
    let mut preview = page(Command::Preview {
        account: ACCOUNT,
        revision: daemon.call(Command::Snapshot)?.revision,
        config,
    })?;
    let mut listed = std::mem::take(&mut preview.observations);
    let mut pages = 1;
    while let Some(after) = preview.next {
        let token = preview.token.clone();
        preview = page(Command::More { token, after })?;
        listed.append(&mut preview.observations);
        pages += 1;
    }
    assert!(pages > 2);
    assert_eq!(listed.len() as u64, preview.total);
    let found: BTreeMap<_, _> = listed
        .into_iter()
        .filter_map(|item| Some((item.path, item.remote_id?)))
        .collect();
    let expected = lab.cloud.library(|library| library.tree(films));
    assert_eq!(expected.len(), 3_005);
    assert_eq!(found, expected);
    Ok(())
}
