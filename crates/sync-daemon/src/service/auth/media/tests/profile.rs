mod exclusions;
mod independent;
mod locked;
mod rescan;
mod sizes;
mod space;

use super::*;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use sync_core::folders::{Catalog, Entry};
use sync_core::planner::{Action, Receipt, Verified, Version};
use sync_core::profile::{Boundary, Goal, Operation, Outcome, Profile, Source};

const DATA: &[u8] = b"abcdefgh";
const NAME: &str = "fixture.bin";

#[test]
fn settings_wait_for_a_reader_and_stop_can_cancel_before_save() -> io::Result<()> {
    use crate::service::{Inbox, attend, auth::Owner, client, glance, settings};
    use std::os::unix::fs::PermissionsExt;
    use sync_client::Command;

    for pause in [true, false] {
        let (pair, request) = Pair::prepare()?;
        fs::set_permissions(&pair.root, fs::Permissions::from_mode(0o700))?;
        pair.download(&request, DATA, full(DATA))?;
        pair.advance_request(&request, Goal::Verify)?;
        let interrupted = pair.open()?.advance(
            7,
            &request,
            Goal::Commit,
            pair.now.get(),
            || pair.read(),
            |at| match at {
                Boundary::Installed => Err(ErrorKind::Interrupted.into()),
                _ => Ok(()),
            },
        );
        assert_eq!(interrupted.unwrap_err().kind(), ErrorKind::Interrupted);
        let mut profile = pair.open()?;
        let (revision, limit) = profile.current()?;
        let change = |profile: &mut Profile| -> io::Result<Command> {
            Ok(if pause {
                Command::Pause {
                    account: 7,
                    name: "films".into(),
                    revision,
                    paused: true,
                }
            } else {
                let text = format!("download_limit_kib = {limit}\n");
                let token = profile
                    .preview(&pair.catalog, revision, text)?
                    .token
                    .clone();
                Command::Apply { token }
            })
        };
        let command = change(&mut profile)?;
        let mut owner = Owner::open(
            &pair.root,
            false,
            Some(pair.catalog.clone()),
            &profile,
            client().into(),
        )?;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        runtime.block_on(async {
            let (entered, opening) = tokio::sync::oneshot::channel();
            let (release, held) = std::sync::mpsc::channel();
            settings::before_open(move || {
                entered.send(()).unwrap();
                held.recv_timeout(Duration::from_secs(10)).unwrap();
            });
            let root = &pair.root;
            let listener = crate::service::listen(root)?;
            listener.set_nonblocking(true)?;
            let inbox = Inbox::new(tokio::net::UnixListener::from_std(listener)?);
            let pending = Ok(glance(&profile, Some(&pair.catalog), None, None)?);
            let limits = profile.deadlines();
            let client = {
                let work = owner.dispatch(&mut profile, root, command);
                let mut waiting = std::pin::pin!(attend(&inbox, None, &pending, &limits, None, work));
                tokio::select! {
                    result = &mut waiting => panic!("Settings finished before open: {result:?}"),
                    opened = tokio::time::timeout(Duration::from_secs(5), opening) => opened?.unwrap(),
                }
                let path = root.clone();
                let client = tokio::task::spawn_blocking(move || {
                    let status = sync_client::call(&path, Command::Snapshot)?;
                    assert_eq!(status.revision, revision);
                    sync_client::call(&path, Command::Stop)
                });
                let result = tokio::time::timeout(Duration::from_secs(5), waiting).await?;
                assert_eq!(result.unwrap_err(), "Cancelled by stop.");
                client
            };
            let (stop, response) = inbox.pop().unwrap();
            assert!(matches!(stop, Command::Stop));
            response.reply(Ok(owner.dispatch(&mut profile, root, stop).await?))?;
            assert!(client.await??.stopped);
            release.send(()).unwrap();
            Ok::<_, io::Error>(())
        })?;
        drop(profile);
        let mut profile = pair.open()?;
        assert!(profile.runtime()?.1);
        assert_eq!(profile.current()?.0, revision);
        profile.stop(false)?;
        let command = change(&mut profile)?;
        let reply = runtime.block_on(owner.dispatch(&mut profile, &pair.root, command))?;
        assert_eq!(reply.revision, revision + 1);
        assert_eq!(fs::read(&pair.target)?, DATA);
    }
    Ok(())
}

