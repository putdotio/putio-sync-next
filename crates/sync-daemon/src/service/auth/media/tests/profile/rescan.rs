use super::*;
use sync_core::profile::Rescan;

fn scan(
    pair: &Pair,
    bytes: &[u8],
    script: impl IntoIterator<Item = (Option<u64>, Vec<u8>)> + Send,
) -> io::Result<Option<Operation>> {
    let mut profile = pair.open()?;
    serve(profile.deadlines(), script, |runtime, media, account| {
        let mut api = api([metadata(bytes), metadata(bytes), metadata(bytes)]);
        profile.rescan_with(
            Rescan {
                account: account.user_id,
                revision: profile.current()?.0,
                pair: "films",
                now: SystemTime::now(),
            },
            || pair.read(),
            |op, offset, stage| {
                media.stage_ready(offset, bytes.len() as u64)?;
                let source = runtime.block_on(source(bytes, &mut api));
                source.check_operation(op)?;
                runtime.block_on(media.download(account, &mut api, &source, offset, stage))?;
                Ok(())
            },
            |_| Ok(()),
        )
    })
}

#[test]
fn automatic_stream_resumes_first_download_and_replacement() -> io::Result<()> {
    let mut pair = Pair::unprepared(DATA)?;
    for (index, bytes) in [DATA, b"changed!"].into_iter().enumerate() {
        pair.catalog.verify_bytes(FILE.get(), bytes)?;
        let error = scan(&pair, bytes, range(bytes.len(), 0, &bytes[..3]))
            .err()
            .unwrap();
        assert_eq!(error.kind(), ErrorKind::ConnectionAborted);
        if index == 0 {
            assert!(!pair.target.try_exists()?);
        } else {
            assert_eq!(fs::read(&pair.target)?, DATA);
        }
        let pending = pair.open()?.latest(7)?.unwrap();
        let Outcome::Allocated(receipt) = pending.outcome else {
            panic!("interrupted scan lost its allocation");
        };
        let stage = pair.entry(receipt.identity)?;
        assert_eq!(fs::read(stage.path())?, &bytes[..3]);
        let cursor = pair.open()?.runtime()?;
        let changed = b"CHANGED!";
        pair.catalog.verify_bytes(FILE.get(), changed)?;
        let error = scan(&pair, changed, []).err().unwrap();
        assert!(error.to_string().contains("Operation changed"), "{error}");
        assert_eq!(pair.open()?.runtime()?, cursor);
        assert_eq!(fs::read(stage.path())?, &bytes[..3]);
        pair.catalog.verify_bytes(FILE.get(), bytes)?;
        let replica = || Source::new(pair.catalog.clone(), [(FILE.get(), bytes.to_vec())].into());
        assert!(
            pair.open()?
                .rescan_local(7, 2, "films", SystemTime::now(), replica, |_| Ok(()))
                .is_err()
        );
        assert_eq!(fs::read(stage.path())?, &bytes[..3]);
        let committed = scan(&pair, bytes, range(bytes.len(), 3, &bytes[3..]))?.unwrap();
        assert_eq!(committed.id, pending.id);
        assert!(matches!(committed.outcome, Outcome::Committed(_)));
        assert_eq!(pair.target.metadata()?.ino(), receipt.identity);
        assert_eq!(fs::read(&pair.target)?, bytes);
        let cursor = pair.open()?.runtime()?;
        assert!(scan(&pair, bytes, [])?.is_none());
        assert_eq!(pair.open()?.runtime()?, cursor);
        assert!(pair.open()?.plan(&pair.catalog, "films")?.is_empty());
    }
    fs::write(&pair.target, b"my edits")?;
    pair.catalog.verify_bytes(FILE.get(), DATA)?;
    assert!(scan(&pair, DATA, [])?.is_none());
    assert_eq!(fs::read(&pair.target)?, b"my edits");
    Ok(())
}
