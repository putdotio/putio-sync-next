use super::*;
use std::os::unix::fs::PermissionsExt;
use std::thread;
use std::time::{Duration, Instant};
use sync_client::call;

#[test]
fn require_a_verified_account_and_tree() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    fs::write(root.join("config.toml"), "download_limit_kib = 1\n")?;
    let mut profile = Profile::open(root)?;
    assert!(handle(&mut profile, root, None, Command::Folders).is_err());
    let preview = || Command::Preview {
        account: 8,
        revision: 1,
        config: "download_limit_kib = 1\n".into(),
    };
    assert!(handle(&mut profile, root, None, preview()).is_err());
    assert!(handle(&mut profile, root, Some(&folders::fixture()?), preview()).is_err());
    assert_eq!(profile.current()?, (1, 1));
    Ok(())
}

#[test]
fn manual_preview_matches_the_next_terminal_snapshot() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let base = dir.path().canonicalize()?;
    let profile_path = base.join("profile");
    let root = profile_path.as_path();
    let films = base.join("Films");
    fs::create_dir(root)?;
    fs::create_dir(&films)?;
    let initial = "download_limit_kib = 1\n";
    let file = root.join("config.toml");
    fs::write(&file, initial)?;
    let mut profile = Profile::open(root)?;
    let catalog = folders::fixture()?;
    let config = format!(
        "{initial}[folders.7.pairs.films]\nlocal = {films:?}\nremote = 1\nmode = 'download'\n"
    );
    fs::write(file, &config)?;
    let mut preview = handle(
        &mut profile,
        root,
        Some(&catalog),
        Command::Preview {
            account: 7,
            revision: 1,
            config,
        },
    )?;
    let token = preview
        .folders
        .as_mut()
        .and_then(|v| v.preview.take())
        .expect("preview")
        .token;
    assert_eq!(
        preview,
        handle(&mut profile, root, Some(&catalog), Command::Snapshot)?
    );
    let saved = handle(&mut profile, root, Some(&catalog), Command::Apply { token })?;
    assert!(saved.warning.is_none());
    assert_eq!(saved.revision, 2);
    Ok(())
}

#[test]
fn another_account_cannot_read_a_kept_list() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let base = dir.path().canonicalize()?;
    let root = base.join("profile");
    let films = base.join("Films");
    fs::create_dir(&root)?;
    fs::create_dir(&films)?;
    let mut profile = Profile::open(&root)?;
    let owner = folders::fixture()?;
    let other = Catalog::new(8, [])?;
    let mut ask = |catalog: &Catalog, command| {
        let folders = handle(&mut profile, &root, Some(catalog), command)?.folders;
        Ok::<_, io::Error>(folders.expect("folders"))
    };
    let config = format!(
        "download_limit_kib = 1048576\n[folders.7.pairs.films]\nlocal = {films:?}\nremote = 1\nmode = 'download'\n"
    );
    let preview = Command::Preview {
        account: 7,
        revision: 1,
        config,
    };
    let token = ask(&owner, preview)?.preview.expect("preview").token;
    let more = |token: &str| Command::More {
        token: token.into(),
        after: 0,
    };
    let refused = "Account changed. List folders again.";
    assert!(ask(&owner, more(&token))?.preview.is_some());
    assert_eq!(ask(&other, more(&token)).unwrap_err().to_string(), refused);

    ask(&owner, Command::Apply { token })?;
    let plan = Command::Plan {
        account: 7,
        name: "films".into(),
    };
    let token = ask(&owner, plan)?.plan.expect("plan").token;
    assert!(ask(&owner, more(&token))?.plan.is_some());
    assert_eq!(ask(&other, more(&token)).unwrap_err().to_string(), refused);
    Ok(())
}

#[test]
fn simultaneous_clients_cannot_commit_overlapping_roots() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let base = dir.path().canonicalize()?;
    let profile_path = base.join("profile");
    let root = profile_path.as_path();
    fs::create_dir(root)?;
    fs::set_permissions(root, fs::Permissions::from_mode(0o700))?;
    let initial = "download_limit_kib = 1\n";
    fs::write(root.join("config.toml"), initial)?;
    let films = base.join("Films");
    fs::create_dir_all(films.join("Extras"))?;
    let mut profile = Profile::open(root)?;
    assert!(Profile::open(root).is_err());
    let listener = UnixListener::bind(root.join(SOCKET))?;
    let catalog = folders::fixture()?;
    let mut tokens = Vec::new();
    for (name, path, id) in [
        ("films", films.clone(), 1),
        ("extras", films.join("Extras"), 5),
    ] {
        let config = format!(
            "{initial}[folders.7.pairs.{name}]\nlocal = {path:?}\nremote = {id}\nmode = 'download'\n"
        );
        let snapshot = handle(
            &mut profile,
            root,
            Some(&catalog),
            Command::Preview {
                account: 7,
                revision: 1,
                config,
            },
        )?;
        let token = snapshot
            .folders
            .and_then(|v| v.preview)
            .expect("preview")
            .token;
        tokens.push((name, token));
    }
    listener.set_nonblocking(true)?;
    let outcomes = thread::scope(|scope| -> io::Result<_> {
        let clients = tokens
            .into_iter()
            .map(|(name, token)| scope.spawn(move || (name, call(root, Command::Apply { token }))))
            .collect::<Vec<_>>();
        let deadline = Instant::now() + Duration::from_secs(3);
        for _ in 0..clients.len() {
            let stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(error)
                        if error.kind() == io::ErrorKind::WouldBlock
                            && Instant::now() < deadline =>
                    {
                        thread::yield_now()
                    }
                    Err(error) => return Err(error),
                }
            };
            stream.set_nonblocking(false)?;
            respond(stream, |cmd| {
                handle(&mut profile, root, Some(&catalog), cmd).map_err(|e| e.to_string())
            })?;
        }
        Ok(clients
            .into_iter()
            .map(|client| client.join().expect("client"))
            .collect::<Vec<_>>())
    })?;
    drop(profile);
    let profile = Profile::open(root)?;
    assert_eq!(profile.current()?, (2, 1));
    let states = profile.folders(&catalog)?.1;
    assert_eq!(states.len(), 1);
    for (name, result) in outcomes {
        assert_eq!(result.is_ok(), name == states[0].name);
    }
    Ok(())
}
