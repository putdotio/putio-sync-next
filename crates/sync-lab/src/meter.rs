//! Counts the memory the lab daemon asks for, and reports it over a local socket.

use std::alloc::{GlobalAlloc, Layout, System};
use std::io::{self, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::{env, fs, thread};

pub const METER: &str = "SYNC_LAB_METER";

/// The system allocator with counters. Install it as the global allocator.
pub struct Meter {
    allocations: AtomicU64,
    live: AtomicU64,
    peak: AtomicU64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Memory {
    pub allocations: u64,
    /// The most heap bytes in use at once since the daemon started.
    pub peak: u64,
}

#[allow(clippy::new_without_default)]
impl Meter {
    pub const fn new() -> Self {
        Self {
            allocations: AtomicU64::new(0),
            live: AtomicU64::new(0),
            peak: AtomicU64::new(0),
        }
    }

    fn grew(&self, bytes: usize) {
        self.allocations.fetch_add(1, Relaxed);
        let bytes = bytes as u64;
        let live = self.live.fetch_add(bytes, Relaxed) + bytes;
        self.peak.fetch_max(live, Relaxed);
    }

    /// Answer every connection to the socket named in the environment, if there is one.
    pub fn serve(&'static self) -> io::Result<()> {
        let Some(path) = env::var_os(METER) else {
            return Ok(());
        };
        match fs::remove_file(&path) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
            _ => {}
        }
        let listener = UnixListener::bind(path)?;
        thread::spawn(move || {
            for stream in listener.incoming() {
                let mut reply = [0; 16];
                reply[..8].copy_from_slice(&self.allocations.load(Relaxed).to_le_bytes());
                reply[8..].copy_from_slice(&self.peak.load(Relaxed).to_le_bytes());
                let _ = stream.and_then(|mut stream| stream.write_all(&reply));
            }
        });
        Ok(())
    }
}

/// Ask the daemon that serves `path`.
pub fn read(path: &Path) -> io::Result<Memory> {
    let mut stream = UnixStream::connect(path)?;
    let mut word = || {
        let mut word = [0; 8];
        stream.read_exact(&mut word)?;
        io::Result::Ok(u64::from_le_bytes(word))
    };
    Ok(Memory {
        allocations: word()?,
        peak: word()?,
    })
}

// SAFETY: every call goes to the system allocator with the caller's own arguments.
unsafe impl GlobalAlloc for Meter {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        self.grew(layout.size());
        // SAFETY: the caller upholds the contract of `alloc`.
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        self.grew(layout.size());
        // SAFETY: the caller upholds the contract of `alloc_zeroed`.
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn dealloc(&self, at: *mut u8, layout: Layout) {
        self.live.fetch_sub(layout.size() as u64, Relaxed);
        // SAFETY: `at` came from the system allocator with this layout.
        unsafe { System.dealloc(at, layout) }
    }

    unsafe fn realloc(&self, at: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        self.live.fetch_sub(layout.size() as u64, Relaxed);
        self.grew(size);
        // SAFETY: `at` came from the system allocator with this layout.
        unsafe { System.realloc(at, layout, size) }
    }
}
