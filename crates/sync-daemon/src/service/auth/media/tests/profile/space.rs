use super::*;
use rusqlite::{Connection, params};

#[test]
fn enospc_during_append_keeps_the_prefix_and_original_until_verified_commit() -> io::Result<()> {
    let mut pair = Pair::prepare()?;
    let staged = pair.download(REQUEST, DATA, full(DATA))?;
    let original = pair.commit_download(REQUEST, DATA, staged, None)?;
    let previous = Some((original, DATA));
    let request = "1123456789abcdef0123456789abcdef";
    let bytes: Vec<_> = (0..=u8::MAX).cycle().take(BLOCK + 64).collect();
    pair.catalog.verify_bytes(FILE.get(), &bytes)?;
    pair.begin("films", FILE, request)?;
    let start = 3;
    let allocated = pair.interrupt_at(request, &bytes, start)?;
    let path = pair.entry(allocated.identity)?.path();
    let budget = BLOCK + 13;
    let error = pair
        .stage_observed(
            request,
            &bytes,
            range(bytes.len(), start, &bytes[start..]),
            metadata(&bytes),
            Some(budget),
            |_| Ok(()),
        )
        .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::StorageFull);
    assert_eq!(error.raw_os_error(), Some(nix::libc::ENOSPC));
    let saved = pair.open()?.operation(7, request)?.retry.unwrap();
    assert_eq!((saved.attempts, saved.after), (1, pair.now.get()));
    let end = start + budget;
    assert_eq!(path.metadata()?.len(), end as u64);
    assert!(fs::read(&path)? == bytes[..end]);
    pair.assert_target(previous)?;
    assert!(pair.advance_request(request, Goal::Verify).is_err());
    assert!(pair.advance_request(request, Goal::Commit).is_err());
    assert_eq!(
        pair.open()?.operation(7, request)?.outcome,
        Outcome::Allocated(allocated.identity)
    );
    pair.assert_target(previous)?;
    let staged = pair.download(request, &bytes, range(bytes.len(), end, &bytes[end..]))?;
    assert_eq!(staged, Outcome::Staged(allocated));
    pair.commit_download(request, &bytes, staged, previous)?;
    Ok(())
}

#[test]
fn competing_reservation_blocks_new_and_resumed_streams_until_cancelled() -> io::Result<()> {
    let other = "1123456789abcdef0123456789abcdef";
    for start in [0, 3] {
        let pair = Pair::prepare()?;
        let before = if start == 0 {
            Outcome::Intent
        } else {
            Outcome::Allocated(pair.interrupt_at(REQUEST, DATA, start)?.identity)
        };
        pair.begin("films", FILE, other)?;
        let db = Connection::open(pair.root.join("runtime.sqlite")).unwrap();
        assert_eq!(
            db.execute(
                "UPDATE operations SET reserved=?1 WHERE id=?2",
                params![i64::MAX, other],
            )
            .unwrap(),
            1
        );
        drop(db);
        let cursor = pair.open()?.runtime()?;
        let error = pair.download(REQUEST, DATA, []).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::StorageFull);
        assert_eq!(pair.outcome()?, before);
        assert_eq!(pair.open()?.runtime()?, cursor);
        if let Outcome::Allocated(identity) = before {
            assert_eq!(fs::read(pair.entry(identity)?.path())?, &DATA[..start]);
        } else {
            assert!(!pair.root.join(format!("{REQUEST}.stage")).try_exists()?);
        }
        pair.assert_target(None)?;
        let cancelled = pair.open()?.cancel(7, other, || pair.read(), |_| Ok(()))?;
        assert_eq!(cancelled.outcome, Outcome::Cancelled);
        let staged = pair.download(REQUEST, DATA, range(DATA.len(), start, &DATA[start..]))?;
        pair.commit_download(REQUEST, DATA, staged, None)?;
    }
    Ok(())
}
