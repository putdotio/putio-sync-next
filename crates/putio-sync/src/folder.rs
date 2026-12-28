//! `add`, `remove` and `apply`: show what will happen, ask, then apply.

use crate::autostart::Runs;
use crate::failure::{Failure, reason};
use crate::hold::Hold;
use crate::service::{Link, Service};
use crate::short::{count, one_line};
use crate::terminal::{say, visible};
use std::ffi::OsStr;
use std::io::{self, IsTerminal, Write};
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};
use std::{env, fs, thread};
use sync_client::{
    Addition, Amount, Answer, Changed, Command, EXPIRED, Found, NOT_OPEN, Refusal, Removal, Review,
    Skipped, Snapshot,
};

/// How long `add` and `apply` wait for a folder to open.
const OPENS: Duration = Duration::from_secs(5 * 60);

fn failed(text: impl ToString) -> Failure {
    Failure::Failed(one_line(&text.to_string()))
}

/// A script with an unset variable gives an empty argument, which must not mean everything.
fn check_filled(args: &[&str]) -> Result<(), Failure> {
    if args.iter().all(|arg| !arg.trim().is_empty()) {
        return Ok(());
    }
    Err(Failure::Usage(
        "This command got an empty argument. Nothing changed.".into(),
    ))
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
    // SAFETY: this has no memory effects. Keys from before the question are no answer to it.
    unsafe { libc::tcflush(0, libc::TCIFLUSH) };
    let mut out = io::stdout();
    let shown = write!(out, "{} [y/N] ", visible(question)).and_then(|()| out.flush());
    shown.map_err(|error| failed(reason(&error)))?;
    let mut answer = String::new();
    let read = io::stdin().read_line(&mut answer);
    let whole = answer.ends_with('\n');
    if !whole {
        say("")?;
    }
    if whole && read.is_ok() && matches!(answer.trim().to_lowercase().as_str(), "y" | "yes") {
        return Ok(());
    }
    Err(failed("Nothing changed."))
}

/// Ctrl-C ends this program, but the service can have the request already.
fn apply(send: impl FnOnce() -> Result<Snapshot, Failure>) -> Result<Snapshot, Failure> {
    extern "C" fn interrupted(_: libc::c_int) {
        let text = b"\nSync can still finish this. Check with \"putio-sync status\".\n";
        // SAFETY: a signal handler can call both, and the text outlives the call.
        unsafe {
            libc::write(2, text.as_ptr().cast(), text.len());
            libc::_exit(130);
        }
    }
    let handler = interrupted as extern "C" fn(libc::c_int);
    // SAFETY: the handler calls only functions that a signal handler can call.
    unsafe { libc::signal(libc::SIGINT, handler as libc::sighandler_t) };
    let done = send();
    // SAFETY: this restores the default, for a question that can follow.
    unsafe { libc::signal(libc::SIGINT, libc::SIG_DFL) };
    done
}

