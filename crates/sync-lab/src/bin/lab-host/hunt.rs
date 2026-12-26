//! Generated edits, faults and restarts against the shipped daemon, driven by Tear.

use crate::expected::{Folders, MARKER, NAMES, Plan, Seen, Tree, key};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};
use std::{fs, io};
use sync_client::{Action, Command, Mode, PlanItem, Preview};
use sync_lab::{ACCOUNT, Daemon, Fault, Item, Lab, Library};
use tear_host::{
    Choice, CoverRequirement, Failure, Host, HostCtx, Hosts, Sent, Test, TestInfo, World,
    expect_eq, g, serve_tests,
};

const PAIR: &str = "films";
const HIDDEN: &str = "listing-hides-an-item";
const UNMARKED: [&str; 1] = ["Restore the original"];
const DAMAGED: &str = "has a damaged .putio-sync-root file";
const NESTED: &str = "Move the nested Sync folder";
const EXPIRED: &str = "Preview expired.";

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
enum Break {
    LostReply,
    CutReply,
    Unavailable,
    ShortListing,
}

impl Break {
    fn fault(self) -> Fault {
        match self {
            Self::LostReply => Fault::LostReply,
            Self::CutReply => Fault::CutReply,
            Self::Unavailable => Fault::Unavailable,
            Self::ShortListing => Fault::ShortListing,
        }
    }

    fn message(self) -> &'static str {
        match self {
            Self::LostReply | Self::CutReply => "The connection to put.io failed.",
            Self::Unavailable => "put.io is unavailable (HTTP 503).",
            Self::ShortListing => "put.io sent an incomplete or unexpected reply.",
        }
    }
}

/// Break one request, counted from the start of the call.
type Plant = Option<(usize, Break)>;

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
enum Marker {
    Original,
    /// A valid marker from another folder, as on a replacement drive.
    Foreign,
    Garbage,
    Missing,
}

/// What changes after a preview, before it is applied.
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
enum Between {
    Nothing,
    LocalFile,
    RemoteFile,
    ForeignMarker,
    /// Keeps the number of items.
    RemoteRename,
}

/// Items are picked by position, so a shrunk run still names something real.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[rustfmt::skip]
enum Step {
    AddFile { parent: usize, name: usize, size: u64 },
    AddFolder { parent: usize, name: usize },
    Rename { item: usize, name: usize },
    Move { item: usize, parent: usize },
    Remove { item: usize },
    WriteLocal { parent: usize, name: usize },
    /// Save a put.io file in its place, with one byte changed or none.
    CopyLocal { item: usize, changed: bool },
    MakeLocalFolder { parent: usize, name: usize },
    RemoveLocal { item: usize },
    SetMarker { to: Marker },
    NestMarker { folder: usize },
    PreviewMode { two_way: bool, fault: Plant },
    ApplyMode { two_way: bool, between: Between, fault: Plant },
    Kill,
    Plan { fault: Plant },
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
enum Reply {
    Done,
    /// The step had nothing to act on.
    Skipped,
    /// The daemon refused because of a fault, an old preview, or a marker here or in a subfolder.
    Refused {
        fault: bool,
        marker: bool,
        expired: bool,
    },
    Planned {
        uploads: usize,
        conflicts: usize,
        matched: usize,
    },
}

type Contents = BTreeMap<u64, Vec<u8>>;

struct App {
    lab: Lab,
    daemon: Option<Daemon>,
    remote: u64,
    local: PathBuf,
    marker: Vec<u8>,
    tree: Tree,
    config: String,
    two_way: bool,
    writes: usize,
}

fn broken(step: &str) -> impl Fn(io::Error) -> Failure {
    move |error| Failure::assert(step, error.to_string())
}

/// Commands run in order, so an answer means the check at startup has ended.
fn settle(daemon: &Daemon) -> io::Result<()> {
    daemon.call(Command::Folders).map(drop)
}

fn walk(root: &Path) -> io::Result<Tree> {
    let (mut found, mut pending) = (Tree::new(), vec![root.to_owned()]);
    while let Some(folder) = pending.pop() {
        for entry in fs::read_dir(folder)? {
            let path = entry?.path();
            let bytes = if fs::symlink_metadata(&path)?.is_dir() {
                pending.push(path.clone());
                None
            } else {
                Some(fs::read(&path)?)
            };
            let name = path.strip_prefix(root).map_err(io::Error::other)?;
            found.insert(name.to_owned(), bytes);
        }
    }
    Ok(found)
}

impl App {
    fn open(bug: Option<&str>) -> io::Result<Self> {
        let mut library = Library::new(218);
        let remote = library.folder(0, "Films");
        library.file(remote, "first.mkv", 3);
        library.file(0, "Outside.mkv", 5);
        let program = std::env::current_exe()?.with_file_name("lab-daemon");
        let lab = Lab::new(program, library)?;
        let local = lab.local(PAIR)?;
        let daemon = lab.headless(&lab.cloud.token())?;
        daemon.pair(PAIR, &local, remote)?;
        lab.cloud.set_page(2);
        lab.cloud.hide_last_item(bug == Some(HIDDEN));
        Ok(Self {
            config: fs::read_to_string(lab.profile().join("config.toml"))?,
            marker: fs::read(local.join(MARKER))?,
            tree: walk(&local)?,
            daemon: Some(daemon),
            two_way: false,
            writes: 0,
            lab,
            remote,
            local,
        })
    }

