use putio_sdk::{AccessToken, Session};
use std::cell::OnceCell;
use std::path::{Path, PathBuf};

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
mod mark;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Failure {
    Missing,
    Locked,
    Invalid,
    /// The store is open, but another build of Sync saved this entry.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    Unreadable,
    /// Sync cannot reach the session bus or the keyring.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    Absent,
    /// The keyring is closed and does not show whether it has the entry.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    Unseen,
    #[cfg(target_os = "linux")]
    StillSaved,
    #[cfg(target_os = "linux")]
    SearchFailed,
    Unavailable,
}

impl From<keyring::Error> for Failure {
    fn from(error: keyring::Error) -> Self {
        match error {
            keyring::Error::NoEntry => Self::Missing,
            keyring::Error::BadEncoding(_) => Self::Invalid,
            #[cfg(target_os = "macos")]
            error => macos::failure(&error, macos::user_status),
            #[cfg(not(target_os = "macos"))]
            keyring::Error::NoStorageAccess(_) => Self::Locked,
            #[cfg(not(target_os = "macos"))]
            _ => Self::Unavailable,
        }
    }
}

pub(super) trait Vault {
    /// Fails if a save cannot work. Linux can open a password dialog for a closed keyring.
    fn prepare(&self) -> Result<(), Failure> {
        Ok(())
    }
    /// The user asks for it. Linux can open a password dialog, macOS never does.
    fn load(&self) -> Result<(Session, AccessToken), Failure>;
    /// Fails instead of asking the user for a password.
    fn load_quietly(&self) -> Result<(Session, AccessToken), Failure>;
    fn save(&self, session: &Session, token: &AccessToken) -> Result<(), Failure>;
    fn remove(&self) -> Result<(), Failure>;
    /// Fails instead of asking the user for a password.
    fn remove_quietly(&self) -> Result<(), Failure>;
}

pub(in super::super) struct OsVault(keyring::Entry);

impl OsVault {
    pub(super) fn open(profile: &Path) -> Result<Self, Failure> {
        let path = profile.canonicalize().map_err(|_| Failure::Unavailable)?;
        let key = path.to_str().ok_or(Failure::Unavailable)?;
        Ok(Self(keyring::Entry::new("io.put.sync", key)?))
    }

    fn quietly<T>(&self, action: impl FnOnce(&Self) -> Result<T, Failure>) -> Result<T, Failure> {
        #[cfg(target_os = "macos")]
        let _quiet = macos::quiet()?;
        #[cfg(target_os = "linux")]
        linux::require_unlocked(&self.0)?;
        action(self)
    }
}

pub(super) fn decode(value: String) -> Result<(Session, AccessToken), Failure> {
    let mut fields = value.splitn(3, ':');
    let mut id = || {
        fields
            .next()
            .and_then(|s| s.parse::<u64>().ok())
            .filter(|id| *id != 0)
            .ok_or(Failure::Invalid)
    };
    let session = Session {
        user_id: id()?,
        token_id: id()?,
    };
    let token = AccessToken::new(fields.next().ok_or(Failure::Invalid)?.to_owned())
        .map_err(|_| Failure::Invalid)?;
    Ok((session, token))
}

pub(super) fn encode(session: &Session, token: &AccessToken) -> String {
    format!(
        "{}:{}:{}",
        session.user_id,
        session.token_id,
        token.expose()
    )
}

impl Vault for OsVault {
    #[cfg(target_os = "linux")]
    fn prepare(&self) -> Result<(), Failure> {
        linux::open(&self.0)
    }

    fn load(&self) -> Result<(Session, AccessToken), Failure> {
        #[cfg(target_os = "macos")]
        let _quiet = macos::quiet()?;
        decode(self.0.get_password()?)
    }

    fn load_quietly(&self) -> Result<(Session, AccessToken), Failure> {
        self.quietly(Self::load)
    }

    fn save(&self, session: &Session, token: &AccessToken) -> Result<(), Failure> {
        let text = encode(session, token);
        #[cfg(target_os = "macos")]
        macos::save(&self.0, &text)?;
        #[cfg(not(target_os = "macos"))]
        self.0.set_password(&text)?;
        Ok(())
    }