/// The absolute form of a typed path. The service follows the links in it.
fn absolute(typed: &str) -> Result<PathBuf, Failure> {
    let unusable = |error| failed(format!("Cannot use \"{typed}\". {}", reason(&error)));
    let home = env::var_os("HOME").map(PathBuf::from);
    let home = home.filter(|home| home.is_absolute());
    let mut path = env::current_dir().map_err(unusable)?;
    let mut rest = Path::new(typed);
    if typed.starts_with('~') && !rest.starts_with("~") {
        return Err(failed(format!(
            "Cannot use \"{typed}\". Write the whole path of the folder, or \"./{typed}\" if this is its name."
        )));
    }
    if let Ok(below) = rest.strip_prefix("~") {
        path = home.ok_or_else(|| {
            failed(format!(
                "Cannot use \"{typed}\", because HOME is not set to a folder. Write the whole path of the folder."
            ))
        })?;
        rest = below;
    }
    for part in rest.components() {
        match part {
            Component::CurDir => (),
            Component::ParentDir => {
                match fs::canonicalize(&path) {
                    Err(error)
                        if error.kind() == io::ErrorKind::NotFound
                            && path
                                .symlink_metadata()
                                .is_err_and(|e| e.kind() == io::ErrorKind::NotFound) => {}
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

fn files(files: u64) -> String {
    count(files, "file")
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

fn summary(added: &Addition) -> String {
    let mut text = headline(added);
    if added.remote_path.file_name() != Some(OsStr::new(&added.name)) {
        text.push_str(&format!("\nSync calls this folder {}.", added.name));
    }
    text.push_str(&details(added));
    text.push_str("\nNothing on put.io will change.");
    text
}

fn headline(added: &Addition) -> String {
    let remote = one_line(&added.remote_path.display().to_string());
    let (local, download) = (short(&added.local), amount(added.download));
    format!("Download {remote} to {local}: {download}.")
}

/// Everything that differs from a plain download, each on its own line.
fn details(added: &Addition) -> String {
    let (mut text, local) = (String::new(), short(&added.local));
    if added.create {
        text.push_str(&format!("\n{local} does not exist yet. Sync creates it."));
    }
    if added.present.files > 0 {
        text.push_str(&format!(
            "\nHere already: {}. Sync compares them first. If one differs, it stays, and the one on put.io does not arrive.",
            amount(added.present)
        ));
    }
    for (why, count) in &added.skipped {
        let count = files(*count);
        text.push_str(&match why {
            Skipped::Conflict => format!(
                "\nSkipped, because another file or folder is in the way, here or on put.io: {count}."
            ),
            Skipped::Name => format!(
                "\nSkipped, because the name does not work here, or another file or folder has it, perhaps in other capitals: {count}."
            ),
            Skipped::NoChecksum => format!("\nLater, when put.io has checked them: {count}."),
            Skipped::Excluded => {
                format!("\nSkipped by the exclude rules in your settings: {count}.")
            }
            Skipped::CancelledUpdate => format!(
                "\nUpdates you cancelled: {count}. After the start, \"putio-sync plan {}\" shows how to download them.",
                added.name
            ),
            Skipped::Deleted => format!(
                "\nNot downloaded, because you deleted them here before: {count}. After the start, \"putio-sync plan {}\" shows how to get them back.",
                added.name
            ),
        });
    }
    if !added.fits {
        text.push_str(&format!(
            "\nNot enough space: only {} are free there. Sync downloads until the drive is full.",
            size(added.free)
        ));
    }
    text
}

fn changed(pair: &Changed) -> String {
    let now = &pair.now;
    let mut text = match pair.before {
        Some(_) => format!("Changed: {}", now.name),
        None => format!("New: {}", now.name),
    };
    if let Some(before) = &pair.before {
        if before.local != now.local {
            text.push_str(&format!(
                "\nThe local folder was {}. The files there stay.",
                short(&before.local)
            ));
        }
        if before.remote != now.remote {
            let path = before.remote_path.as_ref();
            let path = path.map_or("another one".into(), |path| path.display().to_string());
            text.push_str(&format!("\nThe put.io folder was {}.", one_line(&path)));
            if before.local == now.local {
                text.push_str(" Files from there stay here.");
            }
        }
    }
    if pair.two_way {
        let remote = one_line(&now.remote_path.display().to_string());
        let local = short(&now.local);
        text.push_str(&format!(
            "\nTwo-way for {remote} and {local}: Sync shows only a plan and downloads nothing."
        ));
    } else {
        text.push_str(&format!("\n{}{}", headline(now), details(now)));
    }
    if pair.again {
        text.push_str("\nFiles that you deleted here before can download again.");
    }
    if pair.paused {
        text.push_str("\nIt stays paused.");
    }
    text
}

fn review(review: &Review) -> String {
    let changed = review.changed.iter().map(changed);
    let removed = review.removed.iter().map(|Removal { name, .. }| {
        format!("Removed: {name}\nBoth copies stay, here and on put.io.")
    });
    let parts = changed.chain(removed);
    let mut text: String = parts
        .map(|part| part.replace('\n', "\n  ") + "\n\n")
        .collect();
    if review.rules {
        text.push_str("Limits or exclude patterns change too.\n");
    }
    text + "Nothing on put.io will change."
}

fn farewell(removed: &Removal) -> String {
    let (name, local) = (&removed.name, short(&removed.local));
    let mut text = format!("Remove {name}: ");
    if let Some(path) = &removed.remote_path {
        text.push_str(&format!("{} to ", one_line(&path.display().to_string())));
    }
    text.push_str(&format!("{local}.\nput.io account: "));
    let account = removed.account;
    text.push_str(&match &removed.user {
        Some(user) => format!("{} ({account})", one_line(user)),
        None => account.to_string(),
    });
    text.push_str(&format!(
        "\nBoth copies stay, here and on put.io. New files no longer arrive.\nFiles that you deleted here do not come back if you add it to {local} again."
    ));
    if removed.remote_path.is_some() {
        text.push_str(&format!(
            "\nTo get them back, first run \"putio-sync plan {name}\"."
        ));
    }
    text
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

/// Ask again until every folder opens. Nothing changes during the wait, so Ctrl-C can end it.
fn once_open(
    limit: Duration,
    mut ask: impl FnMut() -> Result<Answer, Failure>,
) -> Result<Answer, Failure> {
    fn waiting(reason: &Refusal) -> Option<String> {
        match reason {
            Refusal::Waiting { path, .. } => Some(path.display().to_string()),
            Refusal::Pair { name, reason } => Some(format!("{name}: {}", waiting(reason)?)),
            _ => None,
        }
    }
    let deadline = Instant::now() + limit;
    let mut pause = Duration::from_millis(500);
    let mut told = String::new();
    loop {
        let reply = ask()?;
        let Answer::Refused(reason) = reply else {
            return Ok(reply);
        };
        let Some(path) = waiting(&reason) else {
            return Err(failed(reason));
        };
        if Instant::now() >= deadline {
            let minutes = count(limit.as_secs() / 60, "minute");
            return Err(failed(format!(
                "{reason} Then run the same command again. Nothing changed in {minutes}."
            )));
        }
        let text = if cfg!(target_os = "macos") {
            "macOS may ask about \"sync-daemon\" on the screen. Waiting for your answer...".into()
        } else {
            let folder = one_line(&path);
            format!("{folder} {NOT_OPEN} Waiting for the drive or network share...")
        };
        if told != text {
            say(&text)?;
            told = text;
        }
        thread::sleep(pause);
        // Each question about config.toml lists folders on put.io.
        pause = (pause * 2).min(Duration::from_secs(5));
    }
}

pub fn add(service: &Service, remote: &str, local: &str, yes: bool) -> Result<(), Failure> {
    check_filled(&[remote, local])?;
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
    let mut first = false;
    let added = once_open(OPENS, || {
        let local = local.clone();
        let command = Command::Add {
            account,
            remote,
            local,
        };
        let show = |items: usize| {
            if !yes && io::stderr().is_terminal() {
                let items = count(items as u64, "item");
                let _ = writeln!(io::stderr(), "Listing on put.io: {items} so far.");
            }
        };
        let preview = service.send_with_progress(command, show)?;
        first = preview
            .folders
            .is_some_and(|folders| folders.pairs.is_empty());
        preview.answer.ok_or_else(unexpected)
    })?;
    let Answer::Add(added) = added else {
        return Err(unexpected());
    };
    say(&summary(&added))?;
    if !yes {
        for warning in &added.warnings {
            say(&one_line(warning))?;
        }
    }
    // Only the first folder pair, so a service that the user removed never comes back by itself.
    let login = if first { service.offer() } else { None };
    if let Some(Ok(runs)) = &login {
        say(runs.plan())?;
    }
    confirm("Start?", yes)?;
    let accepted = matches!(login, Some(Ok(_)));
    let token = added.token;
    let command = if accepted {
        Command::ApplyWithLogin { token }
    } else {
        Command::Apply { token }
    };
    let saved = apply(|| service.send(command))?;
    let started = if added.download.files > 0 {
        "Downloading."
    } else {
        "Started. New files arrive by themselves."
    };
    // The folder pair is saved, so nothing after this is a failure of `add`.
    let Some(offer) = login else {
        return say(&closing(service, started, service.complete()));
    };
    if accepted && !service.has_promise() {
        let warning = saved.warning.map(|why| Err(failed(why)));
        return say(&closing(service, started, warning));
    }
    let _hold = accepted.then(Hold::new);
    let login = offer.and_then(|_| service.hand_over());
    let off = match service.status() {
        Ok(Ok(_)) => return say(&closing(service, started, Some(login))),
        Ok(Err(off)) => off.text(),
        Err(failure) => failure.text().to_owned(),
    };
    let mut text = format!("Added. {off}");
    if let Err(failure) = login {
        text.push_str(&format!("\n{}", one_line(failure.text())));
    }
    say(&text)
}

/// `text` and what the user must know before they leave. `login` is the result of a handover to
/// the start at login.
pub fn closing(service: &Service, text: &str, login: Option<Result<Runs, Failure>>) -> String {
    let runs =
        login.map(|login| login.unwrap_or_else(|failure| Runs::Refused(failure.text().into())));
    let ends = match runs {
        Some(Runs::WhileLoggedIn) => Some(true),
        _ => service.ends_at_logout(),
    };
    let stays = match ends {
        Some(false) => " You can close this terminal.",
        _ => "",
    };
    let runs = runs.or((ends == Some(true)).then_some(Runs::WhileLoggedIn));
    let line = runs.map(|runs| {
        let line = runs
            .hint()
            .unwrap_or("Sync starts when this computer starts. After a restart, downloads may wait until you log in with your password.");
        format!("\n{}", one_line(line))
    });
    format!("{text}{stays}{}", line.unwrap_or_default())
}

fn removal(link: &mut Link, name: &str) -> Result<Removal, Failure> {
    let mut seen = link.send(Command::Remove {
        account: None,
        name: name.to_owned(),
    })?;
    match answer(&mut seen)? {
        Answer::Remove(removed) => Ok(removed),
        _ => Err(unexpected()),
    }
}

/// Use the folder changes in config.toml. The user sees all of them in one preview.
pub fn edits(service: &Service, yes: bool) -> Result<(), Failure> {
    check_terminal(yes)?;
    loop {
        let seen = once_open(OPENS, || {
            service.send(Command::Review)?.answer.ok_or_else(unexpected)
        })?;
        let seen = match seen {
            Answer::Unchanged => return say("Nothing to apply."),
            Answer::Missing => {
                say("config.toml is missing. Sync still has its last text, with your comments.")?;
                confirm("Write it back?", yes)?;
                service.send(Command::WriteBack)?;
                return say("Written back. The settings did not change.");
            }
            Answer::Review(seen) => seen,
            _ => return Err(unexpected()),
        };
        say(&review(&seen))?;
        confirm("Apply?", yes)?;
        match apply(|| service.send(Command::Apply { token: seen.token })) {
            Err(Failure::Failed(why)) if !yes && why.starts_with(EXPIRED) => {
                say("Something changed after this preview, so nothing was applied.\n")?;
            }
            done => {
                done?;
                return say(&closing(service, "Applied.", None));
            }
        }
    }
}

/// This also works while Sync is stopped, and Sync stays stopped.
pub fn remove(service: &Service, name: &str, yes: bool) -> Result<(), Failure> {
    check_filled(&[name])?;
    check_terminal(yes)?;
    let open = || {
        service.link()?.ok_or_else(|| {
            failed(Refusal::NoPair {
                name: name.to_owned(),
                known: Vec::new(),
            })
        })
    };
    let mut link = open()?;
    let mut removed = removal(&mut link, name)?;
    let step = link.is_step();
    // Nothing owns the profile while the question is open.
    drop(link);
    say(&farewell(&removed))?;
    confirm("Remove?", yes)?;
    let mut link = open()?;
    // The preview of a process or service that has ended is gone.
    if step || link.is_step() {
        let again = removal(&mut link, name)?;
        let shown = |removed: &Removal| (removed.account, removed.local.clone(), removed.remote);
        if shown(&again) != shown(&removed) {
            return Err(failed(
                "This folder changed after the question. Nothing changed now. Try again.",
            ));
        }
        removed = again;
    }
    let token = removed.token;
    apply(|| link.send(Command::Apply { token }))?;
    say("Removed. Both copies stay.")
}

#[test]
fn a_wait_for_a_folder_ends_with_its_reason() {
    let mut asked = 0;
    let seen = once_open(Duration::from_millis(700), || {
        asked += 1;
        Ok(Answer::Refused(Refusal::Waiting {
            path: "/films".into(),
            advice: "Check the drive.".into(),
        }))
    });
    let text = "/films does not open yet. Check the drive. Then run the same command again. Nothing changed in 0 minutes.";
    assert_eq!((seen, asked), (Err(failed(text)), 3));
    let file = Refusal::NotFolder {
        path: "/films does not open yet.".into(),
    };
    let other = once_open(Duration::ZERO, || Ok(Answer::Refused(file.clone())));
    assert_eq!(other, Err(failed(file)));
    let why = "Server does not open yet.";
    assert_eq!(
        once_open(Duration::ZERO, || Err(failed(why))),
        Err(failed(why))
    );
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
        warnings: Vec::new(),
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
        summary(&added),
        "Download /Movies to /drive/Movies: 214 files, 380 GB.\nNothing on put.io will change."
    );
    added.remote_path = "/Mov\nies".into();
    added.present = count(1, 20);
    added.skipped = vec![(Skipped::Conflict, 2), (Skipped::Deleted, 1)];
    (added.create, added.fits, added.free) = (true, false, 100_000_000_000);
    assert_eq!(
        summary(&added),
        "Download /Mov\\nies to /drive/Movies: 214 files, 380 GB.
Sync calls this folder Movies.
/drive/Movies does not exist yet. Sync creates it.
Here already: 1 file, 20 bytes. Sync compares them first. If one differs, it stays, and the one on put.io does not arrive.
Skipped, because another file or folder is in the way, here or on put.io: 2 files.
Not downloaded, because you deleted them here before: 1 file. After the start, \"putio-sync plan Movies\" shows how to get them back.
Not enough space: only 100 GB are free there. Sync downloads until the drive is full.
Nothing on put.io will change."
    );
}
