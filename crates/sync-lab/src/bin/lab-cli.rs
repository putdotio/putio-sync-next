//! The shipped command line client, built next to the lab daemon.

fn main() -> std::process::ExitCode {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        putio_sync::run()
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    std::process::ExitCode::FAILURE
}
