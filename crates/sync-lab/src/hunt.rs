//! Generated edits, faults and restarts against the shipped daemon, driven by Tear.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};
use std::{fs, io};
use sync_client::{Action, Command, PlanItem};
use sync_lab::{ACCOUNT, Daemon, Fault, Lab, Library};
use tear_host::{
    Choice, Failure, Host, HostCtx, Hosts, Sent, Test, TestInfo, World, expect_eq, g, serve_tests,
};

/// Names that clash by letter case, Unicode form, device name or the folder marker.
const NAMES: [&str; 8] = [
    "a", "A", "b.mkv", "\u{e9}", "e\u{301}", "CON", "x:y", MARKER,
];
const MARKER: &str = ".putio-sync-root";
const PAIR: &str = "films";
const HIDDEN: &str = "listing-hides-an-item";

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
enum Break {
    LostReply,
    CutReply,
    Unavailable,
    ShortListing,
}

impl From<Break> for Fault {
    fn from(value: Break) -> Self {
        match value {
            Break::LostReply => Self::LostReply,
            Break::CutReply => Self::CutReply,
            Break::Unavailable => Self::Unavailable,
            Break::ShortListing => Self::ShortListing,
        }
    }
}

/// Items are picked by position, so a shrunk run still names something real.
#[derive(Clone, Debug, Serialize, Deserialize)]
enum Step {
    AddFile {
        parent: usize,
        name: usize,
        size: u64,
    },
    AddFolder {
        parent: usize,
        name: usize,
    },
    Rename {
        item: usize,
        name: usize,
    },
    Move {
        item: usize,
        parent: usize,
    },
    Remove {
        item: usize,
    },
    WriteLocal {
        name: usize,
    },
    MakeLocalFolder {
        name: usize,
    },
    RemoveLocal {
        name: usize,
    },
    SetMode {
        two_way: bool,
        fault: Option<(usize, Break)>,
    },
    Kill,
    Plan {
        fault: Option<(usize, Break)>,
    },
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
enum Reply {
    Done,
    Refused,
    Planned(usize),
}

type Tree = BTreeMap<PathBuf, Option<Vec<u8>>>;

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

    fn daemon(&self) -> io::Result<&Daemon> {
        self.daemon
            .as_ref()
            .ok_or_else(|| io::Error::other("The daemon is not running."))
    }

    /// Whether the folder still carries the marker written when it was paired.
    fn marked(&self) -> bool {
        self.tree.get(Path::new(MARKER)) == Some(&Some(self.marker.clone()))
    }

    fn edit(&mut self, step: &Step) -> io::Result<()> {
        let films = self.remote;
        self.lab.cloud.library(|library| {
            let items = library.items(films);
            let folders: Vec<_> = std::iter::once(films)
                .chain(items.iter().filter(|item| item.2).map(|item| item.0))
                .collect();
            let folder = |at: usize| folders[at % folders.len()];
            let item = |at: usize| items.get(at % items.len().max(1)).map(|item| item.0);
            match *step {
                Step::AddFile { parent, name, size } => {
                    library.file(folder(parent), NAMES[name], size);
                }
                Step::AddFolder { parent, name } => {
                    library.folder(folder(parent), NAMES[name]);
                }
                Step::Rename { item: at, name } => {
                    if let Some(id) = item(at) {
                        library.rename(id, NAMES[name])?;
                    }
                }
                Step::Move { item: at, parent } => {
                    let parent = folder(parent);
                    if let Some(id) = item(at)
                        && id != parent
                        && !library.items(id).iter().any(|item| item.0 == parent)
                    {
                        library.move_to(id, parent)?;
                    }
                }
                Step::Remove { item: at } => {
                    if let Some(id) = item(at) {
                        library.remove(id)?;
                    }
                }
                _ => {}
            }
            Ok(())
        })
    }

    fn edit_local(&mut self, step: &Step) -> io::Result<()> {
        let path = |name: usize| self.local.join(NAMES[name]);
        match *step {
            Step::WriteLocal { name } if !path(name).is_dir() => {
                self.writes += 1;
                let restored = NAMES[name] == MARKER && !path(name).exists();
                let bytes = format!("local {}", self.writes).into_bytes();
                fs::write(path(name), if restored { &self.marker } else { &bytes })?;
            }
            Step::MakeLocalFolder { name } if !path(name).exists() => fs::create_dir(path(name))?,
            Step::RemoveLocal { name } if path(name).is_dir() => fs::remove_dir_all(path(name))?,
            Step::RemoveLocal { name } if path(name).exists() => fs::remove_file(path(name))?,
            _ => return Ok(()),
        }
        self.tree = walk(&self.local)?;
        Ok(())
    }