struct Pair {
    now: std::cell::Cell<SystemTime>,
    _temp: tempfile::TempDir,
    root: PathBuf,
    target: PathBuf,
    catalog: Catalog,
}

impl Pair {
    fn configured(catalog: Catalog, roots: &[(&str, FileId)]) -> io::Result<Self> {
        let temp = tempfile::tempdir()?;
        let base = temp.path().canonicalize()?;
        let root = base.join("profile");
        fs::create_dir(&root)?;
        let mut config = String::from("download_limit_kib = 100\n");
        fs::write(root.join("config.toml"), &config)?;
        for (name, remote) in roots {
            let local = base.join(name);
            fs::create_dir(&local)?;
            config.push_str(&format!(
                "[folders.7.pairs.{name}]\nlocal = {local:?}\nremote = {}\nmode = 'download'\n",
                remote.get()
            ));
        }
        let mut profile = Profile::open(&root)?;
        let token = profile.preview(&catalog, 1, config)?.token.clone();
        profile.apply(&catalog, &token, |_| Ok(()))?;
        Ok(Self {
            now: std::cell::Cell::new(SystemTime::now()),
            _temp: temp,
            root,
            target: base.join("films").join(NAME),
            catalog,
        })
    }

    fn prepare() -> io::Result<(Self, String)> {
        Self::prepare_bytes(DATA)
    }

    fn prepare_bytes(bytes: &[u8]) -> io::Result<(Self, String)> {
        let pair = Self::unprepared(bytes)?;
        assert_eq!(pair.open()?.plan(&pair.catalog, "films")?.len(), 1);
        let id = pair.begin("films", FILE)?;
        Ok((pair, id))
    }

    fn unprepared(bytes: &[u8]) -> io::Result<Self> {
        let mut catalog = Catalog::new(
            7,
            [Entry {
                id: FILE,
                parent: FileId::ROOT,
                name: NAME.into(),
                directory: false,
                version: None,
            }],
        )?
        .with_complete_trees(&[FileId::ROOT])?;
        catalog.verify_bytes(FILE.get(), bytes)?;
        Self::configured(catalog, &[("films", FileId::ROOT)])
    }

    fn begin(&self, pair: &str, id: FileId) -> io::Result<String> {
        self.begin_with(pair, id, Action::Download)
    }

    fn begin_with(&self, pair: &str, id: FileId, expected: Action) -> io::Result<String> {
        let mut profile = self.open()?;
        let plan = profile.plan(&self.catalog, pair)?;
        let item = plan.iter().find(|item| item.remote == Some(id.get()));
        assert_eq!(item.map(|item| item.action), Some(expected));
        let request = profile
            .request_download(&self.read()?, pair, id.get(), |_| Ok(()))?
            .expect("expected download request");
        assert_eq!(profile.operation(7, &request)?.outcome, Outcome::Intent);
        Ok(request)
    }

    fn open(&self) -> io::Result<Profile> {
        Profile::open(&self.root)
    }

    fn read(&self) -> io::Result<Source> {
        Source::new(self.catalog.clone(), Default::default())
    }

    fn advance_request(&self, request: &str, goal: Goal) -> io::Result<Outcome> {
        Ok(self
            .open()?
            .advance(7, request, goal, self.now.get(), || self.read(), |_| Ok(()))?
            .outcome)
    }

    fn outcome(&self, id: &str) -> io::Result<Outcome> {
        Ok(self.open()?.operation(7, id)?.outcome)
    }

