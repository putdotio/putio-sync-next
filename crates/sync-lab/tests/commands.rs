#![cfg(any(target_os = "macos", target_os = "linux"))]

use std::io::{self, Read, Write};
use std::os::fd::{FromRawFd, OwnedFd};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use std::{fs, ptr, thread};
use sync_lab::installed::{Installed, OFF, STOPPED, done, off};
use sync_lab::{ACCOUNT, Daemon, Lab, Library, Link};

const DAEMON: &str = env!("CARGO_BIN_EXE_lab-daemon");
const CLI: &str = env!("CARGO_BIN_EXE_lab-cli");
const EVERY: Duration = Duration::from_millis(400);

fn wait(what: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !done() {
        assert!(Instant::now() < deadline, "{what}");
        thread::sleep(Duration::from_millis(10));
    }
}

/// The client as the user runs it, in the home folder.
fn client(lab: &Lab, home: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(CLI);
    command
        .arg("--profile")
        .arg(lab.profile())
        .args(args)
        .env_clear()
        .env("HOME", home)
        .current_dir(home);
    command
}

/// Run without a terminal.
fn piped(lab: &Lab, home: &Path, args: &[&str], input: &str) -> io::Result<Output> {
    let mut command = client(lab, home, args);
    let command = command.stdin(Stdio::piped()).stdout(Stdio::piped());
    let mut child = command.stderr(Stdio::piped()).spawn()?;
    let mut stdin = child.stdin.take().expect("a pipe");
    let _ = stdin.write_all(input.as_bytes());
    drop(stdin);
    child.wait_with_output()
}

