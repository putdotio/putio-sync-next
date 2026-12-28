use super::*;

const BINARY: &[u8] = b"\x00\xff\r\n\x80\x00\xfe";

#[test]
fn unexpected_tail_survives_cancel_and_a_fresh_replacement() -> io::Result<()> {
    for tail in [&b"X"[..], b"XXXXX", b"XXXXXX"] {
        let (mut pair, id) = Pair::prepare()?;
        let staged = pair.download(&id, DATA, full(DATA))?;
        let original = pair.commit_download(&id, DATA, staged, None)?;
        let replacement = b"ABCDEFGH";
        pair.catalog.verify_bytes(FILE.get(), replacement)?;
        let request = &pair.begin("films", FILE)?;
        let partial = pair.interrupt_at(request, replacement, 3)?;
        let path = pair.entry(partial.identity)?.path();
        let mut writer = File::options().append(true).open(&path)?;
        writer.write_all(tail)?;
        writer.sync_all()?;
        drop(writer);
        let unexpected = [&replacement[..3], tail].concat();
        let error = pair.download(request, replacement, []).unwrap_err();
        if unexpected.len() > replacement.len() {
            assert_eq!(
                error.to_string(),
                "The download no longer matches its file or folder. Sync checks both again."
            );
        } else {
            assert_eq!(
                error.kind(),
                ErrorKind::InvalidData,
                "tail length {}",
                tail.len()
            );
        }
        for goal in [Goal::Stage, Goal::Verify, Goal::Commit] {
            let result = pair.open()?.advance(
                7,
                request,
                goal,
                pair.now.get(),
                || {
                    Source::new(
                        pair.catalog.clone(),
                        [(FILE.get(), replacement.to_vec())].into(),
                    )
                },
                |_| Ok(()),
            );
            assert!(
                result.is_err(),
                "{goal:?} accepted a {}-byte tail",
                tail.len()
            );
        }
        assert_eq!(
            pair.open()?.operation(7, request)?.outcome,
            Outcome::Allocated(partial.identity)
        );
        pair.assert_target(Some((original, DATA)))?;
        assert_eq!(fs::read(&path)?, unexpected);
        let interrupted = pair.open()?.cancel(
            7,
            request,
            || pair.read(),
            |boundary| {
                if boundary == Boundary::CleanupPending {
                    return Err(ErrorKind::Interrupted.into());
                }
                Ok(())
            },
        );
        assert_eq!(interrupted.unwrap_err().kind(), ErrorKind::Interrupted);
        assert_eq!(fs::read(&path)?, unexpected);
        let cancelled = pair
            .open()?
            .cancel(7, request, || pair.read(), |_| Ok(()))?;
        assert_eq!(cancelled.outcome, Outcome::Cancelled);
        let next = &pair.begin_with("films", FILE, Action::CancelledUpdate)?;
        let staged = pair.download(next, replacement, full(replacement))?;
        pair.commit_download(next, replacement, staged, Some((original, DATA)))?;
        assert_eq!(path.metadata()?.ino(), partial.identity);
        assert_eq!(fs::read(path)?, unexpected);
    }
    Ok(())
}

impl Pair {
    pub(super) fn assert_target(&self, expected: Option<(Receipt, &[u8])>) -> io::Result<()> {
        if let Some((file, bytes)) = expected {
            assert_eq!(self.target.metadata()?.ino(), file.identity);
            assert!(fs::read(&self.target)? == bytes);
        } else {
            assert!(!self.target.try_exists()?);
        }
        Ok(())
    }

    pub(super) fn commit_download(
        &self,
        request: &str,
        bytes: &[u8],
        staged: Outcome,
        previous: Option<(Receipt, &[u8])>,
    ) -> io::Result<Receipt> {
        let Outcome::Staged(file) = staged else {
            panic!("expected completed stage");
        };
        let path = self.entry(file.identity)?.path();
        assert!(fs::read(&path)? == bytes);
        assert!(self.advance_request(request, Goal::Commit).is_err());
        self.assert_target(previous)?;
        assert_eq!(
            self.advance_request(request, Goal::Verify)?,
            Outcome::Verified(file)
        );
        self.assert_target(previous)?;
        assert_eq!(
            self.advance_request(request, Goal::Commit)?,
            Outcome::Committed(file)
        );
        assert!(!path.try_exists()?);
        let profile = self.open()?;
        assert_eq!(
            profile.operation(7, request)?.outcome,
            Outcome::Committed(file)
        );
        assert!(profile.plan(&self.catalog, "films")?.is_empty());
        let cursor = profile.runtime()?;
        drop(profile);
        assert_eq!(self.download(request, bytes, [])?, Outcome::Committed(file));
        assert_eq!(self.open()?.runtime()?, cursor);
        self.assert_target(Some((file, bytes)))?;
        Ok(file)
    }
}

