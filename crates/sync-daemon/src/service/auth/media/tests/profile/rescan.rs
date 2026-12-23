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
                now: pair.now.get(),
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
fn https_disconnect_before_headers_reuses_the_partial_download() -> io::Result<()> {
    let pair = Pair::unprepared(DATA)?;
    let first = scan(&pair, DATA, range(DATA.len(), 0, &DATA[..3])).unwrap_err();
    assert_eq!(first.kind(), ErrorKind::ConnectionAborted);
    let pending = pair.open()?.latest(7)?.unwrap();
    let Outcome::Allocated(receipt) = pending.outcome else {
        panic!("missing allocation");
    };
    let receipt = saved(receipt, DATA);
    let stage = pair.entry(receipt.identity)?;
    let initial = pending.retry.unwrap();
    pair.now.set(initial.after);
    let cursor = pair.open()?.runtime()?;
    assert!(scan(&pair, DATA, [(Some(3), b"bad status\r\n\r\n".to_vec())]).is_err());
    assert_eq!(pair.open()?.runtime()?, cursor);
    for (attempt, response) in [(2, Vec::new()), (3, b"HTTP/1.1 206".to_vec())] {
        let error = scan(&pair, DATA, [(Some(3), response)]).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::ConnectionAborted);
        let op = pair.open()?.operation(7, &pending.id)?;
        let retry = op.retry.unwrap();
        assert_eq!(retry.attempts, attempt, "missing pre-header retry");
        assert_eq!(retry.automatic_after().is_some(), attempt < 3);
        let elapsed = retry
            .after
            .duration_since(pair.now.get())
            .unwrap()
            .as_millis();
        let base = 1000_u128 << (attempt - 1);
        assert!((base..base + base / 2).contains(&elapsed));
        assert_eq!(fs::read(stage.path())?, b"abc");
        assert!(!pair.target.try_exists()?);
        pair.now.set(retry.after);
    }
    assert!(
        scan(&pair, DATA, [])
            .unwrap_err()
            .to_string()
            .contains("operation retry")
    );
    pair.advance_request(&pending.id, Goal::Retry)?;
    let committed = scan(&pair, DATA, range(DATA.len(), 3, &DATA[3..]))?.unwrap();
    assert_eq!(committed.id, pending.id);
    assert!(committed.retry.is_none());
    assert_eq!(pair.target.metadata()?.ino(), receipt.identity);
    assert_eq!(fs::read(pair.target)?, DATA);
    Ok(())
}

#[test]
fn automatic_stream_resumes_a_suffix_larger_than_the_api_body_limit() -> io::Result<()> {
    use crate::service::auth::transport::MAX_BODY;

    let words = 10 * 1024 * 1024 / size_of::<u32>();
    let bytes: Vec<_> = (0..u32::try_from(words).unwrap())
        .flat_map(u32::to_le_bytes)
        .collect();
    let cut = 1024 * 1024 + 13;
    assert!(bytes.len() - cut > MAX_BODY);
    let pair = Pair::unprepared(&bytes)?;
    let error = scan(&pair, &bytes, range(bytes.len(), 0, &bytes[..cut])).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::ConnectionAborted);
    let pending = pair.open()?.latest(7)?.unwrap();
    let Outcome::Allocated(receipt) = pending.outcome else {
        panic!("missing allocation");
    };
    let receipt = saved(receipt, &bytes);
    let stage = pair.entry(receipt.identity)?;
    assert_eq!(stage.metadata()?.len(), cut as u64);
    assert!(fs::read(stage.path())? == bytes[..cut]);
    assert!(!pair.target.try_exists()?);

    pair.now.set(pending.retry.unwrap().after);
    let suffix = range(bytes.len(), cut, &bytes[cut..]);
    let committed = scan(&pair, &bytes, suffix)?.unwrap();
    assert_eq!(committed.id, pending.id);
    assert!(matches!(committed.outcome, Outcome::Committed(_)));
    assert!(committed.retry.is_none());
    assert_eq!(pair.target.metadata()?.ino(), receipt.identity);
    assert!(fs::read(&pair.target)? == bytes);
    let cursor = pair.open()?.runtime()?;
    assert!(scan(&pair, &bytes, [])?.is_none());
    assert_eq!(pair.open()?.runtime()?, cursor);
    assert!(pair.open()?.plan(&pair.catalog, "films")?.is_empty());
    Ok(())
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
        let receipt = saved(receipt, bytes);
        let stage = pair.entry(receipt.identity)?;
        assert_eq!(fs::read(stage.path())?, &bytes[..3]);
        let cursor = pair.open()?.runtime()?;
        let retry = pending
            .retry
            .expect("HTTPS disconnect must schedule a retry");
        assert_eq!(retry.attempts, 1);
        let wait = retry
            .after
            .duration_since(pair.now.get())
            .unwrap()
            .as_millis();
        assert!((1000..1500).contains(&wait));
        pair.now.set(retry.after - Duration::from_millis(1));
        let early = scan(&pair, bytes, []).unwrap_err();
        assert_eq!(early.to_string(), retry.message());
        let saved = pair.open()?.operation(7, &pending.id)?.retry.unwrap();
        assert_eq!((saved.attempts, saved.after), (1, retry.after));
        assert_eq!(pair.open()?.runtime()?, cursor);
        assert_eq!(fs::read(stage.path())?, &bytes[..3]);
        pair.now.set(retry.after);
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
                .rescan_local(7, 2, "films", pair.now.get(), replica, |_| Ok(()))
                .is_err()
        );
        assert_eq!(fs::read(stage.path())?, &bytes[..3]);
        let committed = scan(&pair, bytes, range(bytes.len(), 3, &bytes[3..]))?.unwrap();
        assert_eq!(committed.id, pending.id);
        assert!(committed.retry.is_none());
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
