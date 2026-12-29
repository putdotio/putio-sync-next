#![forbid(unsafe_code)]

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod window;

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn main() {
    window::run();
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn main() {
    eprintln!("The Activity example needs a Linux or macOS Sync service.");
    std::process::exit(2);
}