    fn stage(
        &self,
        id: &str,
        script: impl IntoIterator<Item = (Option<u64>, Vec<u8>)> + Send,
        file: Value,
    ) -> io::Result<Outcome> {
        self.stage_observed(id, DATA, script, file, None, |_| Ok(()))
    }

    fn download(
        &self,
        request: &str,
        bytes: &[u8],
        script: impl IntoIterator<Item = (Option<u64>, Vec<u8>)> + Send,
    ) -> io::Result<Outcome> {
        self.stage_observed(request, bytes, script, metadata(bytes), None, |_| Ok(()))
    }

    fn stage_observed(
        &self,
        request: &str,
        bytes: &[u8],
        script: impl IntoIterator<Item = (Option<u64>, Vec<u8>)> + Send,
        file: Value,
        write_budget: Option<usize>,
        observe: impl FnMut(Boundary) -> io::Result<()>,
    ) -> io::Result<Outcome> {
        let mut profile = self.open()?;
        serve(profile.deadlines(), script, |runtime, media, account| {
            let mut api = api([file.clone(), file.clone(), file]);
            let op = profile.stage_with(
                account.user_id,
                request,
                self.now.get(),
                || self.read(),
                |op, offset, stage| {
                    media.stage_ready(offset, bytes.len() as u64)?;
                    let source = runtime.block_on(source(bytes, &mut api));
                    source.check_operation(op)?;
                    let mut bounded = Bounded {
                        stage,
                        read: 0,
                        write_budget,
                    };
                    runtime.block_on(media.download(
                        account,
                        &mut api,
                        &source,
                        offset,
                        &mut bounded,
                    ))?;
                    assert!(bounded.read >= offset + source.file.size);
                    Ok(())
                },
                observe,
            )?;
            Ok(op.outcome)
        })
    }

    fn entry(&self, identity: u64) -> io::Result<fs::DirEntry> {
        for entry in self.root.read_dir()? {
            let entry = entry?;
            if entry.metadata()?.ino() == identity {
                return Ok(entry);
            }
        }
        Err(ErrorKind::NotFound.into())
    }

    fn interrupt(&self, id: &str) -> io::Result<fs::DirEntry> {
        let file = self.interrupt_at(id, DATA, 3)?;
        assert!(!self.target.try_exists()?);
        self.entry(file.identity)
    }

    fn interrupt_at(&self, request: &str, bytes: &[u8], end: usize) -> io::Result<Receipt> {
        let prefix = &bytes[..end];
        let error = self
            .download(request, bytes, range(bytes.len(), 0, prefix))
            .unwrap_err();
        assert_eq!(error.kind(), ErrorKind::ConnectionAborted);
        let op = self.open()?.operation(7, request)?;
        let Outcome::Allocated(identity) = op.outcome else {
            panic!("lost allocation after disconnect");
        };
        let retry = op.retry.expect("HTTPS disconnect must schedule a retry");
        assert_eq!(retry.attempts, 1);
        self.now.set(retry.after);
        assert!(fs::read(self.entry(identity)?.path())? == prefix);
        assert!(self.advance_request(request, Goal::Verify).is_err());
        assert!(self.advance_request(request, Goal::Commit).is_err());
        Ok(saved(identity, bytes))
    }
}

/// The receipt of a stage once it holds these bytes.
fn saved(identity: u64, bytes: &[u8]) -> Receipt {
    Receipt {
        identity,
        content: Verified::of(bytes),
    }
}

struct Bounded<T> {
    stage: T,
    read: u64,
    write_budget: Option<usize>,
}

impl<T: Read> Read for Bounded<T> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        assert!(bytes.len() <= BLOCK);
        let n = self.stage.read(bytes)?;
        self.read += n as u64;
        Ok(n)
    }
}

impl<T: Seek> Seek for Bounded<T> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.stage.seek(pos)
    }
}

