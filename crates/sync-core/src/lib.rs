//! Reconciliation and transfer logic for the Sync daemon.

pub mod filenames;
pub mod limit;

#[cfg(any(target_os = "macos", target_os = "linux"))]
pub mod folders;

#[cfg(any(target_os = "macos", target_os = "linux"))]
pub mod planner;

#[cfg(any(target_os = "macos", target_os = "linux"))]
pub mod profile;
