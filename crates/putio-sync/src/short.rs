//! Commands that need only the name of a folder. The running Sync knows the account and revision.

use crate::failure::Failure;
use crate::service::Service;
use crate::terminal::say;
use sync_client::{Action, Command, Folders, Pair, PlanItem, Snapshot, call};

/// A client can end the list that another one reads.
const TRIES: usize = 3;

/// A name can hold a line break, and must not look like a line of this program.
pub fn one_line(text: &str) -> String {
    text.replace('\n', r"\n")
}

pub fn number(value: u64) -> String {
    let digits = value.to_string();
    let mut text = String::new();
    for (at, digit) in digits.chars().enumerate() {
        if at > 0 && (digits.len() - at).is_multiple_of(3) {
            text.push(',');
        }
        text.push(digit);
    }
    text
}

pub fn count(count: u64, thing: &str) -> String {
    let end = if count == 1 { "" } else { "s" };
    format!("{} {thing}{end}", number(count))
}

type Page<T> = (String, Vec<T>, Option<u64>);

/// Read a list to its end. A list that another client ended starts again.
pub fn pages<T>(
    first: impl Fn() -> Result<Snapshot, Failure>,
    service: &Service,
    page: impl Fn(Folders) -> Option<Page<T>>,
) -> Result<Vec<T>, Failure> {
    let none = || Failure::Failed("Sync gave no answer to this command. Try again.".into());
    let page = |seen: Snapshot| seen.folders.and_then(&page).ok_or_else(none);
    let mut tries = 0;
    'list: loop {
        tries += 1;
        let (mut token, mut items, mut next) = page(first()?)?;
        while let Some(after) = next {
            match call(service.profile(), Command::More { token, after }) {
                Err(_) if tries < TRIES => continue 'list,
                seen => {
                    let more;
                    (token, more, next) = page(seen?)?;
                    items.extend(more);
                }
            }
        }
        return Ok(items);
    }
}

pub enum Change {
    Pause,
    Resume,
    Retry,
    Restore(u64),
}

pub enum Short {
    Plan,
    Change(Change),
}

/// `None` for every other command, also for the long form of one of these.
pub fn parse(args: &[&str]) -> Option<(Short, String)> {
    let (command, name) = match args {
        ["plan", name] => (Short::Plan, name),
        ["folders", "pause", name] => (Short::Change(Change::Pause), name),
        ["folders", "resume", name] => (Short::Change(Change::Resume), name),
        ["folders", "retry", name] => (Short::Change(Change::Retry), name),
        ["folders", "restore", name, id] => {
            let id = id.parse().ok()?;
            (Short::Change(Change::Restore(id)), name)
        }
        _ => return None,
    };
    // The name of an option is a mistake, and must not start Sync.
    (!name.starts_with("--")).then(|| (command, (*name).to_owned()))
}

/// The account and revision, once this folder is known. This starts Sync and signs in if needed.
fn find(service: &Service, command: &Short, name: &str) -> Result<(u64, u64), Failure> {
    let mut seen = service.send(Command::Snapshot)?;
    if seen.account.is_none() || seen.folders.is_none() {
        seen = service.send(Command::Folders)?;
    }
    let account = seen.account.ok_or_else(|| {
        let why = seen.warning.unwrap_or_default();
        Failure::Failed(one_line(why.lines().last().unwrap_or("Not signed in.")))
    })?;
    let pairs = seen.folders.map(|folders| folders.pairs);
    let names: Vec<_> = pairs
        .iter()
        .flatten()
        .map(|pair: &Pair| &*pair.name)
        .collect();
    let found = pairs.iter().flatten().find(|pair| pair.name == name);
    if let Some(pair) = found {
        let any = matches!(command, Short::Change(Change::Pause | Change::Resume));
        if pair.paused && !any {
            return Err(Failure::Failed(format!(
                "{name} is paused. First run \"putio-sync folders resume {name}\"."
            )));
        }
        return Ok((account, seen.revision));
    }
    let mut text = format!("There is no folder named {}.", one_line(name));
    if !names.is_empty() {
        text.push_str(&format!(" Your folders: {}.", names.join(", ")));
    }
    Err(Failure::Failed(text))
}

