#[cfg(any(target_os = "macos", target_os = "linux"))]
mod service;

#[cfg(any(
    all(windows, feature = "fixture"),
    all(test, any(target_os = "linux", target_os = "macos"))
))]
mod shared;

#[cfg(all(windows, feature = "fixture"))]
fn pipe_fixture(shared: bool) -> std::io::Result<()> {
    use std::io::Write;
    use sync_client::{Command, Snapshot, pipe::Listener};
    sync_testkit::api::reject_ambient_auth()?;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let mut listener = Listener::bind(u128::from(std::process::id()))?;
            if shared {
                let mut state = shared::Settings::open(std::env::current_dir()?)?;
                loop {
                    writeln!(std::io::stdout(), "ready")?;
                    if let sync_client::pipe::Exchange::Unacknowledged(error) = listener
                        .serve_next(|command| state.dispatch(command))
                        .await?
                    {
                        eprintln!("Fixture connection closed: {}", error.kind());
                    }
                }
            }
            writeln!(std::io::stdout(), "ready")?;
            listener
                .serve_once(|command| match command {
                    Command::Snapshot => Ok(Snapshot {
                        cursor: 0,
                        stopped: true,
                        operation: None,
                        account: None,
                        link: None,
                        revision: 1,
                        download_limit_kib: 100,
                        warning: None,
                        folders: None,
                    }),
                    _ => Err("The Windows fixture only supports status.".into()),
                })
                .await
        })
}

fn main() -> std::io::Result<()> {
    #[cfg(all(windows, feature = "fixture"))]
    if std::env::args_os().skip(1).eq(["--fixture-pipe"]) {
        return pipe_fixture(false);
    }
    #[cfg(all(windows, feature = "fixture"))]
    if std::env::args_os().skip(1).eq(["--fixture-shared"]) {
        return pipe_fixture(true);
    }
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    return service::run();
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    Err(std::io::Error::other(
        "Local IPC is unavailable on this platform.",
    ))
}
