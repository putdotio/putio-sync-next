//! Messages hold affected downloads until a listing confirms what changed.

use super::transport::Https;
use crate::timeline::{FullReason, Point};
use base64::{Engine, engine::general_purpose::STANDARD};
use futures_util::{SinkExt, StreamExt};
use putio_sdk::AccessToken;
use reqwest::{StatusCode, Upgraded, header};
use sha1::{Digest, Sha1};
use std::collections::BTreeSet;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant as Time};
use tokio::time::{Instant, sleep, sleep_until, timeout, timeout_at};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::protocol::{Role, WebSocketConfig};
use tokio_tungstenite::tungstenite::{Bytes, Error, Message};

const ADDRESS: &str = "https://socket.put.io/socket/sockjs/websocket";
/// RFC 6455 defines it for the answer to a handshake.
const ACCEPT: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
const REFUSED: u16 = 4001;
const LARGEST: usize = 256 * 1024;
/// The most messages to read, and the most items to remember, in one [`Events::settle`].
const MANY: usize = 1000;
const MAX_GAP_FACTOR: u32 = 12;
const HANDSHAKE: Duration = Duration::from_secs(15);
/// The longest wait before a connection when the last one failed to open.
const LONGEST: Duration = Duration::from_secs(60);
/// The same after one that opened, because each of those causes a check.
const LONGEST_OPENED: Duration = Duration::from_secs(900);

/// How to listen for changes on put.io.
#[derive(Clone, Copy, Debug)]
pub struct Events {
    /// Collect messages for this long before a check.
    pub settle: Duration,
    /// The shortest time between two checks of a folder pair. It grows while messages keep coming.
    pub gap: Duration,
    /// Ask whether put.io is still there after this much silence.
    pub beat: Duration,
    /// The first wait before a new connection.
    pub retry: Duration,
}

impl Events {
    /// What the shipped program uses.
    pub const SHIPPED: Self = Self {
        settle: Duration::from_secs(3),
        gap: Duration::from_secs(5),
        beat: Duration::from_secs(30),
        retry: Duration::from_secs(2),
    };
}

/// What the messages named.
#[derive(Debug, Default, PartialEq, Eq)]
pub(in crate::service) struct Found {
    /// Check every folder pair.
    pub everything: bool,
    pub reasons: u64,
    /// Items and, if known, their folders.
    pub items: BTreeSet<(u64, Option<u64>)>,
}

impl Found {
    pub fn names_parent(&self, id: u64) -> bool {
        self.items
            .range((id, Some(0))..=(id, Some(u64::MAX)))
            .next()
            .is_some()
    }

    pub fn is_empty(&self) -> bool {
        !self.everything && self.items.is_empty()
    }

    pub fn add(&mut self, other: Self) {
        self.reasons |= other.reasons;
        self.everything |= other.everything;
        self.items.extend(other.items);
        if self.items.len() > MANY {
            self.reasons |= FullReason::Overflow.bit();
            self.everything = true;
        }
        if self.everything {
            self.items.clear();
        }
    }

    /// `None` when the message is not about files. A file message without the usual fields can mean
    /// any folder.
    fn read(text: &str) -> Option<Self> {
        let message: serde_json::Value = serde_json::from_str(text).ok()?;
        let kind = message["type"].as_str()?;
        if !kind.starts_with("file_") {
            return None;
        }
        let field = |name: &str| message["value"][name].as_u64();
        let (id, parent) = (field("id"), field("parent_id"));
        // The ID finds an item that keeps its folder or leaves it. Others need the new folder.
        let stays = matches!(kind, "file_update" | "file_delete");
        let mut found = Self::default();
        let known = stays || matches!(kind, "file_create" | "file_move");
        let invalid = |name| message["value"].get(name).is_some() && field(name).is_none();
        let valid = known
            && (stays || parent.is_some())
            && !invalid("parent_id")
            && !invalid("old_parent_id");
        match id {
            Some(id) if valid => {
                found.items.insert((id, parent));
                if let Some(old) = field("old_parent_id") {
                    found.items.insert((id, Some(old)));
                }
            }
            _ => {
                found.everything = true;
                found.reasons = FullReason::Broad.bit();
            }
        }
        Some(found)
    }
}

