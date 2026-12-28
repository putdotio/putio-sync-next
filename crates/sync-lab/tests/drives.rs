//! Changes the drive below a paired folder or a profile while the daemon is down.
#![cfg(target_os = "linux")]

use std::fs;
use std::io;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command as Process;
use std::thread;
use std::time::{Duration, Instant};
use sync_client::{Answer, Command, Refusal};
use sync_lab::{ACCOUNT, Daemon, Lab, Library};
use tempfile::TempDir;

const DAEMON: &str = env!("CARGO_BIN_EXE_lab-daemon");
const EVERY: Duration = Duration::from_millis(100);
const REPLACED: &str = "Restore the original drive";
const MISSING: &str = "Sync cannot find the folder that it knows";
/// How often to try for a number that the kernel gives out.
const TRIES: usize = 32;

fn run(program: &str, args: &[&str]) -> io::Result<String> {
    let path = std::env::var("PATH").unwrap_or_default();
    let output = Process::new(program)
        .args(args)
        .env("PATH", format!("{path}:/usr/sbin:/sbin"))
        .output()
        .map_err(|error| io::Error::new(error.kind(), format!("{program}: {error}")))?;
    if !output.status.success() {
        let text = String::from_utf8_lossy(&output.stderr);
        return Err(io::Error::other(format!("{program} {args:?}: {text}")));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

fn root(args: &[&str]) -> io::Result<String> {
    run("sudo", &[&["-n"], args].concat())
}

fn text(path: &Path) -> &str {
    path.to_str().expect("a UTF-8 path")
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    Ext4,
    Btrfs,
    Xfs,
}

const KINDS: [Kind; 3] = [Kind::Ext4, Kind::Btrfs, Kind::Xfs];

impl Kind {
    /// An image with one folder, `home`, that belongs to this user.
    fn format(self, dir: &Path) -> io::Result<PathBuf> {
        let image = dir.join("image");
        fs::File::create_new(&image)?.set_len(400 << 20)?;
        let files = dir.join("files");
        fs::create_dir_all(files.join("home"))?;
        match self {
            Self::Ext4 => run("mkfs.ext4", &["-q", "-d", text(&files), text(&image)]),
            Self::Btrfs => run("mkfs.btrfs", &["-q", "-r", text(&files), text(&image)]),
            Self::Xfs => {
                let owner = fs::metadata(&files)?;
                let (user, group) = (owner.uid(), owner.gid());
                let home = format!("d--755 0 0\nhome d--755 {user} {group}\n$\n$\n");
                let layout = dir.join("layout");
                fs::write(&layout, format!("none\n0 0\n{home}"))?;
                run("mkfs.xfs", &["-q", "-p", text(&layout), text(&image)])
            }
        }?;
        Ok(image)
    }

    /// Give an image the ID of another drive. Every inode and byte in its files stays.
    fn rename(self, image: &Path) -> io::Result<()> {
        let image = text(image);
        match self {
            Self::Ext4 => {
                run("e2fsck", &["-f", "-p", image])?;
                run("tune2fs", &["-U", "random", image])
            }
            Self::Btrfs => run("btrfstune", &["-f", "-u", image]),
            Self::Xfs => run("xfs_admin", &["-U", "generate", image]),
        }
        .map(drop)
    }
}

/// A mount that ends with this value. `device` is its loop device.
struct Mount {
    at: PathBuf,
    device: Option<String>,
}

impl Mount {
    fn end(&mut self) -> io::Result<()> {
        if !self.at.as_os_str().is_empty() {
            let deadline = Instant::now() + Duration::from_secs(10);
            // Another program can look at a new mount for a moment.
            while let Err(error) = root(&["umount", text(&self.at)]) {
                if Instant::now() > deadline {
                    return Err(error);
                }
                thread::sleep(EVERY);
            }
            self.at = PathBuf::new();
        }
        if let Some(device) = &self.device {
            root(&["losetup", "-d", device])?;
            self.device = None;
        }
        Ok(())
    }
}

impl Drop for Mount {
    fn drop(&mut self) {
        if let Err(error) = self.end() {
            eprintln!("Cannot clean up: {error}");
        }
    }
}

fn number(path: &Path) -> io::Result<u64> {
    Ok(fs::metadata(path)?.dev())
}

/// One drive at a fixed path. Its files are below `top`, which is a subvolume on Btrfs.
struct Drive {
    kind: Kind,
    /// Unmounts before `dir` goes.
    mount: Option<Mount>,
    /// Mounts and loop devices that keep a number busy.
    busy: Vec<Mount>,
    image: PathBuf,
    at: PathBuf,
    dir: TempDir,
}

impl Drive {
    fn new(kind: Kind) -> io::Result<Self> {
        let dir = tempfile::tempdir()?;
        let at = dir.path().canonicalize()?.join("drive");
        fs::create_dir(&at)?;
        let image = kind.format(dir.path())?;
        let mut drive = Self {
            kind,
            mount: None,
            busy: Vec::new(),
            image: image.clone(),
            at,
            dir,
        };
        drive.connect(&image, None)?;
        match kind {
            Kind::Btrfs => {
                run("btrfs", &["-q", "subvolume", "create", text(&drive.top())])?;
            }
            _ => fs::create_dir(drive.top())?,
        }
        Ok(drive)
    }

    fn home(&self) -> PathBuf {
        self.at.join("home")
    }

    fn top(&self) -> PathBuf {
        self.home().join("top")
    }

    fn device(&self) -> Option<String> {
        self.mount.as_ref()?.device.clone()
    }

    fn connect(&mut self, image: &Path, device: Option<&str>) -> io::Result<()> {
        let device = match device {
            Some(device) => root(&["losetup", device, text(image)]).map(|_| device.to_owned()),
            None => root(&["losetup", "--find", "--show", text(image)]),
        }?;
        let mut mount = Mount {
            at: PathBuf::new(),
            device: Some(device.clone()),
        };
        root(&["mount", &device, text(&self.at)])?;
        mount.at.clone_from(&self.at);
        self.mount = Some(mount);
        Ok(())
    }

    fn disconnect(&mut self) -> io::Result<()> {
        self.mount.take().map_or(Ok(()), |mut mount| mount.end())
    }

    /// Connect the same drive again under another device number.
    fn renumber(&mut self) -> io::Result<()> {
        let before = number(&self.top())?;
        let device = self.device().expect("a connected drive");
        self.disconnect()?;
        let other = self.dir.path().join("other");
        fs::File::create(&other)?.set_len(1 << 20)?;
        root(&["losetup", &device, text(&other)])?;
        self.busy.push(Mount {
            at: PathBuf::new(),
            device: Some(device),
        });
        // Btrfs has numbers of its own. A small mount takes the lowest free one.
        for index in 0..TRIES {
            if self.kind != Kind::Btrfs {
                break;
            }
            let at = self.dir.path().join(format!("busy-{index}"));
            fs::create_dir(&at)?;
            root(&["mount", "-t", "tmpfs", "tmpfs", text(&at)])?;
            let taken = number(&at)?;
            self.busy.push(Mount { at, device: None });
            if taken == before {
                break;
            }
        }
        self.connect(&self.image.clone(), None)?;
        assert_ne!(number(&self.top())?, before, "the number did not change");
        Ok(())
    }

    /// Connect another drive with the same files, inodes and device number. Only its ID differs.
    fn replace(&mut self, target: &Path) -> io::Result<()> {
        let seen = || -> io::Result<_> {
            let meta = fs::metadata(target)?;
            let marker = match fs::read(target.join(".putio-sync-root")) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => None,
                marker => Some(marker?),
            };
            Ok((meta.dev(), meta.ino(), marker))
        };
        let before = seen()?;
        let device = self.device().expect("a connected drive");
        self.disconnect()?;
        let other = self.dir.path().join("other");
        run("cp", &["--sparse=always", text(&self.image), text(&other)])?;
        self.kind.rename(&other)?;
        for _ in 0..TRIES {
            self.connect(&other, Some(&device))?;
            if number(target)? == before.0 {
                break;
            }
            self.disconnect()?;
        }
        assert_eq!(seen()?, before, "the other drive looks different");
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Place {
    Folder,
    Profile,
}

const PLACES: [Place; 2] = [Place::Folder, Place::Profile];

/// One downloaded file and a stopped daemon, with the folder or the profile on its own drive.
/// The fields drop in this order, so the drive goes last.
struct Case {
    lab: Lab,
    local: PathBuf,
    remote: u64,
    files: u32,
    place: Place,
    _elsewhere: TempDir,
    drive: Drive,
}

impl Case {
    fn new(kind: Kind, place: Place) -> io::Result<Self> {
        eprintln!("{kind:?}, {place:?}");
        let drive = Drive::new(kind)?;
        let elsewhere = tempfile::tempdir()?;
        let other = elsewhere.path().canonicalize()?;
        let (home, local) = match place {
            Place::Folder => (other, drive.top()),
            Place::Profile => (drive.top(), other),
        };
        let mut library = Library::new(41);
        let remote = library.folder(0, "Films");
        let mut lab = Lab::new_in(home, DAEMON, library)?;
        lab.downloads = Some((1, EVERY));
        let local = local.join("films");
        fs::create_dir(&local)?;
        let mut case = Self {
            lab,
            local,
            remote,
            files: 0,
            place,
            _elsewhere: elsewhere,
            drive,
        };
        let daemon = case.start()?;
        daemon.pair("films", &case.local, remote)?;
        case.goes_on(daemon)?;
        Ok(case)
    }

    fn start(&self) -> io::Result<Daemon> {
        self.lab.headless(&self.lab.cloud.token())
    }

    /// The folder that the daemon has to recognize.
    fn target(&self) -> PathBuf {
        match self.place {
            Place::Folder => self.local.clone(),
            Place::Profile => self.lab.profile(),
        }
    }

    /// Add a file on put.io and wait until it is here. Then end the daemon.
    fn goes_on(&mut self, daemon: Daemon) -> io::Result<()> {
        self.files += 1;
        let name = format!("{}.mkv", self.files);
        let remote = self.remote;
        self.lab
            .cloud
            .library(|library| library.file(remote, &name, 300));
        let deadline = Instant::now() + Duration::from_secs(30);
        while !self.local.join(&name).exists() {
            if Instant::now() > deadline {
                let warning = daemon.call(Command::Snapshot)?.warning;
                panic!("{name} did not arrive: {warning:?}");
            }
            thread::sleep(Duration::from_millis(20));
        }
        thread::sleep(EVERY * 3);
        daemon.kill()
    }

    /// Sync writes nothing here, for this reason.
    fn refused(&self, reason: &str) -> io::Result<()> {
        let names = || -> io::Result<Vec<_>> {
            let entries = match fs::read_dir(&self.local) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
                entries => entries?,
            };
            let names = entries.map(|entry| entry.map(|entry| entry.file_name()));
            let mut names = names.collect::<io::Result<Vec<_>>>()?;
            names.sort();
            Ok(names)
        };
        let before = names()?;
        let remote = self.remote;
        self.lab
            .cloud
            .library(|library| library.file(remote, "refused.mkv", 300));
        match (self.place, self.start()) {
            (Place::Profile, Err(error)) => {
                assert!(error.to_string().starts_with("Daemon exited"), "{error}");
            }
            (Place::Profile, Ok(_)) => panic!("the profile opened"),
            (Place::Folder, daemon) => {
                let daemon = daemon?;
                let deadline = Instant::now() + Duration::from_secs(30);
                loop {
                    let warning = daemon.call(Command::Snapshot)?.warning;
                    if warning.as_ref().is_some_and(|text| text.contains(reason)) {
                        break;
                    }
                    assert!(Instant::now() < deadline, "not refused: {warning:?}");
                    thread::sleep(Duration::from_millis(20));
                }
                thread::sleep(EVERY * 5);
                daemon.kill()?;
            }
        }
        assert_eq!(names()?, before);
        Ok(())
    }
}

#[test]
#[ignore = "mounts drives with sudo"]
fn a_drive_with_another_number_goes_on() -> io::Result<()> {
    for kind in KINDS {
        for place in PLACES {
            let mut case = Case::new(kind, place)?;
            case.drive.renumber()?;
            let daemon = case.start()?;
            if place == Place::Folder {
                let docs = case.lab.cloud.library(|library| library.folder(0, "Docs"));
                add(&daemon, docs, &case.drive.top().join("docs"))?;
            }
            case.goes_on(daemon)?;
        }
    }
    Ok(())
}

#[test]
#[ignore = "mounts drives with sudo"]
fn another_drive_with_the_same_number_inode_and_marker_is_refused() -> io::Result<()> {
    for kind in KINDS {
        for place in PLACES {
            let mut case = Case::new(kind, place)?;
            let target = case.target();
            case.drive.replace(&target)?;
            case.refused(REPLACED)?;
            case.drive.disconnect()?;
            let original = case.drive.image.clone();
            case.drive.connect(&original, None)?;
            let daemon = case.start()?;
            case.goes_on(daemon)?;
        }
    }
    Ok(())
}

#[test]
#[ignore = "mounts drives with sudo"]
fn an_empty_mount_point_is_refused() -> io::Result<()> {
    for kind in KINDS {
        let mut case = Case::new(kind, Place::Folder)?;
        case.drive.disconnect()?;
        assert_eq!(fs::read_dir(&case.drive.at)?.count(), 0);
        case.refused(MISSING)?;
        fs::create_dir_all(&case.local)?;
        case.refused(REPLACED)?;
        let original = case.drive.image.clone();
        case.drive.connect(&original, None)?;
        let daemon = case.start()?;
        case.goes_on(daemon)?;
    }
    Ok(())
}

#[test]
#[ignore = "mounts drives with sudo"]
fn removing_a_pair_while_unmounted_leaves_the_mount_point_empty() -> io::Result<()> {
    for kind in KINDS {
        let mut case = Case::new(kind, Place::Folder)?;
        let movie = case.local.join("1.mkv");
        let original = fs::read(&movie)?;
        case.drive.disconnect()?;
        let daemon = case.start()?;
        let remove = Command::Remove {
            account: Some(ACCOUNT),
            name: "films".into(),
        };
        let reply = answer(&daemon, remove)?;
        let Answer::Remove(removal) = reply else {
            panic!("{reply:?}");
        };
        daemon.call(Command::Apply {
            token: removal.token,
        })?;
        daemon.kill()?;
        assert_eq!(fs::read_dir(&case.drive.at)?.count(), 0);
        let image = case.drive.image.clone();
        case.drive.connect(&image, None)?;
        let daemon = case.start()?;
        let folders = daemon.call(Command::Folders)?.folders.expect("the folders");
        assert!(folders.pairs.is_empty(), "{folders:?}");
        assert_eq!(fs::read(&movie)?, original);
        daemon.kill()?;
    }
    Ok(())
}

#[test]
#[ignore = "mounts drives with sudo"]
fn a_btrfs_snapshot_in_place_of_the_original_is_refused() -> io::Result<()> {
    for place in PLACES {
        let mut case = Case::new(Kind::Btrfs, place)?;
        let (top, away) = (case.drive.top(), case.drive.home().join("away"));
        let snapshot = case.drive.home().join("snapshot");
        let inode = fs::metadata(case.target())?.ino();
        let args = ["-q", "subvolume", "snapshot", text(&top), text(&snapshot)];
        run("btrfs", &args)?;
        fs::rename(&top, &away)?;
        fs::rename(&snapshot, &top)?;
        assert_eq!(fs::metadata(case.target())?.ino(), inode);
        case.refused(REPLACED)?;
        fs::rename(&top, &snapshot)?;
        fs::rename(&away, &top)?;
        let daemon = case.start()?;
        case.goes_on(daemon)?;
    }
    Ok(())
}

fn answer(daemon: &Daemon, command: Command) -> io::Result<Answer> {
    let answer = daemon.call(command)?.answer;
    answer.ok_or_else(|| io::Error::other("The daemon gave no answer."))
}

fn ask(daemon: &Daemon, remote: u64, local: &Path) -> io::Result<Answer> {
    let (account, local) = (ACCOUNT, local.to_owned());
    let command = Command::Add {
        account,
        remote,
        local,
    };
    answer(daemon, command)
}

fn add(daemon: &Daemon, remote: u64, local: &Path) -> io::Result<()> {
    match ask(daemon, remote, local)? {
        Answer::Add(added) => {
            let token = added.token;
            daemon.call(Command::Apply { token }).map(drop)
        }
        other => Err(io::Error::other(format!("{local:?}: {other:?}"))),
    }
}

/// No new pair can have this folder, because the pair `films` has it.
fn overlaps(daemon: &Daemon, remote: u64, local: &Path) -> io::Result<()> {
    let pair = "films".into();
    let expected = Answer::Refused(Refusal::LocalOverlap { pair });
    assert_eq!(ask(daemon, remote, local)?, expected, "{local:?}");
    Ok(())
}

/// Show the folder `from` at the new folder `at` too.
fn bind(from: &Path, at: &Path) -> io::Result<Mount> {
    fs::create_dir_all(at)?;
    root(&["mount", "--bind", text(from), text(at)])?;
    Ok(Mount {
        at: at.to_owned(),
        device: None,
    })
}

fn wait(what: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !done() {
        assert!(Instant::now() < deadline, "{what}");
        thread::sleep(Duration::from_millis(20));
    }
}

#[test]
#[ignore = "mounts drives with sudo"]
fn other_folders_change_while_a_drive_is_away_and_after_it_comes_back() -> io::Result<()> {
    for kind in KINDS {
        let mut case = Case::new(kind, Place::Folder)?;
        let other = tempfile::tempdir()?;
        let other = other.path().canonicalize()?;
        let new = |name: &str| case.lab.cloud.library(|library| library.folder(0, name));
        let [docs, music, shows] = ["Docs", "Music", "Shows"].map(new);
        let file = |remote, name: &str| {
            let add = |library: &mut Library| library.file(remote, name, 300);
            case.lab.cloud.library(add)
        };
        let below = case.local.strip_prefix(&case.drive.at).expect("a place");
        let mount = case.drive.at.clone();
        case.drive.disconnect()?;
        let daemon = case.start()?;
        let mut view = bind(mount.parent().expect("a folder"), &other.join("view"))?;
        let seen = view.at.join("drive");
        // First nothing has the path. Then a folder of another drive has it.
        for (remote, name) in [(docs, "docs"), (music, "music")] {
            if name == "music" {
                fs::create_dir_all(&case.local)?;
            }
            for place in [&mount, &seen] {
                overlaps(&daemon, shows, place)?;
                overlaps(&daemon, shows, &place.join(below).join("new"))?;
                let sibling = place.join("docs");
                let answer = ask(&daemon, shows, &sibling)?;
                assert!(
                    matches!(&answer, Answer::Refused(Refusal::OtherPair { pair, reason })
                        if pair == "films" && reason.contains("parent folder")),
                    "{sibling:?}: {answer:?}"
                );
                assert!(!sibling.try_exists()?);
            }
            overlaps(&daemon, shows, &seen.join(below))?;
            let same = ask(&daemon, shows, &case.local)?;
            assert!(matches!(same, Answer::Refused(_)), "{same:?}");
            add(&daemon, remote, &other.join(name))?;
            file(remote, "new.mkv");
            wait(name, || other.join(name).join("new.mkv").exists());
        }
        view.end()?;
        file(case.remote, "late.mkv");

        // The drive appears at another path. Its pair waits, and nobody else gets its folder.
        let original = case.drive.image.clone();
        case.drive.at = other.join("elsewhere");
        fs::create_dir(&case.drive.at)?;
        case.drive.connect(&original, None)?;
        let elsewhere = case.drive.at.join(below);
        for local in [elsewhere.clone(), elsewhere.join("new"), case.drive.top()] {
            overlaps(&daemon, shows, &local)?;
        }
        file(docs, "2.mkv");
        wait("2.mkv", || other.join("docs/2.mkv").exists());
        assert!(!elsewhere.join("late.mkv").exists());

        // Both paths lead to it. Only its own pair works there.
        let mut both = bind(&case.drive.at, &mount)?;
        wait("late.mkv", || elsewhere.join("late.mkv").exists());
        overlaps(&daemon, shows, &elsewhere.join("new"))?;
        file(docs, "3.mkv");
        wait("3.mkv", || other.join("docs/3.mkv").exists());
        assert!(!elsewhere.join("3.mkv").exists());
        daemon.kill()?;
        both.end()?;
    }
    Ok(())
}

#[test]
#[ignore = "mounts drives with sudo"]
fn a_new_mount_folder_after_a_restart_leaves_other_drives_available() -> io::Result<()> {
    mount_folder(false)
}

#[test]
#[ignore = "mounts drives with sudo"]
fn a_missing_bind_mount_can_hide_a_second_drive() -> io::Result<()> {
    mount_folder(true)
}

fn mount_folder(same_volume: bool) -> io::Result<()> {
    let temp = tempfile::tempdir()?;
    let base = temp.path().canonicalize()?;
    let volatile = base.join("run");
    let mounts = volatile.join("media");
    let connect = |name: &str| -> io::Result<Mount> {
        let at = mounts.join(name);
        fs::create_dir_all(&at)?;
        root(&["mount", "-t", "tmpfs", "-o", "mode=777", "tmpfs", text(&at)])?;
        Ok(Mount { at, device: None })
    };
    let source = base.join("outer");
    let start = || -> io::Result<Mount> {
        if same_volume {
            fs::create_dir_all(&source)?;
            return bind(&source, &volatile);
        }
        root(&[
            "mount",
            "-t",
            "tmpfs",
            "-o",
            "mode=777",
            "tmpfs",
            text(&volatile),
        ])?;
        let at = volatile.clone();
        Ok(Mount { at, device: None })
    };
    fs::create_dir(&volatile)?;
    let mut library = Library::new(44);
    let [films, docs, shows] = ["Films", "Docs", "Shows"].map(|name| library.folder(0, name));
    let lab = Lab::new(DAEMON, library)?;
    let mut run = start()?;
    let mut first = connect("first")?;
    let daemon = lab.headless(&lab.cloud.token())?;
    add(&daemon, films, &mounts.join("first/films"))?;
    daemon.kill()?;
    first.end()?;
    run.end()?;

    // Both mounts are gone. Restoring the outer one would hide this drive.
    let mut exposed = connect("second")?;
    let daemon = lab.headless(&lab.cloud.token())?;
    let docs_here = mounts.join("second/docs");
    assert!(
        matches!(
            ask(&daemon, docs, &docs_here)?,
            Answer::Refused(Refusal::OtherPair { .. })
        ),
        "accepted a drive below a missing outer mount"
    );
    assert!(!docs_here.try_exists()?);
    daemon.kill()?;
    exposed.end()?;

    let _run = start()?;
    let _second = connect("second")?;
    fs::create_dir_all(mounts.join("first"))?;
    if !same_volume {
        // An older binding does not say whether `media` was a bind mount.
        let db = lab.profile().join("sync.db");
        let saved = fs::read_to_string(&db)?;
        let (header, json) = saved.split_once('\0').expect("checkpoint");
        let mut checkpoint: serde_json::Value = serde_json::from_str(json)?;
        let binding = checkpoint["bindings"][ACCOUNT.to_string()]["Films"]
            .as_object_mut()
            .expect("saved Films binding");
        assert!(binding.remove("mounts").is_some());
        fs::write(&db, format!("{header}\0{checkpoint}"))?;
        let daemon = lab.headless(&lab.cloud.token())?;
        assert!(matches!(
            ask(&daemon, docs, &docs_here)?,
            Answer::Refused(Refusal::OtherPair { .. })
        ));
        daemon.kill()?;
        fs::write(db, saved)?;
    }
    let daemon = lab.headless(&lab.cloud.token())?;
    let hidden = ask(&daemon, shows, &mounts.join("first/shows"))?;
    assert!(
        matches!(&hidden, Answer::Refused(Refusal::OtherPair { .. })),
        "{hidden:?}"
    );
    let _nested = connect("first/nested")?;
    let nested = ask(&daemon, shows, &mounts.join("first/nested/shows"))?;
    assert!(
        matches!(&nested, Answer::Refused(Refusal::OtherPair { .. })),
        "expected a refusal under the missing mount"
    );
    add(&daemon, docs, &docs_here)?;
    daemon.kill()
}

#[test]
#[ignore = "mounts drives with sudo"]
fn a_missing_bind_inside_a_recreated_mount_can_hide_a_second_drive() -> io::Result<()> {
    let temp = tempfile::tempdir()?;
    let run = temp.path().canonicalize()?.join("run");
    let media = run.join("media");
    let source = run.join("source");
    let connect = |at: &Path| -> io::Result<Mount> {
        fs::create_dir_all(at)?;
        root(&["mount", "-t", "tmpfs", "-o", "mode=777", "tmpfs", text(at)])?;
        Ok(Mount {
            at: at.to_owned(),
            device: None,
        })
    };
    let mut library = Library::new(44);
    let films = library.folder(0, "Films");
    let docs = library.folder(0, "Docs");
    let lab = Lab::new(DAEMON, library)?;
    {
        let _run = connect(&run)?;
        fs::create_dir(&source)?;
        let _media = bind(&source, &media)?;
        let _first = connect(&media.join("first"))?;
        let daemon = lab.headless(&lab.cloud.token())?;
        add(&daemon, films, &media.join("first/films"))?;
        daemon.kill()?;
    }
    let _run = connect(&run)?;
    let second = media.join("second");
    let _second = connect(&second)?;
    let daemon = lab.headless(&lab.cloud.token())?;
    let result = ask(&daemon, docs, &second.join("docs"))?;
    if let Answer::Add(added) = &result {
        daemon.call(Command::Apply {
            token: added.token.clone(),
        })?;
        assert!(second.join("docs").try_exists()?);
        eprintln!("Add and Apply created second/docs");
    }
    daemon.kill()?;
    fs::create_dir(&source)?;
    let mut restored = bind(&source, &media)?;
    assert!(!second.try_exists()?);
    restored.end()?;
    assert!(second.try_exists()?);
    assert!(
        matches!(result, Answer::Refused(Refusal::OtherPair { .. })),
        "restoring the bind hid a drive accepted by Add"
    );
    Ok(())
}

#[test]
#[ignore = "mounts drives with sudo"]
fn a_returning_drive_resumes_only_its_missing_bytes() -> io::Result<()> {
    let mut case = Case::new(Kind::Ext4, Place::Folder)?;
    let second = Drive::new(Kind::Ext4)?;
    let docs = second.top().join("docs");
    let cloud = &case.lab.cloud;
    let ranges = || {
        cloud
            .take_requests()
            .into_iter()
            .filter_map(|line| {
                line.strip_prefix("GET https://s1.put.io/download/")
                    .map(str::to_owned)
            })
            .collect::<Vec<_>>()
    };
    cloud.take_requests();
    let (movie, remote, note) = cloud.library(|library| {
        let remote = library.folder(0, "Docs");
        (
            library.file(case.remote, "movie", 500_000),
            remote,
            library.file(remote, "note", 300),
        )
    });
    let expected = cloud.library(|library| library.bytes(movie))?;
    let film = case.local.join("movie");
    cloud.hold();
    let daemon = case.start()?;
    let stage = || -> io::Result<Option<PathBuf>> {
        for dir in fs::read_dir(&case.local)? {
            let dir = dir?;
            if !dir.file_type()?.is_dir() {
                continue;
            }
            for file in fs::read_dir(dir.path())? {
                let path = file?.path();
                if path.extension().is_some_and(|ext| ext == "stage") && path.metadata()?.len() > 0
                {
                    return Ok(Some(path));
                }
            }
        }
        Ok(None)
    };
    wait("no partial download", || stage().unwrap().is_some());
    daemon.kill()?;
    cloud.release();
    let partial = stage()?.expect("the partial download survived the kill");
    let inode = partial.metadata()?.ino();
    let prefix = fs::read(&partial)?;
    let offset = prefix.len();
    assert!((1..expected.len()).contains(&offset));
    assert_eq!(prefix, expected[..offset]);
    assert_eq!(ranges(), [format!("{movie} bytes=0-")]);
    assert!(!film.try_exists()?);
    case.drive.disconnect()?;
    let daemon = case.start()?;
    add(&daemon, remote, &docs)?;
    wait("second drive stalled", || docs.join("note").exists());
    assert_eq!(
        fs::read(docs.join("note"))?,
        cloud.library(|lib| lib.bytes(note))?
    );
    assert_eq!(ranges(), [format!("{note} bytes=0-")]);
    assert!(fs::read_dir(&case.drive.at)?.next().is_none());

    case.drive.connect(&case.drive.image.clone(), None)?;
    wait("movie did not resume", || film.exists());
    assert_eq!(film.metadata()?.ino(), inode);
    assert_eq!(fs::read(&film)?, expected);
    daemon.kill()?;
    assert_eq!(ranges(), [format!("{movie} bytes={offset}-")]);
    let daemon = case.start()?;
    wait("both pairs checked after restart", || {
        let status = daemon.call(Command::Snapshot).unwrap();
        status.folders.is_some_and(|folders| {
            folders.pairs.len() == 2
                && folders.pairs.iter().all(|pair| {
                    pair.downloads.is_none() && pair.state == Some(sync_client::State::UpToDate)
                })
        })
    });
    daemon.kill()?;
    assert_eq!(ranges(), Vec::<String>::new());
    assert_eq!(film.metadata()?.ino(), inode);
    Ok(())
}

#[test]
#[ignore = "mounts drives with sudo"]
fn two_pairs_stop_when_a_mount_puts_one_inside_the_other() -> io::Result<()> {
    let mut library = Library::new(42);
    let films = library.folder(0, "Films");
    let docs = library.folder(0, "Docs");
    let mut lab = Lab::new(DAEMON, library)?;
    lab.downloads = Some((2, EVERY));
    let home = lab.local("home")?;
    let (films_here, away, outer) = (home.join("films"), home.join("away"), home.join("outer"));
    let daemon = lab.headless(&lab.cloud.token())?;
    fs::create_dir(&films_here)?;
    daemon.pair("films", &films_here, films)?;
    fs::rename(&films_here, &away)?;
    let inner = outer.join("docs");
    add(&daemon, docs, &inner)?;
    fs::rename(&inner, away.join("docs"))?;
    let mount = bind(&away, &outer)?;
    fs::rename(&away, &films_here)?;
    let file = |remote| {
        lab.cloud
            .library(|library| library.file(remote, "a.mkv", 300))
    };
    file(films);
    file(docs);
    thread::sleep(EVERY * 20);
    let folders = daemon.call(Command::Folders)?.folders.expect("the folders");
    for pair in &folders.pairs {
        let why = pair.unavailable.as_deref().unwrap_or_default();
        assert!(why.contains("overlaps"), "{pair:?}");
    }
    assert!(!films_here.join("a.mkv").exists() && !inner.join("a.mkv").exists());
    daemon.kill()?;
    drop(mount);
    Ok(())
}

#[test]
#[ignore = "changes a group with sudo"]
fn a_folder_with_a_group_of_other_users_still_gets_the_file() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let at = dir.path().canonicalize()?;
    let own = fs::metadata(&at)?.gid();
    root(&["chgrp", "65534", text(&at)])?;
    root(&["chmod", "2777", text(&at)])?;
    let mut library = Library::new(43);
    let remote = library.folder(0, "Films");
    library.file(remote, "film.mkv", 300);
    let tools = tempfile::tempdir()?;
    let program = tools.path().join("daemon");
    let script = format!("#!/bin/sh\numask 002\nexec '{DAEMON}' \"$@\"\n");
    fs::write(&program, script)?;
    fs::set_permissions(&program, fs::Permissions::from_mode(0o700))?;
    let mut lab = Lab::new(program, library)?;
    lab.downloads = Some((1, EVERY));
    let daemon = lab.headless(&lab.cloud.token())?;
    daemon.pair("films", &at, remote)?;
    let deadline = Instant::now() + Duration::from_secs(30);
    let film = at.join("film.mkv");
    while !film.exists() {
        assert!(Instant::now() < deadline, "the file did not arrive");
        thread::sleep(Duration::from_millis(20));
    }
    let found = fs::metadata(film)?;
    assert_eq!((found.mode() & 0o777, found.gid()), (0o644, own));
    Ok(())
}
