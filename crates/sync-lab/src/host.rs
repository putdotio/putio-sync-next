//! Replaces the network route and credential store of the shipped daemon.

use keyring::credential::{Credential, CredentialApi, CredentialBuilderApi, CredentialPersistence};
use reqwest::ClientBuilder;
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use std::any::Any;
use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::os::fd::AsFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime};
use std::{env, fs, io, process, thread};
use sync_daemon::{Events, Limit, Limits, Network, Schedule};

pub const ROUTE: &str = "SYNC_LAB_ROUTE";
/// The [`ROUTE`] of a live check: public DNS and certificates, as in the shipped program.
pub const LIVE: &str = "put.io";
pub const CERTIFICATE: &str = "SYNC_LAB_CERTIFICATE";
pub const SECRETS: &str = "SYNC_LAB_SECRETS";
/// The [`SECRETS`] of a check with the real credential store of a disposable machine.
pub const SYSTEM: &str = "system";
/// Files at once and milliseconds between checks, as in `4 900000`. Empty keeps downloads off.
pub const DOWNLOADS: &str = "SYNC_LAB_DOWNLOADS";
pub const TIMELINE: &str = "SYNC_LAB_TIMELINE";
/// Set to listen for messages about changes. A live check always listens, as the shipped program.
pub const EVENTS: &str = "SYNC_LAB_EVENTS";
/// Short times, so that a test sees every wait.
const QUICK: Events = Events {
    settle: Duration::from_millis(200),
    gap: Duration::from_millis(300),
    beat: Duration::from_millis(500),
    retry: Duration::from_millis(100),
};
/// Items and folders of a new folder pair, then of a synced one, as in `10 3 20 3`.
/// A fifth number limits path bytes in a synced pair. Omitted limits keep the shipped values.
pub const LIMITS: &str = "SYNC_LAB_LIMITS";
pub(crate) const SLOW: &str = "SYNC_LAB_SLOW";

/// Set when standard output is a socket that the parent holds.
pub const LEASE: &str = "SYNC_LAB_LEASE";

/// End this process as soon as its parent is gone, however the parent ended.
pub fn end_with_parent() -> io::Result<()> {
    if env::var_os(LEASE).is_none() {
        return Ok(());
    }
    let mut parent = UnixStream::from(io::stdout().as_fd().try_clone_to_owned()?);
    let timeline = env::var_os(TIMELINE).is_some();
    if timeline {
        crate::timeline::install();
    }
    thread::spawn(move || {
        if timeline {
            let _ = crate::timeline::serve(&mut parent);
        }
        let _ = io::copy(&mut parent, &mut io::sink());
        process::exit(0);
    });
    Ok(())
}

/// The address and certificate of a stand-in on loopback. `None` when none is set.
pub fn stand_in() -> io::Result<Option<(SocketAddr, Vec<u8>)>> {
    if env::var_os(ROUTE).is_none() {
        return Ok(None);
    }
    let route: SocketAddr = setting(ROUTE)?
        .to_string_lossy()
        .parse()
        .map_err(io::Error::other)?;
    if !route.ip().is_loopback() {
        return Err(io::Error::other("Route the lab to loopback."));
    }
    Ok(Some((route, fs::read(setting(CERTIFICATE)?)?)))
}

fn setting(name: &str) -> io::Result<std::ffi::OsString> {
    env::var_os(name).ok_or_else(|| io::Error::other(format!("Set {name}.")))
}

/// Send every hostname to `route` and trust only `certificate`.
pub fn client(route: SocketAddr, certificate: &[u8]) -> io::Result<ClientBuilder> {
    Ok(sync_daemon::client_for(certificate)?
        .no_proxy()
        .dns_resolver(Arc::new(Everywhere(route))))
}

/// Read the lab settings, replace the credential store and return the network route.
pub fn install() -> io::Result<Network> {
    let mut downloads = schedule(&setting(DOWNLOADS)?.to_string_lossy())?;
    let secrets = setting(SECRETS)?;
    let live = setting(ROUTE)? == LIVE;
    sync_daemon::before_open(wait_held);
    if secrets != SYSTEM {
        if !live && Path::new(&secrets).with_extension("move").exists() {
            sync_core::profile::Profile::observe_move(wait_move);
        }
        if Path::new(&secrets).with_extension("read").exists() {
            sync_daemon::before_read(wait_read);
        }
        keyring::set_default_credential_builder(Box::new(Secrets(secrets.into())));
    }
    if let Some(schedule) = &mut downloads {
        let quick = env::var_os(EVENTS).map(|_| QUICK);
        schedule.events = if live { Some(Events::SHIPPED) } else { quick };
    }
    if live {
        return Ok(Network {
            downloads,
            ..sync_daemon::client().into()
        });
    }
    let (route, certificate) = stand_in()?.ok_or(io::ErrorKind::NotFound)?;
    let client = client(route, &certificate)?;
    Ok(Network {
        client,
        window: crate::WINDOW,
        downloads,
        clock,
        limits: limits()?,
    })
}

