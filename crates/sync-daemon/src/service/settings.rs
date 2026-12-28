use std::io;
use std::path::Path;
use sync_client::{Command, Snapshot};
use sync_core::folders::Catalog;
use sync_core::profile::{Profile, SettingsRead};
use tokio::sync::{Semaphore, oneshot};

static SLOT: Semaphore = Semaphore::const_new(1);

#[cfg(test)]
thread_local! {
    static BEFORE_OPEN: std::cell::Cell<Option<Box<dyn FnOnce() + Send>>> = const { std::cell::Cell::new(None) };
}

#[cfg(test)]
pub(super) fn before_open(gate: impl FnOnce() + Send + 'static) {
    BEFORE_OPEN.set(Some(Box::new(gate)));
}

pub(super) async fn handle(
    profile: &mut Profile,
    root: &Path,
    catalog: Option<&Catalog>,
    command: Command,
) -> io::Result<Snapshot> {
    if !matches!(
        command,
        Command::Pause { .. } | Command::Apply { .. } | Command::ApplyWithLogin { .. }
    ) {
        return super::handle(profile, root, catalog, command);
    }
    retry(profile, |profile| {
        super::handle(profile, root, catalog, command.clone())
    })
    .await
}

pub(super) async fn retry<T>(
    profile: &mut Profile,
    mut attempt: impl FnMut(&mut Profile) -> io::Result<T>,
) -> io::Result<T> {
    let mut remaining = profile.settings_read_limit();
    loop {
        match attempt(profile) {
            Ok(result) => return Ok(result),
            Err(error) => {
                let read = error.downcast::<SettingsRead>()?;
                remaining = remaining.checked_sub(1).ok_or_else(|| {
                    io::Error::other("Too many local changes. Run the command again.")
                })?;
                check(profile, read).await?;
            }
        }
    }
}

pub(super) async fn check(profile: &Profile, read: SettingsRead) -> io::Result<()> {
    // A cancelled command can leave a system read in progress. Keep its slot until it returns.
    let permit = SLOT.acquire().await.map_err(io::Error::other)?;
    let (send, receive) = oneshot::channel();
    #[cfg(test)]
    let gate = BEFORE_OPEN.take();
    std::thread::Builder::new()
        .name("settings".into())
        .spawn(move || {
            let _permit = permit;
            #[cfg(test)]
            if let Some(gate) = gate {
                gate();
            }
            let result = read.check(|| send.is_closed());
            let _ = send.send(result);
        })?;
    let file = receive.await.map_err(io::Error::other)??;
    tokio::task::yield_now().await;
    profile.checked_file(file);
    Ok(())
}
