use super::*;
use std::path::Path;
use sync_core::folders::PlanItem;

const FEATURE: FileId = FileId::new(10);
const EXTRAS: FileId = FileId::new(11);
const FOLDER: &str = "Feature/Extras";

struct FileReads<'a>(&'a mut Api);

impl Transport for FileReads<'_> {
    async fn send(&mut self, request: Request) -> io::Result<Response> {
        assert_eq!(request.method, "GET");
        assert_eq!(request.url, "https://api.put.io/v2/files/42");
        assert!(request.body.is_empty());
        self.0.send(request).await
    }
}

fn download(pair: &Pair, bytes: &[u8]) -> io::Result<(String, Receipt)> {
    let id = pair.begin("films", FILE)?;
    let mut file = metadata(bytes);
    file["parent_id"] = json!(EXTRAS.get());
    let mut reads = Api([file.clone(), file].into());
    let mut profile = pair.open()?;
    let op = serve(
        profile.deadlines(),
        full(bytes),
        |runtime, media, account| {
            let token = AccessToken::new("synthetic-api".into()).unwrap();
            let mut api = putio_sdk::Client::new(FileReads(&mut reads), Some(token));
            profile.stage_with(
                account.user_id,
                &id,
                SystemTime::now(),
                || pair.read(),
                |op, offset, stage| {
                    media.stage_ready(offset, bytes.len() as u64)?;
                    let source = FixtureSource {
                        file: runtime.block_on(api.file(FILE)).unwrap(),
                        bytes,
                    };
                    source.check_operation(op)?;
                    runtime.block_on(media.download(account, &mut api, &source, offset, stage))
                },
                |_| Ok(()),
            )
        },
    )?;
    drop(profile);
    assert!(reads.0.is_empty());
    let Outcome::Staged(file) = op.outcome else {
        panic!("expected staged download");
    };
    assert_eq!(
        pair.advance_request(&id, Goal::Verify)?,
        Outcome::Verified(file)
    );
    assert_eq!(
        pair.advance_request(&id, Goal::Commit)?,
        Outcome::Committed(file)
    );
    Ok((id, file))
}

fn apply(pair: &Pair, config: String, excluded: bool) -> io::Result<Profile> {
    let mut profile = pair.open()?;
    let revision = profile.current()?.0;
    let proposal = profile.preview(&pair.catalog, revision, config)?;
    let observations = &proposal.preview.observations;
    let folder = Path::new(FOLDER);
    let relative = folder.join(NAME);
    for id in [None, Some(EXTRAS.get())] {
        assert!(observations.iter().any(|item| {
            item.remote_id == id && item.path == folder && item.excluded == excluded
        }));
    }
    for id in [None, Some(FILE.get())] {
        assert_eq!(
            observations
                .iter()
                .any(|item| item.remote_id == id && item.path == relative),
            !excluded
        );
    }
    let token = proposal.token.clone();
    profile.apply(&pair.catalog, &token, |_| Ok(()))?;
    drop(profile);
    let restarted = pair.open()?;
    assert_eq!(restarted.current()?.0, revision + 1);
    Ok(restarted)
}

