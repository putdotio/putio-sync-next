use crate::args::{self, Request};
use crate::autostart::{self, Runs};
use crate::failure::{Failure, reason};
use crate::folder::closing;
use crate::service::{Off, Service};
use crate::short::{Short, one_line};
use crate::status::{problems, status};
use std::io::{self, IsTerminal, Read, Write};
use std::path::Path;
use std::process::ExitCode;
use std::sync::mpsc;
use std::time::{Duration, Instant};
use std::{env, thread};
use sync_client::{Action, Command, Downloads, Mode, Pair, Snapshot, Step, call};

const LOST: &str = "Disconnected. Reconnecting…";

/// Characters that can move the cursor, change the terminal or reorder the text around them.
pub fn hidden(c: char) -> bool {
    c.is_control()
        || matches!(c, '\u{61c}' | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

/// Text for the terminal, with every hidden character except a line break as an escape.
pub fn visible(text: &str) -> String {
    let mut shown = String::with_capacity(text.len());
    for c in text.chars() {
        if hidden(c) && c != '\n' {
            shown.extend(c.escape_default());
        } else {
            shown.push(c);
        }
    }
    shown
}

/// A path or rule in quotes, on one line.
fn quoted(text: impl AsRef<Path>) -> String {
    let text = text.as_ref().to_string_lossy();
    let text = text.replace('\\', r"\\").replace('"', "\\\"");
    format!("\"{}\"", text.replace('\n', r"\n"))
}

fn rules(rules: &[String]) -> String {
    let rules: Vec<_> = rules.iter().map(quoted).collect();
    format!("[{}]", rules.join(", "))
}

fn progress(downloads: &Downloads) -> String {
    let mut parts = Vec::new();
    if downloads.running > 0 {
        let mib = |bytes: u64| bytes as f64 / 1_048_576.0;
        parts.push(format!(
            "Downloading: {} ({:.1} of {:.1} MiB)",
            downloads.running,
            mib(downloads.received),
            mib(downloads.total)
        ));
    }
    if downloads.waiting > 0 {
        parts.push(format!("Waiting: {}", downloads.waiting));
    }
    if downloads.held > 0 {
        parts.push(format!("Failed three times: {}", downloads.held));
    }
    parts.join(" | ")
}

fn render_pair(text: &mut String, pair: &Pair, shared: u32) {
    let (mode, direction) = match pair.mode {
        Mode::Download => ("download", "←"),
        Mode::TwoWay => ("two-way", "↔"),
    };
    let remote = pair
        .remote_path
        .as_ref()
        .map(quoted)
        .unwrap_or_else(|| "unavailable".into());
    text.push_str(&format!(
        "\n{} | {mode} | {} {direction} {remote} (ID {})",
        pair.name,
        quoted(&pair.local),
        pair.remote
    ));
    text.push_str(" | ");
    text.push_str(&crate::settings::folder_limit(
        shared,
        pair.download_limit_kib,
    ));
    if pair.paused {
        text.push_str(" | Paused manually");
    }
    if let Some(reason) = &pair.unavailable {
        text.push_str(&format!(" | Paused: {reason}"));
    }
    if !pair.exclude.is_empty() {
        text.push_str(&format!("\n  Exclude: {}", rules(&pair.exclude)));
    }
    if let Some(downloads) = &pair.downloads {
        text.push_str(&format!("\n  {}", progress(downloads)));
    }
}

/// The current state with the preview, plan and choices of an earlier reply. `None` once anything
/// changed except progress. The service checks a preview again before it applies it.
fn kept(shown: &Snapshot, mut current: Snapshot) -> Option<Snapshot> {
    let settled = |snapshot: &Snapshot| {
        let mut snapshot = snapshot.clone();
        snapshot.cursor = 0;
        snapshot.problems = 0;
        if let Some(folders) = snapshot.folders.as_mut() {
            folders.preview = None;
            folders.plan = None;
            folders.choices.clear();
            folders.activity.clear();
            folders.next = None;
            for pair in &mut folders.pairs {
                pair.downloads = None;
                pair.files = None;
                pair.state = None;
                pair.problems = 0;
            }
        }
        snapshot
    };
    if settled(shown) != settled(&current) {
        return None;
    }
    let old = shown.folders.clone()?;
    let folders = current.folders.as_mut()?;
    folders.preview = old.preview;
    folders.plan = old.plan;
    folders.choices = old.choices;
    folders.next = old.next;
    Some(current)
}

fn render(snapshot: Snapshot) -> String {
    visible(&describe(snapshot))
}

fn describe(snapshot: Snapshot) -> String {
    let mut text = crate::settings::summary(&snapshot);
    if snapshot.stopped {
        text.push_str("\nSync stopped. Run start to resume.");
    }
    if let Some(op) = snapshot.operation {
        text.push_str(&format!(
            "\nRequest {} | {:?} | {} | remote {} | {}",
            op.request,
            op.outcome,
            op.pair,
            op.remote,
            quoted(&op.local)
        ));
        if let Some(retry) = op.retry {
            let wait = retry
                .after
                .duration_since(std::time::SystemTime::now())
                .unwrap_or_default();
            text.push_str(&format!(
                "\nAttempt {} | wait {} ms | {}",
                retry.attempts,
                wait.as_millis(),
                retry.message
            ));
        }
    }
    if let Some(warning) = snapshot.warning {
        text.push_str(&format!("\n{warning}"));
    }
    if let Some(account) = snapshot.account {
        text.push_str(&format!("\nSigned in as account {account}."));
        if snapshot.folders.is_none() {
            text.push_str("\nFolders paused. Run folders to verify the remote paths.");
        }
    }
    if let Some(view) = snapshot.folders
        && (!view.pairs.is_empty() || !view.choices.is_empty() || view.preview.is_some())
    {
        text.push_str(&format!(
            "\nAccount {} | Exclude: {}",
            view.account,
            rules(&view.exclude)
        ));
        for pair in &view.pairs {
            render_pair(&mut text, pair, snapshot.download_limit_kib);
        }
        if let Some(plan) = view.plan {
            text.push_str(&format!(
                "\nRead-only plan for {}. No files changed.",
                plan.name
            ));
            if plan.total == 0 {
                text.push_str("\nNo changes proposed.");
            } else {
                text.push_str(&format!("\nChanges proposed: {}.", plan.total));
            }
            let restorable = plan.items.iter().any(|item| item.action.restorable());
            for item in plan.items {
                let action = match item.action {
                    Action::Checking => "Checking existing file",
                    Action::Unlisted => "Waiting for a checksum from put.io",
                    Action::FolderName => "Rename a folder in its path on put.io to download",
                    Action::SamePath => "Several put.io items have this path: rename one",
                    Action::CancelledUpdate => "Update cancelled, previous version kept",
                    Action::Deleted => "Deleted here, kept on put.io",
                    Action::DeletedInside => "Folder with files to restore",
                    Action::Download => "Download",
                    Action::Upload => "Upload",
                    Action::Conflict => "Conflict: keep both copies",
                    Action::Blocked => "Blocked: check the destination name",
                    Action::RenameLocal => "Rename local copy",
                    Action::ReviewMissingLocal => "Review missing local copy",
                    Action::ReviewMissingRemote => "Review missing remote copy",
                };
                text.push_str(&format!("\n{action} | {}", quoted(&item.path)));
                if let Some(id) = item.remote {
                    text.push_str(&format!(" | remote {id}"));
                }
            }
            if restorable {
                text.push_str(&format!(
                    "\nDownload again with: folders restore {} {} REMOTE\nUse the file ID to restore a deleted file or cancelled update. A folder ID restores both kinds below it.",
                    view.account, plan.name
                ));
            }
            if let Some(after) = plan.next {
                text.push_str(&format!("\nNext page: folders more {} {after}", plan.token));
            }
        }
        if !view.choices.is_empty() || view.preview.is_some() {
            text.push_str("\nDownload to this device (recommended): download. Only local copies can change.\nKeep both folders in sync: two-way. For now this only shows a plan and changes no files.");
        }
        if !view.choices.is_empty() {
            text.push_str("\nRemote folders:");
            for (id, path) in view.choices {
                text.push_str(&format!("\n  {id}  {}", quoted(path)));
            }
            text.push_str(&format!(
                "\nOpen a folder: folders list {} ID",
                view.account
            ));
            if let Some((parent, after)) = view.next {
                text.push_str(&format!(
                    "\nNext page: folders list {} {parent} {after}",
                    view.account
                ));
            }
            text.push_str(&format!(
                "\nEdit a copy of config.toml. Example:\n[folders.{}.pairs.films]\nlocal = '/absolute/folder'\nremote = 1\nmode = 'download'\nexclude = ['*.tmp', '**/cache/**']\nReview with: folders preview {} {} FILE",
                view.account, view.account, snapshot.revision
            ));
        }
        if let Some(preview) = view.preview {
            text.push_str(&format!(
                "\nProposed folders | Exclude: {}",
                rules(&preview.exclude)
            ));
            for name in preview.removed {
                text.push_str(&format!("\nRemove pair {name} and keep both copies."));
            }
            for pair in &preview.pairs {
                render_pair(&mut text, pair, snapshot.download_limit_kib);
            }
            text.push_str(&format!("\nItems reviewed: {}.", preview.total));
            for item in preview.observations {
                let source = item
                    .remote_id
                    .map_or_else(|| "local".into(), |id| format!("remote {id}"));
                let action = if item.excluded {
                    "excluded"
                } else {
                    "included"
                };
                let kind = if item.directory { "folder" } else { "file" };
                text.push_str(&format!(
                    "\n{} | {source} {kind} | {action} | {}",
                    item.pair,
                    quoted(&item.path)
                ));
            }
            if let Some(after) = preview.next {
                text.push_str(&format!(
                    "\nNext page: folders more {} {after}",
                    preview.token
                ));
            }
            text.push_str(&format!("\nExcluded copies stay in place. After you apply, download folders that are not paused start to download. Two-way folders only show a plan for now.\nConfirm with: folders apply {}", preview.token));
        }
    }
    text
}

fn tui_args(line: &str) -> Vec<String> {
    // Only preview takes a path, which can contain spaces.
    if line.starts_with("folders preview ") {
        line.splitn(5, ' ').map(str::to_owned).collect()
    } else {
        line.split_whitespace().map(str::to_owned).collect()
    }
}

#[test]
fn a_preview_path_can_still_contain_spaces() {
    assert_eq!(
        tui_args("folders preview 7 12 /my files/new config.toml"),
        ["folders", "preview", "7", "12", "/my files/new config.toml"]
    );
}

fn watch(service: &Service) -> io::Result<()> {
    let profile = service.profile();
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Err(io::Error::other("Open the TUI in a terminal."));
    }
    let (send, input) = mpsc::channel();
    thread::spawn(move || {
        for line in io::stdin().lines().map_while(Result::ok) {
            if line.trim() == "q" || send.send(line).is_err() {
                break;
            }
        }
    });
    let mut previous = String::new();
    let mut message = String::new();
    let mut proposal: Option<Snapshot> = None;
    let mut lost: Option<(Instant, String)> = None;
    loop {
        let current = match call(profile, Command::Snapshot) {
            Ok(snapshot) => {
                if lost.take().is_some() {
                    message.clear();
                }
                let shown = proposal.as_ref();
                if let Some(shown) = shown.and_then(|shown| kept(shown, snapshot.clone())) {
                    render(shown)
                } else {
                    proposal = None;
                    format!("{}{message}", render(snapshot))
                }
            }
            Err(_) => {
                proposal = None;
                let fresh = lost.take();
                let fresh = fresh.filter(|(since, _)| since.elapsed() < Duration::from_secs(1));
                let (since, why) = fresh.unwrap_or_else(|| {
                    let off = service.off();
                    let why = match off {
                        Off::Stopped(_) => off.text(),
                        Off::Because(_) => format!("{LOST}\n{}", visible(&off.text())),
                        Off::Idle | Off::Changing => LOST.into(),
                    };
                    (Instant::now(), why)
                });
                let shown = format!("{why}{message}");
                lost = Some((since, why));
                shown
            }
        };
        if previous != current {
            print!("\x1b[2J\x1b[Hput.io Sync\n{current}\n\nfolders | status | q + Enter to quit\n");
            io::stdout().flush()?;
            previous = current;
        }
        match input.recv_timeout(Duration::from_millis(100)) {
            Ok(line) => {
                message.clear();
                proposal = None;
                if lost.is_some() {
                    message.push_str("\nThis command was not sent, because Sync is not running.");
                } else if line.trim() != "status" {
                    match folder_command(&tui_args(&line)).and_then(|cmd| Ok(call(profile, cmd)?)) {
                        Ok(snapshot) => {
                            proposal = snapshot.folders.is_some().then_some(snapshot);
                        }
                        Err(err) => message = visible(&format!("\n{}", err.text())),
                    }
                }
                previous.clear();
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(()),
            Err(mpsc::RecvTimeoutError::Timeout) => (),
        }
    }
}

fn folder_command(args: &[String]) -> Result<Command, Failure> {
    let usage = || args::wrong(args);
    let [cmd, rest @ ..] = args else {
        return Err(usage());
    };
    if cmd != "folders" {
        return Err(usage());
    }
    let number = |arg: &str| arg.parse().map_err(|_| usage());
    match rest {
        [] => Ok(Command::Folders),
        [op, account, revision, name, limit] if op == "limit" => Ok(Command::SetFolderLimit {
            account: number(account)?,
            revision: number(revision)?,
            name: name.clone(),
            kib: match limit.as_str() {
                "inherit" => None,
                _ => Some(limit.parse().map_err(|_| usage())?),
            },
        }),
        [op, account, parent, rest @ ..] if op == "list" && rest.len() <= 1 => {
            Ok(Command::Browse {
                account: number(account)?,
                parent: number(parent)?,
                after: rest.first().map(|value| number(value)).transpose()?,
            })
        }
        [op, account, revision, file] if op == "preview" => {
            let mut config = String::new();
            std::fs::File::open(file)
                .and_then(|file| file.take(65537).read_to_string(&mut config))
                .map_err(|error| {
                    Failure::Failed(format!("Cannot read \"{file}\". {}", reason(&error)))
                })?;
            Ok(Command::Preview {
                account: number(account)?,
                revision: number(revision)?,
                config,
            })
        }
        [op, token, after] if op == "more" => Ok(Command::More {
            token: token.clone(),
            after: number(after)?,
        }),
        [op, token] if op == "apply" => Ok(Command::Apply {
            token: token.clone(),
        }),
        [op, account, name] if op == "retry" => Ok(Command::Retry {
            account: number(account)?,
            name: name.clone(),
        }),
        [op, account, name, remote] if op == "restore" => Ok(Command::RestoreDeleted {
            account: number(account)?,
            name: name.clone(),
            remote: number(remote)?,
        }),
        [op, account, revision, name] if matches!(op.as_str(), "pause" | "resume") => {
            Ok(Command::Pause {
                account: number(account)?,
                revision: number(revision)?,
                name: name.clone(),
                paused: op == "pause",
            })
        }
        _ => Err(usage()),
    }
}

fn login(service: &Service) -> Result<(), Failure> {
    let failed = |text: &str| Failure::Failed(text.into());
    if !io::stdout().is_terminal() {
        return Err(failed("Open a terminal to display a link code."));
    }
    let link = service.send(Command::Login)?.link;
    let link =
        link.ok_or_else(|| failed("put.io gave no code. Run \"putio-sync login\" again."))?;
    say(&format!("Open put.io/link and enter {}.", link.code))?;
    for _ in 0..60 {
        thread::sleep(Duration::from_secs(2));
        let result = call(
            service.profile(),
            Command::Check {
                ticket: link.ticket.clone(),
            },
        )?;
        if result.account.is_some() {
            let user = result.user.map(|user| one_line(&user));
            return say(&user.map_or("Signed in.".into(), |user| format!("Signed in as {user}.")));
        }
    }
    Err(failed("The code expired. Run \"putio-sync login\" again."))
}

/// Print one answer. A reader that has enough, such as `head`, is no failure.
pub fn say(text: &str) -> Result<(), Failure> {
    let mut out = io::stdout();
    let written = writeln!(out, "{}", visible(text)).and_then(|()| out.flush());
    match written {
        Err(error) if error.kind() != io::ErrorKind::BrokenPipe => Err(Failure::Failed(format!(
            "Cannot print the answer. {}",
            reason(&error)
        ))),
        _ => Ok(()),
    }
}

/// The recovery commands of the test scenarios. A shipped service refuses them.
fn operation(args: &[String]) -> Option<Command> {
    let step = |action: &str| {
        Some(match action {
            "inspect" => Step::Inspect,
            "stage" => Step::Stage,
            "verify" => Step::Verify,
            "commit" => Step::Commit,
            "retry" => Step::Retry,
            "cancel" => Step::Cancel,
            "rollback" => Step::Rollback,
            _ => return None,
        })
    };
    match args {
        [action, account, revision, name] if action == "rescan" => Some(Command::RescanLocal {
            account: account.parse().ok()?,
            revision: revision.parse().ok()?,
            name: name.clone(),
        }),
        [action, account, revision, name, remote, request] if action == "prepare" => {
            Some(Command::PrepareLocal {
                account: account.parse().ok()?,
                revision: revision.parse().ok()?,
                name: name.clone(),
                remote: remote.parse().ok()?,
                request: request.clone(),
            })
        }
        [action, account, request] => Some(Command::Operation {
            account: account.parse().ok()?,
            request: request.clone(),
            step: step(action)?,
        }),
        _ => None,
    }
}

enum Task {
    Start,
    Autostart,
    TurnOn,
    TurnOff,
    Stop,
    Status {
        json: bool,
    },
    Problems {
        json: bool,
    },
    Snapshot,
    Short(Short, String),
    Login,
    Logout,
    Watch,
    Add {
        remote: String,
        local: String,
        yes: bool,
    },
    Remove {
        name: String,
        yes: bool,
    },
    Apply {
        yes: bool,
    },
    Send(Command),
}

fn task(args: &[String]) -> Result<Task, Failure> {
    let wrong = || args::wrong(args);
    let words: Vec<_> = args.iter().map(String::as_str).collect();
    if let Some((command, name)) = crate::short::parse(&words) {
        return Ok(Task::Short(command, name));
    }
    let (flags, rest): (Vec<&str>, Vec<_>) = words.iter().partition(|word| **word == "--yes");
    let yes = flags.len() == 1;
    Ok(match words.as_slice() {
        ["add", ..] => match rest[1..] {
            [remote, local] if flags.len() < 2 => Task::Add {
                remote: remote.to_owned(),
                local: local.to_owned(),
                yes,
            },
            _ => return Err(wrong()),
        },
        ["remove", ..] => match rest[1..] {
            [name] if flags.len() < 2 => Task::Remove {
                name: name.to_owned(),
                yes,
            },
            _ => return Err(wrong()),
        },
        ["apply", ..] if rest.len() == 1 && flags.len() < 2 => Task::Apply { yes },
        ["start"] => Task::Start,
        ["stop"] => Task::Stop,
        ["autostart"] => Task::Autostart,
        ["autostart", "on"] => Task::TurnOn,
        ["autostart", "off"] => Task::TurnOff,
        ["status"] => Task::Status { json: false },
        ["problems"] => Task::Problems { json: false },
        ["status", "--json"] | ["--json", "status"] => Task::Status { json: true },
        ["problems", "--json"] | ["--json", "problems"] => Task::Problems { json: true },
        ["snapshot"] => Task::Snapshot,
        ["login"] => Task::Login,
        ["logout"] => Task::Logout,
        ["tui"] => Task::Watch,
        ["restore"] => Task::Send(Command::Restore),
        ["operation", ..] => Task::Send(operation(&args[1..]).ok_or_else(wrong)?),
        ["plan", account, name] => Task::Send(Command::Plan {
            account: account.parse().map_err(|_| wrong())?,
            name: (*name).to_owned(),
        }),
        ["folders", ..] => Task::Send(folder_command(args)?),
        _ => Task::Send(crate::settings::parse(args).ok_or_else(wrong)?),
    })
}

/// The saved stop decides at each login, so a stopped Sync stays off.
fn turned_on(service: &Service, runs: &Runs) -> String {
    let (on, plan) = (autostart::ON, runs.plan());
    match service.status() {
        Ok(Err(Off::Stopped(_))) => format!(
            "{on} Sync is stopped, and stays off after a login too, until you run \"putio-sync start\"."
        ),
        Ok(Err(off)) => format!("{on} {}\n{plan}", off.text()),
        _ => format!("{on}\n{plan}"),
    }
}

fn execute(profile: Option<std::path::PathBuf>, args: &[String]) -> Result<(), Failure> {
    let task = match task(args) {
        Err(wrong @ Failure::Usage(_)) => return Err(wrong),
        task => task,
    };
    let service = Service::new(profile)?;
    let task = task?;
    match task {
        Task::Start => {
            service.start()?;
            say(&closing(&service, "Sync is running.", service.complete()))
        }
        Task::Autostart => {
            let login = service.registration()?;
            match login.text() {
                text if text == autostart::ON => say(&turned_on(&service, &login.runs())),
                text => say(&text),
            }
        }
        Task::TurnOn => {
            let runs = service.turn_on()?;
            say(&turned_on(&service, &runs))
        }
        Task::TurnOff => {
            service.turn_off()?;
            match service.status() {
                Ok(Ok(_)) => {
                    let goes = match cfg!(target_os = "linux") {
                        true => "Sync goes on, but does not start again by itself.",
                        false => "Sync goes on.",
                    };
                    let text = format!("{} {goes}", autostart::OFF);
                    say(&closing(&service, &text, None))
                }
                _ => say(autostart::OFF),
            }
        }
        Task::Stop => {
            use crate::service::Stop;
            let text = "Stopped. Sync stays off until you run \"putio-sync start\".";
            match service.stop()? {
                Stop::Saved(Some(notice)) => say(&format!("{text}\n{notice}")),
                Stop::Saved(None) => say(text),
                Stop::Unused => say("Sync was never started here, so there is nothing to stop."),
            }
        }
        Task::Status { json } => status(&service, json),
        Task::Problems { json } => problems(&service, json),
        Task::Snapshot => match service.status()? {
            Ok(snapshot) => say(&describe(snapshot)),
            Err(off) => Err(Failure::NotRunning(off.text())),
        },
        Task::Short(command, name) => crate::short::run(&service, command, name),
        Task::Login => login(&service),
        Task::Logout => {
            service.logout()?;
            say("Signed out. Folder pairs are paused.")
        }
        Task::Add { remote, local, yes } => crate::folder::add(&service, &remote, &local, yes),
        Task::Remove { name, yes } => crate::folder::remove(&service, &name, yes),
        Task::Apply { yes } => crate::folder::edits(&service, yes),
        Task::Watch => {
            service.join()?;
            Ok(watch(&service)?)
        }
        Task::Send(command) => say(&describe(service.send(command)?)),
    }
}

pub fn run() -> ExitCode {
    let result = args::parse(env::args_os().skip(1)).and_then(|request| match request {
        Request::Help => say(&args::help()),
        Request::Version => say(concat!("putio-sync ", env!("CARGO_PKG_VERSION"))),
        Request::Run { profile, args } => execute(profile, &args),
    });
    let Err(failure) = result else {
        return ExitCode::SUCCESS;
    };
    let text = visible(failure.text());
    if matches!(failure, Failure::NotRunning(_)) {
        let _ = writeln!(io::stdout(), "{text}");
    } else {
        let _ = writeln!(io::stderr(), "{text}");
    }
    ExitCode::from(failure.code())
}

#[test]
fn a_folder_pair_shows_only_the_downloads_it_has() {
    let pair = |downloads| Pair {
        name: "films".into(),
        local: "/films".into(),
        remote: 1,
        remote_path: None,
        mode: Mode::Download,
        download_limit_kib: None,
        exclude: Vec::new(),
        paused: false,
        unavailable: None,
        waiting_for_open: false,
        too_large: false,
        state: None,
        files: None,
        problems: 0,
        downloads,
    };
    let shown = |downloads| {
        let mut text = String::new();
        render_pair(&mut text, &pair(downloads), 512);
        text.lines().skip(2).map(str::to_owned).collect::<Vec<_>>()
    };
    assert_eq!(shown(None), [""; 0]);
    let mut downloads = Downloads {
        running: 2,
        waiting: 4998,
        held: 1,
        received: 1_572_864,
        total: 10_485_760,
    };
    assert_eq!(
        shown(Some(downloads)),
        ["  Downloading: 2 (1.5 of 10.0 MiB) | Waiting: 4998 | Failed three times: 1"]
    );
    (downloads.running, downloads.held) = (0, 0);
    assert_eq!(shown(Some(downloads)), ["  Waiting: 4998"]);
}

#[test]
fn a_displayed_preview_stays_and_shows_current_progress() {
    let snapshot = |cursor, received| Snapshot {
        cursor,
        stopped: false,
        operation: None,
        account: Some(7),
        user: None,
        link: None,
        revision: 1,
        download_limit_kib: 100,
        warning: None,
        notice: None,
        problems: 0,
        folders: Some(sync_client::Folders {
            activity: vec![sync_client::ActivityFile {
                cancel: None,
                pair: "films".into(),
                path: "movie.mkv".into(),
                state: sync_client::ActivityState::Downloading {
                    received,
                    total: 10_485_760,
                },
            }],
            account: 7,
            choices: Vec::new(),
            next: None,
            exclude: Vec::new(),
            pairs: vec![Pair {
                name: "films".into(),
                local: "/films".into(),
                remote: 1,
                remote_path: None,
                mode: Mode::Download,
                download_limit_kib: None,
                exclude: Vec::new(),
                paused: false,
                unavailable: None,
                waiting_for_open: false,
                too_large: false,
                state: None,
                files: None,
                problems: 0,
                downloads: Some(Downloads {
                    running: 1,
                    received,
                    total: 10_485_760,
                    ..Downloads::default()
                }),
            }],
            preview: None,
            plan: None,
            problems: None,
        }),
        answer: None,
    };
    let mut shown = snapshot(1, 0);
    let folders = shown.folders.as_mut().expect("folders");
    folders.choices = vec![(5, "Extras".into())];
    folders.next = Some((0, 5));
    folders.preview = Some(sync_client::Preview {
        token: "preview-token".into(),
        exclude: Vec::new(),
        pairs: Vec::new(),
        removed: Vec::new(),
        total: 0,
        observations: Vec::new(),
        next: None,
    });
    folders.plan = Some(sync_client::Plan {
        name: "films".into(),
        token: "plan-token".into(),
        total: 0,
        items: Vec::new(),
        next: Some(3),
    });
    let text = render(kept(&shown, snapshot(2, 5_242_880)).expect("still shown"));
    for part in [
        "(5.0 of 10.0 MiB)",
        "folders apply preview-token",
        "folders more plan-token 3",
        "Extras",
        "folders list 7 0 5",
    ] {
        assert!(text.contains(part), "{part}: {text}");
    }
    let changes: [fn(&mut Snapshot); 3] = [
        |snapshot| snapshot.revision = 2,
        |snapshot| snapshot.stopped = true,
        |snapshot| snapshot.folders = None,
    ];
    for change in changes {
        let mut current = snapshot(2, 0);
        change(&mut current);
        assert_eq!(kept(&shown, current), None);
    }
}

#[test]
fn a_plan_lists_deleted_files_apart_from_its_changes() {
    let item = |path: &str, remote, action| sync_client::PlanItem {
        path: path.into(),
        remote: Some(remote),
        action,
    };
    let shown = |total, items: Vec<_>| {
        let text = render(Snapshot {
            cursor: 1,
            stopped: false,
            operation: None,
            account: Some(7),
            user: None,
            link: None,
            revision: 1,
            download_limit_kib: 100,
            warning: None,
            notice: None,
            problems: 0,
            folders: Some(sync_client::Folders {
                activity: Vec::new(),
                account: 7,
                choices: Vec::new(),
                next: None,
                exclude: Vec::new(),
                pairs: vec![Pair {
                    name: "films".into(),
                    local: "/films".into(),
                    remote: 1,
                    remote_path: None,
                    mode: Mode::Download,
                    download_limit_kib: None,
                    exclude: Vec::new(),
                    paused: false,
                    unavailable: None,
                    waiting_for_open: false,
                    too_large: false,
                    state: None,
                    files: None,
                    problems: 0,
                    downloads: None,
                }],
                preview: None,
                plan: Some(sync_client::Plan {
                    name: "films".into(),
                    token: "plan-token".into(),
                    total,
                    items,
                    next: None,
                }),
                problems: None,
            }),
            answer: None,
        });
        let plan = text.split_once("No files changed.\n").expect("a plan").1;
        plan.lines().map(str::to_owned).collect::<Vec<_>>()
    };
    let deleted = || item("Show/01.mkv", 42, Action::Deleted);
    let hint = "Download again with: folders restore 7 films REMOTE";
    let ids = "Use the file ID to restore a deleted file or cancelled update. A folder ID restores both kinds below it.";
    let folder = item("Show", 41, Action::DeletedInside);
    assert_eq!(
        shown(
            1,
            vec![item("new.mkv", 43, Action::Download), folder, deleted()]
        ),
        [
            "Changes proposed: 1.",
            "Download | \"new.mkv\" | remote 43",
            "Folder with files to restore | \"Show\" | remote 41",
            "Deleted here, kept on put.io | \"Show/01.mkv\" | remote 42",
            hint,
            ids,
        ]
    );
    assert_eq!(shown(0, vec![deleted()])[0], "No changes proposed.");
    assert_eq!(shown(0, Vec::new()), ["No changes proposed."]);
    let args = ["folders", "restore", "7", "films", "42"].map(str::to_owned);
    assert!(matches!(
        folder_command(&args),
        Ok(Command::RestoreDeleted { account: 7, name, remote: 42 }) if name == "films"
    ));
}

#[test]
fn names_cannot_change_the_terminal_and_stay_readable() {
    let evil = "a\u{1b}[2J\r\u{7}\u{7f}\u{9b}\u{61c}\u{200e}\u{202e}\u{2066}\u{2029}b";
    let shown = r"a\u{1b}[2J\r\u{7}\u{7f}\u{9b}\u{61c}\u{200e}\u{202e}\u{2066}\u{2029}b";
    let names = "Şarkı I\u{307}s\u{327} 日本語 か\u{3099} ❤\u{fe0f} 👨\u{200d}👩\u{200d}👧 עברית";
    let name = format!("{evil} {names}");
    let pair = || Pair {
        name: name.clone(),
        local: name.clone().into(),
        remote: 1,
        remote_path: Some(name.clone().into()),
        mode: Mode::Download,
        download_limit_kib: None,
        exclude: vec![name.clone()],
        paused: false,
        unavailable: Some(name.clone()),
        waiting_for_open: false,
        too_large: false,
        state: None,
        files: None,
        problems: 0,
        downloads: None,
    };
    let text = render(Snapshot {
        cursor: 1,
        stopped: false,
        operation: Some(sync_client::Operation {
            request: name.clone(),
            pair: name.clone(),
            remote: 1,
            local: name.clone(),
            outcome: sync_client::Outcome::Staged,
            retry: Some(sync_client::Retry {
                attempts: 1,
                after: std::time::SystemTime::UNIX_EPOCH,
                message: name.clone(),
            }),
        }),
        account: Some(7),
        user: None,
        link: None,
        revision: 1,
        download_limit_kib: 100,
        warning: Some(format!("First {name}\nSecond {name}")),
        notice: None,
        problems: 0,
        folders: Some(sync_client::Folders {
            activity: Vec::new(),
            account: 7,
            choices: vec![(5, name.clone().into())],
            next: None,
            exclude: vec![name.clone()],
            pairs: vec![pair()],
            preview: Some(sync_client::Preview {
                token: name.clone(),
                exclude: vec![name.clone()],
                pairs: vec![pair()],
                removed: vec![name.clone()],
                total: 1,
                observations: vec![sync_client::Observation {
                    pair: name.clone(),
                    remote_id: None,
                    path: name.clone().into(),
                    directory: false,
                    excluded: false,
                }],
                next: Some(1),
            }),
            plan: Some(sync_client::Plan {
                name: name.clone(),
                token: name.clone(),
                total: 1,
                items: vec![sync_client::PlanItem {
                    path: name.clone().into(),
                    remote: None,
                    action: Action::Deleted,
                }],
                next: Some(1),
            }),
            problems: None,
        }),
        answer: None,
    });
    assert_eq!(text.chars().find(|c| hidden(*c) && *c != '\n'), None);
    let escaped = text.matches(shown).count();
    assert_eq!(text.matches(&format!("{shown} {names}")).count(), escaped);
    assert_eq!(escaped, text.matches(names).count());
    assert!(escaped > 20, "{escaped}: {text}");
    let warning = format!("\nFirst {shown} {names}\nSecond {shown} {names}\n");
    assert!(text.contains(&warning), "{text}");
    assert_eq!(quoted("a\n\"b\"\\c"), r#""a\n\"b\"\\c""#);
}