    fn daemon(&self) -> Result<&Daemon, Failure> {
        let daemon = self.daemon.as_ref();
        daemon.ok_or_else(|| Failure::assert("daemon-runs", "The daemon is not running."))
    }

    /// Whether the folder still carries the marker written when it was paired.
    fn marked(&self) -> bool {
        self.tree.get(Path::new(MARKER)) == Some(&Some(self.marker.clone()))
    }

    fn foreign(&self) -> Vec<u8> {
        let mut marker = self.marker.clone();
        marker[0] = if marker[0] == b'0' { b'1' } else { b'0' };
        marker
    }

    /// Everything in the put.io folder, with the bytes of each file.
    fn remote(&self) -> Result<(Vec<Item>, Contents), Failure> {
        let found = self.lab.cloud.library(|library| {
            let items = library.items(self.remote);
            let files = items.iter().filter(|item| !item.folder);
            let bytes = files
                .map(|item| Ok((item.id, library.bytes(item.id)?)))
                .collect::<io::Result<_>>()?;
            Ok((items, bytes))
        });
        found.map_err(broken("lab-reads-put-io"))
    }

    fn copy(&mut self, item: usize, changed: bool) -> Result<Reply, Failure> {
        let (items, files) = self.remote()?;
        let Some((id, bytes)) = files.iter().nth(item % files.len().max(1)) else {
            return Ok(Reply::Skipped);
        };
        let mut path = PathBuf::new();
        let mut at = *id;
        while let Some(item) = items.iter().find(|item| item.id == at) {
            path = if path.as_os_str().is_empty() {
                PathBuf::from(&item.name)
            } else {
                Path::new(&item.name).join(path)
            };
            at = item.parent;
        }
        let path = self.local.join(path);
        let vacant = path.parent().is_some_and(Path::is_dir) && !path.is_dir();
        if !vacant || path == self.local.join(MARKER) {
            return Ok(Reply::Skipped);
        }
        let mut bytes = bytes.clone();
        if let Some(byte) = bytes.first_mut().filter(|_| changed) {
            *byte ^= 1;
        }
        let write = || -> io::Result<Tree> {
            fs::write(path, bytes)?;
            walk(&self.local)
        };
        self.tree = write().map_err(broken("local-edit"))?;
        Ok(Reply::Done)
    }