/// Carries what was found to the main loop, which can be busy for minutes.
#[derive(Clone, Default)]
pub(in crate::service) struct Hints(Arc<Mutex<Pending>>);

#[derive(Default)]
struct Pending {
    /// Blocks publication immediately. Only a finished batch wakes the scheduler.
    collecting: Found,
    found: Found,
    waker: Option<Waker>,
    connected: Option<bool>,
    opened: bool,
    changed: bool,
}

impl Hints {
    fn lock(&self) -> MutexGuard<'_, Pending> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn disconnected(&self) -> bool {
        self.lock().connected == Some(false)
    }

    pub fn connected(&self) -> bool {
        self.lock().connected == Some(true)
    }

    fn connection(&self, connected: bool) {
        let mut held = self.lock();
        if held.connected.replace(connected) != Some(connected) {
            held.changed = true;
            if let Some(waker) = held.waker.take() {
                waker.wake();
            }
        }
    }

    fn opening(&self) {
        let mut held = self.lock();
        let reason = if held.opened {
            FullReason::Reconnected
        } else {
            FullReason::Connected
        };
        held.opened = true;
        held.collecting = Found {
            everything: true,
            reasons: reason.bit(),
            ..Found::default()
        };
    }

    pub fn affects(&self, affected: impl Fn(u64) -> bool) -> bool {
        let held = self.lock();
        [&held.collecting, &held.found]
            .into_iter()
            .any(|batch| batch.everything || batch.items.iter().any(|&(id, _)| affected(id)))
    }

    fn flush(&self) {
        let mut held = self.lock();
        let found = std::mem::take(&mut held.collecting);
        let point = if found.everything {
            Point::BroadBatch
        } else {
            Point::Batch
        };
        point.record(found.items.len() as u64);
        held.found.add(found);
        if let Some(waker) = held.waker.take() {
            waker.wake();
        }
    }

    #[cfg(test)]
    pub(in crate::service) fn post_batch(&self, messages: &[&str]) {
        for message in messages {
            self.lock().collecting.add(Found::read(message).unwrap());
        }
        let old = messages
            .iter()
            .filter(|m| m.contains("\"old_parent_id\""))
            .count();
        assert_eq!(self.lock().collecting.items.len(), messages.len() + old);
        self.flush();
    }

    #[cfg(test)]
    pub(super) fn post(&self, found: Found) {
        self.lock().collecting.add(found);
        self.flush();
    }

    pub fn take(&self) -> Found {
        let mut held = self.lock();
        held.changed = false;
        std::mem::take(&mut held.found)
    }

    pub fn poll(&self, cx: &mut Context<'_>) -> Poll<()> {
        let mut held = self.lock();
        if !held.changed && held.found.is_empty() {
            held.waker = Some(cx.waker().clone());
            return Poll::Pending;
        }
        Poll::Ready(())
    }
}

/// Whether messages ask for a check of one folder pair, and when it may start.
pub(in crate::service) struct Hint {
    /// An empty set is idle. `None` requires a complete check.
    pub parents: Option<BTreeSet<u64>>,
    /// File IDs a targeted listing must confirm before it can replace a full check.
    pub confirm: BTreeSet<u64>,
    /// Observations only. Keep all causes until a successful check consumes them.
    pub reasons: u64,
    /// A full listing can still have a precise set of affected IDs.
    files: BTreeSet<u64>,
    all: bool,
    calm: Time,
    /// The gap starts small again after this much time without a check for messages.
    forget: Time,
    streak: u32,
}

impl Hint {
    pub fn new(now: Time) -> Self {
        Self {
            parents: Some(BTreeSet::new()),
            confirm: BTreeSet::new(),
            reasons: 0,
            files: BTreeSet::new(),
            all: false,
            calm: now,
            forget: now,
            streak: 0,
        }
    }

