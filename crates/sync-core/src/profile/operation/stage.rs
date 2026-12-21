use super::Operation;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};

pub(super) type Stream<'a> = dyn FnMut(&Operation, u64, &mut Stage<'_>) -> io::Result<()> + 'a;

struct WriteAndSync {
    write: io::Error,
    sync: io::Error,
}

impl std::fmt::Debug for WriteAndSync {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(self, f)
    }
}

impl std::fmt::Display for WriteAndSync {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Download failed ({}). Could not sync the partial file ({}). Recheck it before resuming.",
            self.write.kind(),
            self.sync.kind()
        )
    }
}

impl std::error::Error for WriteAndSync {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.write)
    }
}

pub(super) fn failed_write(write: io::Error, sync: io::Result<()>) -> io::Error {
    match sync {
        Ok(()) => write,
        Err(sync) => io::Error::new(write.kind(), WriteAndSync { write, sync }),
    }
}

pub struct Stage<'a> {
    file: &'a mut File,
    remaining: u64,
}

impl<'a> Stage<'a> {
    pub(super) fn new(file: &'a mut File, remaining: u64) -> Self {
        Self { file, remaining }
    }
}

impl Read for Stage<'_> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        self.file.read(bytes)
    }
}

impl Seek for Stage<'_> {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        self.file.seek(position)
    }
}

impl Write for Stage<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() as u64 > self.remaining {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let count = self.file.write(&bytes[..bytes.len().min(8192)])?;
        self.remaining -= count as u64;
        Ok(count)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

#[test]
fn stream_failure_survives_a_failed_sync_and_profile_reopen() -> io::Result<()> {
    use super::{Outcome, Profile, Source};
    use crate::folders::{Catalog, Entry};
    use putio_sdk::FileId;
    use std::fs;
    use std::os::fd::OwnedFd;
    use std::time::SystemTime;

    let dir = tempfile::tempdir()?;
    let base = dir.path().canonicalize()?;
    let root = base.join("profile");
    let local = base.join("films");
    fs::create_dir(&root)?;
    fs::create_dir(&local)?;
    fs::write(root.join("config.toml"), "download_limit_kib = 100\n")?;
    let mut catalog = Catalog::new(
        7,
        [Entry {
            id: FileId::new(42),
            parent: FileId::ROOT,
            name: "fixture.bin".into(),
            directory: false,
        }],
    )?
    .with_complete_trees(&[FileId::ROOT])?;
    catalog.verify_bytes(42, b"abc")?;
    let mut profile = Profile::open(&root)?;
    let config = format!(
        "download_limit_kib = 100\n[folders.7.pairs.films]\nlocal = {local:?}\nremote = 0\nmode = 'download'\n"
    );
    let token = profile.preview(&catalog, 1, config)?.token.clone();
    profile.apply(&catalog, &token, |_| Ok(()))?;
    let read = || Source::new(catalog.clone(), Default::default());
    let request = "0123456789abcdef0123456789abcdef";
    profile.prepare_local(&read()?, profile.current()?.0, "films", 42, request, |_| {
        Ok(())
    })?;
    let error = profile
        .stage_with(
            7,
            request,
            SystemTime::now(),
            read,
            |_, offset, stage| {
                assert_eq!(offset, 0);
                stage.write_all(b"a")?;
                let (_reader, writer) = io::pipe()?;
                *stage.file = File::from(OwnedFd::from(writer));
                Err(io::ErrorKind::StorageFull.into())
            },
            |_| Ok(()),
        )
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::StorageFull);
    assert!(error.to_string().contains("Could not sync"));
    drop(profile);
    let mut profile = Profile::open(&root)?;
    assert!(matches!(
        profile.operation(7, request)?.outcome,
        Outcome::Allocated(_)
    ));
    let resumed = profile.stage_with(
        7,
        request,
        SystemTime::now(),
        read,
        |_, offset, stage| {
            assert_eq!(offset, 1);
            let mut saved = Vec::new();
            stage.read_to_end(&mut saved)?;
            assert_eq!(saved, b"a");
            stage.write_all(b"bc")
        },
        |_| Ok(()),
    )?;
    assert!(matches!(resumed.outcome, Outcome::Staged(_)));
    assert!(!local.join("fixture.bin").try_exists()?);
    Ok(())
}

#[test]
fn failed_sync_keeps_the_stream_error_and_reports_uncertain_durability() {
    let full = || io::Error::from(rustix::io::Errno::NOSPC);
    assert_eq!(
        failed_write(full(), Ok(())).raw_os_error(),
        full().raw_os_error()
    );
    let sync = io::Error::new(io::ErrorKind::PermissionDenied, "private path");
    let error = failed_write(full(), Err(sync));
    assert_eq!(error.kind(), io::ErrorKind::StorageFull);
    let cause = std::error::Error::source(&error)
        .unwrap()
        .downcast_ref::<io::Error>()
        .unwrap();
    assert_eq!(cause.raw_os_error(), full().raw_os_error());
    assert!(error.to_string().contains("Could not sync"));
    assert!(!error.to_string().contains("private path"));
    assert!(!format!("{error:?}").contains("private path"));
}
