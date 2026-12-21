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