    pub fn affects(&self, affected: impl Fn(u64) -> bool) -> bool {
        self.all || self.files.iter().copied().any(affected)
    }

    pub fn note_files(&mut self, now: Time, parents: Option<BTreeSet<u64>>, files: BTreeSet<u64>) {
        self.files.extend(files);
        if self.files.len() > MANY {
            self.reasons |= FullReason::Overflow.bit();
            self.all = true;
        }
        self.schedule(now, parents);
    }

    pub fn note(&mut self, now: Time, parents: Option<BTreeSet<u64>>) {
        self.all |= parents.is_none();
        self.schedule(now, parents);
    }

    fn schedule(&mut self, now: Time, parents: Option<BTreeSet<u64>>) {
        if self.at().is_none() && now >= self.forget {
            self.streak = 0;
        }
        if let (Some(pending), Some(parents)) = (&mut self.parents, parents) {
            pending.extend(parents);
            if pending.len() <= MANY && !self.all {
                return;
            }
            self.reasons |= FullReason::Overflow.bit();
            self.all = true;
        }
        self.parents = None;
        self.confirm.clear();
        if self.all {
            self.files.clear();
        }
    }

    pub fn at(&self) -> Option<Time> {
        (!self.parents.as_ref().is_some_and(BTreeSet::is_empty)).then_some(self.calm)
    }

    /// A check that took this long has ended. Large folders wait longer for the next one, so that
    /// messages without end leave time for downloads and requests for other apps.
    pub fn checked(&mut self, now: Time, took: Duration, gap: Duration) {
        if self.at().is_some() {
            self.parents = Some(BTreeSet::new());
            self.confirm.clear();
            self.reasons = 0;
            self.files.clear();
            self.all = false;
            let longer = gap * (1 << self.streak.min(4)).min(MAX_GAP_FACTOR);
            self.calm = now + longer.max(took * 10);
            self.forget = self.calm + gap * (2 * MAX_GAP_FACTOR);
            self.streak += 1;
        }
    }
}

/// The running connection. It ends with this value.
pub(super) struct Listener {
    task: tokio::task::JoinHandle<()>,
    pub hints: Hints,
}

impl Drop for Listener {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Listener {
    pub(super) fn start(
        transport: &Https,
        token: AccessToken,
        events: Events,
        runtime: &tokio::runtime::Runtime,
    ) -> Self {
        let client = transport.client();
        // An aborted task can still post to its own queue.
        let hints = Hints::default();
        let task = runtime.spawn(listen(client, token, events, hints.clone()));
        Self { task, hints }
    }
}

/// Why a connection ended.
struct End {
    why: &'static str,
    /// The shortest wait that put.io asks for.
    wait: Duration,
}

impl From<&'static str> for End {
    fn from(why: &'static str) -> Self {
        Self {
            why,
            wait: Duration::ZERO,
        }
    }
}

async fn listen(client: reqwest::Client, token: AccessToken, events: Events, hints: Hints) {
    // Connections in a row that did not open, and that opened but ended early.
    let (mut closed, mut dropped, mut told) = (0_u32, 0_u32, false);
    loop {
        let opened = timeout(HANDSHAKE, open(&client, &token)).await;
        let opened = opened.unwrap_or_else(|_| Err("put.io does not answer.".into()));
        let (end, failures, longest) = match opened {
            Err(end) => {
                closed += 1;
                (end, closed, LONGEST)
            }
            Ok(mut socket) => {
                hints.connection(true);
                let start = Instant::now();
                let (end, heard) = follow(&mut socket, events, &hints).await;
                if heard - start >= events.beat {
                    (dropped, told) = (0, false);
                }
                closed = 0;
                dropped += 1;
                (end, dropped, LONGEST_OPENED)
            }
        };
        hints.connection(false);
        if !std::mem::replace(&mut told, true) {
            eprintln!(
                "No messages about changes on put.io: {} Sync connects again and still checks on its schedule.",
                end.why
            );
        }
        let wait = events.retry * (1 << (failures - 1).min(16));
        sleep(spread(wait.min(longest)).max(end.wait)).await;
    }
}

