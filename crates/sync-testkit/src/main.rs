#[cfg(any(target_os = "macos", target_os = "linux"))]
mod scenario;

fn main() -> std::io::Result<()> {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    return scenario::run();
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    Err(std::io::Error::other(
        "Fixture processes require macOS or Linux.",
    ))
}