    fn edit(&mut self, step: &Step) -> io::Result<Reply> {
        let films = self.remote;
        self.lab.cloud.library(|library| {
            let items = library.items(films);
            let folders: Vec<_> = std::iter::once(films)
                .chain(items.iter().filter(|item| item.folder).map(|item| item.id))
                .collect();
            let folder = |at: usize| folders[at % folders.len()];
            let item = |at: usize| items.get(at % items.len().max(1)).map(|item| item.id);
            match *step {
                Step::AddFile { parent, name, size } => {
                    library.file(folder(parent), NAMES[name].0, size);
                }
                Step::AddFolder { parent, name } => {
                    library.folder(folder(parent), NAMES[name].0);
                }
                Step::Rename { item: at, name } => match item(at) {
                    Some(id) => library.rename(id, NAMES[name].0)?,
                    None => return Ok(Reply::Skipped),
                },
                Step::Move { item: at, parent } => {
                    let parent = folder(parent);
                    let inside = |id| library.items(id).iter().any(|item| item.id == parent);
                    match item(at) {
                        Some(id) if id != parent && !inside(id) => library.move_to(id, parent)?,
                        _ => return Ok(Reply::Skipped),
                    }
                }
                Step::Remove { item: at } => match item(at) {
                    Some(id) => library.remove(id)?,
                    None => return Ok(Reply::Skipped),
                },
                _ => return Ok(Reply::Skipped),
            }
            Ok(Reply::Done)
        })
    }

    fn edit_local(&mut self, step: &Step) -> io::Result<Reply> {
        let marker = self.local.join(MARKER);
        let target = |parent: usize, name: usize| {
            let folders: Vec<_> = std::iter::once(Path::new(""))
                .chain(
                    self.tree
                        .iter()
                        .filter_map(|(path, bytes)| bytes.is_none().then_some(path.as_path())),
                )
                .collect();
            let folder = folders[parent % folders.len()];
            self.local.join(folder).join(NAMES[name].0)
        };
        match *step {
            Step::WriteLocal { parent, name } => {
                let path = target(parent, name);
                if path == marker || path.is_dir() {
                    return Ok(Reply::Skipped);
                }
                self.writes += 1;
                fs::write(path, format!("local {}", self.writes))?;
            }
            Step::MakeLocalFolder { parent, name } => {
                let path = target(parent, name);
                if path == marker || path.exists() {
                    return Ok(Reply::Skipped);
                }
                fs::create_dir(path)?;
            }
            Step::RemoveLocal { item } => {
                let items: Vec<_> = self
                    .tree
                    .iter()
                    .filter(|(path, _)| *path != Path::new(MARKER))
                    .collect();
                let Some((path, bytes)) = items.get(item % items.len().max(1)) else {
                    return Ok(Reply::Skipped);
                };
                let path = self.local.join(path);
                match bytes {
                    Some(_) => fs::remove_file(path)?,
                    None => fs::remove_dir_all(path)?,
                }
            }
            Step::SetMarker { to } => match to {
                Marker::Original => fs::write(marker, &self.marker)?,
                Marker::Foreign => fs::write(marker, self.foreign())?,
                Marker::Garbage => fs::write(marker, "not a marker")?,
                Marker::Missing if marker.exists() => fs::remove_file(marker)?,
                Marker::Missing => return Ok(Reply::Skipped),
            },
            Step::NestMarker { folder } => {
                let folders: Vec<_> = self
                    .tree
                    .iter()
                    .filter(|(_, bytes)| bytes.is_none())
                    .collect();
                let Some((path, _)) = folders.get(folder % folders.len().max(1)) else {
                    return Ok(Reply::Skipped);
                };
                let path = self.local.join(path).join(MARKER);
                if path.is_dir() {
                    return Ok(Reply::Skipped);
                }
                fs::write(path, self.foreign())?;
            }
            _ => return Ok(Reply::Skipped),
        }
        self.tree = walk(&self.local)?;
        Ok(Reply::Done)
    }

    /// The refusals the local folder calls for. An empty list means it can sync.
    fn problems(&self) -> Vec<&'static str> {
        let mut problems = Vec::new();
        if !self.marked() {
            problems.extend(UNMARKED);
        }
        for (path, bytes) in &self.tree {
            if path == Path::new(MARKER) || path.file_name().is_none_or(|name| name != MARKER) {
                continue;
            }
            let valid =
                |bytes: &Vec<u8>| bytes.len() == 32 && bytes.iter().all(u8::is_ascii_hexdigit);
            let valid = bytes.as_ref().is_some_and(valid);
            problems.push(if valid { NESTED } else { DAMAGED });
        }
        problems
    }