/// Between half and all of this wait, so that not every Sync comes back at once.
fn spread(wait: Duration) -> Duration {
    let mut byte = [0];
    let _ = getrandom::fill(&mut byte);
    wait.mul_f64(0.5 + f64::from(byte[0]) / 510.0)
}

async fn open(
    client: &reqwest::Client,
    token: &AccessToken,
) -> Result<WebSocketStream<Upgraded>, End> {
    let failed = |_| End::from("No connection.");
    let mut key = [0; 16];
    getrandom::fill(&mut key).map_err(|_| End::from("No random numbers."))?;
    let key = STANDARD.encode(key);
    let request = client
        .get(ADDRESS)
        .header(header::CONNECTION, "Upgrade")
        .header(header::UPGRADE, "websocket")
        .header(header::SEC_WEBSOCKET_VERSION, "13")
        .header(header::SEC_WEBSOCKET_KEY, &key);
    let reply = request.send().await.map_err(failed)?;
    let text = |name| reply.headers().get(name)?.to_str().ok();
    let accept = STANDARD.encode(Sha1::digest(key + ACCEPT));
    if reply.status() != StatusCode::SWITCHING_PROTOCOLS
        || text(header::SEC_WEBSOCKET_ACCEPT) != Some(&accept)
    {
        let wait = text(header::RETRY_AFTER).and_then(|wait| wait.parse().ok());
        return Err(End {
            why: "put.io refused the connection.",
            wait: Duration::from_secs(wait.unwrap_or(0)).min(LONGEST_OPENED),
        });
    }
    let stream = reply.upgrade().await.map_err(failed)?;
    let config = WebSocketConfig::default()
        .read_buffer_size(8 * 1024)
        .write_buffer_size(0)
        .max_write_buffer_size(64 * 1024)
        .max_message_size(Some(LARGEST))
        .max_frame_size(Some(LARGEST));
    let mut socket = WebSocketStream::from_raw_socket(stream, Role::Client, Some(config)).await;
    let token = Message::text(token.expose());
    let sent = socket.send(token).await;
    sent.map_err(|_| End::from("The connection closed."))?;
    Ok(socket)
}

/// Post what the messages name until the connection ends. Also return when put.io was last heard.
async fn follow(
    socket: &mut WebSocketStream<impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin>,
    events: Events,
    hints: &Hints,
) -> (End, Instant) {
    let mut heard = Instant::now();
    // Messages from the time without a connection are lost.
    hints.opening();
    let (mut due, mut count, mut asked) = (heard + events.settle, 0, false);
    let mut batching = true;
    let end = loop {
        let now = Instant::now();
        if due <= now {
            if batching {
                hints.flush();
                batching = false;
            }
            (due, count) = (now + events.settle, 0);
        }
        let silent = heard + events.beat * (1 + u32::from(asked));
        if silent <= now {
            let ping = socket.send(Message::Ping(Bytes::new()));
            if asked || !matches!(timeout(events.beat, ping).await, Ok(Ok(()))) {
                break "put.io does not answer.".into();
            }
            asked = true;
            continue;
        }
        if count >= MANY {
            sleep_until(due).await;
            continue;
        }
        let until = if !batching { silent } else { due.min(silent) };
        let Ok(message) = timeout_at(until, socket.next()).await else {
            continue;
        };
        if matches!(message, Some(Ok(_))) {
            (heard, asked) = (Instant::now(), false);
        }
        count += 1;
        match message {
            Some(Ok(Message::Text(text))) => {
                if let Some(named) = Found::read(&text) {
                    hints.lock().collecting.add(named);
                    if !batching {
                        Point::Collecting.record(1);
                        due = heard + events.settle;
                        batching = true;
                    }
                }
            }
            Some(Ok(Message::Close(Some(frame)))) if u16::from(frame.code) == REFUSED => {
                break End {
                    why: "put.io refused the sign-in.",
                    wait: LONGEST_OPENED,
                };
            }
            Some(Ok(_)) => (),
            Some(Err(Error::Capacity(_))) => break "A message is too large.".into(),
            Some(Err(_)) | None => break "The connection closed.".into(),
        }
    };
    if batching {
        // A check also tells whether put.io still accepts the sign-in.
        hints.flush();
    }
    (end, heard)
}