    /// Run one request with a fault. Report whether the fault reached put.io.
    fn attempt<T>(
        &self,
        fault: Option<(usize, Break)>,
        run: impl FnOnce(&Daemon) -> io::Result<T>,
    ) -> Result<(io::Result<T>, bool), Failure> {
        if let Some((at, fault)) = fault {
            self.lab.cloud.fail(at, fault.into());
        }
        let result = run(self.daemon().map_err(broken("daemon-runs"))?);
        let left = self.lab.cloud.take_unexpected();
        let (unused, unexpected): (Vec<_>, Vec<_>) = left.into_iter().partition(|line| {
            line.ends_with("never happened") || line.ends_with("nothing to change")
        });
        expect_eq!("known-requests", unexpected, Vec::<String>::new());
        Ok((result, fault.is_some() && unused.is_empty()))
    }

    fn set_mode(&mut self, two_way: bool, fault: Option<(usize, Break)>) -> Result<Reply, Failure> {
        let mode = |two_way| if two_way { "two-way" } else { "download" };
        let wanted = self.config.replace(
            &format!("mode = {:?}", mode(self.two_way)),
            &format!("mode = {:?}", mode(two_way)),
        );
        let (result, faulted) = self.attempt(fault, |daemon| {
            let preview = daemon
                .call(Command::Preview {
                    account: ACCOUNT,
                    revision: daemon.call(Command::Snapshot)?.revision,
                    config: wanted.clone(),
                })?
                .folders
                .and_then(|folders| folders.preview)
                .ok_or_else(|| io::Error::other("Preview returned no proposal."))?;
            daemon.call(Command::Apply {
                token: preview.token,
            })
        })?;
        let saved = fs::read_to_string(self.lab.profile().join("config.toml"))
            .map_err(broken("settings-readable"))?;
        if let Err(error) = result {
            if !faulted && self.marked() {
                return Err(Failure::assert("settings-accepted", error.to_string()));
            }
            expect_eq!("refused-settings-unchanged", saved, self.config);
            return Ok(Reply::Refused);
        }
        expect_eq!("settings-need-the-marker", self.marked(), true);
        expect_eq!("settings-saved", saved, wanted);
        (self.config, self.two_way) = (saved, two_way);
        Ok(Reply::Done)
    }

    fn plan(&self, fault: Option<(usize, Break)>) -> Result<Reply, Failure> {
        let (result, faulted) = self.attempt(fault, |daemon| daemon.plan(PAIR))?;
        match result {
            Ok(items) => {
                expect_eq!("plan-needs-the-marker", self.marked(), true);
                self.check_plan(&items)?;
                Ok(Reply::Planned(items.len()))
            }
            Err(_) if faulted || !self.marked() => Ok(Reply::Refused),
            Err(error) => Err(Failure::assert("plan-answers", error.to_string())),
        }
    }

    fn check_plan(&self, items: &[PlanItem]) -> Result<(), Failure> {
        let fail = |name: &str, item: &PlanItem| Err(Failure::assert(name, format!("{item:?}")));
        let remote = self.lab.cloud.library(|library| library.items(self.remote));
        let names = self.lab.cloud.library(|library| library.names(self.remote));
        let known: BTreeSet<_> = remote.iter().map(|item| item.0).collect();
        let (mut planned, mut targets) = (BTreeMap::new(), BTreeSet::new());
        for item in items {
            if !item
                .path
                .components()
                .all(|part| matches!(part, Component::Normal(_)))
            {
                return fail("plan-stays-inside", item);
            }
            if let Some(id) = item.remote {
                if !known.contains(&id) {
                    return fail("plan-knows-the-item", item);
                }
                if planned.insert(id, item.action).is_some() {
                    return fail("plan-has-each-item-once", item);
                }
            }
            match item.action {
                Action::Download if self.local.join(&item.path).symlink_metadata().is_ok() => {
                    return fail("download-never-replaces", item);
                }
                Action::Download => {
                    let folded = item.path.to_string_lossy().to_lowercase();
                    if !targets.insert(folded) {
                        return fail("downloads-never-clash", item);
                    }
                }
                Action::Upload if !self.two_way || !self.tree.contains_key(&item.path) => {
                    return fail("upload-is-a-local-item", item);
                }
                Action::Upload | Action::Conflict | Action::Blocked => {}
                _ => return fail("nothing-was-synced-yet", item),
            }
        }
        let paths = self.lab.cloud.library(|library| library.tree(self.remote));
        let matched: BTreeSet<_> = paths
            .iter()
            .filter(|(path, _)| self.tree.get(*path) == Some(&None))
            .map(|(_, id)| *id)
            .collect();
        let mut open = vec![self.remote];
        while let Some(folder) = open.pop() {
            for &(id, _, is_folder) in remote.iter().filter(|item| item.1 == folder) {
                let action = planned.get(&id);
                if names[&id] == MARKER {
                    expect_eq!("marker-is-never-planned", action.is_none(), true);
                    continue;
                }
                if action.is_none() && !(is_folder && matched.contains(&id)) {
                    return Err(Failure::assert("plan-misses-nothing", format!("item {id}")));
                }
                if is_folder && matches!(action, None | Some(Action::Download)) {
                    open.push(id);
                }
            }
        }
        Ok(())
    }