/// Our end and the end of the client.
fn terminal() -> io::Result<(OwnedFd, OwnedFd)> {
    let (mut ours, mut theirs) = (0, 0);
    // SAFETY: both numbers live through the call, and the other arguments can be null.
    if unsafe {
        libc::openpty(
            &raw mut ours,
            &raw mut theirs,
            ptr::null_mut(),
            ptr::null_mut(),
            ptr::null_mut(),
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: openpty just made both, and nothing else owns them.
    let (ours, theirs) = unsafe { (OwnedFd::from_raw_fd(ours), OwnedFd::from_raw_fd(theirs)) };
    // SAFETY: the descriptor is open.
    unsafe {
        libc::fcntl(
            std::os::fd::AsRawFd::as_raw_fd(&ours),
            libc::F_SETFD,
            libc::FD_CLOEXEC,
        )
    };
    Ok((ours, theirs))
}

/// The client in its own terminal.
struct Terminal {
    child: Child,
    keys: fs::File,
    shown: Arc<Mutex<String>>,
    reader: thread::JoinHandle<()>,
}

impl Terminal {
    fn open(lab: &Lab, home: &Path, args: &[&str]) -> io::Result<Self> {
        Self::run(client(lab, home, args))
    }

    fn run(mut command: Command) -> io::Result<Self> {
        let (ours, theirs) = terminal()?;
        command
            .stdin(theirs.try_clone()?)
            .stdout(theirs.try_clone()?)
            .stderr(theirs);
        // SAFETY: these calls are safe between fork and exec.
        unsafe {
            command.pre_exec(|| {
                // A test run in the background ignores Ctrl-C, and a new process inherits that.
                libc::signal(libc::SIGINT, libc::SIG_DFL);
                if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = command.spawn()?;
        drop(command);
        let keys = fs::File::from(ours);
        let mut screen = keys.try_clone()?;
        let shown = Arc::new(Mutex::new(String::new()));
        let seen = shown.clone();
        let reader = thread::spawn(move || {
            let mut bytes = Vec::new();
            let mut part = [0; 4096];
            while let Ok(count @ 1..) = screen.read(&mut part) {
                bytes.extend(&part[..count]);
                *seen.lock().unwrap() = String::from_utf8_lossy(&bytes).replace("\r\n", "\n");
            }
        });
        Ok(Self {
            child,
            keys,
            shown,
            reader,
        })
    }

    fn asks(self, question: &str) -> Self {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let shown = self.shown.lock().unwrap().clone();
            if shown.ends_with(question) {
                return self;
            }
            assert!(Instant::now() < deadline, "no question: {shown}");
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn press(&mut self, keys: &[u8]) -> io::Result<()> {
        self.keys.write_all(keys)
    }

    /// Type this and wait for the end of the client.
    fn types(mut self, keys: &str) -> io::Result<(ExitStatus, String)> {
        self.keys.write_all(keys.as_bytes())?;
        self.ends()
    }

    fn ends(mut self) -> io::Result<(ExitStatus, String)> {
        let deadline = Instant::now() + Duration::from_secs(60);
        let status = loop {
            if let Some(status) = self.child.try_wait()? {
                break status;
            }
            let shown = self.shown.lock().unwrap().clone();
            assert!(Instant::now() < deadline, "the client goes on: {shown}");
            thread::sleep(Duration::from_millis(10));
        };
        self.reader.join().expect("the screen");
        let shown = self.shown.lock().unwrap().clone();
        Ok((status, shown))
    }
}

struct Setup {
    lab: Lab,
    home: PathBuf,
    movies: u64,
}

fn setup(seed: u64) -> io::Result<Setup> {
    let mut library = Library::new(seed);
    let movies = library.folder(0, "Movies");
    library.file(movies, "a.mkv", 300);
    library.file(movies, "b.mkv", 1200);
    let mut lab = Lab::new(DAEMON, library)?;
    lab.downloads = Some((2, EVERY));
    let home = lab.local("home")?;
    Ok(Setup { lab, home, movies })
}

fn settings(lab: &Lab) -> io::Result<String> {
    fs::read_to_string(lab.profile().join("config.toml"))
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn start(setup: &Setup) -> io::Result<Daemon> {
    setup.lab.headless(&setup.lab.cloud.token())
}

const QUESTION: &str = "Download /Movies to ~/Movies: 2 files, 1.5 KB.
~/Movies does not exist yet. Sync creates it.
Nothing on put.io will change.
Start? [y/N] ";

#[test]
fn add_and_remove_ask_first_and_then_do_what_they_say() -> io::Result<()> {
    let setup = setup(50)?;
    let (lab, home) = (&setup.lab, &setup.home);
    lab.cloud.set_name("al\u{1b}tay");
    let _daemon = start(&setup)?;
    let original = settings(lab)?;
    let local = home.join("Movies");
    let (status, shown) = Terminal::open(lab, home, &["add", "/Movies", "~/Movies"])?
        .asks("[y/N] ")
        .types("y\n")?;
    assert_eq!(
        shown,
        format!("{QUESTION}y\nDownloading. You can close this terminal.\n")
    );
    assert!(status.success());
    wait("the files did not arrive", || {
        local.join("a.mkv").exists() && local.join("b.mkv").exists()
    });

    let question = format!(
        "Remove Movies: /Movies to ~/Movies.
put.io account: al\\u{{1b}}tay ({ACCOUNT})
Both copies stay, here and on put.io. New files no longer arrive.
Files that you deleted here do not come back if you add it to ~/Movies again.
To get them back, first run \"putio-sync plan Movies\".
Remove? [y/N] "
    );
    let open = || Terminal::open(lab, home, &["remove", "Movies"]).map(|open| open.asks("[y/N] "));
    let added = settings(lab)?;
    let (status, shown) = open()?.types("\n")?;
    assert_eq!(shown, format!("{question}\nNothing changed.\n"));
    assert_eq!((status.code(), settings(lab)?), (Some(1), added));
    let (status, shown) = open()?.types("YES\n")?;
    assert!(
        shown.ends_with("YES\nRemoved. Both copies stay.\n"),
        "{shown}"
    );
    assert!(status.success() && local.join("a.mkv").exists());
    assert_eq!(settings(lab)?, original);

    fs::remove_file(local.join("a.mkv"))?;
    let (_, shown) = Terminal::open(lab, home, &["add", "Movies", "./x/../Movies"])?
        .asks("[y/N] ")
        .types("y\n")?;
    for line in [
        "Download /Movies to ~/Movies: 0 files, 0 bytes.\n",
        "Here already: 1 file, 1.2 KB.",
        "Not downloaded, because you deleted them here before: 1 file. After the start, \"putio-sync plan Movies\" shows how to get them back.\n",
        "Started. New files arrive by themselves.",
    ] {
        assert!(shown.contains(line), "{line}: {shown}");
    }
    let plan = text(&piped(lab, home, &["plan", "Movies"], "")?.stdout);
    for line in [
        "Deleted here, kept on put.io:\n",
        "   a.mkv\nTo download one again: putio-sync folders restore Movies ID\n",
    ] {
        assert!(plan.contains(line), "{line}: {plan}");
    }
    let output = piped(lab, home, &["remove", "Nothing", "--yes"], "")?;
    assert_eq!(
        text(&output.stderr),
        "There is no folder named Nothing. Your folders: Movies.\n"
    );
    Ok(())
}

#[test]
fn only_a_typed_yes_starts_a_download() -> io::Result<()> {
    let setup = setup(51)?;
    let (lab, home) = (&setup.lab, &setup.home);
    let _daemon = start(&setup)?;
    let original = settings(lab)?;
    let open = || {
        let open = Terminal::open(lab, home, &["add", "/Movies", "Movies"])?;
        Ok::<_, io::Error>(open.asks("[y/N] "))
    };
    // The last one is the end of the input.
    for (keys, code) in [
        ("n\n", Some(1)),
        ("\n", Some(1)),
        ("yo\n", Some(1)),
        ("\u{4}", Some(1)),
    ] {
        let (status, shown) = open()?.types(keys)?;
        assert!(shown.starts_with(QUESTION), "{shown}");
        assert!(shown.ends_with("\nNothing changed.\n"), "{keys:?}: {shown}");
        assert_eq!(status.code(), code);
    }
    let (status, shown) = open()?.types("\u{3}")?;
    assert_eq!(status.signal(), Some(libc::SIGINT), "{shown}");

    let (status, shown) = {
        let open = open()?;
        lab.cloud
            .library(|library| library.file(setup.movies, "new.mkv", 10));
        open.types("y\n")?
    };
    assert_eq!(status.code(), Some(1));
    assert!(
        shown.contains("Preview expired. Something changed after it"),
        "{shown}"
    );
    assert!(!shown.contains("Downloading."), "{shown}");

    for args in [&["add", "/Movies", "Movies"][..], &["remove", "Movies"]] {
        let output = piped(lab, home, args, "y\n")?;
        assert_eq!(
            (output.status.code(), text(&output.stdout)),
            (Some(2), String::new())
        );
        assert!(text(&output.stderr).contains("Add --yes to confirm."));
    }
    thread::sleep(2 * EVERY);
    assert_eq!(settings(lab)?, original);
    assert!(!home.join("Movies").exists());

    let output = piped(lab, home, &["add", "--yes", "/Movies", "Movies"], "")?;
    assert!(output.status.success(), "{output:?}");
    let shown = text(&output.stdout);
    assert!(
        shown.ends_with("change.\nDownloading. You can close this terminal.\n"),
        "{shown}"
    );
    wait("the files did not arrive", || {
        home.join("Movies/new.mkv").exists()
    });
    Ok(())
}

#[test]
fn add_says_why_it_refuses_and_no_name_changes_the_terminal() -> io::Result<()> {
    let setup = setup(52)?;
    let (lab, home) = (&setup.lab, &setup.home);
    lab.cloud.library(|library| {
        let evil = library.folder(0, "Evil \u{202e}x");
        library.file(evil, "a", 1);
    });
    let refuses = |args: &[&str], expected: &str| -> io::Result<()> {
        let output = piped(lab, home, args, "")?;
        assert_eq!(
            (output.status.code(), text(&output.stdout)),
            (Some(1), String::new())
        );
        assert_eq!(text(&output.stderr), format!("{expected}\n"));
        Ok(())
    };
    let daemon = lab.daemon()?;
    let login = "Not signed in. Run \"putio-sync login\".";
    refuses(&["add", "/Movies", "Movies", "--yes"], login)?;
    daemon.kill()?;

    let _daemon = start(&setup)?;
    fs::write(home.join("file"), "")?;
    let file = format!(
        "{} is not a folder. Choose a folder.",
        home.join("file").display()
    );
    for (remote, local, expected) in [
        (
            "/Moveis",
            "m",
            "put.io has no /Moveis. Did you mean Movies?",
        ),
        (
            "/Movies/a.mkv",
            "m",
            "/Movies/a.mkv is a file. Choose a folder.",
        ),
        (
            "/No\u{202e}\nthing",
            "m",
            r"put.io has no /No\u{202e}\nthing.",
        ),
        ("/Movies", "file", &file),
    ] {
        refuses(&["add", remote, local, "--yes"], expected)?;
    }
    let (_, shown) = Terminal::open(lab, home, &["add", "/Evil \u{202e}x", "e\u{202e}"])?
        .asks("[y/N] ")
        .types("n\n")?;
    assert!(
        shown.starts_with(r"Download /Evil \u{202e}x to ~/e\u{202e}: 1 file, 1 byte."),
        "{shown}"
    );
    assert!(!shown.contains('\u{202e}'), "{shown}");
    for args in [
        &["add", "/Movies"][..],
        &["add", "/Movies", "m", "--no"],
        &["remove"],
    ] {
        assert_eq!(
            piped(lab, home, args, "")?.status.code(),
            Some(2),
            "{args:?}"
        );
    }
    Ok(())
}

#[test]
fn an_empty_argument_never_means_everything() -> io::Result<()> {
    let setup = setup(53)?;
    let (lab, home) = (&setup.lab, &setup.home);
    let daemon = start(&setup)?;
    let original = settings(lab)?;
    for args in [
        &["add", "", "", "--yes"][..],
        &["add", "", "Movies", "--yes"],
        &["add", "/Movies", "", "--yes"],
        &["add", " ", "Movies", "--yes"],
        &["remove", "", "--yes"],
    ] {
        let output = piped(lab, home, args, "")?;
        assert_eq!(output.status.code(), Some(2), "{args:?}: {output:?}");
        assert!(
            text(&output.stderr).contains("empty argument"),
            "{output:?}"
        );
    }
    for path in ["", " "] {
        let path = path.into();
        assert!(daemon.call(sync_client::Command::Find { path }).is_err());
    }
    assert_eq!((settings(lab)?, fs::read_dir(home)?.count()), (original, 0));
    let output = piped(lab, home, &["add", "/", ".", "--yes"], "")?;
    assert!(
        text(&output.stdout).starts_with("Download / to ~: "),
        "{output:?}"
    );
    Ok(())
}

#[test]
fn only_an_answer_to_the_question_counts() -> io::Result<()> {
    let setup = setup(54)?;
    let (lab, home) = (&setup.lab, &setup.home);
    let _daemon = start(&setup)?;
    let original = settings(lab)?;
    let args = ["add", "/Movies", "Movies"];
    let slow = |delay| {
        let link = Link {
            delay: Duration::from_millis(delay),
            ..Link::default()
        };
        lab.cloud.set_link(link);
    };
    slow(700);
    let mut early = Terminal::open(lab, home, &args)?;
    early.press(b"y\n")?;
    let (status, shown) = early.asks("[y/N] ").types("n\n")?;
    assert!(shown.ends_with("n\nNothing changed.\n"), "{shown}");
    assert_eq!(status.code(), Some(1));
    for keys in [&b"y\x04\x04"[..], b"\xff\n"] {
        let mut open = Terminal::open(lab, home, &args)?.asks("[y/N] ");
        open.press(keys)?;
        let (status, shown) = open.ends()?;
        assert!(shown.ends_with("\nNothing changed.\n"), "{shown}");
        assert_eq!(status.code(), Some(1));
    }
    let (_ours, theirs) = terminal()?;
    let output = client(lab, home, &args).stdin(theirs).output()?;
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    assert_eq!(settings(lab)?, original);

    let mut open = Terminal::open(lab, home, &args)?.asks("[y/N] ");
    slow(5000);
    open.press(b"y\n")?;
    thread::sleep(Duration::from_millis(500));
    let (status, shown) = open.types("\u{3}")?;
    let last = "Sync can still finish this. Check with \"putio-sync status\".\n";
    assert!(shown.ends_with(last), "{shown}");
    assert!(!shown.contains("Downloading"), "{shown}");
    assert_eq!(status.code(), Some(130));
    Ok(())
}

#[test]
fn the_name_in_sync_is_shown_and_remove_lists_the_names() -> io::Result<()> {
    let setup = setup(55)?;
    let (lab, home) = (&setup.lab, &setup.home);
    let _daemon = start(&setup)?;
    let run = |args: &[&str]| {
        piped(lab, home, args, "").map(|output| {
            (
                output.status.code(),
                text(&output.stdout),
                text(&output.stderr),
            )
        })
    };
    let (_, _, shown) = run(&["remove", "Movies", "--yes"])?;
    assert_eq!(
        shown,
        "There is no folder named Movies, and no other one to remove.\n"
    );
    let (code, shown, _) = run(&["add", "/Movies", "one", "--yes"])?;
    assert!(code == Some(0) && !shown.contains("Sync calls"), "{shown}");
    wait("the files did not arrive", || {
        home.join("one/a.mkv").exists() && home.join("one/b.mkv").exists()
    });
    assert_eq!(run(&["remove", "Movies", "--yes"])?.0, Some(0));
    let (_, shown, _) = run(&["add", "/Movies", "two", "--yes"])?;
    assert!(
        shown.contains("\nSync calls this folder Movies-2.\n"),
        "{shown}"
    );
    let (_, _, shown) = run(&["remove", "Movies", "--yes"])?;
    assert_eq!(
        shown,
        "There is no folder named Movies. Your folders: Movies-2.\n"
    );

    let open = Terminal::open(lab, home, &["remove", "Movies-2"])?.asks("[y/N] ");
    let changed = settings(lab)? + "# edited\n";
    fs::write(lab.profile().join("config.toml"), &changed)?;
    let (status, shown) = open.types("y\n")?;
    assert!(
        shown.contains("Preview expired.") && !shown.contains("Removed."),
        "{shown}"
    );
    assert_eq!((status.code(), settings(lab)?), (Some(1), changed));
    Ok(())
}

#[test]
fn a_local_path_means_what_the_shell_would_mean() -> io::Result<()> {
    let setup = setup(56)?;
    let (lab, home) = (&setup.lab, &setup.home);
    let _daemon = start(&setup)?;
    fs::create_dir_all(home.join("deep/dir"))?;
    std::os::unix::fs::symlink(home.join("deep/dir"), home.join("link"))?;
    for (local, why) in [
        (
            "~bob/Movies",
            "Cannot use \"~bob/Movies\". Write the whole path",
        ),
        ("/", "Choose a folder, not the whole drive."),
        (
            "a\nb",
            "a line break, a tab or another character that Sync cannot store",
        ),
        (
            "a\tb",
            "a line break, a tab or another character that Sync cannot store",
        ),
    ] {
        let output = piped(lab, home, &["add", "/Movies", local, "--yes"], "")?;
        let shown = text(&output.stderr);
        assert!(
            output.status.code() == Some(1) && shown.contains(why),
            "{local}: {shown}"
        );
    }
    let output = piped(
        lab,
        home,
        &["add", "/Movies", "link/../Movies", "--yes"],
        "",
    )?;
    assert!(output.status.success(), "{output:?}");
    assert!(home.join("deep/Movies").is_dir() && !home.join("Movies").exists());
    Ok(())
}

#[test]
fn a_file_that_differs_stays_and_the_text_says_so() -> io::Result<()> {
    let setup = setup(57)?;
    let (lab, home) = (&setup.lab, &setup.home);
    let _daemon = start(&setup)?;
    let local = home.join("Movies");
    fs::create_dir(&local)?;
    fs::write(local.join("a.mkv"), [7; 300])?;
    let output = piped(lab, home, &["add", "/Movies", "Movies", "--yes"], "")?;
    let shown = text(&output.stdout);
    assert!(shown.contains("Here already: 1 file, 300 bytes. Sync compares them first. If one differs, it stays, and the one on put.io does not arrive.\n"), "{shown}");
    wait("the other file did not arrive", || {
        local.join("b.mkv").exists()
    });
    thread::sleep(3 * EVERY);
    assert_eq!(fs::read(local.join("a.mkv"))?, [7; 300]);
    Ok(())
}

#[test]
fn a_signed_out_removal_promises_only_what_works() -> io::Result<()> {
    let setup = setup(58)?;
    let (lab, home) = (&setup.lab, &setup.home);
    let daemon = start(&setup)?;
    let local = home.join("Movies").display().to_string();
    assert!(
        piped(lab, home, &["add", "/Movies", &local, "--yes"], "")?
            .status
            .success()
    );
    wait("the files did not arrive", || {
        home.join("Movies/b.mkv").exists()
    });
    daemon.kill()?;
    let _daemon = lab.daemon()?;
    let (_, shown) = Terminal::open(lab, home, &["remove", "Movies"])?
        .asks("[y/N] ")
        .types("y\n")?;
    let expected = format!(
        "Remove Movies: ~/Movies.
put.io account: {ACCOUNT}
Both copies stay, here and on put.io. New files no longer arrive.
Files that you deleted here do not come back if you add it to ~/Movies again.
Remove? [y/N] y
Removed. Both copies stay.
"
    );
    assert_eq!(shown, expected);
    Ok(())
}

#[test]
fn remove_works_while_sync_is_stopped_and_starts_nothing() -> io::Result<()> {
    let mut library = Library::new(59);
    let remote = library.folder(0, "Films");
    library.file(remote, "film.mkv", 1_600_000);
    let sync = Installed::new(CLI, DAEMON, library)?;
    let lab = &sync.lab;
    let films = lab.local("films")?;
    let profile = lab.profile().to_string_lossy().into_owned();
    let cli = |args: &[&str]| sync.cli(&[&["--profile", &profile], args].concat());
    let daemon = lab.daemon()?;
    daemon.sign_in(&lab.cloud)?;
    let revision = daemon.call(sync_client::Command::Snapshot)?.revision;
    daemon.call(sync_client::Command::SetLimit { revision, kib: 16 })?;
    let original = settings(lab)?;
    daemon.pair("films", &films, remote)?;
    drop(daemon);
    assert_eq!(cli(&["stop"])?, done(STOPPED));
    lab.cloud.take_requests();

    let open = || -> io::Result<Terminal> {
        let mut command = sync.command("putio-sync");
        command.args(["--profile", &profile, "remove", "films"]);
        Ok(Terminal::run(command)?.asks("[y/N] "))
    };
    let paired = settings(lab)?;
    let (status, shown) = open()?.types("n\n")?;
    assert_eq!(
        (status.code(), settings(lab)?),
        (Some(1), paired),
        "{shown}"
    );

    let question = open()?;
    assert!(
        sync.services()?.is_empty(),
        "a process waits for the answer"
    );
    let other = lab.local("other")?;
    let daemon = lab.daemon()?;
    let gone = daemon.call(sync_client::Command::Remove {
        account: None,
        name: "films".into(),
    })?;
    let Some(sync_client::Answer::Remove(gone)) = gone.answer else {
        panic!("{gone:?}");
    };
    daemon.call(sync_client::Command::Apply { token: gone.token })?;
    daemon.call(sync_client::Command::Start)?;
    wait("not signed in", || {
        let seen = daemon.call(sync_client::Command::Snapshot);
        seen.is_ok_and(|seen| seen.account.is_some())
    });
    daemon.pair("films", &other, remote)?;
    daemon.call(sync_client::Command::Stop)?;
    drop(daemon);
    let moved = settings(lab)?;
    let (status, shown) = question.types("y\n")?;
    assert!(shown.contains("changed after the question"), "{shown}");
    assert_eq!((status.code(), settings(lab)?), (Some(1), moved));
    lab.cloud.take_requests();

    let refused = cli(&["remove", "nothing", "--yes"])?;
    let names = "There is no folder named nothing. Your folders: films.\n";
    assert_eq!((refused.code, &*refused.err), (Some(1), names));
    let removed = cli(&["remove", "films", "--yes"])?;
    assert_eq!(removed.code, Some(0), "{removed:?}");
    assert!(removed.out.ends_with("Removed. Both copies stay.\n"));
    assert_eq!(settings(lab)?, original);
    assert_eq!(cli(&["status"])?, off(OFF));
    assert!(sync.services()?.is_empty());
    assert_eq!(lab.cloud.take_requests(), [""; 0]);
    Ok(())
}

/// An installation with these folder pairs, signed in, with Sync stopped.
fn stopped(seed: u64, names: &[&str]) -> io::Result<Installed> {
    let mut library = Library::new(seed);
    let folders: Vec<_> = names.iter().map(|name| library.folder(0, *name)).collect();
    let sync = Installed::new(CLI, DAEMON, library)?;
    let daemon = sync.lab.daemon()?;
    daemon.sign_in(&sync.lab.cloud)?;
    for (name, remote) in names.iter().zip(folders) {
        let local = sync.lab.local(name)?;
        let account = ACCOUNT;
        let added = daemon.call(sync_client::Command::Add {
            account,
            remote,
            local,
        })?;
        let Some(sync_client::Answer::Add(added)) = added.answer else {
            panic!("{added:?}");
        };
        let token = added.token;
        daemon.call(sync_client::Command::Apply { token })?;
    }
    drop(daemon);
    assert_eq!(
        run(&sync, &["stop"])?.wait_with_output()?.status.code(),
        Some(0)
    );
    sync.lab.cloud.take_requests();
    Ok(sync)
}

fn run(sync: &Installed, args: &[&str]) -> io::Result<Child> {
    let mut command = sync.command("putio-sync");
    command
        .arg("--profile")
        .arg(sync.lab.profile())
        .args(args)
        .spawn()
}

/// Speaks to `sync-daemon --step` as the client does.
struct Step(Child);

impl Step {
    fn open(sync: &Installed) -> io::Result<Self> {
        let mut command = sync.command("sync-daemon");
        command.arg(sync.lab.profile()).arg("--step");
        Ok(Self(command.stdin(Stdio::piped()).spawn()?))
    }

    fn ask(&mut self, command: sync_client::Command) -> io::Result<sync_client::Reply> {
        sync_client::wire::send(self.0.stdin.as_mut().expect("a pipe"), command)?;
        sync_client::wire::receive(self.0.stdout.as_mut().expect("a pipe"))
    }

    fn end(mut self) -> io::Result<ExitStatus> {
        drop(self.0.stdin.take());
        self.0.wait()
    }
}

#[test]
fn a_step_accepts_only_what_a_stopped_sync_may_do() -> io::Result<()> {
    use sync_client::Command as Ask;
    let sync = stopped(60, &["films"])?;
    let before = settings(&sync.lab)?;
    let mut step = Step::open(&sync)?;
    let revision = step.ask(Ask::Snapshot)?.expect("a state").revision;
    for refused in [
        Ask::Start,
        Ask::Stop,
        Ask::Restore,
        Ask::Login,
        Ask::Folders,
        Ask::Find { path: "/".into() },
        Ask::SetLimit { revision, kib: 5 },
        Ask::Apply { token: "x".into() },
    ] {
        let name = format!("{refused:?}");
        let reply = step.ask(refused)?;
        assert_eq!(reply.expect_err(&name), "A stopped Sync cannot do this.");
    }
    let state = step.ask(Ask::Snapshot)?.expect("a state");
    assert_eq!((state.stopped, state.account), (true, None));
    let account = None;
    let name = "films".into();
    let removed = step.ask(Ask::Remove { account, name })?.expect("a preview");
    let Some(sync_client::Answer::Remove(removed)) = removed.answer else {
        panic!("{removed:?}");
    };
    assert_eq!(settings(&sync.lab)?, before);
    let token = removed.token;
    step.ask(Ask::Apply { token })?.expect("the removal");
    assert!(!settings(&sync.lab)?.contains("films"));
    step.ask(Ask::Logout)?.expect("the sign-out");
    assert!(step.end()?.success());
    assert_eq!(sync.lab.cloud.take_requests(), [""; 0]);
    Ok(())
}

#[test]
fn a_step_has_its_own_session_so_that_ctrl_c_cannot_end_it() -> io::Result<()> {
    let sync = stopped(61, &["films"])?;
    let mut step = Step::open(&sync)?;
    step.ask(sync_client::Command::Snapshot)?.expect("a state");
    let id = step.0.id().cast_signed();
    // SAFETY: getsid takes no pointers.
    assert_eq!(unsafe { libc::getsid(id) }, id);
    assert!(step.end()?.success());
    Ok(())
}

#[test]
fn removals_at_once_wait_for_each_other_while_sync_is_stopped() -> io::Result<()> {
    let names = ["a", "b", "c", "d", "e", "f"];
    let sync = stopped(62, &names)?;
    let all: io::Result<Vec<_>> = names
        .iter()
        .map(|name| run(&sync, &["remove", name, "--yes"]))
        .collect();
    for (child, name) in all?.into_iter().zip(names) {
        let output = child.wait_with_output()?;
        assert!(output.status.success(), "{name}: {output:?}");
    }
    assert!(!settings(&sync.lab)?.contains("pairs"));
    assert_eq!(
        sync.cli(&["--profile", &sync.lab.profile().to_string_lossy(), "status"])?,
        off(OFF)
    );
    assert!(sync.services()?.is_empty());
    assert_eq!(sync.lab.cloud.take_requests(), [""; 0]);
    Ok(())
}

#[test]
fn a_stop_during_the_question_does_not_lose_the_answer() -> io::Result<()> {
    let sync = stopped(63, &["films"])?;
    assert_eq!(
        run(&sync, &["start"])?.wait_with_output()?.status.code(),
        Some(0)
    );
    let mut command = sync.command("putio-sync");
    command.arg("--profile").arg(sync.lab.profile());
    command.args(["remove", "films"]);
    let question = Terminal::run(command)?.asks("[y/N] ");
    assert_eq!(
        run(&sync, &["stop"])?.wait_with_output()?.status.code(),
        Some(0)
    );
    sync.lab.cloud.take_requests();
    let (status, shown) = question.types("y\n")?;
    assert!(
        shown.ends_with("y\nRemoved. Both copies stay.\n"),
        "{shown}"
    );
    assert!(status.success() && !settings(&sync.lab)?.contains("films"));
    assert!(sync.services()?.is_empty());
    assert_eq!(sync.lab.cloud.take_requests(), [""; 0]);
    Ok(())
}

#[test]
fn remove_before_the_first_start_creates_and_starts_nothing() -> io::Result<()> {
    let sync = Installed::new(CLI, DAEMON, Library::new(64))?;
    let text = "There is no folder named Movies, and no other one to remove.\n";
    let path = sync.lab.profile().to_string_lossy().into_owned();
    for profile in [&[][..], &["--profile", &path]] {
        let answer = sync.cli(&[profile, &["remove", "Movies", "--yes"]].concat())?;
        assert_eq!(
            (answer.code, &*answer.out, &*answer.err),
            (Some(1), "", text)
        );
    }
    assert!(sync.services()?.is_empty());
    assert!(!sync.profile().exists());
    assert_eq!(fs::read_dir(sync.lab.profile())?.count(), 0);
    Ok(())
}

#[test]
fn a_home_folder_that_is_not_known_is_refused() -> io::Result<()> {
    let setup = setup(65)?;
    let (lab, home) = (&setup.lab, &setup.home);
    let _daemon = start(&setup)?;
    let original = settings(lab)?;
    for value in [None, Some(""), Some("here")] {
        for local in ["~", "~/Movies"] {
            let mut command = client(lab, home, &["add", "/Movies", local, "--yes"]);
            command
                .env_remove("HOME")
                .envs(value.map(|value| ("HOME", value)));
            let output = command.output()?;
            let expected = format!(
                "Cannot use \"{local}\", because HOME is not set to a folder. Write the whole path of the folder.\n"
            );
            assert_eq!(
                (output.status.code(), text(&output.stderr)),
                (Some(1), expected)
            );
        }
    }
    assert_eq!((settings(lab)?, fs::read_dir(home)?.count()), (original, 0));
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn add_names_the_start_at_login_before_it_asks_and_then_keeps_its_word() -> io::Result<()> {
    const PLAN: &str = "Sync will start when you log in and end when you log out, even during a download. To keep it on, run: loginctl enable-linger";
    use std::os::unix::fs::PermissionsExt;
    let mut library = Library::new(60);
    let movies = library.folder(0, "Movies");
    library.file(movies, "a.mkv", 300);
    library.file(movies, "b.mkv", 1200);
    let sync = Installed::new(CLI, DAEMON, library)?;
    sync.start()?;
    sync.sign_in()?;
    // This systemd accepts everything and says that it runs the daemon already.
    for name in ["systemctl", "loginctl"] {
        let tool = sync.home.path().join(name);
        fs::write(&tool, "#!/bin/sh\n")?;
        fs::set_permissions(tool, fs::Permissions::from_mode(0o755))?;
    }
    let unit = sync.home.path().join(".config/systemd/user");
    let question = QUESTION.replace("Start?", &format!("{PLAN}\nStart?"));
    for (answer, result) in [
        ("n", "Nothing changed."),
        (
            "y",
            "^CDownloading.\nSync ends when you log out, even during a download. To keep it on, run: loginctl enable-linger",
        ),
    ] {
        assert!(!unit.exists());
        let mut command = sync.command("putio-sync");
        command.args(["add", "/Movies", "~/Movies"]);
        command.env("PATH", sync.home.path());
        let mut open = Terminal::run(command)?.asks("[y/N] ");
        if answer == "y" {
            // Press Ctrl-C while Sync still checks the folder pair at put.io.
            sync.lab.cloud.set_link(Link {
                delay: Duration::from_secs(1),
                pace: Duration::ZERO,
            });
            open.press(b"y\n")?;
            wait("no check at put.io", || sync.lab.cloud.open() > 0);
            open.press(b"\x03")?;
        } else {
            open.press(b"n\n")?;
        }
        let (status, shown) = open.ends()?;
        assert_eq!(status.signal(), (answer == "y").then_some(libc::SIGINT));
        assert_eq!(shown, format!("{question}{answer}\n{result}\n"));
    }
    assert!(unit.exists());
    Ok(())
}
