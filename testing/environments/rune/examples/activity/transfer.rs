use super::{Activity, Window};
use std::path::{Component, Path};
use std::process::{Command, Stdio};
use std::sync::mpsc::{Receiver, TryRecvError};
use std::time::{Duration, Instant};
use sync_client::{ActivityFile, ActivityState};

#[derive(Default, PartialEq)]
pub(super) struct Rates(Vec<Option<u64>>);

impl Rates {
    pub(super) fn expire(
        &mut self,
        sampled: Instant,
        now: Instant,
        wake: impl FnOnce(Duration),
    ) -> bool {
        if !self.0.iter().any(Option::is_some) {
            return false;
        }
        let remaining = Duration::from_secs(3).saturating_sub(now.duration_since(sampled));
        if remaining.is_zero() {
            self.0.clear();
            return true;
        }
        wake(remaining);
        false
    }
    pub fn between(before: &Activity, after: &Activity, interval: Option<Duration>) -> Self {
        let (
            Activity::Folders {
                account,
                revision,
                files,
                ..
            },
            Activity::Folders {
                account: new,
                revision: version,
                files: current,
                ..
            },
            Some(elapsed),
        ) = (before, after, interval)
        else {
            return Self::default();
        };
        if account != new
            || revision != version
            || !(Duration::from_millis(500)..=Duration::from_secs(3)).contains(&elapsed)
        {
            return Self::default();
        }
        // Rows can reorder between samples. The result follows the new snapshot.
        Self(
            current
                .iter()
                .map(|file| {
                    let ActivityState::Downloading { received, total } = file.state else {
                        return None;
                    };
                    let prior = files
                        .iter()
                        .find(|f| f.pair == file.pair && f.path == file.path)?;
                    let ActivityState::Downloading {
                        received: old,
                        total: size,
                    } = prior.state
                    else {
                        return None;
                    };
                    if file.cancel.as_deref().is_none_or(str::is_empty)
                        || prior.cancel != file.cancel
                        || size != total
                        || received <= old
                        || received > total
                    {
                        return None;
                    }
                    let speed = ((received - old) as f64 / elapsed.as_secs_f64()).round() as u64;
                    (speed > 0).then_some(speed)
                })
                .collect(),
        )
    }

    pub fn remaining(&self, index: usize, file: &ActivityFile) -> Option<String> {
        let speed = (*self.0.get(index)?)?;
        let ActivityState::Downloading { received, total } = file.state else {
            return None;
        };
        let seconds = total.checked_sub(received)?.div_ceil(speed);
        let (value, unit) = match seconds {
            0 => return None,
            1..60 => (seconds, "second"),
            60..3600 => (seconds.div_ceil(60), "minute"),
            _ => (seconds.div_ceil(3600), "hour"),
        };
        let plural = if value == 1 { "" } else { "s" };
        Some(format!("{value} {unit}{plural} left"))
    }

    pub fn speed(&self, files: &[ActivityFile], pair: &str, running: u64) -> Option<u64> {
        let mut count = 0;
        let mut sum = 0_u64;
        for (i, file) in files.iter().enumerate() {
            if file.pair == pair && matches!(file.state, ActivityState::Downloading { .. }) {
                count += 1;
                sum = sum.checked_add((*self.0.get(i)?)?)?;
            }
        }
        // The service caps the list. Never label a partial sum as folder speed.
        (count == running && sum > 0).then_some(sum)
    }
}

#[cfg(test)]
mod estimates {
    use super::*;

    #[test]
    fn rejects_redirected_roots_and_children() -> std::io::Result<()> {
        use std::{fs, os::unix::fs::symlink};
        let base = std::env::temp_dir()
            .canonicalize()?
            .join(format!("sync-reveal-{}", std::process::id()));
        fs::create_dir(&base)?;
        let real = base.join("real");
        fs::create_dir(&real)?;
        fs::write(real.join("video"), b"")?;
        symlink(&real, base.join("link"))?;
        let file = Path::new("video");
        let allowed = destination(&real, file);
        let root = destination(&base.join("link"), file);
        let nested = destination(&base, Path::new("link/video"));
        let parent = destination(&real, Path::new("../real/video"));
        fs::remove_dir_all(&base)?;
        assert_eq!(allowed, Some(real.join(file)));
        assert_eq!((root, nested, parent), (None, None, None));
        Ok(())
    }

