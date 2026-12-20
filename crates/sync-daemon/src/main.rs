#[cfg(any(target_os = "macos", target_os = "linux"))]
mod service;

fn main() -> std::io::Result<()> {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    return service::run();
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    Err(std::io::Error::other(
        "Local IPC is unavailable on this platform.",
    ))
}
