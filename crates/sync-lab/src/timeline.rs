//! Only the live lab asks for a snapshot, over the socket it already holds for the daemon.

use crate::Daemon;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::time::{Duration, Instant};
use sync_daemon::timeline::{
    FullReason,
    Point::{self, *},
    observe,
};

const LIMIT: usize = 128;
const MAX_BYTES: u64 = 8192;
type Event = (usize, Instant, Point, u64);
struct History {
    next: AtomicUsize,
    slots: [Mutex<Option<Event>>; LIMIT],
}

impl History {
    const fn new() -> Self {
        Self {
            next: AtomicUsize::new(0),
            slots: [const { Mutex::new(None) }; LIMIT],
        }
    }

    fn record(&self, point: Point, count: u64) {
        // Simultaneous listing requests and publication use different slots.
        let index = self.next.fetch_add(1, Relaxed);
        if let Ok(mut slot) = self.slots[index % LIMIT].try_lock()
            && slot.is_none_or(|event| event.0 < index)
        {
            *slot = Some((index, Instant::now(), point, count));
        }
    }

    fn snapshot(&self) -> (usize, Vec<Event>) {
        let end = self.next.load(Relaxed);
        let mut events = Vec::with_capacity(LIMIT);
        for index in end.saturating_sub(LIMIT)..end {
            let slot = self.slots[index % LIMIT].lock().unwrap();
            if let Some(event) = *slot
                && event.0 == index
            {
                events.push(event);
            }
        }
        events.sort_by_key(|event| event.1);
        (end - events.len(), events)
    }
}

static EVENTS: History = History::new();

pub fn install() {
    observe(|point, count| EVENTS.record(point, count));
}

pub fn serve(socket: &mut UnixStream) -> io::Result<()> {
    socket.read_exact(&mut [0])?;
    let (lost, events) = EVENTS.snapshot();
    let now = Instant::now();
    let rows: Vec<_> = events
        .into_iter()
        .map(|(_, at, point, count)| ((now - at).as_nanos() as u64, point as u8, count))
        .collect();
    serde_json::to_writer(&mut *socket, &(lost, rows))?;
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
    socket.set_read_timeout(Some(Duration::from_secs(1)))?;
    let sent = start.elapsed();
    socket.write_all(b"?")?;
    let mut line = String::new();
    BufReader::new(socket.take(MAX_BYTES)).read_line(&mut line)?;
    let received = start.elapsed();
    let (lost, rows): (usize, Vec<(u64, u8, u64)>) = serde_json::from_str(&line)?;
    let before = |at| start.duration_since(at).as_millis() as i64;
    let end = arrived.map_or(sent.as_millis() as i64, |seconds| (seconds * 1000.0) as i64);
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
            Collecting,
            Batch,
            BroadBatch,
            WaitMs,
            Targeted,
            Full,
            List,
            Continue,
            Download,
            Deferred,
            Installed,
            CommitReturned,
            Failed,
        ]
        .into_iter()
        .find(|point| *point as u8 == code)
        .ok_or(io::ErrorKind::InvalidData)?;
        if let Some((low, high)) = bounds(start - quiet, sent, received, Duration::from_nanos(age))
        {
            text += &format!("; {low:+}..{high:+} {point:?} ");
            if point == Full {
                let reasons: Vec<_> = FullReason::decode(count).collect();
                text += &format!("1 {reasons:?}");
            } else {
                text += &count.to_string();
            }
        }
    }
    Ok(text)
}

fn bounds(
    before: Duration,
    sent: Duration,
    received: Duration,
    age: Duration,
) -> Option<(i128, i128)> {
    if age > before + received {
        return None;
    }
    let offset = |time: Duration| time.as_nanos() as i128 - age.as_nanos() as i128;
    let ms = 1_000_000;
    Some((
        offset(sent).div_euclid(ms),
        -(-offset(received)).div_euclid(ms),
    ))
}

#[test]
fn even_the_largest_snapshot_fits_the_socket_read() {
    let rows = vec![(u64::MAX, u8::MAX, u64::MAX); LIMIT];
    let bytes = serde_json::to_vec(&(usize::MAX, rows)).unwrap();
    assert!(bytes.len() < MAX_BYTES as usize);
}

#[test]
fn delayed_snapshot_keeps_events_that_can_overlap_quiet() {
    let ms = Duration::from_millis;
    let estimate = |age| bounds(ms(3000), ms(200), ms(250), age);
    assert_eq!(estimate(ms(3250)), Some((-3050, -3000)));
    assert_eq!(estimate(ms(3250) + Duration::from_nanos(1)), None);
    assert_eq!(estimate(Duration::from_micros(200_001)), Some((-1, 50)));
}

#[test]
fn busy_and_overwritten_slots_do_not_hide_installation() {
    let history = History::new();
    for _ in 0..LIMIT {
        history.record(List, 1);
    }
    history.record(Batch, 1);
    let (lost, events) = history.snapshot();
    assert_eq!((lost, events.len()), (1, LIMIT));
    assert_eq!(events.first().unwrap().0, 1);
    let held = history.slots[1].lock().unwrap();
    history.record(List, 1);
    history.record(Installed, 1);
    drop(held);
    let (lost, events) = history.snapshot();
    assert_eq!((lost, events.len()), (4, LIMIT - 1));
    assert_eq!(events.last().unwrap().2, Installed);
    history.record(CommitReturned, 1);
    assert_eq!(history.snapshot().1.last().unwrap().2, CommitReturned);
}
