//! Private folders on other drives whose folder pair is gone.

use super::{Accounts, Bindings, Root, Staging};
use serde::{Deserialize, Serialize};
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};

/// Kept until the private folder is deleted, or a new pair of the same local folder uses it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Left {
    pub account: u64,
    pub(crate) local: PathBuf,
    #[cfg_attr(target_os = "linux", serde(flatten, with = "super::local::saved_root"))]
    root: Root,
    staging: Staging,
}

impl Left {
    pub(crate) fn is(&self, account: u64, marker: &str, identity: &[u8]) -> io::Result<bool> {
        Ok(self.account == account
            && self.root.marker.as_deref() == Some(marker)
            && self.root.key()? == identity)
    }

    pub(crate) fn open(&self, profile: &Path) -> io::Result<File> {
        Root::inspect(&self.local, profile, Some(&self.root)).map(|(_, dir)| dir)
    }

    /// Whether a new pair of this local folder can use the private folder.
    pub(crate) fn fits(&self, account: u64, local: &Path, profile: &Path) -> io::Result<bool> {
        if self.account != account {
            return Ok(false);
        }
        let open = || {
            let (_, root) = Root::inspect(local, profile, Some(&self.root))?;
            self.staging.open(&root, &File::open(profile)?)
        };
        match open() {
            Err(error) if super::is_waiting(&error) => Err(error),
            result => Ok(result.is_ok()),
        }
    }

    /// Delete the private folder once it is empty. Return whether it is gone.
    pub(crate) fn discard(&self, profile: &Path) -> io::Result<bool> {
        self.staging
            .discard(&self.open(profile)?, &File::open(profile)?)
    }
}

impl Bindings {
    /// The private folders that `next` no longer has.
    pub(crate) fn leaving(&self, next: &Self, accounts: &Accounts) -> Vec<Left> {
        let mut left = Vec::new();
        for (&account, pairs) in &self.0 {
            for (name, binding) in pairs {
                let pair = accounts.get(&account).and_then(|all| all.pairs.get(name));
                if let (Some(pair), Some(staging)) = (pair, &binding.staging)
                    && !next.has(account, staging)
                {
                    left.push(Left {
                        account,
                        local: pair.local.clone(),
                        root: binding.root.clone(),
                        staging: staging.clone(),
                    });
                }
            }
        }
        left
    }

    /// Let new pairs use the private folders that are still in their local folders. A pair that is
    /// the same in `previous` can wait to open, and needs nothing.
    pub(crate) fn claim(
        &mut self,
        previous: &Self,
        left: &[Left],
        accounts: &Accounts,
        profile: &Path,
    ) -> io::Result<()> {
        for (account, pairs) in &mut self.0 {
            for (name, binding) in pairs {
                let pair = accounts.get(account).and_then(|all| all.pairs.get(name));
                let before = previous.0.get(account).and_then(|all| all.get(name));
                #[cfg(target_os = "linux")]
                if let Some(old) = before
                    && old.root == binding.root
                    && old.root.serial.get() != super::local::Serial::Unknown
                {
                    binding.root.serial.set(old.root.serial.get());
                }
                let new = binding.staging.is_none() && before != Some(&*binding);
                let Some(pair) = pair.filter(|_| new) else {
                    continue;
                };
                for left in left {
                    if left.fits(*account, &pair.local, profile)? {
                        binding.staging = Some(left.staging.clone());
                        break;
                    }
                }
            }
        }
        Ok(())
    }

    /// Whether a private folder in this folder belongs to a pair. A copy has another identity.
    pub(crate) fn owns(&self, account: u64, root: &File, profile: &File) -> bool {
        let mut pairs = self.0.get(&account).into_iter().flat_map(|m| m.values());
        pairs.any(|binding| {
            let staging = binding.staging.as_ref();
            staging.is_some_and(|staging| staging.open(root, profile).is_ok())
        })
    }

    pub(crate) fn uses(&self, left: &Left) -> bool {
        self.has(left.account, &left.staging)
    }

    fn has(&self, account: u64, staging: &Staging) -> bool {
        let mut pairs = self.0.get(&account).into_iter().flat_map(|m| m.values());
        pairs.any(|binding| binding.staging.as_ref() == Some(staging))
    }

    /// Open the folder of any pair with this identity, whatever its name is now.
    pub(crate) fn same_root(
        &self,
        profile: &Path,
        accounts: &Accounts,
        (account, marker, identity): (u64, &str, &[u8]),
    ) -> io::Result<Option<(File, PathBuf)>> {
        for (name, binding) in self.0.get(&account).into_iter().flatten() {
            let pair = accounts.get(&account).and_then(|all| all.pairs.get(name));
            if let Some(pair) = pair
                && binding.root.marker.as_deref() == Some(marker)
                && binding.root.key()? == identity
            {
                let (_, dir) = Root::inspect(&pair.local, profile, Some(&binding.root))?;
                return Ok(Some((dir, pair.local.clone())));
            }
        }
        Ok(None)
    }
}