    fn check(&self) -> Result<(), Failure> {
        let now = walk(&self.local).map_err(broken("local-readable"))?;
        expect_eq!("local-files-untouched", now, self.tree);
        let config = fs::read_to_string(self.lab.profile().join("config.toml"))
            .map_err(broken("settings-readable"))?;
        expect_eq!("settings-survive", config, self.config);
        for line in self.lab.cloud.take_requests() {
            if !line.starts_with("GET ") && !line.starts_with("POST /v2/files/list/continue?") {
                return Err(Failure::assert("put-io-is-only-read", line));
            }
        }
        Ok(())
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
        let reply = match &step {
            Step::Plan { fault } => app.plan(*fault)?,
            Step::SetMode { two_way, fault } => app.set_mode(*two_way, *fault)?,
            Step::Kill => {
                if let Some(daemon) = app.daemon.take() {
                    daemon.kill().map_err(broken("daemon-ends"))?;
                }
                let daemon = app.lab.headless(&app.lab.cloud.token());
                app.daemon = Some(daemon.map_err(broken("daemon-restarts"))?);
                Reply::Done
            }
            Step::WriteLocal { .. } | Step::MakeLocalFolder { .. } | Step::RemoveLocal { .. } => {
                app.edit_local(&step).map_err(broken("local-edit"))?;
                Reply::Done
            }
            _ => {
                app.edit(&step).map_err(broken("remote-edit"))?;
                Reply::Done
            }
        };
        app.check()?;
        Ok(reply)
    }

    fn observe(&self, app: &App, _: &HostCtx) -> Option<Value> {
        let remote = app.lab.cloud.library(|library| library.tree(app.remote));
        Some(json!({
            "remote": remote,
            "local": app.tree.keys().collect::<Vec<_>>(),
            "two_way": app.two_way,
        }))
    }
}

struct Plans;

impl Test for Plans {
    type State = Option<Reply>;
    type Action = Step;

    fn info(&self) -> TestInfo {
        TestInfo {
            id: "plans".into(),
            description: Some("Plans match put.io through edits, faults and restarts".into()),
            max_steps: Some(16),
            bug: Some(HIDDEN.into()),
            services: None,
            hosts: vec!["lab".into()],
            concurrency: None,
            allow_pending: None,
            processes: None,
            cover: None,
        }
    }

    fn hosts(&self) -> Hosts {
        Hosts::new().host("lab", LabHost)
    }

    fn state(&self) -> Self::State {
        None
    }

    fn choices(&self, _: &World<'_, Self::State>) -> Vec<Choice<Step>> {
        let name = || g::int(0, NAMES.len() as i64 - 1);
        let at = || g::int(0, 7);
        let fault = || {
            let kinds = ["LostReply", "CutReply", "Unavailable", "ShortListing"];
            g::option(g::tuple([g::int(0, 6), g::element(kinds)]))
        };
        let step = |tag: &'static str, fields: Vec<(&'static str, _)>| {
            Choice::generated(tag, g::object([(tag, g::object(fields))]))
        };
        vec![
            step(
                "AddFile",
                vec![("parent", at()), ("name", name()), ("size", g::int(0, 9))],
            ),
            step("AddFolder", vec![("parent", at()), ("name", name())]),
            step("Rename", vec![("item", at()), ("name", name())]),
            step("Move", vec![("item", at()), ("parent", at())]),
            step("Remove", vec![("item", at())]),
            step("WriteLocal", vec![("name", name())]),
            step("MakeLocalFolder", vec![("name", name())]),
            step("RemoveLocal", vec![("name", name())]),
            step(
                "SetMode",
                vec![("two_way", g::boolean()), ("fault", fault())],
            ),
            Choice::exact(Step::Kill),
            step("Plan", vec![("fault", fault())]).weight(6),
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
        match w.state {
            Some(Reply::Planned(_)) => w.collect("planned"),
            Some(Reply::Refused) => w.collect("refused"),
            _ => {}
        }
        Ok(())
    }
}

pub fn serve() -> io::Result<()> {
    serve_tests(vec![Box::new(Plans)])
}
