fn main() -> std::io::Result<()> {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    return sync_daemon::run(sync_lab::host::install()?);
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    Err(std::io::Error::other("The lab needs Linux or macOS."))
}
