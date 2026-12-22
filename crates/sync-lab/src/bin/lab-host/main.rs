#[cfg(any(target_os = "macos", target_os = "linux"))]
mod expected;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod hunt;

fn main() -> std::io::Result<()> {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    return hunt::serve();
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    Err(std::io::Error::other("The lab needs Linux or macOS."))
}