    /// Make one call with a fault. It must succeed exactly when no fault took effect and the
    /// local folder can sync. Otherwise the daemon must say what went wrong.
    fn call<T>(
        &self,
        plant: Plant,
        problems: &[&str],
        run: impl FnOnce(&Daemon) -> io::Result<T>,
    ) -> Result<Result<T, Reply>, Failure> {
        if let Some((at, fault)) = plant {
            self.lab.cloud.fail_call(at, fault.fault());
        }
        let result = run(self.daemon()?);
        let unused = self.lab.cloud.take_unused();
        let unexpected = self.lab.cloud.take_unexpected();
        expect_eq!("known-requests", unexpected, Vec::<String>::new());
        let fault = plant.map(|(_, fault)| fault).filter(|_| unused.is_empty());
        let error = match result {
            Ok(value) if fault.is_none() && problems.is_empty() => return Ok(Ok(value)),
            Ok(_) => {
                let message = format!("the call succeeded with {fault:?} and {problems:?}");
                return Err(Failure::assert("problem-is-refused", message));
            }
            Err(error) => error.to_string(),
        };
        let faulted = fault.is_some_and(|fault| error.contains(fault.message()));
        if !faulted && !problems.iter().any(|problem| error.contains(problem)) {
            return Err(Failure::assert("refusal-has-a-reason", error));
        }
        Ok(Err(Reply::Refused {
            fault: faulted,
            marker: !faulted && !error.contains(EXPIRED),
            expired: !faulted && error.contains(EXPIRED),
        }))
    }

    fn saved(&self) -> Result<String, Failure> {
        let path = self.lab.profile().join("config.toml");
        fs::read_to_string(path).map_err(broken("settings-readable"))
    }

    fn set_mode(
        &mut self,
        two_way: bool,
        at_preview: Plant,
        between: Between,
        at_apply: Plant,
    ) -> Result<Reply, Failure> {
        let mode = |two_way| {
            if two_way {
                "mode = 'two-way'"
            } else {
                "mode = 'download'"
            }
        };
        let wanted = self.config.replace(mode(self.two_way), mode(two_way));
        expect_eq!(
            "mode-step-edits-settings",
            wanted != self.config,
            two_way != self.two_way
        );
        let revision = self.daemon()?.call(Command::Snapshot);
        let revision = revision.map_err(broken("status-answers"))?.revision;
        let preview = self.call(at_preview, &self.problems(), |daemon| {
            let preview = daemon.call(Command::Preview {
                account: ACCOUNT,
                revision,
                config: wanted.clone(),
            })?;
            preview
                .folders
                .and_then(|folders| folders.preview)
                .ok_or_else(|| io::Error::other("Preview returned no proposal."))
        })?;
        let applied = match preview {
            Ok(preview) => {
                let token = preview.token.clone();
                self.check_preview(preview, two_way)?;
                let mut problems = self
                    .interrupt(between)
                    .map_err(broken("edit-after-preview"))?;
                problems.extend(self.problems());
                self.call(at_apply, &problems, |daemon| {
                    daemon.call(Command::Apply { token })
                })?
            }
            Err(refused) => Err(refused),
        };
        if let Err(refused) = applied {
            expect_eq!("refused-settings-unchanged", self.saved()?, self.config);
            return Ok(refused);
        }
        expect_eq!("settings-saved", self.saved()?, wanted);
        (self.config, self.two_way) = (wanted, two_way);
        Ok(Reply::Done)
    }

