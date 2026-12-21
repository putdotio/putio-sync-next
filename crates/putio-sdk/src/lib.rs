#![doc = include_str!("../README.md")]
#![forbid(unsafe_code)]
#![deny(missing_docs)]

mod auth;
mod client;
mod download;
mod error;
mod files;
mod tus;

pub use auth::{AccessToken, Account, DeviceCode, Session};
pub use client::{Client, Request, Response, Transport};
pub use download::DownloadBody;
pub use error::{ApiCode, Cause, Error, ErrorKind, RateLimit, Result};
pub use files::{File, Transfer, TransferStatus};
pub use tus::{Append, Upload, UploadState};

/// A remote file or folder identifier.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct FileId(u64);

impl FileId {
    /// The account's root folder.
    pub const ROOT: Self = Self(0);

    /// Wraps a numeric file identifier.
    pub const fn new(id: u64) -> Self {
        Self(id)
    }

    /// Returns the numeric identifier used by the API.
    pub const fn get(self) -> u64 {
        self.0
    }
}
