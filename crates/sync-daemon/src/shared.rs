use std::fs::File;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use sync_client::{Command, Reply, Snapshot};
use sync_core::limit;
use sync_testkit::fixture_file;

const MAX_REVISION: u64 = 32;

pub(super) struct Settings {
    _owner: File,
    root: PathBuf,
    revision: u64,
    text: String,
}

fn read(path: &Path) -> io::Result<String> {
    let mut text = String::new();
    fixture_file(path)?.take(65537).read_to_string(&mut text)?;
    limit::read_only_limit(&text)?;
    Ok(text)
}

impl Settings {
    pub(super) fn open(root: PathBuf) -> io::Result<Self> {
        let mut owner = fixture_file(&root.join("shared-state.fixture"))?;
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(250);
        loop {
            match owner.try_lock() {
                Ok(()) => break,
                Err(std::fs::TryLockError::WouldBlock) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                Err(error) => return Err(io::Error::other(error)),
            }
        }
        let mut marker = String::new();
        (&mut owner).take(64).read_to_string(&mut marker)?;
        if marker != "sync-shared-state-v1" {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let mut text = read(&root.join("config.toml"))?;
        let mut revision = 1;
        for next in 2..=MAX_REVISION {
            match read(&root.join(format!("limit-{next}.toml"))) {
                Ok(saved) if next == revision + 1 => {
                    text = saved;
                    revision = next;
                }
                Ok(_) => return Err(io::ErrorKind::InvalidData.into()),
                Err(error) if error.kind() == io::ErrorKind::NotFound => (),
                Err(error) => return Err(error),
            }
        }
        Ok(Self {
            _owner: owner,
            root,
            revision,
            text,
        })
    }

    fn save(&mut self, revision: u64, kib: u32) -> io::Result<()> {
        if revision != self.revision {
            return Err(io::Error::other(limit::STALE));
        }
        let next = limit::edit(&self.text, kib)?;
        if next == self.text {
            return Ok(());
        }
        if self.revision == MAX_REVISION {
            return Err(io::Error::other("Fixture revision limit reached."));
        }
        let revision = self.revision + 1;
        let mut pending = tempfile::NamedTempFile::new_in(&self.root)?;
        pending.write_all(next.as_bytes())?;
        pending.as_file().sync_all()?;
        pending
            .persist_noclobber(self.root.join(format!("limit-{revision}.toml")))
            .map_err(|error| error.error)?;
        self.text = next;
        self.revision = revision;
        Ok(())
    }

    pub(super) fn dispatch(&mut self, command: Command) -> Reply {
        match command {
            Command::SetLimit { revision, kib } => {
                self.save(revision, kib).map_err(|e| e.to_string())?
            }
            Command::Snapshot => (),
            _ => return Err("Only status and set-limit are available in this fixture.".into()),
        }
        Ok(Snapshot {
            cursor: self.revision - 1,
            stopped: true,
            operation: None,
            account: None,
            link: None,
            revision: self.revision,
            download_limit_kib: limit::read_only_limit(&self.text).map_err(|e| e.to_string())?,
            warning: None,
            folders: None,
        })
    }
}

#[test]
fn exclusive_fixture_preserves_prior_edits_and_rejects_gaps() -> io::Result<()> {
    use std::fs;
    let scratch = tempfile::tempdir()?;
    let root = scratch.path();
    let open = || Settings::open(root.to_owned());
    fs::write(
        root.join("config.toml"),
        "# keep\r\ndownload_limit_kib = 100\r\n",
    )?;
    assert!(open().is_err());
    fs::write(root.join("shared-state.fixture"), "sync-shared-state-v1")?;
    let mut state = open()?;
    assert!(open().is_err());
    assert!(
        state
            .dispatch(Command::SetLimit {
                revision: 1,
                kib: 0
            })
            .is_err()
    );
    let saved = state
        .dispatch(Command::SetLimit {
            revision: 1,
            kib: 250,
        })
        .unwrap();
    assert_eq!((saved.revision, saved.download_limit_kib), (2, 250));
    assert_eq!(
        fs::read_to_string(root.join("limit-2.toml"))?,
        "# keep\r\ndownload_limit_kib = 250\r\n"
    );
    drop(state);
    let mut state = open()?;
    assert_eq!(state.dispatch(Command::Snapshot).unwrap(), saved);
    assert!(
        state
            .dispatch(Command::SetLimit {
                revision: 1,
                kib: 333
            })
            .is_err()
    );
    fs::write(root.join("limit-3.toml"), b"interrupted")?;
    assert!(
        state
            .dispatch(Command::SetLimit {
                revision: 2,
                kib: 333
            })
            .is_err()
    );
    assert_eq!(fs::read(root.join("limit-3.toml"))?, b"interrupted");
    assert_eq!(state.dispatch(Command::Snapshot).unwrap(), saved);
    drop(state);
    assert!(open().is_err());
    fs::rename(root.join("limit-2.toml"), root.join("limit-4.toml"))?;
    fs::remove_file(root.join("limit-3.toml"))?;
    assert!(open().is_err());
    scratch.close()
}
