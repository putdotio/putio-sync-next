#![doc = include_str!("../README.md")]
#![forbid(unsafe_code)]
#![deny(missing_docs)]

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
