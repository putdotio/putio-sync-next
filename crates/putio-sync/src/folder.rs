//! `add` and `remove`: show what will happen, ask, then apply.

use crate::failure::{Failure, reason};
use crate::service::Service;
use crate::terminal::{say, visible};
use std::io::{self, IsTerminal, Write};
use std::path::{Component, Path, PathBuf};
use std::{env, fs};
use sync_client::{Addition, Amount, Answer, Command, Found, Removal, Skipped, Snapshot};

fn failed(text: impl ToString) -> Failure {
    Failure::Failed(one_line(&text.to_string()))
}

/// A name can hold a line break, and must not look like a line of this program.
fn one_line(text: &str) -> String {
    text.replace('\n', r"\n")
}

/// Fail before anything is listed when nobody can answer the question.
fn check_terminal(yes: bool) -> Result<(), Failure> {
    if yes || (io::stdin().is_terminal() && io::stdout().is_terminal()) {
        return Ok(());
    }
    Err(Failure::Usage(
        "This command asks before it changes anything, and there is no terminal. Add --yes to confirm.".into(),
    ))
}

/// Only a typed yes counts. Every other answer, and the end of the input, is a no.
fn confirm(question: &str, yes: bool) -> Result<(), Failure> {
    if yes {
        return Ok(());
    }
    let mut out = io::stdout();
    let shown = write!(out, "{} [y/N] ", visible(question)).and_then(|()| out.flush());
    shown.map_err(|error| failed(reason(&error)))?;
    let mut answer = String::new();
    let read = io::stdin().read_line(&mut answer);
    if !answer.ends_with('\n') {
        say("")?;
    }
    if read.is_ok() && matches!(answer.trim().to_lowercase().as_str(), "y" | "yes") {
        return Ok(());
    }
    Err(failed("Nothing changed."))
}

/// The absolute form of a typed path. The service follows the links in it.
fn absolute(typed: &str) -> Result<PathBuf, Failure> {
    let unusable = |error| failed(format!("Cannot use \"{typed}\". {}", reason(&error)));
    let home = env::var_os("HOME").filter(|home| !home.is_empty());
    let mut path = env::current_dir().map_err(unusable)?;
    let mut rest = Path::new(typed);
    if let (Ok(below), Some(home)) = (rest.strip_prefix("~"), home) {
        path.push(home);
        rest = below;
    }
    for part in rest.components() {
        match part {
            Component::CurDir => (),
            Component::ParentDir => {
                match fs::canonicalize(&path) {
                    Err(error) if error.kind() == io::ErrorKind::NotFound => (),
                    found => path = found.map_err(unusable)?,
                }
                path.pop();
            }
            part => path.push(part),
        }
    }
    Ok(path)
}

/// A local path as the user writes it, with `~` for the home folder.
fn short(path: &Path) -> String {
    let home = env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
    let real = fs::canonicalize(&home).unwrap_or_default();
    let homes = [home, real].into_iter();
    let mut homes = homes.filter(|home| home.is_absolute() && home.parent().is_some());
    let below = homes.find_map(|home| path.strip_prefix(home).ok());
    one_line(&match below {
        Some(below) if below.as_os_str().is_empty() => "~".into(),
        Some(below) => format!("~/{}", below.display()),
        None => path.display().to_string(),
    })
}

