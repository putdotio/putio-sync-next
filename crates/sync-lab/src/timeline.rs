//! Only the live lab asks for a snapshot, over the socket it already holds for the daemon.

use crate::Daemon;
use std::collections::VecDeque;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::time::{Duration, Instant};
use sync_daemon::timeline::{
    Point::{self, *},
    observe,
};

const LIMIT: usize = 128;
static EVENTS: Mutex<VecDeque<(Instant, Point, u64)>> = Mutex::new(VecDeque::new());
static LOST: AtomicUsize = AtomicUsize::new(0);

pub fn install() {
    EVENTS.lock().unwrap().reserve(LIMIT);
    observe(|point, count| {
        let Ok(mut events) = EVENTS.try_lock() else {
            LOST.fetch_add(1, Relaxed);
            return;
        };
        if events.len() == LIMIT {
            events.pop_front();
            LOST.fetch_add(1, Relaxed);
        }
        events.push_back((Instant::now(), point, count));
    });
}

pub fn serve(socket: &mut UnixStream) -> io::Result<()> {
    socket.read_exact(&mut [0])?;
    let events = EVENTS.lock().unwrap().clone();
    let now = Instant::now();
    let rows: Vec<_> = events
        .into_iter()
        .map(|(at, point, count)| ((now - at).as_millis() as u64, point as u8, count))
        .collect();
    serde_json::to_writer(&mut *socket, &(LOST.load(Relaxed), rows))?;
    socket.write_all(b"\n")
}

pub fn report(
    daemon: &Daemon,
    quiet: Instant,
    uploading: Instant,
    start: Instant,
    arrived: Option<f64>,
) -> io::Result<String> {
    let mut socket = daemon.lease.as_ref().ok_or(io::ErrorKind::NotConnected)?;
    let snapshot = start.elapsed().as_millis() as i64;
    socket.set_read_timeout(Some(Duration::from_secs(1)))?;
    socket.write_all(b"?")?;
    let mut line = String::new();
    BufReader::new(socket.take(8192)).read_line(&mut line)?;
    let (lost, rows): (usize, Vec<(u64, u8, u64)>) = serde_json::from_str(&line)?;
    let before = |at| start.duration_since(at).as_millis() as i64;
    let end = arrived.map_or(snapshot, |seconds| (seconds * 1000.0) as i64);
    let outcome = if arrived.is_some() {
        "arrived"
    } else {
        "stopped"
    };
    let mut text = format!(
        "Timeline ms: quiet -{}, upload -{}, uploaded 0, {outcome} +{end}, lost {lost}",
        before(quiet),
        before(uploading),
    );
    for (age, code, count) in rows.into_iter().take(LIMIT) {
        let point = [
            Collecting, Batch, BroadBatch, WaitMs, Targeted, Full, List, Continue, Download,
            Deferred, Published, Failed,
        ]
        .into_iter()
        .find(|point| *point as u8 == code)
        .ok_or(io::ErrorKind::InvalidData)?;
        if age <= (snapshot + before(quiet)) as u64 {
            let at = snapshot - age as i64;
            text += &format!("; {at:+} {point:?} {count}");
        }
    }
    Ok(text)
}