#[test]
fn empty_download_requires_unranged_200_before_commit() -> io::Result<()> {
    let (pair, id) = Pair::prepare_bytes(b"")?;
    for rejected in [
        reply(416, "Content-Range: bytes */0\r\nContent-Length: 0", ""),
        reply(200, "Content-Range: bytes */0\r\nContent-Length: 0", ""),
        reply(206, "Content-Length: 0", ""),
    ] {
        let error = pair.download(&id, b"", [(None, rejected)]).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidData);
        let retry = pair.open()?.operation(7, &id)?.retry.unwrap();
        pair.now.set(retry.after);
        pair.assert_target(None)?;
    }
    let Outcome::Allocated(file) = pair.outcome(&id)? else {
        panic!("unexpected empty download outcome");
    };
    let file = saved(file, b"");
    pair.advance_request(&id, Goal::Retry)?;
    assert!(pair.advance_request(&id, Goal::Verify).is_err());
    assert!(pair.advance_request(&id, Goal::Commit).is_err());
    pair.assert_target(None)?;
    let staged = pair.download(&id, b"", full(b""))?;
    assert_eq!(staged, Outcome::Staged(file));
    pair.commit_download(&id, b"", staged, None)?;
    Ok(())
}

#[test]
fn commits_one_byte_and_small_binary_downloads_once() -> io::Result<()> {
    for bytes in [b"\xff".as_slice(), BINARY] {
        let (pair, id) = Pair::prepare_bytes(bytes)?;
        let staged = pair.download(&id, bytes, full(bytes))?;
        pair.commit_download(&id, bytes, staged, None)?;
    }
    Ok(())
}

#[test]
fn resumes_allocated_media_then_verifies_and_explicitly_commits() -> io::Result<()> {
    let bytes: Vec<_> = (0..=512 * 1024_u32).flat_map(u32::to_le_bytes).collect();
    let (pair, id) = Pair::prepare_bytes(&bytes)?;
    assert!(pair.advance_request(&id, Goal::Stage).is_err());
    assert_eq!(pair.outcome(&id)?, Outcome::Intent);
    let start = 1024 * 1024 + 13;
    let allocated = pair.interrupt_at(&id, &bytes, start)?;
    pair.assert_target(None)?;
    let suffix = range(bytes.len(), start, &bytes[start..]);
    let staged = pair.download(&id, &bytes, suffix)?;
    assert_eq!(staged, Outcome::Staged(allocated));
    pair.commit_download(&id, &bytes, staged, None)?;
    Ok(())
}

#[test]
fn same_size_replacement_keeps_previous_copy_until_verified_commit() -> io::Result<()> {
    let (mut pair, id) = Pair::prepare_bytes(BINARY)?;
    let staged = pair.download(&id, BINARY, full(BINARY))?;
    let original = pair.commit_download(&id, BINARY, staged, None)?;
    let previous = Some((original, BINARY));
    let changed = b"\x00\xff\r\n\x81\x00\xfe";
    assert_eq!(BINARY.len(), changed.len());
    pair.catalog.verify_bytes(FILE.get(), changed)?;

    let corrupt = &pair.begin("films", FILE)?;
    let error = pair.download(corrupt, changed, full(BINARY)).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::InvalidData);
    assert!(pair.advance_request(corrupt, Goal::Verify).is_err());
    assert!(pair.advance_request(corrupt, Goal::Commit).is_err());
    pair.assert_target(previous)?;
    pair.open()?
        .cancel(7, corrupt, || pair.read(), |_| Ok(()))?;

    let retry = &pair.begin_with("films", FILE, Action::CancelledUpdate)?;
    let allocated = pair.interrupt_at(retry, changed, 3)?;
    pair.assert_target(previous)?;
    let ignored = reply(200, "Content-Length: 7", changed);
    let error = pair
        .download(retry, changed, [(Some(3), ignored)])
        .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::InvalidData);
    assert_eq!(
        fs::read(pair.entry(allocated.identity)?.path())?,
        &changed[..3]
    );
    let wait = pair.open()?.operation(7, retry)?.retry.unwrap();
    pair.now.set(wait.after);
    assert!(pair.advance_request(retry, Goal::Commit).is_err());
    pair.assert_target(previous)?;
    let staged = pair.download(retry, changed, range(changed.len(), 3, &changed[3..]))?;
    assert_eq!(staged, Outcome::Staged(allocated));
    let replacement = pair.commit_download(retry, changed, staged, previous)?;
    assert_ne!(replacement.identity, original.identity);
    Ok(())
}