impl<T: Write> Write for Bounded<T> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        assert!(bytes.len() <= BLOCK);
        let Some(remaining) = &mut self.write_budget else {
            return self.stage.write(bytes);
        };
        if *remaining == 0 && !bytes.is_empty() {
            return Err(io::Error::from_raw_os_error(nix::libc::ENOSPC));
        }
        let written = self.stage.write(&bytes[..bytes.len().min(*remaining)])?;
        *remaining -= written;
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stage.flush()
    }
}

impl FixtureSource<'_> {
    fn check_operation(&self, op: &Operation) -> io::Result<()> {
        if self.file.id.get() != op.mapping.id
            || self.file.parent != Some(FileId::new(op.directory.parent))
            || self.file.name != op.mapping.remote
            || self.file.size != op.version().size
            || Version::of(self.bytes) != op.version()
        {
            return Err(invalid());
        }
        Ok(())
    }
}

fn full(bytes: &[u8]) -> [(Option<u64>, Vec<u8>); 1] {
    if bytes.is_empty() {
        [(None, reply(200, "Content-Length: 0", bytes))]
    } else {
        range(bytes.len(), 0, bytes)
    }
}

fn range(size: usize, start: usize, body: &[u8]) -> [(Option<u64>, Vec<u8>); 1] {
    let headers = format!(
        "Content-Range: bytes {start}-{}/{size}\r\nContent-Length: {}",
        size - 1,
        size - start
    );
    [(Some(start as u64), reply(206, &headers, body))]
}

#[test]
fn abrupt_origin_eof_preserves_the_verified_prefix_and_retry_deadline() -> io::Result<()> {
    let (pair, id) = Pair::prepare()?;
    let prefix = pair.interrupt(&id)?;
    let inode = prefix.metadata()?.ino();
    let mut profile = pair.open()?;
    let error = serve_at(
        profile.deadlines(),
        ORIGIN,
        [(Some(3), Vec::new())],
        |runtime, media, account| {
            let mut api = api([metadata(DATA), metadata(DATA)]);
            profile.stage_with(
                7,
                &id,
                pair.now.get(),
                || pair.read(),
                |op, offset, stage| {
                    let source = runtime.block_on(source(DATA, &mut api));
                    source.check_operation(op)?;
                    runtime.block_on(media.download(account, &mut api, &source, offset, stage))
                },
                |_| Ok(()),
            )
        },
    )
    .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::ConnectionAborted);
    drop(profile);
    let saved = pair.open()?.operation(7, &id)?.retry.unwrap();
    assert_eq!(saved.attempts, 2, "abrupt TLS close lost the retry");
    assert_eq!(saved.automatic_after(), Some(saved.after));
    assert_eq!(fs::read(prefix.path())?, b"abc");
    assert!(!pair.target.try_exists()?);
    pair.now.set(saved.after - Duration::from_millis(1));
    assert_eq!(
        pair.download(&id, DATA, []).unwrap_err().to_string(),
        saved.cause()
    );
    pair.now.set(saved.after);
    let staged = pair.download(&id, DATA, range(DATA.len(), 3, &DATA[3..]))?;
    let committed = pair.commit_download(&id, DATA, staged, None)?;
    assert_eq!(committed.identity, inode);
    assert!(pair.open()?.operation(7, &id)?.retry.is_none());
    Ok(())
}

#[test]
fn media_limit_preserves_the_allocated_prefix_after_reopen() -> io::Result<()> {
    let (pair, id) = Pair::prepare()?;
    let prefix = pair.interrupt(&id)?.path();
    let allocated = pair.outcome(&id)?;
    let limited = reply(429, "Retry-After: 600\r\nContent-Length: 0", "");
    let error = pair
        .stage(&id, [(Some(3), limited)], metadata(DATA))
        .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::WouldBlock);
    let error = pair.stage(&id, [], metadata(DATA)).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::WouldBlock);
    assert_eq!(pair.outcome(&id)?, allocated);
    let saved = pair.open()?.operation(7, &id)?.retry.unwrap();
    assert_eq!((saved.attempts, saved.after), (1, pair.now.get()));
    assert_eq!(fs::read(prefix)?, b"abc");
    assert!(!pair.target.try_exists()?);
    Ok(())
}