#[cfg(test)]
pub(super) fn before_batch(
    hints: &Hints,
    id: u64,
) -> (
    tokio::runtime::Runtime,
    WebSocketStream<tokio::io::DuplexStream>,
) {
    let clock = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .start_paused(true)
        .build()
        .unwrap();
    let server = clock.block_on(async {
        let (client, server) = tokio::io::duplex(4096);
        let mut client = WebSocketStream::from_raw_socket(client, Role::Client, None).await;
        let mut server = WebSocketStream::from_raw_socket(server, Role::Server, None).await;
        let queue = hints.clone();
        tokio::spawn(async move { follow(&mut client, Events::SHIPPED, &queue).await });
        timeout(HANDSHAKE, std::future::poll_fn(|cx| hints.poll(cx)))
            .await
            .unwrap();
        assert!(hints.take().everything);
        let now = Instant::now();
        let text = format!(r#"{{"type":"file_move","value":{{"id":{id},"parent_id":99}}}}"#);
        server.send(Message::text(text)).await.unwrap();
        server.send(Message::Ping(Bytes::new())).await.unwrap();
        let pong = timeout(Events::SHIPPED.settle, server.next())
            .await
            .unwrap();
        assert!(matches!(pong, Some(Ok(Message::Pong(_)))));
        assert!(now.elapsed() < Events::SHIPPED.settle);
        assert!(
            hints
                .poll(&mut Context::from_waker(Waker::noop()))
                .is_pending()
        );
        server
    });
    (clock, server)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unread_batch_and_the_next_move_both_hold_publication() {
        let hints = Hints::default();
        let (clock, _server) = before_batch(&hints, 10);
        assert!(hints.affects(|id| id == 10));
        assert!(!hints.affects(|id| id == 11));
        clock.block_on(async {
            timeout(HANDSHAKE, std::future::poll_fn(|cx| hints.poll(cx)))
                .await
                .unwrap();
        });
        let second = Found::read(r#"{"type":"file_update","value":{"id":11}}"#).unwrap();
        hints.lock().collecting.add(second);
        assert!(hints.affects(|id| id == 10));
        assert!(hints.affects(|id| id == 11));
        assert_eq!(hints.take().items, [(10, Some(99))].into());
        assert!(!hints.affects(|id| id == 10));
        assert!(hints.affects(|id| id == 11));
        assert!(
            hints
                .poll(&mut Context::from_waker(Waker::noop()))
                .is_pending()
        );
    }

    #[tokio::test(start_paused = true)]
    async fn messages_wait_for_the_scheduler_retry_without_losing_items() -> std::io::Result<()> {
        use crate::service::{
            Inbox,
            downloads::{Backoff, Downloads, Schedule},
            event,
        };
        use sync_core::profile::Profile;

        let dir = tempfile::tempdir()?;
        let mut profile = Profile::open(dir.path())?;
        let inbox = Inbox::new(tokio::net::UnixListener::bind(
            dir.path().join("test.sock"),
        )?);
        let mut downloads = Downloads::new(Some(Schedule::SHIPPED));
        let hints = Hints::default();
        let mut failed = Backoff {
            failures: 6,
            ..Default::default()
        };
        let delay = failed.after(Err(std::io::Error::other("database is locked")));
        {
            let mut next = std::pin::pin!(event(
                &inbox,
                &mut downloads,
                &mut profile,
                delay,
                &failed,
                Some(&hints)
            ));
            let mut poll = || next.as_mut().poll(&mut Context::from_waker(Waker::noop()));
            assert!(poll().is_pending());
            for id in 1..=10 {
                tokio::time::advance(Duration::from_secs(3)).await;
                hints.post(Found {
                    items: [(id, None)].into(),
                    ..Default::default()
                });
                assert!(poll().is_pending());
            }
            tokio::time::advance(Duration::from_secs(31)).await;
            assert!(poll().is_ready());
        }
        assert!(
            hints
                .poll(&mut Context::from_waker(Waker::noop()))
                .is_ready()
        );
        assert_eq!(hints.take().items, (1..=10).map(|id| (id, None)).collect());
        Ok(())
    }

    #[test]
    fn disconnects_wake_once_even_before_the_loop_starts_waiting() {
        use std::sync::atomic::{AtomicBool, Ordering};
        #[derive(Default)]
        struct Waiting(AtomicBool);
        impl std::task::Wake for Waiting {
            fn wake(self: Arc<Self>) {
                self.0.store(true, Ordering::Relaxed);
            }
        }
        let waiting = Arc::new(Waiting::default());
        let waker = Waker::from(waiting.clone());
        let hints = Hints::default();
        let poll = || hints.poll(&mut Context::from_waker(&waker));
        assert!(!hints.connected() && !hints.disconnected());
        hints.connection(true);
        assert!(hints.take().is_empty());
        hints.connection(false);
        assert!(poll().is_ready());
        assert!(hints.take().is_empty());
        assert!(hints.disconnected());
        hints.connection(false);
        assert!(poll().is_pending());
        hints.connection(true);
        assert!(poll().is_ready());
        assert!(hints.take().is_empty());
        assert!(poll().is_pending());
        waiting.0.store(false, Ordering::Relaxed);
        hints.connection(false);
        assert!(waiting.0.load(Ordering::Relaxed));
        assert!(poll().is_ready());
        assert!(hints.take().is_empty());
        assert!(poll().is_pending());
    }

    #[test]
    fn only_named_files_wait_unless_the_set_overflows_or_a_full_check_is_needed() {
        let now = Time::now();
        let mut hint = Hint::new(now);
        let named = |id| move |item| item == id;
        hint.note_files(now, Some([1].into()), [2].into());
        hint.note_files(now, None, [3].into());
        assert!(hint.affects(named(2)) && hint.affects(named(3)) && !hint.affects(named(4)));
        hint.checked(now, Duration::ZERO, Duration::from_secs(1));
        assert!(!hint.affects(named(2)));
        hint.note_files(now, Some([1].into()), (0..MANY as u64).collect());
        assert!(!hint.affects(named(u64::MAX)));
        hint.note_files(now, Some([1].into()), [MANY as u64].into());
        assert!(hint.affects(named(u64::MAX)));
        hint.checked(now, Duration::ZERO, Duration::from_secs(1));
        hint.note(now, None);
        assert!(hint.affects(named(4)));
    }

    #[test]
    fn pending_parents_accumulate_until_a_complete_check_is_needed() {
        let now = Time::now();
        let mut hint = Hint::new(now);
        hint.note(now, Some([1, 2].into()));
        hint.note(now, Some([2, 3].into()));
        assert_eq!(hint.parents, Some([1, 2, 3].into()));
        hint.note(now, None);
        hint.note(now, Some([4].into()));
        assert_eq!(hint.parents, None);
        hint.checked(now, Duration::ZERO, Duration::from_secs(1));
        assert_eq!(hint.at(), None);
        hint.note(now, Some([5].into()));
        assert_eq!(hint.parents, Some([5].into()));
    }

    #[test]
    fn a_message_names_an_item_or_everything_or_nothing() {
        let everything = || Found {
            everything: true,
            reasons: FullReason::Broad.bit(),
            ..Found::default()
        };
        let named = |id, parent| Found {
            everything: false,
            reasons: 0,
            items: [(id, parent)].into(),
        };
        for (text, found) in [
            (
                r#"{"type":"file_create","value":{"id":5,"parent_id":3}}"#,
                Some(named(5, Some(3))),
            ),
            (
                r#"{"type":"file_move","value":{"id":5,"parent_id":3}}"#,
                Some(named(5, Some(3))),
            ),
            (
                r#"{"type":"file_update","value":{"id":5}}"#,
                Some(named(5, None)),
            ),
            (
                r#"{"type":"file_delete","value":{"id":5,"parent_id":3}}"#,
                Some(named(5, Some(3))),
            ),
            (
                r#"{"type":"file_create","value":{"id":5}}"#,
                Some(everything()),
            ),
            (
                r#"{"type":"file_move","value":{"id":5,"parent_id":null}}"#,
                Some(everything()),
            ),
            (
                r#"{"type":"file_other","value":{"id":5}}"#,
                Some(everything()),
            ),
            (
                r#"{"type":"file_delete","value":{"id":"5"}}"#,
                Some(everything()),
            ),
            (r#"{"type":"file_update","value":[-5]}"#, Some(everything())),
            (r#"{"type":"file_update"}"#, Some(everything())),
            (r#"{"type":"transfer_update","value":{"id":5}}"#, None),
            (r#"{"type":7}"#, None),
            ("[]", None),
            ("file_update", None),
        ] {
            assert_eq!(Found::read(text), found, "{text}");
        }
    }

    #[test]
    fn opening_and_broad_messages_keep_both_reasons() {
        let hints = Hints::default();
        let broad = || Found::read(r#"{"type":"file_other"}"#).unwrap();
        hints.opening();
        hints.post(broad());
        let first = hints.take();
        assert!(first.everything);
        assert_eq!(
            first.reasons,
            FullReason::Connected.bit() | FullReason::Broad.bit()
        );
        hints.post(broad());
        hints.opening();
        hints.flush();
        let next = hints.take();
        assert!(next.everything);
        assert_eq!(
            next.reasons,
            FullReason::Reconnected.bit() | FullReason::Broad.bit()
        );
    }

    #[test]
    fn many_items_become_everything() {
        let mut found = Found::default();
        for id in 0..=MANY as u64 {
            assert!(!found.everything);
            found.add(Found {
                everything: false,
                reasons: 0,
                items: [(id, None)].into(),
            });
        }
        assert!(found.everything && found.items.is_empty());
        assert_eq!(found.reasons, FullReason::Overflow.bit());
    }

    #[test]
    fn checks_get_rare_while_messages_keep_coming() {
        let (start, second) = (Time::now(), Duration::from_secs(1));
        let (mut hint, mut now, mut gaps) = (Hint::new(start), start, Vec::new());
        assert_eq!(hint.at(), None);
        for _ in 0..7 {
            hint.note(now, None);
            let at = hint.at().expect("a check");
            now = now.max(at);
            hint.checked(now, second / 10, 5 * second);
            assert_eq!(hint.at(), None);
            gaps.push((hint.calm - now).as_secs());
        }
        assert_eq!(gaps, [5, 10, 20, 40, 60, 60, 60]);
        // Slow messages keep the gap, but the next check starts at once.
        now += 90 * second;
        hint.note(now, None);
        assert!(hint.at().is_some_and(|at| at <= now));
        hint.checked(now, second / 10, 5 * second);
        assert_eq!(hint.calm - now, 60 * second);
        let reset = 180 * second;
        for (quiet, gap) in [(reset - Duration::from_nanos(1), 60), (reset, 5)] {
            now += quiet;
            hint.note(now, None);
            hint.checked(now, second / 10, Events::SHIPPED.gap);
            assert_eq!(hint.calm - now, gap * second, "after {quiet:?} quiet");
        }
        hint.note(now, None);
        hint.checked(now, 240 * second, 5 * second);
        assert_eq!(hint.calm - now, 2400 * second);
    }
}