fn limits() -> io::Result<Limits> {
    let shipped = Limits::SHIPPED;
    let Some(text) = env::var_os(LIMITS) else {
        return Ok(shipped);
    };
    let text = text.to_string_lossy();
    let numbers = text
        .split(' ')
        .map(str::parse)
        .collect::<Result<Vec<_>, _>>();
    let mut numbers = numbers.map_err(io::Error::other)?;
    if numbers.len() == 4 {
        numbers.push(shipped.synced.paths);
    }
    let [new, new_folders, synced, folders, paths] = numbers[..] else {
        return Err(io::Error::other(format!(
            "Set {LIMITS} to four or five numbers."
        )));
    };
    Ok(Limits {
        new: Limit {
            items: new,
            folders: new_folders,
            ..shipped.new
        },
        synced: Limit {
            items: synced,
            folders,
            paths,
        },
    })
}

fn passed(secrets: &Path) -> Duration {
    let text = fs::read_to_string(secrets.with_extension("clock"));
    let seconds = text.ok().and_then(|text| text.parse().ok());
    Duration::from_secs(seconds.unwrap_or_default())
}

/// Move the clock for the waits of downloads, also for a running daemon.
pub(crate) fn pass(secrets: &Path, time: Duration) -> io::Result<()> {
    let seconds = (passed(secrets) + time).as_secs();
    let staged = secrets.with_extension("clock-new");
    fs::write(&staged, seconds.to_string())?;
    fs::rename(staged, secrets.with_extension("clock"))
}

fn held(secrets: &Path) -> PathBuf {
    secrets.with_extension("held")
}

/// Hold each open of `folder` and of what is below it, after this many of them.
pub(crate) fn hold(secrets: &Path, folder: &Path, after: usize) -> io::Result<()> {
    let staged = secrets.with_extension("held-new");
    fs::write(&staged, format!("{after} {}", folder.display()))?;
    fs::rename(staged, held(secrets))
}

pub(crate) fn release(secrets: &Path) -> io::Result<()> {
    fs::remove_file(held(secrets))
}

/// A held folder opens as on macOS while it asks the user: not before the answer.
fn wait_held(path: &Path) {
    static OPENED: AtomicUsize = AtomicUsize::new(0);
    let secrets = PathBuf::from(env::var_os(SECRETS).unwrap_or_default());
    if env::var_os(SLOW).is_some_and(|folder| path.starts_with(folder)) {
        thread::sleep(Duration::from_millis(150));
    }
    let held = held(&secrets);
    let after = || {
        let text = fs::read_to_string(&held).ok()?;
        let (after, folder) = text.split_once(' ')?;
        path.starts_with(folder).then(|| after.parse().unwrap_or(0))
    };
    let Some(first) = held.exists().then(after).flatten() else {
        return;
    };
    if OPENED.fetch_add(1, Ordering::SeqCst) < first {
        return;
    }
    while after().is_some() {
        thread::sleep(Duration::from_millis(5));
    }
    OPENED.store(0, Ordering::SeqCst);
}

fn wait_move(inode: u64, event: sync_core::profile::MoveEvent) {
    use std::io::Write;
    use sync_core::profile::MoveEvent;
    let gate = PathBuf::from(setting(SECRETS).unwrap()).with_extension("move");
    let selected = fs::read_to_string(&gate).unwrap();
    let wait = |release: &str| {
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        while !gate.with_extension(release).exists() {
            assert!(std::time::Instant::now() < deadline, "move held");
            thread::sleep(Duration::from_millis(5));
        }
    };
    if let Some(goal) = selected.strip_prefix("batch ") {
        static MOVED: AtomicUsize = AtomicUsize::new(0);
        match event {
            MoveEvent::Returned => {
                MOVED.fetch_add(1, Ordering::Relaxed);
            }
            MoveEvent::Verifying if MOVED.load(Ordering::Relaxed).to_string() == goal => {
                fs::write(gate.with_extension(format!("checking-{goal}")), []).unwrap();
                wait(&format!("resume-{goal}"));
            }
            _ => (),
        }
        return;
    }
    if selected != inode.to_string() {
        return;
    }
    let marker = match event {
        MoveEvent::WaitingForReply => {
            if gate.with_extension("hold-reply").exists() {
                fs::write(gate.with_extension("draining"), []).unwrap();
            }
            return;
        }
        MoveEvent::Verifying => {
            if gate.with_extension("verify").exists() {
                fs::write(gate.with_extension("verifying"), []).unwrap();
                wait("verified");
            }
            return;
        }
        MoveEvent::BeforeCheck if gate.with_extension("precheck").exists() => b'>',
        MoveEvent::BeforeCheck => return,
        MoveEvent::BeforeRename => {
            fs::write(gate.with_extension("submitted"), []).unwrap();
            b'>'
        }
        MoveEvent::BeforeReverse => b'<',
        MoveEvent::Returned => b'.',
    };
    let mut entries = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(gate.with_extension("moving"))
        .unwrap();
    entries.write_all(&[marker]).unwrap();
    if marker == b'>' {
        wait("release");
    } else if marker == b'.' && gate.with_extension("hold-reply").exists() {
        wait("deliver");
    }
}

