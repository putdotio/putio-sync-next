//! `status` and `problems`. They never start Sync and never ask anything.

use crate::failure::Failure;
use crate::report::{Files, Folder, Problem, Problems, State, Status, Sync};
use crate::service::Service;
use crate::short::{count, number, one_line, pages};
use crate::terminal::{hidden, say};
use std::cell::RefCell;
use std::time::{SystemTime, UNIX_EPOCH};
use sync_client::{Command, call};

fn json(report: &impl serde::Serialize) -> Result<String, Failure> {
    let text = serde_json::to_string_pretty(report);
    let text = text.map_err(|error| Failure::Failed(error.to_string()))?;
    let mut shown = String::with_capacity(text.len());
    for c in text.chars() {
        // Every hidden character is in the range of one escape.
        match hidden(c) && c != '\n' {
            true => shown.push_str(&format!("\\u{:04x}", u32::from(c))),
            false => shown.push(c),
        }
    }
    Ok(shown)
}

fn progress(files: &Files, rest: &str) -> String {
    let (here, total) = (number(files.here), count(files.total, "file"));
    format!("{here} of {total}, {rest}")
}

fn folder(folder: &Folder) -> String {
    let name = &folder.name;
    let files = folder.files.filter(|files| files.total > 0);
    let all = files.map_or("No files".into(), |files| count(files.total, "file"));
    match (folder.state, files) {
        (State::Paused, _) => format!("Paused. Run \"putio-sync folders resume {name}\"."),
        (State::Unavailable, _) => "Not available. Run \"putio-sync problems\".".into(),
        (State::TooLarge, _) => "Stopped, too large. Run \"putio-sync problems\".".into(),
        (State::PlanOnly, _) => {
            format!("Two-way, shows only a plan for now. Run \"putio-sync plan {name}\".")
        }
        (State::UpToDate, _) => format!("{all}, up to date"),
        (State::Looking, Some(files)) => progress(&files, "looking for changes"),
        (State::Checking, Some(files)) => {
            let rest = match files.checking {
                0 => "checking files that were already here".into(),
                1 => "checking 1 that was already here".into(),
                some => format!("checking {} that were already here", number(some)),
            };
            progress(&files, &rest)
        }
        (State::Downloading, Some(files)) if files.downloading > 0 => progress(
            &files,
            &format!("{} downloading", number(files.downloading)),
        ),
        (State::Downloading, Some(files)) => {
            progress(&files, &format!("{} to download", number(files.waiting)))
        }
        (State::Waiting, Some(files)) => {
            progress(&files, &format!("{} waiting", number(files.waiting)))
        }
        (State::Problems, Some(files)) if files.held_back > 0 => {
            progress(&files, &format!("{} held back", number(files.held_back)))
        }
        (State::Problems, _) => format!("{all}, all here"),
        (_, None) => "Looking for changes".into(),
    }
}

fn status_text(status: &Status) -> String {
    let mut lines = Vec::new();
    let folders = status.folders.as_deref().unwrap_or_default();
    let widest = folders.iter().map(|one| one.name.len()).max();
    let width = widest.unwrap_or(0) + 3;
    for one in folders {
        lines.push(format!("{:width$}{}", one.name, folder(one)));
    }
    if status.folders.as_ref().is_some_and(Vec::is_empty) {
        lines.push("No folders yet. Add one, for example: putio-sync add /Movies ~/Movies".into());
    }
    if let Some(count @ 1..) = status.problems {
        let count = number(count);
        lines.push(format!("Problems: {count}. Run \"putio-sync problems\"."));
    }
    lines.extend(status.message.iter().map(|text| one_line(text)));
    if status.signed_in == Some(true) {
        let user = status.user.as_deref().map(one_line);
        lines.push(user.map_or("Signed in.".into(), |user| format!("Signed in as {user}.")));
    }
    lines.join("\n")
}