#[test]
fn only_a_wait_for_the_account_uses_no_attempt() -> io::Result<()> {
    let (pair, id) = Pair::prepare()?;
    pair.interrupt(&id)?;
    let now = pair.now.get();
    let ask = |now| {
        let mut profile = pair.open()?;
        let read = || Err(ErrorKind::WouldBlock.into());
        let error = profile
            .advance(7, &id, Goal::Stage, now, read, |_| Ok(()))
            .unwrap_err();
        assert_eq!(error.kind(), ErrorKind::WouldBlock);
        Ok::<_, io::Error>(profile.operation(7, &id)?.retry.unwrap().attempts)
    };
    let due = now + Duration::from_secs(60);
    pair.open()?
        .deadlines()
        .record_api(due, SystemTime::now())?;
    for _ in 0..5 {
        assert_eq!(ask(now)?, 1);
    }
    assert_eq!(ask(due)?, 2);
    Ok(())
}

#[test]
fn complete_stream_rechecks_disk_and_metadata_without_an_eof_range() -> io::Result<()> {
    let (pair, id) = Pair::prepare()?;
    let interrupted =
        pair.stage_observed(&id, DATA, full(DATA), metadata(DATA), None, |boundary| {
            if boundary == Boundary::StageWritten {
                return Err(ErrorKind::Interrupted.into());
            }
            Ok(())
        });
    assert_eq!(interrupted.unwrap_err().kind(), ErrorKind::Interrupted);
    let Outcome::Allocated(file) = pair.outcome(&id)? else {
        panic!("expected an interrupted stage");
    };
    let file = saved(file, DATA);
    let path = pair.entry(file.identity)?.path();
    assert_eq!(fs::read(&path)?, DATA);
    pair.open()?.deadlines().record_media(
        SystemTime::now() + Duration::from_secs(600),
        SystemTime::now(),
    )?;
    let mut wrong = metadata(DATA);
    wrong["crc32"] = json!("00000000");
    assert_eq!(
        pair.stage(&id, [], wrong).unwrap_err().kind(),
        ErrorKind::InvalidData
    );
    assert_eq!(pair.outcome(&id)?, Outcome::Allocated(file.identity));
    assert!(!pair.target.try_exists()?);
    assert_eq!(pair.stage(&id, [], metadata(DATA))?, Outcome::Staged(file));
    assert_eq!(
        pair.advance_request(&id, Goal::Verify)?,
        Outcome::Verified(file)
    );
    assert_eq!(
        pair.advance_request(&id, Goal::Commit)?,
        Outcome::Committed(file)
    );
    assert_eq!(fs::read(&pair.target)?, DATA);
    assert_eq!(pair.target.metadata()?.ino(), file.identity);
    assert!(pair.open()?.plan(&pair.catalog, "films")?.is_empty());
    Ok(())
}

#[test]
fn rejects_bad_prefix_and_wrong_source_before_requesting_media() -> io::Result<()> {
    let (pair, id) = Pair::prepare()?;
    let prefix = pair.interrupt(&id)?;
    let mut wrong = metadata(DATA);
    wrong["name"] = json!("other.bin");
    assert_eq!(
        pair.stage(&id, [], wrong).unwrap_err().kind(),
        ErrorKind::InvalidData
    );
    assert_eq!(fs::read(prefix.path())?, b"abc");
    fs::write(prefix.path(), b"abx")?;
    assert_eq!(
        pair.stage(&id, [], metadata(DATA)).unwrap_err().kind(),
        ErrorKind::InvalidData
    );
    assert_eq!(fs::read(prefix.path())?, b"abx");
    assert!(matches!(pair.outcome(&id)?, Outcome::Allocated(_)));
    assert!(pair.advance_request(&id, Goal::Commit).is_err());
    assert!(!pair.target.try_exists()?);
    Ok(())
}

