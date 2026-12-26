//! How large a folder pair can be.

use std::fmt;
use std::io;

const MIB: usize = 1024 * 1024;

/// The most that one folder can have. Only put.io has a limit of folders, because each needs a
/// request. Folders here count as items.
#[derive(Clone, Copy, Debug)]
pub struct Limit {
    pub items: usize,
    pub folders: usize,
    /// Bytes in all paths together.
    pub paths: usize,
}

/// A new folder pair starts smaller, so that it can grow.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub new: Limit,
    pub synced: Limit,
}

impl Limits {
    /// What the shipped program uses.
    pub const SHIPPED: Self = Self {
        new: Limit {
            items: 32_768,
            folders: 4_096,
            paths: 32 * MIB,
        },
        synced: Limit {
            items: 100_000,
            folders: 4_096,
            paths: 64 * MIB,
        },
    };
}

/// The limit that a folder exceeds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Excess {
    Items(usize),
    Folders(usize),
    Paths(usize),
}

impl fmt::Display for Excess {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Items(most) => write!(f, "more than {} items", grouped(*most)),
            Self::Folders(most) => write!(f, "more than {} folders", grouped(*most)),
            Self::Paths(most) => write!(f, "more than {} MiB of file paths", most / MIB),
        }
    }
}

/// With a comma between thousands.
pub fn grouped(number: usize) -> String {
    let digits = number.to_string();
    let mut text = String::new();
    for (at, digit) in digits.chars().enumerate() {
        if at > 0 && (digits.len() - at).is_multiple_of(3) {
            text.push(',');
        }
        text.push(digit);
    }
    text
}

/// What is still free below a limit.
pub struct Budget {
    pub limit: Limit,
    left: Limit,
}

impl Budget {
    pub fn new(limit: Limit) -> Self {
        Self { limit, left: limit }
    }

    pub fn counts(&self) -> (usize, usize) {
        (
            self.limit.items - self.left.items,
            self.limit.folders - self.left.folders,
        )
    }

    /// Count one item with a path of this many bytes.
    pub fn charge(&mut self, path: usize, folder: bool) -> Result<(), Excess> {
        let (limit, left) = (&self.limit, &mut self.left);
        let take = |left: &mut usize, cost, excess| {
            *left = left.checked_sub(cost).ok_or(excess)?;
            Ok(())
        };
        take(&mut left.items, 1, Excess::Items(limit.items))?;
        let folder = usize::from(folder);
        take(&mut left.folders, folder, Excess::Folders(limit.folders))?;
        take(&mut left.paths, path, Excess::Paths(limit.paths))
    }
}

/// A local folder above its limit.
#[derive(Debug)]
struct TooLarge(Excess);

impl fmt::Display for TooLarge {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let excess = self.0;
        write!(
            f,
            "There are {excess} here. Choose a smaller folder, or move files out of it."
        )
    }
}

impl std::error::Error for TooLarge {}

pub(super) fn too_large(excess: Excess) -> io::Error {
    io::Error::other(TooLarge(excess))
}

/// The limit that a local folder exceeds.
pub fn local_excess(error: &io::Error) -> Option<Excess> {
    let found = error.get_ref()?.downcast_ref::<TooLarge>()?;
    Some(found.0)
}

#[test]
fn a_limit_is_reached_only_above_it() {
    let limit = Limit {
        items: 3,
        folders: 1,
        paths: 10,
    };
    let mut budget = Budget::new(limit);
    assert_eq!(budget.charge(5, true), Ok(()));
    assert_eq!(budget.charge(5, false), Ok(()));
    assert_eq!(budget.charge(0, false), Ok(()));
    assert_eq!(budget.charge(0, false), Err(Excess::Items(3)));
    let mut budget = Budget::new(limit);
    assert_eq!(budget.charge(11, false), Err(Excess::Paths(10)));
    let mut budget = Budget::new(limit);
    assert_eq!(budget.charge(0, true), Ok(()));
    assert_eq!(budget.charge(0, true), Err(Excess::Folders(1)));
}

#[test]
fn the_shipped_limits_read_as_the_client_says_them() {
    let Limits { new, synced } = Limits::SHIPPED;
    let shown = [
        Excess::Items(new.items),
        Excess::Folders(new.folders),
        Excess::Items(synced.items),
        Excess::Folders(synced.folders),
        Excess::Paths(synced.paths),
    ];
    assert_eq!(
        shown.map(|excess| excess.to_string()),
        [
            "more than 32,768 items",
            "more than 4,096 folders",
            "more than 100,000 items",
            "more than 4,096 folders",
            "more than 64 MiB of file paths",
        ]
    );
}
