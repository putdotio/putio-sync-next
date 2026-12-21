use super::Failure;
use keyring::Entry;
use putio_sdk::Upload;
use std::path::Path;

pub struct Location {
    entry: Entry,
    binding: String,
    length: u64,
}

impl Location {
    #[cfg(test)]
    pub fn mock(profile: &Path, account: u64, request: &str, length: u64) -> Self {
        use keyring::mock::MockCredential;
        Self::with_entry(profile, account, request, length, |_, _| {
            Ok(Entry::new_with_credential(Box::<MockCredential>::default()))
        })
        .unwrap()
    }

    #[cfg(test)]
    pub fn mock_read_only(profile: &Path, account: u64, request: &str, length: u64) -> Self {
        #[derive(Default)]
        struct ReadOnly(keyring::mock::MockCredential);

        impl keyring::credential::CredentialApi for ReadOnly {
            fn get_secret(&self) -> keyring::Result<Vec<u8>> {
                self.0.get_secret()
            }

            fn set_secret(&self, secret: &[u8]) -> keyring::Result<()> {
                self.0
                    .set_error(keyring::Error::PlatformFailure("write failed".into()));
                self.0.set_secret(secret)
            }

            fn delete_credential(&self) -> keyring::Result<()> {
                panic!("unexpected delete")
            }

            fn as_any(&self) -> &dyn std::any::Any {
                self
            }
        }

        Self::with_entry(profile, account, request, length, |_, _| {
            Ok(Entry::new_with_credential(Box::<ReadOnly>::default()))
        })
        .unwrap()
    }

    pub fn open(profile: &Path, account: u64, request: &str, length: u64) -> Result<Self, Failure> {
        Self::with_entry(profile, account, request, length, Entry::new)
    }

    fn with_entry(
        profile: &Path,
        account: u64,
        request: &str,
        length: u64,
        open: impl FnOnce(&str, &str) -> keyring::Result<Entry>,
    ) -> Result<Self, Failure> {
        if account == 0
            || request.len() != 32
            || !request
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
            || i64::try_from(length).is_err()
        {
            return Err(Failure::Invalid);
        }
        let path = profile.canonicalize().map_err(|_| Failure::Unavailable)?;
        let path = path.to_str().ok_or(Failure::Unavailable)?;
        let key = format!("{account}:{request}:{path}");
        Ok(Self {
            entry: open("io.put.sync.upload", &key)?,
            binding: format!("{}:{key}:{length}:", key.len()),
            length,
        })
    }

    pub fn load(&self) -> Result<Upload, Failure> {
        let value = self.entry.get_password()?;
        let url = value.strip_prefix(&self.binding).ok_or(Failure::Invalid)?;
        Upload::restore(url, self.length).map_err(|_| Failure::Invalid)
    }

    #[cfg(test)]
    pub fn save(&self, upload: &Upload) -> Result<(), Failure> {
        if upload.length() != self.length {
            return Err(Failure::Invalid);
        }
        match self.load() {
            Err(Failure::Missing) => (),
            Err(error) => return Err(error),
            Ok(_) => return Err(Failure::Invalid),
        }
        self.entry
            .set_password(&format!("{}{}", self.binding, upload.location()))?;
        Ok(())
    }

    #[cfg(test)]
    pub fn remove(&self) -> Result<(), Failure> {
        self.remove_if(|_| true)
    }

    pub fn remove_if(&self, matches: impl FnOnce(&Upload) -> bool) -> Result<(), Failure> {
        match self.load() {
            Err(Failure::Missing) => return Ok(()),
            Err(error) => return Err(error),
            Ok(session) if matches(&session) => (),
            Ok(_) => return Err(Failure::Invalid),
        }
        match self.entry.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(error) => Err(error.into()),
        }
    }
}

#[cfg(test)]
mod tests;