#[test]
fn corrupt_response_cannot_fall_back_to_fixture_bytes() -> io::Result<()> {
    let (pair, id) = Pair::prepare()?;
    let corrupt = b"abcdefgX";
    let error = pair.stage(&id, full(corrupt), metadata(DATA)).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::InvalidData);
    let Outcome::Allocated(file) = pair.outcome(&id)? else {
        panic!("unverified response advanced the journal");
    };
    let file = saved(file, DATA);
    assert_eq!(fs::read(pair.entry(file.identity)?.path())?, corrupt);
    assert!(pair.advance_request(&id, Goal::Stage).is_err());
    assert!(pair.advance_request(&id, Goal::Verify).is_err());
    assert!(pair.advance_request(&id, Goal::Commit).is_err());
    assert!(!pair.target.try_exists()?);
    let stage = pair.entry(file.identity)?.path();
    let interrupted = pair.open()?.cancel(
        7,
        &id,
        || pair.read(),
        |boundary| {
            if boundary == Boundary::CleanupPending {
                return Err(ErrorKind::Interrupted.into());
            }
            Ok(())
        },
    );
    assert_eq!(interrupted.unwrap_err().kind(), ErrorKind::Interrupted);
    pair.open()?.cancel(7, &id, || pair.read(), |_| Ok(()))?;
    assert_eq!(pair.outcome(&id)?, Outcome::Cancelled);
    assert_eq!(fs::read(&stage)?, corrupt);
    let (operation, warning) = pair.open()?.inspect_operation(7, &id)?;
    assert_eq!(operation.outcome, Outcome::Cancelled);
    assert!(warning.unwrap().contains("may still use disk space"));
    let next = pair.begin("films", FILE)?;
    assert_ne!(next, id);
    assert_eq!(fs::read(stage)?, corrupt);
    assert!(!pair.target.try_exists()?);
    Ok(())
}

#[test]
fn inspection_keeps_the_journal_visible_when_the_profile_path_changes() -> io::Result<()> {
    let (pair, id) = Pair::prepare()?;
    let profile = pair.open()?;
    let moved = pair.root.with_file_name("moved");
    fs::rename(&pair.root, &moved)?;
    let missing = profile.inspect_operation(7, &id);
    fs::create_dir(&pair.root)?;
    let replaced = profile.inspect_operation(7, &id);
    let wrong_account = profile.inspect_operation(8, &id);
    fs::remove_dir(&pair.root)?;
    fs::rename(&moved, &pair.root)?;
    for result in [missing, replaced] {
        let (operation, warning) = result?;
        assert_eq!(operation.outcome, Outcome::Intent);
        assert!(warning.unwrap().contains("Could not check"));
    }
    assert!(wrong_account.is_err());
    assert_eq!(profile.inspect_operation(7, &id)?.1, None);
    Ok(())
}

#[test]
fn interrupted_creation_preserves_unclaimed_bytes_and_allows_a_new_request() -> io::Result<()> {
    let (pair, id) = Pair::prepare()?;
    let interrupted = pair.stage_observed(&id, DATA, [], metadata(DATA), None, |boundary| {
        if boundary == Boundary::Created {
            return Err(ErrorKind::Interrupted.into());
        }
        Ok(())
    });
    assert_eq!(interrupted.unwrap_err().kind(), ErrorKind::Interrupted);
    assert_eq!(pair.outcome(&id)?, Outcome::Intent);
    let stage = pair.root.join(format!("{id}.stage"));
    assert_eq!(stage.metadata()?.len(), 0);
    fs::write(&stage, b"unexpected")?;
    let error = pair.stage(&id, [], metadata(DATA)).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::AlreadyExists);
    assert_eq!(
        error.to_string(),
        "Cannot verify the existing staging file. Cancel this request and retry with a new request ID."
    );
    assert_eq!(pair.outcome(&id)?, Outcome::Intent);
    pair.open()?.cancel(7, &id, || pair.read(), |_| Ok(()))?;
    assert_eq!(pair.outcome(&id)?, Outcome::Cancelled);
    assert!(!pair.target.try_exists()?);
    let next = &pair.begin("films", FILE)?;
    let staged = pair.download(next, DATA, full(DATA))?;
    pair.commit_download(next, DATA, staged, None)?;
    assert_eq!(fs::read(stage)?, b"unexpected");
    Ok(())
}

