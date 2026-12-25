//! The command line client of put.io Sync.

#[cfg(any(target_os = "macos", target_os = "linux"))]
mod args;
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub mod autostart;
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub mod failure;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod folder;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod hold;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod report;
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub mod service;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod settings;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod short;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod status;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod terminal;

#[cfg(any(target_os = "macos", target_os = "linux"))]
pub use terminal::run;

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub fn run() -> std::process::ExitCode {
    eprintln!("putio-sync does not run on this system yet.");
    std::process::ExitCode::FAILURE
}