    fn remove(&self) -> Result<(), Failure> {
        #[cfg(target_os = "macos")]
        let removed = macos::remove(&self.0);
        #[cfg(not(target_os = "macos"))]
        let removed = self.0.delete_credential().map_err(Failure::from);
        match removed {
            Err(Failure::Missing) => Ok(()),
            #[cfg(target_os = "linux")]
            Err(failure) => Err(linux::left(&self.0, failure)),
            removed => removed,
        }
    }

    fn remove_quietly(&self) -> Result<(), Failure> {
        self.quietly(Self::remove)
    }
}

type Open<V> = dyn Fn(&Path) -> Result<V, Failure>;

/// The entry of one profile. It opens at first use, so that a missing service cannot stop the daemon.
/// A sign-out holds across a restart, even when the credential could not be removed.
pub(super) struct ProfileVault<V = OsVault> {
    profile: PathBuf,
    entry: OnceCell<V>,
    open: Box<Open<V>>,
}

impl ProfileVault {
    pub(super) fn new(profile: &Path) -> Self {
        Self::with(profile, OsVault::open)
    }
}

impl<V: Vault> ProfileVault<V> {
    pub(super) fn with(
        profile: &Path,
        open: impl Fn(&Path) -> Result<V, Failure> + 'static,
    ) -> Self {
        Self {
            profile: profile.to_owned(),
            entry: OnceCell::new(),
            open: Box::new(open),
        }
    }

    /// `Some` after a sign-out, and whether the credential is gone. An unreadable profile fails
    /// again, with its reason, at the first read.
    pub(super) fn signed_out(&self) -> Option<bool> {
        mark::read(&self.profile).ok().flatten()
    }

    /// Without this note, the next start only removes the credential again.
    fn removed(&self) -> Result<(), Failure> {
        let _ = mark::set(&self.profile, true);
        Ok(())
    }

    fn entry(&self) -> Result<&V, Failure> {
        if let Some(entry) = self.entry.get() {
            return Ok(entry);
        }
        let entry = (self.open)(&self.profile)?;
        Ok(self.entry.get_or_init(|| entry))
    }
}

impl<V: Vault> Vault for ProfileVault<V> {
    fn prepare(&self) -> Result<(), Failure> {
        self.entry()?.prepare()
    }

    fn load(&self) -> Result<(Session, AccessToken), Failure> {
        mark::clear(&self.profile)?;
        self.entry()?.load()
    }

    fn load_quietly(&self) -> Result<(Session, AccessToken), Failure> {
        if mark::read(&self.profile)?.is_some() {
            return Err(Failure::Missing);
        }
        self.entry()?.load_quietly()
    }

    fn save(&self, session: &Session, token: &AccessToken) -> Result<(), Failure> {
        // The next start must never remove the new credential, even after a crash in here.
        // A mark that cannot be read now can ask a later start for a removal.
        let leftover = !matches!(mark::read(&self.profile), Ok(None | Some(true)));
        if leftover {
            mark::set(&self.profile, true)?;
        }
        let saved = self.entry().and_then(|entry| entry.save(session, token));
        if saved.is_err() && leftover {
            let _ = mark::set(&self.profile, false);
        }
        saved?;
        mark::clear(&self.profile)
    }

    fn remove(&self) -> Result<(), Failure> {
        let marked = mark::set(&self.profile, false);
        self.entry()?.remove()?;
        marked?;
        self.removed()
    }

    fn remove_quietly(&self) -> Result<(), Failure> {
        self.entry()?.remove_quietly()?;
        self.removed()
    }
}

#[cfg(test)]
mod native;

pub(super) mod upload;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vault_data_never_escapes_via_failures() {
        for value in ["", "0:1:x", "1:0:x", "7:8:", "7:8:x\n", "7:secret"] {
            assert_eq!(decode(value.into()).unwrap_err(), Failure::Invalid);
        }
        let (session, token) = decode("7:8:x:y".into()).unwrap();
        assert_eq!(session.user_id, 7);
        assert_eq!(session.token_id, 8);
        assert_eq!(token.expose(), "x:y");
        assert_eq!(
            Failure::from(keyring::Error::BadEncoding(b"secret".to_vec())),
            Failure::Invalid
        );
    }
}