fn number(value: u64) -> String {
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

fn files(count: u64) -> String {
    match count {
        1 => "1 file".into(),
        count => format!("{} files", number(count)),
    }
}

/// Decimal units, as file managers show them.
fn size(bytes: u64) -> String {
    if bytes == 1 {
        return "1 byte".into();
    }
    let units = ["KB", "MB", "GB", "TB", "PB", "EB"];
    let mut value = bytes as f64;
    let mut unit = "bytes";
    for next in units {
        if value < 999.5 {
            break;
        }
        (value, unit) = (value / 1000.0, next);
    }
    let digits = usize::from(unit != "bytes" && value < 9.95);
    let text = format!("{value:.digits$}");
    format!("{} {unit}", text.strip_suffix(".0").unwrap_or(&text))
}

fn amount(amount: Amount) -> String {
    format!("{}, {}", files(amount.files), size(amount.bytes))
}

fn summary(added: &Addition, account: u64) -> String {
    let (remote, local) = (added.remote_path.display().to_string(), short(&added.local));
    let mut text = format!(
        "Download {} to {local}: {}.",
        one_line(&remote),
        amount(added.download)
    );
    if added.create {
        text.push_str(&format!("\n{local} does not exist yet. Sync creates it."));
    }
    if added.present.files > 0 {
        text.push_str(&format!(
            "\nHere already: {}. Sync checks first, and does not download matching files again.",
            amount(added.present)
        ));
    }
    for (why, count) in &added.skipped {
        let why = match why {
            Skipped::Conflict => {
                "Skipped, because something else has the same name here or on put.io"
            }
            Skipped::Name => "Skipped, because this computer cannot use the name or path",
            Skipped::NoChecksum => "Later, when put.io has checked them",
            Skipped::Excluded => "Skipped by the exclude rules in your settings",
            Skipped::Deleted => "Not downloaded, because you deleted them here before",
        };
        text.push_str(&format!("\n{why}: {}.", files(*count)));
    }
    if added
        .skipped
        .iter()
        .any(|(why, _)| *why == Skipped::Deleted)
    {
        text.push_str(&format!(
            "\nTo get deleted files back, run \"putio-sync plan {account} {}\" after the start.",
            added.name
        ));
    }
    if !added.fits {
        text.push_str(&format!(
            "\nNot enough space: only {} are free there. Sync downloads until the drive is full.",
            size(added.free)
        ));
    }
    text.push_str("\nNothing on put.io will change.");
    text
}

fn farewell(removed: &Removal, seen: &Snapshot) -> String {
    let (name, account) = (one_line(&removed.name), removed.account);
    let folders = seen.folders.as_ref();
    let folders = folders.filter(|folders| folders.account == account);
    let mut pairs = folders.into_iter().flat_map(|folders| &folders.pairs);
    let remote = pairs
        .find(|pair| pair.name == removed.name)
        .and_then(|pair| pair.remote_path.as_ref())
        .map_or("its put.io folder".into(), |path| {
            one_line(&path.display().to_string())
        });
    let user = seen.user.as_ref().filter(|_| seen.account == Some(account));
    let user = user.map_or(account.to_string(), |user| {
        format!("{} ({account})", one_line(user))
    });
    format!(
        "Remove {name}: {remote} to {}.\nput.io account: {user}\nBoth copies stay, here and on put.io. New files no longer arrive.\nFiles that you deleted here stay deleted, also when you add the folder again.\nTo get them back, run \"putio-sync plan {account} {name}\" before you remove it.",
        short(&removed.local)
    )
}

fn answer(snapshot: &mut Snapshot) -> Result<Answer, Failure> {
    match snapshot.answer.take() {
        Some(Answer::Refused(refusal)) => Err(failed(refusal)),
        Some(answer) => Ok(answer),
        None => Err(unexpected()),
    }
}

fn unexpected() -> Failure {
    failed("Sync gave no answer to this command. Try again.")
}

pub fn add(service: &Service, remote: &str, local: &str, yes: bool) -> Result<(), Failure> {
    check_terminal(yes)?;
    let local = absolute(local)?;
    let path = remote.to_owned();
    let mut found = service.send(Command::Find { path })?;
    let remote = match answer(&mut found)? {
        Answer::Found(Found::Folder { id, .. }) => id,
        Answer::Found(other) => return Err(failed(other)),
        _ => return Err(unexpected()),
    };
    let account = found.account.ok_or_else(unexpected)?;
    let mut added = service.send(Command::Add {
        account,
        remote,
        local,
    })?;
    let Answer::Add(added) = answer(&mut added)? else {
        return Err(unexpected());
    };
    say(&summary(&added, account))?;
    confirm("Start?", yes)?;
    service.send(Command::Apply { token: added.token })?;
    // Install Service::autostart() from cli/22-login here, and announce it in `summary`.
    say(if added.download.files > 0 {
        "Downloading. You can close this terminal."
    } else {
        "Started. New files arrive by themselves. You can close this terminal."
    })
}

pub fn remove(service: &Service, name: &str, yes: bool) -> Result<(), Failure> {
    check_terminal(yes)?;
    let mut seen = service.send(Command::Remove {
        account: None,
        name: name.to_owned(),
    })?;
    let Answer::Remove(removed) = answer(&mut seen)? else {
        return Err(unexpected());
    };
    say(&farewell(&removed, &seen))?;
    confirm("Remove?", yes)?;
    let token = removed.token;
    service.send(Command::Apply { token })?;
    say("Removed. Both copies stay.")
}

#[test]
fn amounts_are_short_and_never_round_to_a_thousand() {
    for (bytes, text) in [
        (0, "0 bytes"),
        (1, "1 byte"),
        (999, "999 bytes"),
        (1000, "1 KB"),
        (1_550_000, "1.6 MB"),
        (9_960_000, "10 MB"),
        (999_600_000, "1 GB"),
        (380_000_000_000, "380 GB"),
        (u64::MAX, "18 EB"),
    ] {
        assert_eq!(size(bytes), text);
    }
    let counts = [0, 1, 214, 1000, 32_768, 1_234_567].map(files);
    let expected = [
        "0 files",
        "1 file",
        "214 files",
        "1,000 files",
        "32,768 files",
        "1,234,567 files",
    ];
    assert_eq!(counts, expected);
}

#[test]
fn the_summary_says_everything_that_differs_from_a_plain_download() {
    let count = |files, bytes| Amount { files, bytes };
    let mut added = Addition {
        token: "token".into(),
        name: "Movies".into(),
        local: "/drive/Movies".into(),
        remote: 5,
        remote_path: "/Movies".into(),
        create: false,
        total: count(214, 380_000_000_000),
        present: Amount::default(),
        download: count(214, 380_000_000_000),
        skipped: Vec::new(),
        free: 900_000_000_000,
        fits: true,
    };
    assert_eq!(
        summary(&added, 7),
        "Download /Movies to /drive/Movies: 214 files, 380 GB.\nNothing on put.io will change."
    );
    added.remote_path = "/Mov\nies".into();
    added.present = count(1, 20);
    added.skipped = vec![(Skipped::Conflict, 2), (Skipped::Deleted, 1)];
    (added.create, added.fits, added.free) = (true, false, 100_000_000_000);
    assert_eq!(
        summary(&added, 7),
        "Download /Mov\\nies to /drive/Movies: 214 files, 380 GB.
/drive/Movies does not exist yet. Sync creates it.
Here already: 1 file, 20 bytes. Sync checks first, and does not download matching files again.
Skipped, because something else has the same name here or on put.io: 2 files.
Not downloaded, because you deleted them here before: 1 file.
To get deleted files back, run \"putio-sync plan 7 Movies\" after the start.
Not enough space: only 100 GB are free there. Sync downloads until the drive is full.
Nothing on put.io will change."
    );
}