fn wait_read(file: &fs::File) {
    use std::os::unix::fs::MetadataExt;
    let gate = PathBuf::from(setting(SECRETS).unwrap()).with_extension("read");
    let Ok(target) = fs::read_to_string(&gate) else {
        return;
    };
    let Ok(meta) = file.metadata() else {
        return;
    };
    let identity = format!("{}:{}", meta.dev(), meta.ino());
    if target == format!("walks:{identity}") {
        // Give each pass its own release, so a restarted walk cannot pass for a resumed one.
        let passes = gate.with_extension("passes");
        let pass = fs::read_to_string(&passes).unwrap_or_default().len() + 1;
        fs::write(passes, "x".repeat(pass)).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        while gate.exists() && !gate.with_extension(format!("release-{pass}")).exists() {
            assert!(std::time::Instant::now() < deadline, "directory walk held");
            thread::sleep(Duration::from_millis(5));
        }
    } else if target.lines().any(|line| line == identity) {
        let marker = if target == identity {
            gate.with_extension("reading")
        } else {
            gate.with_extension(format!("reading-{identity}"))
        };
        fs::write(marker, b"").unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        while gate.exists() {
            assert!(std::time::Instant::now() < deadline, "recovery read held");
            thread::sleep(Duration::from_millis(5));
        }
    }
}

fn clock() -> SystemTime {
    let secrets = env::var_os(SECRETS).unwrap_or_default();
    SystemTime::now() + passed(Path::new(&secrets))
}

fn schedule(text: &str) -> io::Result<Option<Schedule>> {
    let Some((at_once, every)) = text.split_once(' ') else {
        return Ok(None);
    };
    Ok(Some(Schedule {
        at_once: at_once.parse().map_err(io::Error::other)?,
        every: Duration::from_millis(every.parse().map_err(io::Error::other)?),
        events: None,
    }))
}

/// Sends every hostname to the lab, so no request can leave the machine.
struct Everywhere(SocketAddr);

impl Resolve for Everywhere {
    fn resolve(&self, _: Name) -> Resolving {
        let addrs: Addrs = Box::new(std::iter::once(self.0));
        Box::pin(std::future::ready(Ok(addrs)))
    }
}

/// How the credential store answers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Store {
    Open,
    /// It knows the entry, but refuses to read or change it.
    Locked,
    /// It cannot even name an entry, as without its service.
    Missing,
}

impl Store {
    pub(crate) fn save(self, secrets: &Path) -> io::Result<()> {
        fs::write(secrets.with_extension("state"), format!("{self:?}"))
    }

    fn check(self, secrets: &Path) -> keyring::Result<()> {
        match fs::read_to_string(secrets.with_extension("state")) {
            Ok(state) if state == format!("{self:?}") => Err(keyring::Error::NoStorageAccess(
                "The lab store is closed.".into(),
            )),
            _ => Ok(()),
        }
    }
}

struct Secrets(PathBuf);

impl CredentialBuilderApi for Secrets {
    fn build(
        &self,
        _: Option<&str>,
        service: &str,
        user: &str,
    ) -> keyring::Result<Box<Credential>> {
        Store::Missing.check(&self.0)?;
        Ok(Box::new(Secret {
            store: self.0.clone(),
            key: format!("{service}\n{user}"),
        }))
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn persistence(&self) -> CredentialPersistence {
        CredentialPersistence::UntilDelete
    }
}

struct Secret {
    store: PathBuf,
    key: String,
}

fn failure(error: impl std::error::Error + Send + Sync + 'static) -> keyring::Error {
    keyring::Error::PlatformFailure(Box::new(error))
}

fn read(store: &Path) -> keyring::Result<BTreeMap<String, Vec<u8>>> {
    Store::Locked.check(store)?;
    match fs::read(store) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(failure),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(error) => Err(failure(error)),
    }
}

impl Secret {
    fn write(&self, secrets: &BTreeMap<String, Vec<u8>>) -> keyring::Result<()> {
        let staged = self.store.with_extension("new");
        fs::write(&staged, serde_json::to_vec(secrets).map_err(failure)?).map_err(failure)?;
        fs::rename(staged, &self.store).map_err(failure)
    }
}

impl CredentialApi for Secret {
    fn set_secret(&self, secret: &[u8]) -> keyring::Result<()> {
        let mut secrets = read(&self.store)?;
        secrets.insert(self.key.clone(), secret.to_vec());
        self.write(&secrets)
    }

    fn get_secret(&self) -> keyring::Result<Vec<u8>> {
        read(&self.store)?
            .remove(&self.key)
            .ok_or(keyring::Error::NoEntry)
    }

    fn delete_credential(&self) -> keyring::Result<()> {
        let mut secrets = read(&self.store)?;
        secrets.remove(&self.key).ok_or(keyring::Error::NoEntry)?;
        self.write(&secrets)
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}