fn label(action: Action) -> &'static str {
    match action {
        Action::Checking => "Checking",
        Action::Unlisted => "No checksum yet",
        Action::FolderName => "Folder name",
        Action::SamePath => "Same path",
        Action::CancelledUpdate => "Update cancelled",
        Action::Deleted | Action::DeletedInside => "Deleted here",
        Action::Download => "Download",
        Action::Upload => "Upload",
        Action::Conflict => "Conflict",
        Action::Blocked => "Blocked",
        Action::RenameLocal => "Rename here",
        Action::ReviewMissingLocal => "Missing here",
        Action::ReviewMissingRemote => "Missing on put.io",
    }
}

fn plan_text(name: &str, items: &[PlanItem]) -> String {
    let (gone, changes): (Vec<_>, Vec<_>) = items.iter().partition(|item| item.action.restorable());
    let path = |item: &PlanItem| one_line(&item.path.to_string_lossy());
    let mut lines = vec![match changes.len() as u64 {
        0 => format!("No changes for {name}."),
        some => format!(
            "{} for {name}. This only shows them.",
            count(some, "change")
        ),
    }];
    let width = changes.iter().map(|item| label(item.action).len()).max();
    let width = width.unwrap_or(0) + 3;
    for item in changes {
        lines.push(format!("  {:width$}{}", label(item.action), path(item)));
    }
    if !gone.is_empty() {
        let updates = gone
            .iter()
            .any(|item| item.action == Action::CancelledUpdate);
        lines.push(if updates {
            "\nAvailable to restore:".into()
        } else {
            "\nDeleted here, kept on put.io:".into()
        });
        for item in gone {
            let id = item.remote.map_or("-".into(), |id| id.to_string());
            let note = match item.action {
                Action::CancelledUpdate => " (update cancelled, previous version kept)",
                Action::Deleted if updates => " (deleted here)",
                Action::DeletedInside => "/ (all deleted files and cancelled updates in it)",
                _ => "",
            };
            lines.push(format!("{id:>10}   {}{note}", path(item)));
        }
        lines.push(format!(
            "To download one again: putio-sync folders restore {name} ID"
        ));
    }
    lines.join("\n")
}

#[test]
fn a_cancelled_update_is_available_to_restore() {
    let item = PlanItem {
        path: "film".into(),
        remote: Some(2),
        action: Action::CancelledUpdate,
    };
    assert_eq!(
        plan_text("films", &[item]),
        "No changes for films.\n\nAvailable to restore:\n         2   film (update cancelled, previous version kept)\nTo download one again: putio-sync folders restore films ID"
    );
}

pub fn run(service: &Service, command: Short, name: String) -> Result<(), Failure> {
    // This is most likely a wrong option, so it must not start Sync.
    if name.starts_with('-')
        && let Err(off) = service.status()?
    {
        return Err(Failure::NotRunning(off.text()));
    }
    let (account, revision) = find(service, &command, &name)?;
    let change = match command {
        Short::Change(change) => change,
        Short::Plan => {
            let name = &name;
            let items = pages(
                || {
                    let name = name.clone();
                    service.send(Command::Plan { account, name })
                },
                service,
                |folders| folders.plan.map(|page| (page.token, page.items, page.next)),
            )?;
            return say(&plan_text(name, &items));
        }
    };
    let shown = name.clone();
    let (command, answer) = match change {
        Change::Pause | Change::Resume => {
            let paused = matches!(change, Change::Pause);
            let answer = if paused { "is paused" } else { "is on again" };
            let command = Command::Pause {
                account,
                revision,
                name,
                paused,
            };
            (command, format!("{shown} {answer}."))
        }
        Change::Retry => (
            Command::Retry { account, name },
            format!("Sync tries the failed downloads of {shown} again."),
        ),
        Change::Restore(remote) => {
            let command = Command::RestoreDeleted {
                account,
                name,
                remote,
            };
            (command, "Sync downloads it again.".into())
        }
    };
    service.send(command)?;
    say(&answer)
}
