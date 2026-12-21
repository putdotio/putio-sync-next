#[cfg(any(target_os = "macos", target_os = "linux"))]
mod service;

#[cfg(all(windows, feature = "fixture"))]
fn pipe_fixture() -> std::io::Result<()> {
    use std::io::Write;
    use sync_client::{Command, Snapshot, pipe::Listener};
    sync_testkit::api::reject_ambient_auth()?;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let listener = Listener::bind(u128::from(std::process::id()))?;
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
        return pipe_fixture();
    }
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    return service::run();
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    Err(std::io::Error::other(
        "Local IPC is unavailable on this platform.",
    ))
}