#[test]
fn interrupted_stream_refuses_replica_resume_and_substitute_cleanup() -> io::Result<()> {
    let (pair, id) = Pair::prepare()?;
    let stage = pair.interrupt(&id)?.path();
    assert!(
        pair.open()?
            .advance(
                7,
                &id,
                Goal::Stage,
                pair.now.get(),
                || Source::new(pair.catalog.clone(), [(FILE.get(), DATA.to_vec())].into()),
                |_| Ok(()),
            )
            .is_err()
    );
    assert_eq!(fs::read(&stage)?, b"abc");
    let original = pair.root.join("original");
    fs::rename(&stage, &original)?;
    fs::write(&stage, b"abc")?;
    assert!(
        pair.open()?
            .cancel(7, &id, || pair.read(), |_| Ok(()))
            .is_err()
    );
    assert!(matches!(
        pair.outcome(&id)?,
        Outcome::CleanupPending { file: None, .. }
    ));
    assert_eq!(fs::read(stage)?, b"abc");
    assert_eq!(fs::read(original)?, b"abc");
    assert!(!pair.target.try_exists()?);
    Ok(())
}

#[test]
fn bounded_append_failure_keeps_the_partial_even_with_a_complete_replica() -> io::Result<()> {
    let (pair, id) = Pair::prepare()?;
    let prefix = pair.interrupt(&id)?;
    let error = pair
        .open()?
        .stage_with(
            7,
            &id,
            pair.now.get(),
            || Source::new(pair.catalog.clone(), [(FILE.get(), DATA.to_vec())].into()),
            |_, offset, stage| {
                assert_eq!(offset, 3);
                stage.rewind()?;
                stage.write_all(b"d")?;
                stage.write_all(b"efghX")
            },
            |_| Ok(()),
        )
        .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::InvalidData);
    assert_eq!(fs::read(prefix.path())?, b"abcd");
    assert!(matches!(pair.outcome(&id)?, Outcome::Allocated(_)));
    assert!(!pair.target.try_exists()?);
    Ok(())
}

#[test]
fn commit_refuses_a_substituted_stage_or_late_occupant() -> io::Result<()> {
    for substitute in [true, false] {
        let (pair, id) = Pair::prepare()?;
        let Outcome::Staged(file) = pair.stage(&id, full(DATA), metadata(DATA))? else {
            panic!("expected completed stage");
        };
        assert_eq!(
            pair.advance_request(&id, Goal::Verify)?,
            Outcome::Verified(file)
        );
        let stage = pair.entry(file.identity)?.path();
        if substitute {
            fs::rename(&stage, pair.root.join("original"))?;
            fs::write(&stage, DATA)?;
            assert!(pair.advance_request(&id, Goal::Commit).is_err());
            assert_eq!(pair.outcome(&id)?, Outcome::Verified(file));
            assert!(!pair.target.try_exists()?);
        } else {
            let error = pair
                .open()?
                .advance(
                    7,
                    &id,
                    Goal::Commit,
                    SystemTime::now(),
                    || pair.read(),
                    |phase| {
                        if phase == Boundary::BeforeInstall {
                            fs::write(&pair.target, b"local")?;
                        }
                        Ok(())
                    },
                )
                .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::AlreadyExists);
            assert_eq!(fs::read(&pair.target)?, b"local");
            assert_eq!(pair.outcome(&id)?, Outcome::Ambiguous(file));
        }
        assert_eq!(fs::read(stage)?, DATA);
    }
    Ok(())
}