    fn snapshot(account: u64, revision: u64, rows: &[(&str, &str, u64)]) -> Activity {
        Activity::Folders {
            account,
            revision,
            limit: 512,
            pairs: vec![],
            warning: None,
            files: rows
                .iter()
                .map(|&(pair, path, received)| ActivityFile {
                    cancel: Some(format!("running:{pair}:{path}")),
                    pair: pair.into(),
                    path: path.into(),
                    state: ActivityState::Downloading {
                        received,
                        total: 1_400_000_000,
                    },
                })
                .collect(),
        }
    }

    #[test]
    fn measures_only_matching_files_and_complete_folder_totals() {
        let old = snapshot(
            1,
            1,
            &[
                ("A", "video", 904_000_000),
                ("B", "video", 300),
                ("A", "audio", 100),
            ],
        );
        let new = snapshot(
            1,
            1,
            &[
                ("B", "video", 400),
                ("A", "audio", 300),
                ("A", "video", 952_000_000),
            ],
        );
        let rates = Rates::between(&old, &new, Some(Duration::from_secs(2)));
        let Activity::Folders { files, .. } = &new else {
            unreachable!()
        };
        assert_eq!(
            rates.remaining(2, &files[2]).as_deref(),
            Some("19 seconds left")
        );
        assert_eq!(rates.speed(files, "A", 2), Some(24_000_100));
        assert_eq!(rates.speed(files, "B", 1), Some(50));
        assert_eq!(rates.speed(files, "A", 3), None);
    }

    #[test]
    fn missing_worker_identity_cannot_confirm_progress() {
        for token in [None, Some(String::new())] {
            let mut old = snapshot(1, 1, &[("A", "video", 500)]);
            let mut next = snapshot(1, 1, &[("A", "video", 900)]);
            for state in [&mut old, &mut next] {
                let Activity::Folders { files, .. } = state else {
                    unreachable!()
                };
                files[0].cancel.clone_from(&token);
            }
            let rates = Rates::between(&old, &next, Some(Duration::from_secs(1)));
            assert_eq!(rates.0, [None]);
        }
    }

    #[test]
    fn a_replacement_worker_starts_a_new_sample() {
        let mut old = snapshot(1, 1, &[("A", "video", 500)]);
        let mut next = snapshot(1, 1, &[("A", "video", 900)]);
        for (state, token) in [(&mut old, "old"), (&mut next, "new")] {
            let Activity::Folders { files, .. } = state else {
                unreachable!()
            };
            files[0].cancel = Some(token.into());
        }
        let rates = Rates::between(&old, &next, Some(Duration::from_secs(1)));
        assert_eq!(rates.0, [None]);
    }

    #[test]
    fn drops_estimates_on_stalls_resets_and_changed_identity() {
        let old = snapshot(1, 1, &[("A", "video", 500)]);
        for (account, revision, received, millis) in [
            (1, 1, 500, 1000),
            (1, 1, 10, 1000),
            (2, 1, 700, 1000),
            (1, 2, 700, 1000),
            (1, 1, 700, 50),
            (1, 1, 700, 4000),
        ] {
            let next = snapshot(account, revision, &[("A", "video", received)]);
            let rates = Rates::between(&old, &next, Some(Duration::from_millis(millis)));
            assert!(rates.0.iter().all(Option::is_none));
        }
    }
}

pub(super) enum Reveal {
    Pending {
        path: std::path::PathBuf,
        reply: Receiver<bool>,
        deadline: Instant,
    },
    Failed {
        path: std::path::PathBuf,
        until: Instant,
    },
}

impl Window {
    pub(super) fn poll_reveal(&mut self, now: Instant, wake: impl FnOnce(Duration)) -> bool {
        match &self.reveal {
            None => return false,
            Some(Reveal::Failed { until, .. }) if now < *until => {
                wake(*until - now);
                return false;
            }
            Some(Reveal::Failed { .. }) => self.reveal = None,
            Some(Reveal::Pending {
                reply,
                path,
                deadline,
            }) => match reply.try_recv() {
                Err(TryRecvError::Empty) if now < *deadline => {
                    wake(Duration::from_millis(100));
                    return false;
                }
                Ok(true) => self.reveal = None,
                _ => {
                    let duration = Duration::from_secs(5);
                    self.reveal = Some(Reveal::Failed {
                        path: path.clone(),
                        until: now + duration,
                    });
                    wake(duration);
                }
            },
        }
        true
    }