    /// Change something the preview has already shown, and name the refusal it calls for.
    fn interrupt(&mut self, between: Between) -> io::Result<Vec<&'static str>> {
        match between {
            Between::Nothing => return Ok(vec![]),
            Between::RemoteFile => {
                let films = self.remote;
                self.lab
                    .cloud
                    .library(|library| library.file(films, "late.mkv", 1));
                return Ok(vec![EXPIRED]);
            }
            Between::RemoteRename => {
                self.writes += 1;
                let (films, name) = (self.remote, format!("renamed {}", self.writes));
                return self.lab.cloud.library(|library| {
                    let Some(id) = library.items(films).first().map(|item| item.id) else {
                        return Ok(vec![]);
                    };
                    library.rename(id, name)?;
                    Ok(vec![EXPIRED])
                });
            }
            Between::LocalFile => {
                self.writes += 1;
                let name = format!("late {}", self.writes);
                fs::write(self.local.join(&name), name)?;
            }
            Between::ForeignMarker => fs::write(self.local.join(MARKER), self.foreign())?,
        }
        self.tree = walk(&self.local)?;
        let expired = matches!(between, Between::LocalFile);
        Ok(expired.then_some(EXPIRED).into_iter().collect())
    }

    fn check_preview(&self, mut preview: Preview, two_way: bool) -> Result<(), Failure> {
        let pairs: Vec<_> = preview
            .pairs
            .iter()
            .map(|pair| {
                (
                    &pair.name,
                    &pair.local,
                    pair.remote,
                    pair.mode == Mode::TwoWay,
                )
            })
            .collect();
        expect_eq!(
            "preview-shows-the-folder-pair",
            pairs,
            [(&PAIR.to_owned(), &self.local, self.remote, two_way)]
        );
        let mut listed = std::mem::take(&mut preview.observations);
        while let Some(after) = preview.next {
            let token = preview.token.clone();
            let next = self.daemon()?.call(Command::More { token, after });
            let next = next.map_err(broken("preview-continues"))?.folders;
            preview = next
                .and_then(|folders| folders.preview)
                .ok_or_else(|| Failure::assert("preview-continues", "The page is missing."))?;
            listed.append(&mut preview.observations);
        }
        expect_eq!("preview-total", preview.total, listed.len() as u64);
        let found: BTreeSet<Seen> = listed
            .into_iter()
            .map(|item| (item.remote_id, item.path, item.directory, item.excluded))
            .collect();
        expect_eq!(
            "preview-has-each-item-once",
            found.len() as u64,
            preview.total
        );
        let (remote, bytes) = self.remote()?;
        let folders = Folders {
            remote: &remote,
            bytes: &bytes,
            local: &self.tree,
            two_way: self.two_way,
        };
        let expected = folders.preview(self.remote);
        if found != expected {
            let differs: Vec<_> = found.symmetric_difference(&expected).collect();
            let message = format!("differs in {differs:?}");
            return Err(Failure::assert("preview-shows-both-folders", message));
        }
        Ok(())
    }

    fn plan(&self, fault: Plant) -> Result<Reply, Failure> {
        let first = match self.call(fault, &self.problems(), |daemon| daemon.plan(PAIR))? {
            Ok(items) => items,
            Err(refused) => return Ok(refused),
        };
        self.check_safety(&first)?;
        let checking = first
            .iter()
            .filter(|item| item.action == Action::Checking)
            .map(|item| (item.path.clone(), item.remote))
            .collect::<BTreeSet<_>>();
        let items = if checking.is_empty() {
            first
        } else {
            let settled = self.daemon()?.settled_plan(PAIR);
            settled.map_err(broken("existing-files-are-read"))?
        };
        self.check_safety(&items)?;
        let count = |action| items.iter().filter(|item| item.action == action).count();
        let (uploads, conflicts) = (count(Action::Upload), count(Action::Conflict));
        let found: Plan = items
            .into_iter()
            .map(|item| ((item.path, item.remote), item.action))
            .collect();
        let (remote, bytes) = self.remote()?;
        let folders = Folders {
            remote: &remote,
            bytes: &bytes,
            local: &self.tree,
            two_way: self.two_way,
        };
        let expected = folders.plan(self.remote);
        if !checking.is_subset(&expected.unread) {
            let message = format!("checked {checking:?}, expected {:?}", expected.unread);
            return Err(Failure::assert("checking-has-a-reason", message));
        }
        let (matched, expected) = (expected.matched, expected.plan);
        if found != expected {
            let only = |a: &Plan, b: &Plan| -> Vec<_> {
                let differs = |(at, action): &(&_, &_)| b.get(*at) != Some(*action);
                a.iter()
                    .filter(differs)
                    .map(|item| format!("{item:?}"))
                    .collect()
            };
            let (extra, missing) = (only(&found, &expected), only(&expected, &found));
            let message = format!("planned {extra:?}, expected {missing:?}");
            return Err(Failure::assert("plan-matches-both-folders", message));
        }
        Ok(Reply::Planned {
            uploads,
            conflicts,
            matched,
        })
    }

    /// Rules that hold for any plan, whatever the expected one says.
    fn check_safety(&self, items: &[PlanItem]) -> Result<(), Failure> {
        let fail = |name: &str, item: &PlanItem| Err(Failure::assert(name, format!("{item:?}")));
        let (mut seen, mut targets) = (BTreeSet::new(), BTreeSet::new());
        for item in items {
            let mut parts = item.path.components();
            if !parts.all(|part| matches!(part, Component::Normal(_))) {
                return fail("plan-stays-inside", item);
            }
            if !seen.insert((&item.path, item.remote)) {
                return fail("plan-has-each-item-once", item);
            }
            if item.action != Action::Download {
                continue;
            }
            if self.local.join(&item.path).symlink_metadata().is_ok() {
                return fail("download-never-replaces", item);
            }
            if !targets.insert(key(&item.path.to_string_lossy())) {
                return fail("downloads-never-clash", item);
            }
        }
        Ok(())
    }

    fn check(&self) -> Result<(), Failure> {
        let now = walk(&self.local).map_err(broken("local-readable"))?;
        expect_eq!("local-files-untouched", now, self.tree);
        expect_eq!("settings-survive", self.saved()?, self.config);
        for line in self.lab.cloud.take_requests() {
            if !line.starts_with("GET ") && !line.starts_with("POST /v2/files/list/continue?") {
                return Err(Failure::assert("put-io-is-only-read", line));
            }
        }
        Ok(())
    }

    fn restart(&mut self) -> Result<Reply, Failure> {
        if let Some(daemon) = self.daemon.take() {
            daemon.kill().map_err(broken("daemon-ends"))?;
        }
        let daemon = self.lab.headless(&self.lab.cloud.token());
        let daemon = daemon.map_err(broken("daemon-restarts"))?;
        settle(&daemon).map_err(broken("daemon-restores-folders"))?;
        self.daemon = Some(daemon);
        Ok(Reply::Done)
    }
}

