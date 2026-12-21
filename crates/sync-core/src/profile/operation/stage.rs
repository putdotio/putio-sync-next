use super::Operation;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};

pub(super) type Stream<'a> = dyn FnMut(&Operation, u64, &mut Stage<'_>) -> io::Result<()> + 'a;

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
