//! Reconciliation and transfer logic for the Sync daemon.

#[cfg(any(target_os = "macos", target_os = "linux"))]
pub mod folders;

#[cfg(any(target_os = "macos", target_os = "linux"))]
pub mod profile;