    pub(super) fn reveal(&mut self, file: &ActivityFile) {
        let Activity::Folders { pairs, files, .. } = &self.activity else {
            return;
        };
        let pair = &pairs[self.index];
        if matches!(self.reveal, Some(Reveal::Pending { .. }))
            || pair.unavailable.is_some()
            || file.pair != pair.name
            || file.state != ActivityState::Downloaded
            || !files.contains(file)
        {
            return;
        }
        let root = pair.local.clone();
        let path = file.path.clone();
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let deadline = Instant::now() + Duration::from_secs(6);
        self.reveal = Some(Reveal::Pending {
            path: path.clone(),
            reply: rx,
            deadline,
        });
        std::thread::spawn(move || {
            let _ = tx.send(destination(&root, &path).is_some_and(|path| show(&path, deadline)));
        });
    }
}

fn destination(root: &Path, relative: &Path) -> Option<std::path::PathBuf> {
    if !root.is_absolute()
        || !relative
            .components()
            .all(|c| matches!(c, Component::Normal(_)))
    {
        return None;
    }
    // Keep the configured root in the comparison: it too can become a symlink.
    let path = root.join(relative);
    (path.canonicalize().ok()? == path && path.is_file()).then_some(path)
}

#[test]
fn estimates_expire_without_another_snapshot() {
    let at = Instant::now();
    let mut rates = Rates(vec![Some(200)]);
    assert!(
        !rates.expire(at, at + Duration::from_secs(2), |delay| assert_eq!(
            delay,
            Duration::from_secs(1)
        ))
    );
    assert!(rates.expire(at, at + Duration::from_secs(3), |_| panic!()));
    assert!(rates.0.is_empty());
}

#[test]
fn reveal_recovers_from_a_lost_or_stalled_helper() {
    for disconnected in [false, true] {
        let (sender, reply) = std::sync::mpsc::channel();
        let now = Instant::now();
        let deadline = now + Duration::from_secs(6);
        let mut window = Window {
            reveal: Some(Reveal::Pending {
                path: "file".into(),
                reply,
                deadline,
            }),
            ..Window::default()
        };
        assert!(!window.poll_reveal(now, |delay| assert!(delay < Duration::from_secs(1))));
        let failed = if disconnected {
            drop(sender);
            now
        } else {
            deadline
        };
        assert!(window.poll_reveal(failed, |delay| assert_eq!(delay, Duration::from_secs(5))));
        assert!(matches!(window.reveal, Some(Reveal::Failed { .. })));
        assert!(window.poll_reveal(failed + Duration::from_secs(5), |_| panic!()));
        assert!(window.reveal.is_none());
    }
}

fn run(command: &mut Command, deadline: Instant) -> bool {
    if Instant::now() >= deadline {
        return false;
    }
    let Ok(mut child) = command.stdout(Stdio::null()).stderr(Stdio::null()).spawn() else {
        return false;
    };
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(25)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
        }
    }
}

#[cfg(target_os = "macos")]
fn show(path: &Path, deadline: Instant) -> bool {
    run(Command::new("/usr/bin/open").arg("-R").arg(path), deadline)
}

#[cfg(target_os = "linux")]
fn show(path: &Path, deadline: Instant) -> bool {
    let Ok(url) = url::Url::from_file_path(path) else {
        return false;
    };
    let items = format!("['{}']", url.as_str().replace('\'', "%27"));
    if run(
        Command::new("gdbus").args([
            "call",
            "--session",
            "--dest",
            "org.freedesktop.FileManager1",
            "--object-path",
            "/org/freedesktop/FileManager1",
            "--method",
            "org.freedesktop.FileManager1.ShowItems",
            &items,
            "",
        ]),
        // Reserve half the request for opening the parent if D-Bus stalls.
        deadline - Duration::from_secs(3),
    ) {
        return true;
    }
    if !path.is_file() || !path.canonicalize().is_ok_and(|current| current == path) {
        return false;
    }
    let Some(parent) = path
        .parent()
        .and_then(|p| url::Url::from_directory_path(p).ok())
    else {
        return false;
    };
    run(Command::new("xdg-open").arg(parent.as_str()), deadline)
}