fn again(at: Option<u64>, now: u64) -> String {
    let Some(at) = at else {
        return "Sync waits for you.".into();
    };
    let wait = at.saturating_sub(now);
    let minutes = wait.div_ceil(60);
    let when = match (wait, minutes / 60, minutes % 60) {
        (0, ..) => "now".into(),
        (1..60, ..) => "in less than a minute".into(),
        (_, 0, minutes) => format!("in {minutes} min"),
        (_, hours, 0) => format!("in {hours} h"),
        (_, hours, minutes) => format!("in {hours} h {minutes} min"),
    };
    format!("Sync tries again {when}.")
}

fn problem(problem: &Problem, now: u64) -> String {
    let folder = problem.folder.as_deref().unwrap_or("All folders");
    let files = problem.files;
    // These name a folder, or one path of several files.
    let whole = matches!(
        problem.reason,
        "folder_taken" | "folder_name" | "folder_case" | "same_path"
    );
    let place = match &problem.path {
        Some(path) if files < 2 => format!(": {}", one_line(path)),
        Some(path) if whole => format!(": {}, {}", one_line(path), count(files, "file")),
        Some(path) => format!(": {} and {}", one_line(path), count(files - 1, "more file")),
        None if files > 0 => format!(": {}", count(files, "file")),
        None => String::new(),
    };
    let (text, again) = (one_line(&problem.text), again(problem.retry_at, now));
    format!("{folder}{place}\n  {text}\n  {again}\n")
}

fn problems_text(report: &Problems) -> String {
    let problems = report.problems.as_deref().unwrap_or_default();
    let message = report.message.as_deref().map(one_line);
    if problems.is_empty() {
        return message.unwrap_or("No problems.".into());
    }
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    let now = now.unwrap_or_default().as_secs();
    let mut parts: Vec<_> = problems.iter().map(|one| problem(one, now)).collect();
    let total = format!("{}.", count(problems.len() as u64, "problem"));
    let last: Vec<_> = [total].into_iter().chain(message).collect();
    parts.push(last.join("\n"));
    parts.join("\n")
}

pub fn status(service: &Service, as_json: bool) -> Result<(), Failure> {
    let status = service.status()?.map_or_else(Status::from, Status::from);
    let mut text = match as_json {
        true => json(&status)?,
        false => status_text(&status),
    };
    let folders = status.folders.as_ref().is_some_and(|all| !all.is_empty());
    if !as_json && folders && service.lacks_autostart() {
        text.push_str(
            "\nSync does not start at login. To turn it on, run: putio-sync autostart on",
        );
    }
    match status.sync {
        Sync::Running => say(&text),
        _ => Err(Failure::NotRunning(text)),
    }
}

fn not_running(status: Status, as_json: bool) -> Result<Failure, Failure> {
    Ok(Failure::NotRunning(match as_json {
        true => json(&status.with(None))?,
        false => status_text(&status),
    }))
}

/// Exit code 0 means that the list could be read, also when it has entries.
pub fn problems(service: &Service, as_json: bool) -> Result<(), Failure> {
    let seen = service.status()?;
    let account = seen.as_ref().ok().and_then(|seen| seen.account);
    let status = seen.map_or_else(Status::from, Status::from);
    if status.sync != Sync::Running {
        return Err(not_running(status, as_json)?);
    }
    let (Some(account), true) = (account, status.folders.is_some()) else {
        let message = status.message.unwrap_or_default();
        return Err(Failure::Failed(one_line(&message)));
    };
    // The list can wait for another command, so its own view is newer.
    let newer = RefCell::new(None);
    let first = || {
        let seen = call(service.profile(), Command::Problems { account })?;
        newer.replace(Some(Status::from(seen.clone())));
        Ok(seen)
    };
    let found = pages(first, service, |folders| {
        let page = folders.problems?;
        Some((page.token, page.items, page.next))
    });
    let found = match found {
        Ok(found) => found,
        Err(failure) => {
            let now = service.status()?.map_or_else(Status::from, Status::from);
            return Err(match now.sync {
                Sync::Running => failure,
                _ => not_running(now, as_json)?,
            });
        }
    };
    let status = newer.take().unwrap_or(status);
    let found: Vec<_> = found.into_iter().map(Problem::from).collect();
    let report: Problems = status.with(Some(found));
    say(&match as_json {
        true => json(&report)?,
        false => problems_text(&report),
    })
}