struct LabHost;

impl Host for LabHost {
    type App = App;
    type Action = Step;
    type Reply = Reply;
    type Snap = Value;

    fn open(&self, ctx: &HostCtx) -> Result<App, Failure> {
        App::open(ctx.bug.as_deref()).map_err(broken("lab-starts"))
    }

    fn act(&self, app: &mut App, step: Step, _: &HostCtx) -> Result<Reply, Failure> {
        let reply = match step {
            Step::Plan { fault } => app.plan(fault)?,
            Step::PreviewMode { two_way, fault } => {
                app.set_mode(two_way, fault, Between::Nothing, None)?
            }
            Step::ApplyMode {
                two_way,
                between,
                fault,
            } => app.set_mode(two_way, None, between, fault)?,
            Step::Kill => app.restart()?,
            Step::CopyLocal { item, changed } => app.copy(item, changed)?,
            Step::WriteLocal { .. }
            | Step::MakeLocalFolder { .. }
            | Step::RemoveLocal { .. }
            | Step::SetMarker { .. }
            | Step::NestMarker { .. } => app.edit_local(&step).map_err(broken("local-edit"))?,
            _ => app.edit(&step).map_err(broken("remote-edit"))?,
        };
        app.check()?;
        Ok(reply)
    }

    fn observe(&self, app: &App, _: &HostCtx) -> Option<Value> {
        let remote = app.lab.cloud.library(|library| library.tree(app.remote));
        Some(json!({
            "remote": remote,
            "local": app.tree.keys().collect::<Vec<_>>(),
            "marked": app.marked(),
            "two_way": app.two_way,
        }))
    }
}

struct Plans;

impl Test for Plans {
    type State = Option<Reply>;
    type Action = Step;

    fn info(&self) -> TestInfo {
        let cover = |(label, min_percent): (&str, f64)| CoverRequirement {
            label: label.into(),
            min_percent,
        };
        TestInfo {
            id: "plans".into(),
            description: Some("Plans match put.io through edits, faults and restarts".into()),
            max_steps: Some(24),
            bug: Some(HIDDEN.into()),
            services: None,
            hosts: vec!["lab".into()],
            concurrency: None,
            allow_pending: None,
            processes: None,
            cover: Some(
                [
                    ("planned", 60.0),
                    ("planned uploads", 5.0),
                    ("planned conflicts", 5.0),
                    ("planned around a copy", 5.0),
                    ("refused a fault", 50.0),
                    ("refused a marker", 10.0),
                    ("refused an old preview", 5.0),
                ]
                .map(cover)
                .into(),
            ),
        }
    }

