use std::io::{self, IsTerminal, Read, Write};
use std::path::Path;
use std::sync::mpsc;
use std::time::Duration;
use std::{env, thread};
use sync_client::{Action, Command, Downloads, Mode, Pair, Snapshot, Step, call};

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

fn render_pair(text: &mut String, pair: &Pair) {
    let (mode, direction) = match pair.mode {
        Mode::Download => ("download", "←"),
        Mode::TwoWay => ("two-way", "↔"),
    };
    let remote = pair
        .remote_path
        .as_ref()
        .map(|p| format!("{p:?}"))
        .unwrap_or_else(|| "unavailable".into());
    text.push_str(&format!(
        "\n{} | {mode} | {:?} {direction} {remote} (ID {})",
        pair.name, pair.local, pair.remote
    ));
    if let Some(kib) = pair.download_limit_kib {
        text.push_str(&format!(" | {kib} KiB/s"));
    }
    if pair.paused {
        text.push_str(" | Paused manually");
    }
    if let Some(reason) = &pair.unavailable {
        text.push_str(&format!(" | Paused: {reason}"));
    }
    if !pair.exclude.is_empty() {
        text.push_str(&format!("\n  Exclude: {:?}", pair.exclude));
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
        if let Some(folders) = snapshot.folders.as_mut() {
            folders.preview = None;
            folders.plan = None;
            folders.choices.clear();
            folders.next = None;
            for pair in &mut folders.pairs {
                pair.downloads = None;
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
    let mut text = crate::settings::summary(&snapshot);
    if snapshot.stopped {
        text.push_str("\nSync stopped. Run start to resume.");
    }
    if let Some(op) = snapshot.operation {
        text.push_str(&format!(
            "\nRequest {} | {:?} | {} | remote {} | {:?}",
            op.request, op.outcome, op.pair, op.remote, op.local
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
            "\nAccount {} | Exclude: {:?}",
            view.account, view.exclude
        ));
        for pair in &view.pairs {
            render_pair(&mut text, pair);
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
            let deleted = plan.items.iter().any(|item| item.action == Action::Deleted);
            for item in plan.items {
                let action = match item.action {
                    Action::Checking => "Checking existing file",
                    Action::Unlisted => "Waiting for a checksum from put.io",
                    Action::FolderName => "Rename a folder in its path on put.io to download",
                    Action::Deleted => "Deleted here, kept on put.io",
                    Action::DeletedInside => "Folder with deleted files",
                    Action::Download => "Download",
                    Action::Upload => "Upload",
                    Action::Conflict => "Conflict: keep both copies",
                    Action::Blocked => "Blocked: check the destination name",
                    Action::RenameLocal => "Rename local copy",
                    Action::ReviewMissingLocal => "Review missing local copy",
                    Action::ReviewMissingRemote => "Review missing remote copy",
                };
                text.push_str(&format!("\n{action} | {:?}", item.path));
                if let Some(id) = item.remote {
                    text.push_str(&format!(" | remote {id}"));
                }
            }
            if deleted {
                text.push_str(&format!(
                    "\nDownload again with: folders restore {} {} REMOTE\nREMOTE is the ID of a deleted file. The ID of a folder returns every deleted file below it.",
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
                text.push_str(&format!("\n  {id}  {path:?}"));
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
                "\nProposed folders | Exclude: {:?}",
                preview.exclude
            ));
            for name in preview.removed {
                text.push_str(&format!("\nRemove pair {name} and keep both copies."));
            }
            for pair in &preview.pairs {
                render_pair(&mut text, pair);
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
                    "\n{} | {source} {kind} | {action} | {:?}",
                    item.pair, item.path
                ));
            }
            if let Some(after) = preview.next {
                text.push_str(&format!(
                    "\nNext page: folders more {} {after}",
                    preview.token
                ));
            }
            text.push_str(&format!("\nExcluded copies stay in place. After you apply, download folders start to download. Two-way folders only show a plan for now.\nConfirm with: folders apply {}", preview.token));
        }
    }
    text
}

fn watch(profile: &Path) -> io::Result<()> {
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
    loop {
        let current = match call(profile, Command::Snapshot) {
            Ok(snapshot) => {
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
                "Disconnected. Reconnecting…".to_owned()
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
                if line.trim() != "status" {
                    let args: Vec<_> = line.splitn(5, ' ').map(str::to_owned).collect();
                    match folder_command(&args).and_then(|cmd| call(profile, cmd)) {
                        Ok(snapshot) => {
                            proposal = snapshot.folders.is_some().then_some(snapshot);
                        }
                        Err(err) => message = format!("\n{err}"),
                    }
                }
                previous.clear();
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(()),
            Err(mpsc::RecvTimeoutError::Timeout) => (),
        }
    }
}

fn folder_command(args: &[String]) -> io::Result<Command> {
    let usage = || {
        io::Error::other(
            "Use folders [list ACCOUNT PARENT [AFTER] | preview ACCOUNT REVISION FILE | more TOKEN AFTER | apply TOKEN | pause ACCOUNT REVISION NAME | resume ACCOUNT REVISION NAME | retry ACCOUNT NAME | restore ACCOUNT NAME REMOTE]",
        )
    };
    let [cmd, rest @ ..] = args else {
        return Err(usage());
    };
    if cmd != "folders" {
        return Err(usage());
    }
    let number = |arg: &str| arg.parse().map_err(|_| usage());
    match rest {
        [] => Ok(Command::Folders),
        [op, account, parent, rest @ ..] if op == "list" && rest.len() <= 1 => {
            Ok(Command::Browse {
                account: number(account)?,
                parent: number(parent)?,
                after: rest.first().map(|value| number(value)).transpose()?,
            })
        }
        [op, account, revision, file] if op == "preview" => {
            let mut config = String::new();
            std::fs::File::open(file)?
                .take(65537)
                .read_to_string(&mut config)?;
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

fn login(profile: &Path) -> io::Result<()> {
    if !io::stdout().is_terminal() {
        return Err(io::Error::other("Open a terminal to display a link code."));
    }
    let link = call(profile, Command::Login)?
        .link
        .ok_or_else(|| io::Error::other("Missing link code."))?;
    println!("Enter {} at https://app.put.io/link", link.code);
    io::stdout().flush()?;
    for _ in 0..60 {
        thread::sleep(Duration::from_secs(2));
        let result = call(
            profile,
            Command::Check {
                ticket: link.ticket.clone(),
            },
        )?;
        if result.account.is_some() {
            println!("{}", render(result));
            return Ok(());
        }
    }
    Err(io::Error::other("Link expired. Run login again."))
}

pub fn run() -> io::Result<()> {
    let usage = || {
        io::Error::other(
            "Use --profile DIR login | restore | logout | status | stop | start | tui | folders | plan ACCOUNT NAME | set-limit KIB REVISION\nFixture only: operation rescan ACCOUNT REVISION NAME | operation prepare ACCOUNT REVISION NAME REMOTE REQUEST | operation <inspect|stage|verify|commit|retry|cancel|rollback> ACCOUNT REQUEST",
        )
    };
    let args: Vec<_> = env::args().skip(1).collect();
    let [flag, directory, rest @ ..] = args.as_slice() else {
        return Err(usage());
    };
    if flag != "--profile" {
        return Err(usage());
    }
    let profile = Path::new(directory);
    let command = match rest {
        [cmd] if cmd == "tui" => return watch(profile),
        [cmd] if cmd == "login" => return login(profile),
        [cmd] if cmd == "restore" => Command::Restore,
        [cmd] if cmd == "logout" => {
            call(profile, Command::Logout)?;
            println!("Signed out. Folder pairs are paused.");
            return Ok(());
        }
        [cmd] if cmd == "stop" => Command::Stop,
        [cmd] if cmd == "start" => Command::Start,
        [cmd, action, account, revision, name] if cmd == "operation" && action == "rescan" => {
            Command::RescanLocal {
                account: account.parse().map_err(|_| usage())?,
                revision: revision.parse().map_err(|_| usage())?,
                name: name.clone(),
            }
        }
        [cmd, action, account, revision, name, remote, request]
            if cmd == "operation" && action == "prepare" =>
        {
            Command::PrepareLocal {
                account: account.parse().map_err(|_| usage())?,
                revision: revision.parse().map_err(|_| usage())?,
                name: name.clone(),
                remote: remote.parse().map_err(|_| usage())?,
                request: request.clone(),
            }
        }
        [cmd, action, account, request] if cmd == "operation" => Command::Operation {
            account: account.parse().map_err(|_| usage())?,
            request: request.clone(),
            step: match action.as_str() {
                "inspect" => Step::Inspect,
                "stage" => Step::Stage,
                "verify" => Step::Verify,
                "commit" => Step::Commit,
                "retry" => Step::Retry,
                "cancel" => Step::Cancel,
                "rollback" => Step::Rollback,
                _ => return Err(usage()),
            },
        },
        [cmd, account, name] if cmd == "plan" => Command::Plan {
            account: account.parse().map_err(|_| usage())?,
            name: name.clone(),
        },
        [cmd, ..] if cmd == "folders" => folder_command(rest)?,
        _ => crate::settings::parse(rest).ok_or_else(usage)?,
    };
    println!("{}", render(call(profile, command)?));
    Ok(())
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
        downloads,
    };
    let shown = |downloads| {
        let mut text = String::new();
        render_pair(&mut text, &pair(downloads));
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
        link: None,
        revision: 1,
        download_limit_kib: 100,
        warning: None,
        folders: Some(sync_client::Folders {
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
                downloads: Some(Downloads {
                    running: 1,
                    received,
                    total: 10_485_760,
                    ..Downloads::default()
                }),
            }],
            preview: None,
            plan: None,
        }),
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
            link: None,
            revision: 1,
            download_limit_kib: 100,
            warning: None,
            folders: Some(sync_client::Folders {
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
            }),
        });
        let plan = text.split_once("No files changed.\n").expect("a plan").1;
        plan.lines().map(str::to_owned).collect::<Vec<_>>()
    };
    let deleted = || item("Show/01.mkv", 42, Action::Deleted);
    let hint = "Download again with: folders restore 7 films REMOTE";
    let ids = "REMOTE is the ID of a deleted file. The ID of a folder returns every deleted file below it.";
    let folder = item("Show", 41, Action::DeletedInside);
    assert_eq!(
        shown(
            1,
            vec![item("new.mkv", 43, Action::Download), folder, deleted()]
        ),
        [
            "Changes proposed: 1.",
            "Download | \"new.mkv\" | remote 43",
            "Folder with deleted files | \"Show\" | remote 41",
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
