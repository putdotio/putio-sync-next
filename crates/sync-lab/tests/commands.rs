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
fn add_names_each_limit_at_four_fifths_before_the_question() -> io::Result<()> {
    let setup = setup(95)?;
    let (lab, home, movies) = (&setup.lab, &setup.home, setup.movies);
    let local = home.join("Movies");
    fs::create_dir(&local)?;
    for i in 0..26_214 {
        fs::write(local.join(i.to_string()), [])?;
    }
    lab.cloud
        .library(|library| library.grow(movies, 3_276, 26_214 - 3_276 - 2));
    let _daemon = start(&setup)?;
    let original = settings(lab)?;
    let preview = |folders: usize| -> io::Result<String> {
        lab.cloud.take_requests();
        let terminal = Terminal::open(lab, home, &["add", "/Movies", "Movies"])?;
        let (status, shown) = terminal.asks("Start? [y/N] ").types("n\n")?;
        assert_eq!(status.code(), Some(1), "{shown}");
        let requests = lab.cloud.take_requests();
        let lists = requests
            .iter()
            .filter_map(|line| line.strip_prefix("GET /v2/files/list?parent_id="));
        let mut seen = std::collections::BTreeSet::new();
        let mut roots = 0;
        for list in lists {
            let parent = list.split('&').next().unwrap();
            if parent == "0" {
                roots += 1;
            } else {
                assert!(seen.insert(parent), "listed {parent} twice");
            }
        }
        assert_eq!(roots, 2, "one path lookup and one ancestry check");
        assert!(seen.contains(movies.to_string().as_str()));
        assert_eq!(seen.len(), folders + 1);
        assert_eq!(settings(lab)?, original);
        Ok(shown)
    };
    let below = preview(3_276)?;
    assert!(!below.contains("The limit for add"), "{below}");
    fs::create_dir(local.join("folder"))?;
    lab.cloud.library(|library| library.folder(movies, "last"));
    let at = preview(3_277)?;
    let warnings = "On put.io: 26,215 items. The limit for add is 32,768.
Here: 26,215 items. The limit for add is 32,768.
On put.io: 3,277 folders. The limit for add is 4,096.
Start? [y/N] ";
    assert!(at.contains(warnings), "{at}");

    lab.cloud.library(|library| library.folder(0, "Empty"));
    let args = ["add", "/Empty", "Movies"];
    let (status, shown) = Terminal::open(lab, home, &args)?
        .asks("Start? [y/N] ")
        .types("n\n")?;
    assert_eq!(status.code(), Some(1));
    assert!(shown.contains("Here: 26,215 items."), "{shown}");
    assert!(!shown.contains("On put.io:"), "{shown}");
    lab.cloud.fail_call(1, sync_lab::Fault::Limited(7));
    let output = piped(lab, home, &["add", "/Empty", "Movies", "--yes"], "")?;
    assert!(lab.cloud.take_unused().is_empty());
    assert!(output.status.success(), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
    assert_eq!(
        text(&output.stdout),
        "Download /Empty to ~/Movies: 0 files, 0 bytes.\nNothing on put.io will change.\nStarted. New files arrive by themselves. You can close this terminal.\n"
    );
    Ok(())
}

#[test]
fn add_with_yes_keeps_progress_off_the_terminal() -> io::Result<()> {
    let setup = setup(98)?;
    let lab = &setup.lab;
    lab.cloud
        .library(|library| library.grow(setup.movies, 80, 200));
    let _daemon = start(&setup)?;
    lab.cloud.fail(
        20,
        sync_lab::Fault::Spent {
            seconds: 8,
            early: 0,
        },
    );
    let args = ["add", "/Movies", "Movies", "--yes"];
    let (status, shown) = Terminal::open(lab, &setup.home, &args)?.ends()?;
    assert!(status.success(), "{shown}");
    assert!(lab.cloud.take_refused() > 0);
    assert!(!shown.contains("Listing on put.io:"), "{shown}");
    Ok(())
}

#[test]
fn add_reports_a_count_once_during_a_wait_and_stop_cancels_it() -> io::Result<()> {
    for stop in [true, false] {
        let setup = setup(96)?;
        let (lab, home) = (&setup.lab, &setup.home);
        lab.cloud
            .library(|library| library.grow(setup.movies, 80, 200));
        let daemon = start(&setup)?;
        let original = settings(lab)?;
        lab.cloud.fail(
            20,
            sync_lab::Fault::Spent {
                seconds: 13,
                early: 0,
            },
        );
        let mut command = client(lab, home, &["add", "/Movies", "Movies"]);
        command.env("SYNC_LAB_PATIENCE", "7");
        let open = Terminal::run(command)?.asks(" so far.\n");
        let shown = open.shown.lock().unwrap().clone();
        assert!(shown.starts_with("Listing on put.io: "), "{shown}");
        assert!(!shown.contains(": 0 items"), "{shown}");
        let (status, shown) = if stop {
            daemon.call(sync_client::Command::Stop)?;
            open.ends()?
        } else {
            open.asks("Start? [y/N] ").types("n\n")?
        };
        assert_eq!(status.code(), Some(1), "{shown}");
        assert_eq!(shown.matches("Listing on put.io:").count(), 1, "{shown}");
        assert_eq!(shown.contains("Start?"), !stop, "{shown}");
        assert_eq!(shown.contains("Cancelled by stop."), stop, "{shown}");
        assert_eq!(settings(lab)?, original);
        assert!(!home.join("Movies").exists());
    }
    Ok(())
}

#[test]
fn an_older_client_cannot_apply_a_preview() -> io::Result<()> {
    use std::os::unix::net::UnixStream;
    use sync_client::{Answer, Command, Reply, SOCKET, wire};
    assert_eq!(wire::VERSION, 25);
    let setup = setup(97)?;
    let daemon = start(&setup)?;
    let original = settings(&setup.lab)?;
    let local = setup.home.join("Movies");
    let add = Command::Add {
        account: ACCOUNT,
        remote: setup.movies,
        local: local.clone(),
    };
    let Some(Answer::Add(added)) = daemon.call(add)?.answer else {
        panic!("no preview")
    };
    for version in [20, 21, 22, 23, 24] {
        let mut socket = UnixStream::connect(setup.lab.profile().join(SOCKET))?;
        socket.set_read_timeout(Some(Duration::from_secs(5)))?;
        writeln!(
            socket,
            "[{version},{{\"Apply\":{{\"token\":\"{}\"}}}}]",
            added.token
        )?;
        let error = wire::receive::<Reply>(socket)?.unwrap_err();
        assert!(error.contains("different versions"), "{error}");
    }
    assert_eq!(settings(&setup.lab)?, original);
    assert!(!local.exists());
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
fn removing_a_missing_folder_sticks_when_it_returns_after_restart() -> io::Result<()> {
    let setup = setup(92)?;
    let (lab, home) = (&setup.lab, &setup.home);
    let docs = lab.cloud.library(|library| library.folder(0, "Docs"));
    let daemon = start(&setup)?;
    let run = |args: &[&str]| piped(lab, home, args, "");
    for name in ["Movies", "Docs"] {
        let added = run(&["add", &format!("/{name}"), name, "--yes"])?;
        assert!(added.status.success(), "{added:?}");
    }
    let movies = home.join("Movies");
    wait("movies did not arrive", || {
        movies.join("a.mkv").exists() && movies.join("b.mkv").exists()
    });
    let original = fs::read(movies.join("a.mkv"))?;
    let remote = lab.cloud.library(|library| library.tree(setup.movies));
    fs::write(movies.join("b.mkv"), b"my edit")?;
    let away = home.join("away");
    fs::rename(&movies, &away)?;
    let removed = run(&["remove", "Movies", "--yes"])?;
    assert!(removed.status.success(), "{removed:?}");
    assert!(text(&removed.stdout).ends_with("Removed. Both copies stay.\n"));
    daemon.kill()?;
    assert!(!movies.try_exists()?);
    assert_eq!(
        lab.cloud.library(|library| library.tree(setup.movies)),
        remote
    );
    fs::rename(&away, &movies)?;
    lab.cloud.library(|library| {
        library.file(setup.movies, "late.mkv", 300);
        library.file(docs, "new.txt", 80);
    });
    let daemon = start(&setup)?;
    let folders = daemon.call(sync_client::Command::Folders)?.folders.unwrap();
    assert_eq!(folders.pairs.len(), 1);
    assert_eq!(folders.pairs[0].name, "Docs");
    wait("Docs stopped syncing", || {
        home.join("Docs/new.txt").exists()
    });
    assert_eq!(fs::read(movies.join("a.mkv"))?, original);
    assert_eq!(fs::read(movies.join("b.mkv"))?, b"my edit");
    assert!(!movies.join("late.mkv").try_exists()?);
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
    std::os::unix::fs::symlink(home.join("deep/missing"), home.join("broken"))?;
    let before = settings(lab)?;
    for (local, why) in [
        ("broken/../Movies", "Cannot use \"broken/../Movies\"."),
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
    assert_eq!(settings(lab)?, before);
    assert!(!home.join("Movies").exists());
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

fn table(home: &Path, name: &str, local: &str, remote: u64) -> String {
    let local = home.join(local);
    format!(
        "\n[folders.{ACCOUNT}.pairs.{name}]\nlocal = {local:?}\nremote = {remote}\nmode = 'download'\n"
    )
}

/// Three pairs whose files arrived. The user deleted one file in each.
struct Pairs {
    /// It ends before the lab deletes its folders.
    daemon: Daemon,
    lab: Lab,
    home: PathBuf,
    films: u64,
    shows: u64,
}

impl Pairs {
    fn new(seed: u64) -> io::Result<Self> {
        Self::new_in(&std::env::temp_dir(), seed)
    }

    fn new_in(parent: &Path, seed: u64) -> io::Result<Self> {
        let mut library = Library::new(seed);
        let [films, music, old, shows] =
            ["Films", "Music", "Old", "Shows"].map(|name| library.folder(0, name));
        for folder in [films, music, old, shows] {
            for name in ["a.mkv", "b.mkv", "c.mkv"] {
                library.file(folder, name, 1000);
            }
        }
        let mut lab = Lab::new_in(parent, DAEMON, library)?;
        lab.downloads = Some((2, EVERY));
        let home = lab.local("home")?;
        let daemon = lab.headless(&lab.cloud.token())?;
        let mut config = settings(&lab)?;
        for (name, id) in [("films", films), ("music", music), ("old", old)] {
            fs::create_dir(home.join(name))?;
            config += &table(&home, name, name, id);
        }
        let revision = daemon.call(sync_client::Command::Snapshot)?.revision;
        let preview = daemon.call(sync_client::Command::Preview {
            account: ACCOUNT,
            revision,
            config,
        })?;
        let preview = preview.folders.and_then(|folders| folders.preview);
        let token = preview.expect("a preview").token;
        daemon.call(sync_client::Command::Apply { token })?;
        let pairs = Self {
            lab,
            home,
            daemon,
            films,
            shows,
        };
        pairs.settles(3, "3 files, up to date")?;
        for name in ["films", "music", "old"] {
            fs::remove_file(pairs.home.join(name).join("a.mkv"))?;
        }
        pairs.settles(3, "2 files, up to date")?;
        Ok(pairs)
    }

    /// Wait until the status has this text so often.
    fn settles(&self, count: usize, what: &str) -> io::Result<()> {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let shown = text(&piped(&self.lab, &self.home, &["status"], "")?.stdout);
            if shown.matches(what).count() == count {
                return Ok(());
            }
            assert!(Instant::now() < deadline, "{what}: {shown}");
            thread::sleep(Duration::from_millis(20));
        }
    }

    fn save(&self, text: &str) -> io::Result<()> {
        fs::write(self.lab.profile().join("config.toml"), text)
    }

    fn ask(&self) -> io::Result<Terminal> {
        Ok(Terminal::open(&self.lab, &self.home, &["apply"])?.asks("[y/N] "))
    }

    fn table(&self, name: &str, local: &str, remote: u64) -> String {
        table(&self.home, name, local, remote)
    }

    /// The names of the files in a local folder.
    fn files(&self, local: &str) -> io::Result<Vec<String>> {
        let mut names = Vec::new();
        for entry in fs::read_dir(self.home.join(local))? {
            let name = entry?.file_name().to_string_lossy().into_owned();
            if !name.starts_with(".putio") {
                names.push(name);
            }
        }
        names.sort();
        Ok(names)
    }
}

const REVIEW: &str = "Changed: films
  The local folder was ~/films. The files there stay.
  Download /Films to ~/drive/films: 3 files, 3 KB.
  ~/drive/films does not exist yet. Sync creates it.
  Files that you deleted here before can download again.

New: shows
  Download /Shows to ~/shows: 3 files, 3 KB.
  ~/shows does not exist yet. Sync creates it.

New: tunes
  Download /Music to ~/music: 1 file, 1 KB.
  Here already: 2 files, 2 KB. Sync compares them first. If one differs, it stays, and the one on put.io does not arrive.
  Files that you deleted here before can download again.

Removed: music
  Both copies stay, here and on put.io.

Removed: old
  Both copies stay, here and on put.io.

Limits or exclude patterns change too.
Nothing on put.io will change.
Apply? [y/N] ";

#[test]
fn apply_shows_every_folder_change_and_does_what_it_says() -> io::Result<()> {
    let pairs = Pairs::new(61)?;
    let before = settings(&pairs.lab)?;
    let (kept, old) = before.split_at(before.find("pairs.old").expect("a pair"));
    assert!(old.contains("remote"));
    let kept = kept.trim_end_matches(|c| c != '\n');
    let edited = kept
        .replace("pairs.music", "pairs.tunes")
        .replace("home/films", "home/drive/films")
        .replace("download_limit_kib = 1048576", "download_limit_kib = 90000");
    assert_ne!(edited, kept);
    let edited = edited + &pairs.table("shows", "shows", pairs.shows);
    pairs.save(&edited)?;
    // Both answers and Ctrl-C change nothing.
    for (keys, end) in [("n\n", "\nNothing changed.\n"), ("\u{3}", "")] {
        let (status, shown) = pairs.ask()?.types(keys)?;
        assert!(shown.starts_with(REVIEW), "{shown}");
        assert!(!status.success() && shown.ends_with(end), "{shown}");
        assert_eq!(settings(&pairs.lab)?, edited);
        assert!(!pairs.home.join("drive").exists() && !pairs.home.join("shows").exists());
    }
    let output = piped(&pairs.lab, &pairs.home, &["apply"], "y\n")?;
    assert_eq!(output.status.code(), Some(2));
    assert!(text(&output.stderr).contains("Add --yes to confirm."));

    let (status, shown) = pairs.ask()?.types("y\n")?;
    assert_eq!(
        shown,
        format!("{REVIEW}y\nApplied. You can close this terminal.\n")
    );
    assert!(status.success());
    let all = ["a.mkv", "b.mkv", "c.mkv"];
    wait("the new folders", || {
        ["drive/films", "shows"]
            .iter()
            .all(|name| pairs.files(name).is_ok_and(|files| files == all))
    });
    pairs.settles(3, "3 files, up to date")?;
    assert_eq!(pairs.files("music")?, all);
    thread::sleep(3 * EVERY);
    for name in ["films", "old"] {
        assert_eq!(pairs.files(name)?, all[1..], "{name}");
    }
    assert_eq!(settings(&pairs.lab)?, edited);
    let output = piped(&pairs.lab, &pairs.home, &["apply", "--yes"], "")?;
    assert_eq!(text(&output.stdout), "Nothing to apply.\n");
    assert!(output.status.success());
    assert_eq!(pairs.lab.cloud.take_unexpected(), [""; 0]);
    Ok(())
}

#[test]
fn apply_never_does_something_else_than_it_showed() -> io::Result<()> {
    let pairs = Pairs::new(62)?;
    let before = settings(&pairs.lab)?;
    let added = before.clone() + &pairs.table("shows", "shows", pairs.shows);
    fs::create_dir(pairs.home.join("shows"))?;
    pairs.save(&added)?;
    let mut open = pairs.ask()?;
    let changed = "y\nSomething changed after this preview, so nothing was applied.\n\n";
    let other = added.replace("/shows\"", "/series\"");
    let steps: [(&str, &dyn Fn() -> io::Result<()>); 3] = [
        ("Download /Shows to ~/shows: 4 files, 3 KB.", &|| {
            let file = |library: &mut Library| library.file(pairs.shows, "d.mkv", 10);
            pairs.lab.cloud.library(file);
            Ok(())
        }),
        (
            "Skipped, because another file or folder is in the way, here or on put.io: 1 file.",
            &|| fs::write(pairs.home.join("shows/d.mkv"), "mine!"),
        ),
        ("Download /Shows to ~/series: 4 files, 3 KB.", &|| {
            pairs.save(&other)
        }),
    ];
    for (line, step) in steps {
        step()?;
        open.press(b"y\n")?;
        let start = open.shown.lock().unwrap().len();
        wait(line, || {
            open.shown.lock().unwrap().len() > start + changed.len() + 60
        });
        open = open.asks("[y/N] ");
        let shown = open.shown.lock().unwrap().clone();
        let last = shown.rsplit_once(changed).map(|(_, last)| last.to_owned());
        assert!(last.is_some_and(|last| last.contains(line)), "{shown}");
        let folders = pairs.daemon.call(sync_client::Command::Snapshot)?.folders;
        assert_eq!(folders.expect("the folders").pairs.len(), 3);
    }
    // The user takes the change back.
    pairs.save(&before)?;
    let (status, shown) = open.types("y\n")?;
    assert!(
        shown.ends_with(&format!("{changed}Nothing to apply.\n")),
        "{shown}"
    );
    assert!(status.success());
    assert!(!pairs.home.join("series").exists());
    assert_eq!(pairs.files("shows")?, ["d.mkv"]);
    Ok(())
}

#[test]
fn apply_names_what_it_cannot_use_and_writes_a_missing_file_back() -> io::Result<()> {
    let pairs = Pairs::new(63)?;
    let before = settings(&pairs.lab)?;
    let run = || piped(&pairs.lab, &pairs.home, &["apply", "--yes"], "");
    let lines = before.lines().count();
    let inside = pairs.home.join("films");
    for (edit, error) in [
        (
            format!("{before}exclude = [\n"),
            format!(
                "Sync cannot use config.toml and keeps the old settings. Line {}: this is not valid TOML.\n",
                lines + 1
            ),
        ),
        (
            before.clone() + &pairs.table("shows", "films/shows", pairs.shows),
            "shows: This folder is inside the folder of films, or holds it.\n".into(),
        ),
        (
            before.clone() + &pairs.table("shows", "shows", pairs.films),
            "shows: This put.io folder is inside the one of films, or holds it.\n".into(),
        ),
        (
            before.clone() + &pairs.table("shows", "shows", 987_654),
            "shows: put.io has no folder with the ID 987654.\n".into(),
        ),
    ] {
        pairs.save(&edit)?;
        let output = run()?;
        assert_eq!(text(&output.stderr), error);
        assert_eq!(
            (output.status.code(), text(&output.stdout)),
            (Some(1), String::new())
        );
        assert_eq!(settings(&pairs.lab)?, edit);
        assert!(inside.join("b.mkv").exists() && !inside.join("shows").exists());
    }

    let path = pairs.lab.profile().join("config.toml");
    pairs.save(&before)?;
    pairs.daemon.call(sync_client::Command::Snapshot)?;
    fs::remove_file(&path)?;
    let question = "config.toml is missing. Sync still has its last text, with your comments.\nWrite it back? [y/N] ";
    let (_, shown) = pairs.ask()?.types("n\n")?;
    assert_eq!(shown, format!("{question}n\nNothing changed.\n"));
    assert!(!path.exists());
    // A file that comes back during the question stays.
    let open = pairs.ask()?;
    pairs.save("mine")?;
    let (status, shown) = open.types("y\n")?;
    let there =
        "config.toml is there again, so Sync did not write it. Run \"putio-sync apply\" again.\n";
    assert_eq!(shown, format!("{question}y\n{there}"));
    assert_eq!(status.code(), Some(1), "{shown}");
    assert_eq!(settings(&pairs.lab)?, "mine");
    fs::remove_file(&path)?;
    let (status, shown) = pairs.ask()?.types("y\n")?;
    let written = "Written back. The settings did not change.\n";
    assert_eq!(shown, format!("{question}y\n{written}"));
    assert!(status.success());
    assert_eq!(settings(&pairs.lab)?, before);
    Ok(())
}

#[test]
fn apply_says_what_happens_when_pairs_trade_their_names() -> io::Result<()> {
    let pairs = Pairs::new(64)?;
    let run = |args: &[&str]| piped(&pairs.lab, &pairs.home, args, "");
    assert!(run(&["folders", "pause", "old"])?.status.success());
    let films = fs::read(pairs.home.join("films/b.mkv"))?;
    let edited = settings(&pairs.lab)?
        .replace("pairs.music", "pairs.new")
        .replace("pairs.old", "pairs.music")
        .replace("pairs.new", "pairs.old")
        .replace(
            &format!("remote = {}\n", pairs.films),
            &format!("remote = {}\n", pairs.shows),
        );
    pairs.save(&edited)?;
    let output = run(&["apply", "--yes"])?;
    assert!(output.status.success(), "{output:?}");
    let expected = "Changed: films
  The put.io folder was /Films. Files from there stay here.
  Download /Shows to ~/films: 1 file, 1 KB.
  Skipped, because another file or folder is in the way, here or on put.io: 2 files.

Changed: music
  The local folder was ~/music. The files there stay.
  The put.io folder was /Music.
  Download /Old to ~/old: 1 file, 1 KB.
  Here already: 2 files, 2 KB. Sync compares them first. If one differs, it stays, and the one on put.io does not arrive.
  Files that you deleted here before can download again.

Changed: old
  The local folder was ~/old. The files there stay.
  The put.io folder was /Old.
  Download /Music to ~/music: 1 file, 1 KB.
  Here already: 2 files, 2 KB. Sync compares them first. If one differs, it stays, and the one on put.io does not arrive.
  Files that you deleted here before can download again.
  It stays paused.

Nothing on put.io will change.
Applied. You can close this terminal.
";
    assert_eq!(text(&output.stdout), expected);
    let all = ["a.mkv", "b.mkv", "c.mkv"];
    wait("the files of the pairs that run", || {
        let arrived = |name| pairs.files(name).is_ok_and(|files| files == all);
        arrived("films") && arrived("old")
    });
    thread::sleep(3 * EVERY);
    assert_eq!(pairs.files("music")?, all[1..], "it stays paused");
    assert_eq!(fs::read(pairs.home.join("films/b.mkv"))?, films);
    assert!(run(&["folders", "resume", "old"])?.status.success());
    wait("the paused folder", || {
        pairs.home.join("music/a.mkv").exists()
    });
    Ok(())
}

#[test]
fn apply_says_what_happens_when_a_pair_takes_the_folder_of_another() -> io::Result<()> {
    let pairs = Pairs::new(65)?;
    let run = |args: &[&str]| piped(&pairs.lab, &pairs.home, args, "");
    for name in ["music", "old"] {
        assert!(run(&["folders", "pause", name])?.status.success());
    }
    let before = settings(&pairs.lab)?;
    let start = before.find("[folders").expect("a pair");
    let edited = before[start..]
        .split("\n\n")
        .filter(|table| !table.contains("pairs.films"))
        .collect::<Vec<_>>()
        .join("\n\n")
        .replace("pairs.music", "pairs.films")
        .replace("pairs.old", "pairs.archive");
    pairs.save(&(before[..start].to_owned() + &edited))?;
    let output = run(&["apply", "--yes"])?;
    assert!(output.status.success(), "{output:?}");
    let expected = "New: archive
  Download /Old to ~/old: 1 file, 1 KB.
  Here already: 2 files, 2 KB. Sync compares them first. If one differs, it stays, and the one on put.io does not arrive.
  Files that you deleted here before can download again.
  It stays paused.

Changed: films
  The local folder was ~/films. The files there stay.
  The put.io folder was /Films.
  Download /Music to ~/music: 1 file, 1 KB.
  Here already: 2 files, 2 KB. Sync compares them first. If one differs, it stays, and the one on put.io does not arrive.
  Files that you deleted here before can download again.

Removed: music
  Both copies stay, here and on put.io.

Removed: old
  Both copies stay, here and on put.io.

Nothing on put.io will change.
Applied. You can close this terminal.
";
    assert_eq!(text(&output.stdout), expected);
    wait("the deleted file", || {
        pairs.home.join("music/a.mkv").exists()
    });
    thread::sleep(3 * EVERY);
    for name in ["films", "old"] {
        assert_eq!(pairs.files(name)?, ["b.mkv", "c.mkv"], "{name}");
    }
    Ok(())
}

/// The answer of a command that failed.
fn refused(pairs: &Pairs, args: &[&str]) -> io::Result<String> {
    let output = piped(&pairs.lab, &pairs.home, args, "")?;
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    Ok(text(&output.stderr))
}

fn unsaved(help: &str, path: &Path) -> String {
    let help = help.replace("PATH", &format!("{path:?}"));
    format!("Sync cannot save this change and keeps the old settings. {help}\n")
}

#[test]
fn a_change_that_sync_cannot_save_says_what_helps() -> io::Result<()> {
    let pairs = Pairs::new(66)?;
    let before = settings(&pairs.lab)?;
    let block = pairs.lab.profile().join("sync.db.new");
    fs::create_dir(&block)?;
    // macOS and Linux refuse to delete a folder as a file with different errors.
    let help = match cfg!(target_os = "macos") {
        true => "Restore write access to PATH.",
        false => "Check the folder PATH and its drive.",
    };
    let error = unsaved(help, &pairs.lab.profile());
    for args in [
        &["add", "/Shows", "shows", "--yes"][..],
        &["remove", "films", "--yes"],
    ] {
        assert_eq!(refused(&pairs, args)?, error);
        assert_eq!(settings(&pairs.lab)?, before);
    }
    let edited = before + &pairs.table("series", "series", pairs.shows);
    pairs.save(&edited)?;
    for _ in 0..2 {
        assert_eq!(refused(&pairs, &["apply", "--yes"])?, error);
        assert_eq!(settings(&pairs.lab)?, edited);
    }
    let folders = pairs.daemon.call(sync_client::Command::Snapshot)?.folders;
    assert_eq!(folders.expect("the folders").pairs.len(), 3);
    fs::remove_dir(&block)?;
    let output = piped(&pairs.lab, &pairs.home, &["apply", "--yes"], "")?;
    assert!(output.status.success(), "{output:?}");
    pairs.settles(1, "3 files, up to date")
}

#[test]
#[ignore = "needs SYNC_LAB_SMALL_DRIVE, an empty drive of 4 MiB"]
fn apply_on_a_full_drive_says_what_helps() -> io::Result<()> {
    let drive = std::env::var_os("SYNC_LAB_SMALL_DRIVE").ok_or(io::ErrorKind::NotFound)?;
    let pairs = Pairs::new_in(Path::new(&drive), 67)?;
    let before = settings(&pairs.lab)?;
    let filler = pairs.home.join("filler");
    let fill = || {
        let mut file = fs::File::create(&filler)?;
        while file.write_all(&[1; 512]).is_ok() {}
        Ok::<_, io::Error>(())
    };
    let profile = pairs.lab.profile();
    let help = "Free up space on the drive with PATH.";
    let old = before.find("\n[folders.7.pairs.old]").expect("a pair");
    let added = before.clone() + &pairs.table("shows", "shows", pairs.shows);
    for (edited, place) in [
        (added, pairs.home.join("shows")),
        (before[..old].to_owned(), profile.clone()),
    ] {
        pairs.save(&edited)?;
        fill()?;
        assert_eq!(refused(&pairs, &["apply", "--yes"])?, unsaved(help, &place));
        assert_eq!(settings(&pairs.lab)?, edited);
        fs::remove_file(&filler)?;
        let output = piped(&pairs.lab, &pairs.home, &["apply", "--yes"], "")?;
        assert!(output.status.success(), "{output:?}");
    }
    let last = settings(&pairs.lab)?;
    fs::remove_file(profile.join("config.toml"))?;
    fill()?;
    let error = format!(
        "Sync cannot write config.toml back. {}\n",
        help.replace("PATH", &format!("{profile:?}"))
    );
    assert_eq!(refused(&pairs, &["apply", "--yes"])?, error);
    fs::remove_file(&filler)?;
    let output = piped(&pairs.lab, &pairs.home, &["apply", "--yes"], "")?;
    assert!(output.status.success(), "{output:?}");
    assert_eq!(settings(&pairs.lab)?, last);
    Ok(())
}

#[test]
fn apply_works_while_files_arrive() -> io::Result<()> {
    for (from, to, applies) in [
        ("pairs.films", "pairs.cinema", true),
        ("remote = 1\n", "remote = SHOWS\n", true),
        ("pairs.films", "pairs.cinema", false),
    ] {
        let mut library = Library::new(68);
        let films = library.folder(0, "Films");
        let shows = library.folder(0, "Shows");
        library.file(shows, "show.mkv", 1_000);
        for at in 0..8 {
            let season = library.folder(films, format!("Season {at}"));
            for at in 0..15 {
                library.file(season, format!("{at}.mkv"), 1_000);
            }
        }
        let mut lab = Lab::new(DAEMON, library)?;
        lab.downloads = Some((2, EVERY));
        lab.cloud.set_link(Link {
            delay: Duration::from_millis(50),
            pace: Duration::ZERO,
        });
        let home = lab.local("home")?;
        let daemon = lab.headless(&lab.cloud.token())?;
        fs::create_dir(home.join("films"))?;
        daemon.pair("films", &home.join("films"), films)?;
        let count = || {
            let seasons = (0..8).map(|at| home.join(format!("films/Season {at}")));
            let files = seasons.filter_map(|season| fs::read_dir(season).ok());
            files.map(Iterator::count).sum::<usize>()
        };
        wait("the first files", || count() > 5);
        let from = from.replace("= 1\n", &format!("= {films}\n"));
        let to = to.replace("SHOWS", &shows.to_string());
        let text = settings(&lab)?.replace('"', "'");
        let edited = text.replace(&from, &to);
        assert_ne!(edited, text, "{from}");
        fs::write(lab.profile().join("config.toml"), &edited)?;
        let open = Terminal::open(&lab, &home, &["apply"])?.asks("[y/N] ");
        let before = count();
        wait("more files", || count() > before + 8);
        if applies {
            let (status, shown) = open.types("y\n")?;
            assert!(status.success() && count() < 120, "{to}: {shown}");
            assert_eq!(shown.matches("[y/N]").count(), 1, "{to}: {shown}");
            continue;
        }
        fs::write(home.join("films/mine.mkv"), "mine")?;
        let mut open = open;
        open.press(b"y\n")?;
        let text = "Something changed after this preview, so nothing was applied.";
        wait(text, || open.shown.lock().unwrap().contains(text));
    }
    Ok(())
}

#[test]
fn apply_changes_nothing_while_sync_is_stopped() -> io::Result<()> {
    let sync = stopped(69, &["films"])?;
    let edited = settings(&sync.lab)?.replace("pairs.films", "pairs.cinema");
    fs::write(sync.lab.profile().join("config.toml"), &edited)?;
    let output = run(&sync, &["apply", "--yes"])?.wait_with_output()?;
    assert_eq!(
        (output.status.code(), text(&output.stderr)),
        (Some(1), OFF.into())
    );
    assert_eq!(settings(&sync.lab)?, edited);
    let saved = fs::read_to_string(sync.lab.profile().join("sync.db"))?;
    assert!(!saved.contains("cinema"), "{saved}");
    assert!(sync.services()?.is_empty());
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn add_names_the_start_at_login_before_it_asks_and_then_keeps_its_word() -> io::Result<()> {
    interrupted_add(Apply::Saved)
}

#[cfg(target_os = "linux")]
#[test]
fn an_interrupted_add_that_expired_never_grants_login() -> io::Result<()> {
    interrupted_add(Apply::Expired)
}

#[cfg(target_os = "linux")]
#[test]
fn a_killed_add_that_stop_cancelled_never_grants_login() -> io::Result<()> {
    interrupted_add(Apply::Stopped)
}

#[cfg(target_os = "linux")]
#[test]
fn autostart_off_during_apply_overrides_the_offer() -> io::Result<()> {
    interrupted_add(Apply::Off)
}

#[cfg(target_os = "linux")]
#[test]
fn an_unwritable_login_promise_reports_the_problem_after_saving() -> io::Result<()> {
    interrupted_add(Apply::Unwritable)
}

#[cfg(target_os = "linux")]
#[test]
fn overlapping_confirmations_keep_login_with_the_saved_proposal() -> io::Result<()> {
    for offered in [true, false] {
        interrupted_add(Apply::Overlap { offered })?;
    }
    Ok(())
}

#[cfg(target_os = "linux")]
enum Apply {
    Saved,
    Expired,
    Stopped,
    Off,
    Unwritable,
    Overlap { offered: bool },
}

#[cfg(target_os = "linux")]
fn interrupted_add(apply: Apply) -> io::Result<()> {
    const PLAN: &str = "Sync will start when you log in and end when you log out, even during a download. To keep it on after a logout, run: loginctl enable-linger";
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
        fs::write(&tool, "#!/bin/sh\necho \"$2\" >> \"$HOME/calls\"\n")?;
        fs::set_permissions(tool, fs::Permissions::from_mode(0o755))?;
    }
    let label = sync_lab::installed::LABEL;
    let unit = sync
        .home
        .path()
        .join(format!(".config/systemd/user/{label}.service"));
    let question = QUESTION.replace("Start?", &format!("{PLAN}\nStart?"));
    let add = |local: &str, offer: bool| -> io::Result<Terminal> {
        let mut command = sync.command("putio-sync");
        command.args(["add", "/Movies", local]);
        command.env("PATH", if offer { sync.home.path() } else { &sync.root });
        Ok(Terminal::run(command)?.asks("[y/N] "))
    };
    if let Apply::Overlap { offered } = apply {
        use std::os::unix::net::UnixListener;
        let mut first = add("~/Movies", offered)?;
        let mut second = add("~/Other", true)?;
        // Capture both confirmed requests before the daemon saves either proposal.
        let socket = sync.profile().join(sync_client::SOCKET);
        let real = socket.with_extension("real");
        fs::rename(&socket, &real)?;
        let listener = UnixListener::bind(&socket)?;
        listener.set_nonblocking(true)?;
        let confirm = |client: &mut Terminal| -> io::Result<_> {
            client.press(b"y\n")?;
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                match listener.accept() {
                    Ok((stream, _)) => return sync_client::request(stream),
                    Err(e)
                        if e.kind() == io::ErrorKind::WouldBlock && Instant::now() < deadline =>
                    {
                        thread::yield_now();
                    }
                    Err(e) => return Err(e),
                }
            }
        };
        let (winner, _first) = confirm(&mut first)?;
        let (stale, _second) = confirm(&mut second)?;
        fs::rename(real, socket)?;
        for client in [first, second] {
            assert_eq!(client.types("\x03")?.0.code(), Some(130));
        }
        sync_client::call(&sync.profile(), winner)?;
        assert!(sync_client::call(&sync.profile(), stale).is_err());
        assert!(!sync.home.path().join("Other").exists());
    } else {
        let (status, shown) = add("~/Movies", true)?.types("n\n")?;
        assert_eq!(status.code(), Some(1));
        assert_eq!(shown, format!("{question}n\nNothing changed.\n"));
        assert!(!unit.exists());
        let mut open = add("~/Movies", true)?;
        let (reached, release) = sync.lab.cloud.hold_listing(movies);
        open.press(b"y\n")?;
        reached
            .recv_timeout(Duration::from_secs(5))
            .map_err(io::Error::other)?;
        match apply {
            Apply::Off => {
                let off = sync
                    .command("putio-sync")
                    .env("PATH", sync.home.path())
                    .args(["autostart", "off"])
                    .output()?;
                assert!(off.status.success(), "{off:?}");
                drop(release);
                let (status, shown) = open.ends()?;
                assert!(status.success(), "{shown}");
                assert!(!sync.profile().join("login.promised").exists());
            }
            Apply::Unwritable => {
                fs::create_dir(sync.profile().join("login.promised"))?;
                drop(release);
                let (status, shown) = open.ends()?;
                assert!(status.success(), "{shown}");
                assert!(shown.contains("Cannot save the start at login"), "{shown}");
            }
            Apply::Stopped => {
                open.child.kill()?;
                assert_eq!(open.ends()?.0.signal(), Some(libc::SIGKILL));
                sync.stop()?;
                assert_eq!(sync.cli(&["status"])?, off(OFF));
                drop(release);
            }
            Apply::Saved | Apply::Expired => {
                if matches!(apply, Apply::Expired) {
                    let config = sync.profile().join("config.toml");
                    fs::write(&config, fs::read_to_string(&config)? + "# edited\n")?;
                }
                let (status, shown) = open.types("\x03")?;
                assert_eq!(status.code(), Some(130), "{shown}");
                let hint = "Sync can still finish this. Check with \"putio-sync status\".";
                assert_eq!(shown, format!("{question}y\n^C\n{hint}\n"));
                drop(release);
            }
            Apply::Overlap { .. } => unreachable!(),
        }
    }
    assert!(!unit.exists());
    let mut start = sync.command("putio-sync");
    let started = start.env("PATH", sync.home.path()).arg("start").output()?;
    assert!(started.status.success(), "{started:?}");
    let save = !matches!(apply, Apply::Expired | Apply::Stopped);
    let login = matches!(apply, Apply::Saved | Apply::Overlap { offered: true });
    assert_eq!(sync.home.path().join("Movies").exists(), save);
    assert_eq!(unit.exists(), login);
    let calls = fs::read_to_string(sync.home.path().join("calls"))?;
    assert_eq!(calls.lines().any(|call| call == "enable"), login, "{calls}");
    Ok(())
}

#[test]
fn folders_preview_keeps_an_unchanged_missing_pair() -> io::Result<()> {
    let mut library = Library::new(57);
    let films = library.folder(0, "Films");
    let docs = library.folder(0, "Docs");
    let lab = Lab::new(DAEMON, library)?;
    let home = lab.local("home")?;
    let here = lab.local("films")?;
    let away = home.join("away");
    let daemon = lab.headless(&lab.cloud.token())?;
    let base = settings(&lab)?;
    let revision = daemon.pair("films", &here, films)?.revision.to_string();
    let before = settings(&lab)?;
    fs::rename(&here, &away)?;
    fs::create_dir(away.join("inside"))?;
    let local = home.join("docs");
    fs::create_dir(&local)?;
    let account = ACCOUNT.to_string();
    let preview = |config: &str| {
        fs::write(home.join("copy.toml"), config)?;
        let args = ["folders", "preview", &account, &revision, "copy.toml"];
        piped(&lab, &home, &args, "")
    };
    let extra = table(&home, "docs", "docs", docs);
    for invalid in [
        base.clone() + &extra,
        base + &table(&home, "films", "docs", films),
        before.clone() + "exclude = ['*.tmp']\n" + &extra,
        before.clone() + &table(&home, "docs", "away/inside", docs),
        before.clone() + &table(&home, "docs", "docs", films),
    ] {
        let output = preview(&invalid)?;
        assert_eq!(output.status.code(), Some(1), "{invalid}: {output:?}");
    }
    let next = before.clone() + &extra;
    let ask = || -> io::Result<String> {
        let output = preview(&next)?;
        assert!(output.status.success(), "{output:?}");
        let shown = text(&output.stdout);
        let token = shown
            .split_once("Confirm with: folders apply ")
            .expect("a token")
            .1;
        Ok(token.trim().to_owned())
    };
    let apply = |token: &str| piped(&lab, &home, &["folders", "apply", token], "");
    let token = ask()?;
    fs::create_dir(&here)?;
    assert_eq!(apply(&token)?.status.code(), Some(1));
    fs::remove_dir(&here)?;
    assert_eq!(settings(&lab)?, before);
    assert!(!local.join(".putio-sync-root").exists());
    let output = apply(&ask()?)?;
    assert!(output.status.success(), "{output:?}");
    assert_eq!(settings(&lab)?, next);
    assert!(local.join(".putio-sync-root").exists() && !here.exists());
    Ok(())
}