    fn hosts(&self) -> Hosts {
        Hosts::new().host("lab", LabHost)
    }

    fn state(&self) -> Self::State {
        None
    }

    #[rustfmt::skip]
    fn choices(&self, _: &World<'_, Self::State>) -> Vec<Choice<Step>> {
        let name = || g::int(0, NAMES.len() as i64 - 1);
        let at = || g::int(0, 7);
        let fault = || {
            let kinds = ["LostReply", "CutReply", "Unavailable", "ShortListing"];
            g::option(g::tuple([g::int(0, 6), g::element(kinds)]))
        };
        let marker = || g::element(["Original", "Original", "Original", "Foreign", "Garbage", "Missing"]);
        let between = || g::element(["Nothing", "Nothing", "Nothing", "LocalFile", "RemoteFile", "ForeignMarker", "RemoteRename"]);
        let step = |tag: &'static str, fields: Vec<(&'static str, _)>| {
            Choice::generated(tag, g::object([(tag, g::object(fields))]))
        };
        vec![
            step("AddFile", vec![("parent", at()), ("name", name()), ("size", g::int(0, 9))]).weight(4),
            step("AddFolder", vec![("parent", at()), ("name", name())]).weight(4),
            step("Rename", vec![("item", at()), ("name", name())]).weight(2),
            step("Move", vec![("item", at()), ("parent", at())]).weight(2),
            step("Remove", vec![("item", at())]).weight(2),
            step("WriteLocal", vec![("parent", at()), ("name", name())]).weight(4),
            step("CopyLocal", vec![("item", at()), ("changed", g::boolean())]).weight(4),
            step("MakeLocalFolder", vec![("parent", at()), ("name", name())]).weight(4),
            step("RemoveLocal", vec![("item", at())]).weight(2),
            step("SetMarker", vec![("to", marker())]).weight(2),
            step("NestMarker", vec![("folder", at())]).weight(1),
            step("PreviewMode", vec![("two_way", g::boolean()), ("fault", fault())]).weight(2),
            step("ApplyMode", vec![("two_way", g::boolean()), ("between", between()), ("fault", fault())]).weight(4),
            Choice::exact(Step::Kill).weight(2),
            step("Plan", vec![("fault", fault())]).weight(16),
        ]
    }

    fn act(&self, w: &mut World<'_, Self::State>, step: Step) -> Result<(), Failure> {
        w.send("lab", step);
        Ok(())
    }

    fn reply(&self, w: &mut World<'_, Self::State>, _: &Sent, reply: Value) -> Result<(), Failure> {
        let reply = serde_json::from_value(reply)
            .map_err(|error| Failure::assert("reply-decodes", error.to_string()))?;
        *w.state = Some(reply);
        Ok(())
    }

    fn check(&self, w: &World<'_, Self::State>) -> Result<(), Failure> {
        let seen = match &*w.state {
            Some(Reply::Planned {
                uploads,
                conflicts,
                matched,
            }) => vec![
                (true, "planned"),
                (*uploads > 0, "planned uploads"),
                (*conflicts > 0, "planned conflicts"),
                (*matched > 0, "planned around a copy"),
            ],
            Some(Reply::Refused {
                fault,
                marker,
                expired,
            }) => {
                vec![
                    (*fault, "refused a fault"),
                    (*marker, "refused a marker"),
                    (*expired, "refused an old preview"),
                ]
            }
            Some(Reply::Skipped) => vec![(true, "skipped")],
            _ => vec![],
        };
        for (_, label) in seen.into_iter().filter(|(seen, _)| *seen) {
            w.collect(label);
        }
        Ok(())
    }
}

pub fn serve() -> io::Result<()> {
    serve_tests(vec![Box::new(Plans), crate::downloads::test()])
}