#[test]
fn nested_exclusion_preserves_both_copies_across_restart_and_rescan() -> io::Result<()> {
    let mut catalog = Catalog::new(
        7,
        [
            (FEATURE, FileId::ROOT, "Feature"),
            (EXTRAS, FEATURE, "Extras"),
            (FILE, EXTRAS, NAME),
        ]
        .map(|(id, parent, name)| Entry {
            id,
            parent,
            name: name.into(),
            directory: id != FILE,
            version: None,
        }),
    )?
    .with_complete_trees(&[FileId::ROOT])?;
    let replica = tempfile::tempdir()?;
    let relative = PathBuf::from(FOLDER).join(NAME);
    let remote = replica.path().join(&relative);
    fs::create_dir_all(replica.path().join(FOLDER))?;
    fs::write(&remote, DATA)?;
    catalog.verify_bytes(FILE.get(), &fs::read(&remote)?)?;
    let pair = Pair::configured(catalog, &[("films", FileId::ROOT)])?;
    let root = pair.root.with_file_name("films");
    fs::create_dir_all(root.join(FOLDER))?;
    let local = root.join(&relative);
    let (id, receipt) = download(&pair, &fs::read(&remote)?)?;
    assert_eq!(fs::read(&local)?, DATA);
    assert!(pair.open()?.plan(&pair.catalog, "films")?.is_empty());
    let cursor = pair.open()?.runtime()?;
    let original = fs::read_to_string(pair.root.join("config.toml"))?;
    let filtered = format!("{original}exclude = ['{FOLDER}/**']\n");
    let mut changed = pair.catalog.clone();
    changed.verify_bytes(FILE.get(), b"changed!")?;

    for (config, excluded) in [(filtered, true), (original, false)] {
        let mut profile = apply(&pair, config, excluded)?;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !profile.plan(&pair.catalog, "films")?.is_empty() {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let control = profile.plan(&changed, "films")?;
        if excluded {
            assert!(control.is_empty());
        } else {
            assert_eq!(
                control,
                [PlanItem {
                    path: relative.clone(),
                    remote: Some(FILE.get()),
                    action: Action::Download,
                }]
            );
        }
        let scan = profile.rescan_local(
            7,
            profile.current()?.0,
            "films",
            SystemTime::now(),
            || {
                let bytes = [(FILE.get(), fs::read(&remote)?)];
                Source::new(pair.catalog.clone(), bytes.into())
            },
            |phase| panic!("unexpected rescan change: {phase:?}"),
        )?;
        assert!(scan.is_none());
        drop(profile);

        let mut profile = pair.open()?;
        let replay = profile.stage_with(
            7,
            &id,
            SystemTime::now(),
            || panic!("repeat source read"),
            |_, _, _| panic!("repeat download"),
            |phase| panic!("unexpected replay change: {phase:?}"),
        )?;
        assert_eq!(replay.outcome, Outcome::Committed(receipt));
        assert_eq!(profile.runtime()?, cursor);
        assert!(profile.plan(&pair.catalog, "films")?.is_empty());
        assert_eq!(local.metadata()?.ino(), receipt.identity);
        assert_eq!(fs::read(&local)?, DATA);
        assert_eq!(fs::read(&remote)?, DATA);
    }
    let original = fs::read_to_string(pair.root.join("config.toml"))?;
    let global = format!("{original}\n[folders.7]\nexclude = ['{FOLDER}/**']\n");
    drop(apply(&pair, global, true)?);
    fs::remove_file(&local)?;
    let rescan = |mut profile: Profile| {
        profile.rescan_local(
            7,
            profile.current()?.0,
            "films",
            SystemTime::now(),
            || pair.read(),
            |_| Ok(()),
        )
    };
    assert!(rescan(pair.open()?)?.is_none());
    assert_eq!(pair.open()?.runtime()?, cursor);
    let mut profile = pair.open()?;
    let token = profile
        .preview(&pair.catalog, profile.current()?.0, original)?
        .token
        .clone();
    profile.apply(&pair.catalog, &token, |_| Ok(()))?;
    drop(profile);
    let removal = rescan(pair.open()?)?.expect("re-included file is missing");
    assert_eq!(removal.outcome, Outcome::Removed(receipt));
    assert_ne!(removal.id, id);
    assert!(rescan(pair.open()?)?.is_none());
    let reopened = pair.open()?;
    assert_eq!(
        reopened.operation(7, &id)?.outcome,
        Outcome::Committed(receipt)
    );
    assert_eq!(
        reopened.operation(7, &removal.id)?.outcome,
        Outcome::Removed(receipt)
    );
    assert!(reopened.plan(&pair.catalog, "films")?.is_empty());
    assert_eq!(
        reopened.plan(&changed, "films")?,
        [PlanItem {
            path: relative,
            remote: Some(FILE.get()),
            action: Action::Download,
        }]
    );
    assert!(!local.try_exists()?);
    assert_eq!(fs::read(remote)?, DATA);
    Ok(())
}
