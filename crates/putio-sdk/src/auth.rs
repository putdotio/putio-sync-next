use crate::client::{encode, envelope, positive, text};
use crate::{ApiCode, Client, Error, ErrorKind, FileId, Request, Result, Transport};
use serde_json::Value;
use std::fmt;

fn valid_secret(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|b| b.is_ascii_graphic())
}

/// API access token. Never supply this to a media endpoint.
pub struct AccessToken(pub(crate) String);

impl AccessToken {
    /// Validate a token obtained from secure storage or a process-scoped input.
    pub fn new(token: String) -> Result<Self> {
        if !valid_secret(&token) {
            return Err(Error::invalid());
        }
        Ok(Self(token))
    }

    /// Borrow the credential for secure storage.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

/// Pending device link. Only show the code in the local sign-in UI.
pub struct DeviceCode(String);

impl DeviceCode {
    /// Code to enter at the official linking page.
    pub fn code(&self) -> &str {
        &self.0
    }
}

/// A validated full-access token and its owner.
#[derive(Debug, PartialEq, Eq)]
pub struct Session {
    /// Stable account identity.
    pub user_id: u64,
    /// Token identifier, distinct from the secret.
    pub token_id: u64,
}

/// Account identity and its separate download authorization.
pub struct Account {
    /// Stable identifier for account-scoped state.
    pub user_id: u64,
    /// The name that the user knows, unless it is blank or longer than 128 characters.
    /// It can hold control characters.
    pub username: Option<String>,
    download_token: String,
}

impl Account {
    /// Build the first media request. Strip authorization before following redirects.
    pub fn download(&self, file: FileId, offset: u64) -> Result<Request> {
        if file == FileId::ROOT {
            return Err(Error::invalid());
        }
        let mut request = Request::api(&format!("files/{}/download", file.get()));
        request
            .headers
            .push(("Authorization", format!("Token {}", self.download_token)));
        request.headers.push(("Range", format!("bytes={offset}-")));
        Ok(request)
    }
}

macro_rules! redacted {
    ($($ty:ty),+) => {$(
        impl fmt::Debug for $ty {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(concat!(stringify!($ty), " [redacted]"))
            }
        }
    )+};
}

redacted!(
    AccessToken,
    DeviceCode,
    Account,
    Request,
    crate::Response,
    crate::Upload
);

const LONGEST_NAME: usize = 128;

impl<T: Transport> Client<T> {
    /// Request one device link without sending an existing token.
    pub async fn device_code(&mut self, app_id: u64, client_name: &str) -> Result<DeviceCode> {
        if app_id == 0 || client_name.is_empty() {
            return Err(Error::invalid());
        }
        let request = Request::api(&format!(
            "oauth2/oob/code?app_id={app_id}&client_name={}",
            encode(client_name)
        ));
        let data = envelope(self.json(request, false).await?)?;
        let code = text(&data["code"])?;
        if !valid_secret(code) || !data["qr_code_url"].is_string() {
            return Err(Error::contract());
        }
        Ok(DeviceCode(code.into()))
    }

    /// Check once. `None` means the user has not linked the device yet.
    /// HTTP 404 means the code is unavailable, including after expiry or consumption.
    /// Stop polling that code and restart linking with [`Self::device_code`].
    pub async fn check_code(&mut self, code: &DeviceCode) -> Result<Option<AccessToken>> {
        let request = Request::api(&format!("oauth2/oob/code/{}", encode(code.code())));
        let data = envelope(self.json(request, false).await?)?;
        match data.get("oauth_token") {
            Some(Value::Null) => Ok(None),
            Some(Value::String(token)) if valid_secret(token) => {
                Ok(Some(AccessToken(token.clone())))
            }
            _ => Err(Error::contract()),
        }
    }

    /// Reject expired tokens and credentials scoped to other operations.
    pub async fn validate(&mut self) -> Result<Session> {
        let data = self.json(Request::api("oauth2/validate"), true).await?;
        match data["result"].as_bool() {
            Some(false) => {
                return Err(Error {
                    code: Some(ApiCode::InvalidToken),
                    ..Error::new(ErrorKind::Auth)
                });
            }
            Some(true) => (),
            None => return Err(Error::contract()),
        }
        match text(&data["token_scope"])? {
            "default" => (),
            "files_download" | "files_public_access" | "token_validate" | "two_factor" => {
                return Err(Error {
                    code: Some(ApiCode::InvalidScope),
                    ..Error::new(ErrorKind::Auth)
                });
            }
            _ => return Err(Error::contract()),
        }
        Ok(Session {
            user_id: positive(&data["user_id"])?,
            token_id: positive(&data["token_id"])?,
        })
    }

    /// Fetch identity and the account download token together.
    pub async fn account(&mut self) -> Result<Account> {
        let data = self
            .api(Request::api("account/info?download_token=1"))
            .await?;
        let info = &data["info"];
        let token = text(&info["download_token"])?;
        if !valid_secret(token) || self.token.as_ref().is_some_and(|t| t.0 == token) {
            return Err(Error::contract());
        }
        Ok(Account {
            user_id: positive(&info["user_id"])?,
            username: info["username"]
                .as_str()
                .filter(|name| !name.trim().is_empty() && name.chars().nth(LONGEST_NAME).is_none())
                .map(Into::into),
            download_token: token.into(),
        })
    }
}
