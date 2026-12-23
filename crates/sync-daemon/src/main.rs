fn main() -> std::io::Result<()> {
    #[cfg(all(windows, feature = "fixture"))]
    if std::env::args_os().skip(1).eq(["--fixture-pipe"]) {
        return sync_daemon::pipe_fixture(false);
    }
    #[cfg(all(windows, feature = "fixture"))]
    if std::env::args_os().skip(1).eq(["--fixture-shared"]) {
        return sync_daemon::pipe_fixture(true);
    }
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    return sync_daemon::run(sync_daemon::Network {
        downloads: (!cfg!(feature = "fixture")).then_some(sync_daemon::Schedule::SHIPPED),
        ..reqwest::Client::builder().into()
    });
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    Err(std::io::Error::other(
        "Local IPC is unavailable on this platform.",
    ))
}
