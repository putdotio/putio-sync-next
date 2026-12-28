mod adding;
mod catalog;
mod clock;
mod dispatch;
mod events;
mod find;
mod state;
mod transport;
mod upload;
mod vault;

mod media;
#[cfg(test)]
mod tests;

pub(super) use catalog::{Scope, TooLarge, is_gone, too_large};
pub(super) use dispatch::Owner;
pub use events::Events;
pub(super) use events::{Hint, Hints};
pub(super) use media::Route;
use putio_sdk::{AccessToken, ApiCode, Client, DeviceCode, ErrorKind, FileId, Session};
use state::{LEFT, LOGOUT, State};
use std::fmt;
use std::io::{self, Read};
use std::path::Path;
use std::time::{Duration, Instant};
use transport::Https;
pub use transport::{Network, client, client_for};
pub(super) use upload::Wakeups;
use vault::{Failure, ProfileVault, Vault};

const SYNC_DESKTOP: u64 = 4865;
const POLL: Duration = Duration::from_secs(2);
const LIFETIME: Duration = Duration::from_secs(120);

pub(super) struct Link {
    pub ticket: String,
    pub code: String,
}

struct Pending {
    ticket: String,
    code: DeviceCode,
    next: Instant,
    expires: Instant,
}

/// How long a sign-in by the user waits for the name.
const NAME_PATIENCE: Duration = Duration::from_secs(3);

enum VaultAccess {
    Desktop(Box<dyn Vault>),
    LogoutOnly(Box<dyn Vault>),
}

pub(super) struct Auth {
    transport: Https,
    client: Client<Https>,
    vault: VaultAccess,
    /// The token from standard input, until put.io accepts or refuses it.
    piped: Option<AccessToken>,
    state: State,
    next_login: Option<Instant>,
    /// The last known name of an account.
    named: Option<(u64, String)>,
    /// The token of the current client.
    token: Option<AccessToken>,
    listener: Option<events::Listener>,
    /// The paired folders that put.io refused to show in the last listing, and why.
    unknown: Vec<(FileId, Option<String>)>,
}

/// The credential cannot work again.
#[derive(Debug)]
struct Refused(&'static str);

impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for Refused {}

/// The saved sign-in is there, but only a new one helps.
#[derive(Debug)]
struct Unreadable;

impl fmt::Display for Unreadable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "macOS does not let this version of Sync read your saved sign-in. {}",
            state::LOGIN
        )
    }
}

impl std::error::Error for Unreadable {}

fn storage(error: Failure) -> io::Error {
    match error {
        Failure::Missing => io::Error::new(
            io::ErrorKind::NotFound,
            "No saved sign-in. Run \"putio-sync login\".",
        ),
        Failure::Invalid => io::Error::other(Refused("Invalid saved credential.")),
        Failure::Unseen => storage(Failure::Locked),
        Failure::Locked if cfg!(target_os = "linux") => io::Error::other(
            "Your keyring is closed. To open it, log in to this computer with your password. On a server, this also needs pam_gnome_keyring in /etc/pam.d. If it stays closed, restart this computer.",
        ),
        Failure::Locked => io::Error::other("Unlock secure storage and try again."),
        Failure::Absent => io::Error::other(
            "Sync cannot reach your keyring. Check that your session bus is running. If you have no keyring, install gnome-keyring. Then log in to this computer again with your password. On a server, this also needs pam_gnome_keyring in /etc/pam.d.",
        ),
        Failure::Unreadable => io::Error::other(Unreadable),
        #[cfg(target_os = "linux")]
        Failure::StillSaved => io::Error::other(LEFT),
        #[cfg(target_os = "linux")]
        Failure::SearchFailed => {
            io::Error::other("Sync could not check whether your sign-in is still saved.")
        }
        Failure::Unavailable => {
            io::Error::other("Secure storage unavailable. Check the OS credential service.")
        }
    }
}

fn logout_failure(error: Failure) -> String {
    match error {
        Failure::Absent => "Sync cannot reach your keyring. Check that your session bus is running. When the keyring is available, run \"putio-sync logout\" again.".into(),
        Failure::Unseen => "Sync cannot look for a saved sign-in, because your keyring is closed. When it is open, run \"putio-sync logout\" again.".into(),
        #[cfg(target_os = "linux")]
        Failure::StillSaved | Failure::SearchFailed => format!("{} {LOGOUT}", storage(error)),
        error => format!("{LEFT} {} {LOGOUT}", storage(error)),
    }
}

fn expired() -> io::Error {
    io::Error::other("Link expired or already used. Request a new link.")
}

fn signed_out() -> io::Error {
    io::Error::other("Not signed in. Run \"putio-sync login\".")
}

fn changed() -> io::Error {
    io::Error::other(Refused("Account or credential changed."))
}

/// Whether this sign-in cannot work again. Any other 403 is only about one request.
fn revoked(error: &putio_sdk::Error) -> bool {
    error.code == Some(ApiCode::InvalidToken)
        || (error.kind == ErrorKind::Auth && error.status != Some(403))
}

fn remote(error: putio_sdk::Error) -> io::Error {
    match revoked(&error) {
        true => io::Error::other(Refused("Credential refused.")),
        false => io::Error::other(error),
    }
}

fn refused(error: &io::Error) -> bool {
    error.get_ref().is_some_and(|source| {
        source.is::<Refused>()
            || source
                .downcast_ref::<putio_sdk::Error>()
                .is_some_and(revoked)
    })
}

fn read_token(input: impl Read) -> io::Result<AccessToken> {
    let invalid = || io::Error::other("Pipe one valid API token to the daemon.");
    let mut text = String::new();
    input
        .take(4097)
        .read_to_string(&mut text)
        .map_err(|_| invalid())?;
    if text.len() > 4096 {
        return Err(invalid());
    }
    if text.ends_with('\n') {
        text.pop();
        if text.ends_with('\r') {
            text.pop();
        }
    }
    AccessToken::new(text).map_err(|_| invalid())
}

impl Auth {
    fn new(transport: Https, vault: VaultAccess) -> Self {
        Self {
            client: Client::new(transport.clone(), None),
            transport,
            vault,
            piped: None,
            state: State::Trying(0),
            next_login: None,
            named: None,
            token: None,
            listener: None,
            unknown: Vec::new(),
        }
    }

    pub(super) fn desktop(root: &Path, network: impl Into<Network>) -> io::Result<Self> {
        let vault = ProfileVault::new(root);
        Ok(Self::of_profile(Https::new(network)?, vault))
    }

    fn with_vault(transport: Https, vault: impl Vault + 'static) -> Self {
        Self::new(transport, VaultAccess::Desktop(Box::new(vault)))
    }

    fn of_profile(transport: Https, vault: ProfileVault<impl Vault + 'static>) -> Self {
        let state = match vault.signed_out() {
            Some(true) => State::Out(None),
            Some(false) => State::Removing,
            None => State::Trying(0),
        };
        Self {
            state,
            ..Self::with_vault(transport, vault)
        }
    }

    fn piped(transport: Https, token: AccessToken, vault: impl Vault + 'static) -> Self {
        Self {
            piped: Some(token),
            ..Self::new(transport, VaultAccess::LogoutOnly(Box::new(vault)))
        }
    }

    /// Why nobody is signed in.
    pub(super) fn why(&self) -> Option<String> {
        self.state
            .why(matches!(self.vault, VaultAccess::LogoutOnly(_)))
    }

    pub(super) fn account(&self) -> Option<u64> {
        match &self.state {
            State::Active(session) => Some(session.user_id),
            _ => None,
        }
    }

    fn name(&mut self, account: &putio_sdk::Account) {
        let name = account.username.clone();
        self.named = name.map(|name| (account.user_id, name));
    }

    /// Ask for the name right after a sign-in by the user, who can do without it.
    async fn learn_name(&mut self) {
        if self.account().is_some()
            && let Ok(Ok(account)) =
                tokio::time::timeout(NAME_PATIENCE, self.client.account()).await
        {
            self.name(&account);
        }
    }

    /// The name of the signed-in user.
    pub(super) fn user(&self) -> Option<String> {
        let (account, name) = self.named.as_ref()?;
        (self.account() == Some(*account)).then(|| name.clone())
    }

    fn vault(&self) -> io::Result<&dyn Vault> {
        match &self.vault {
            VaultAccess::Desktop(vault) => Ok(vault.as_ref()),
            VaultAccess::LogoutOnly(_) => Err(io::Error::new(
                io::ErrorKind::NotFound,
                "Restart the headless daemon to supply another credential.",
            )),
        }
    }

    /// Drop the credential of the current client and its name. Also end its connection for changes
    /// now, because the removal from the credential store can wait for the user.
    fn detach(&mut self) {
        self.client = Client::new(self.transport.clone(), None);
        self.named = None;
        self.token = None;
        self.listener = None;
    }

    /// End the session. Only the user can continue.
    fn refuse(&mut self, error: io::Error) -> io::Error {
        self.detach();
        self.state = State::Refused(error.to_string());
        error
    }

    pub(super) fn logout(&mut self) -> io::Result<()> {
        self.detach();
        self.remove(|vault| vault.remove())
            .map_err(|rest| io::Error::other(format!("Session stopped. {rest}")))
    }

    /// Repeat the removal of an earlier sign-out, without a question to the user.
    fn finish_logout(&mut self) -> io::Result<()> {
        self.remove(|vault| vault.remove_quietly())
            .map_err(|rest| io::Error::other(format!("Not signed in. {rest}")))
    }

    fn remove(
        &mut self,
        remove: impl FnOnce(&dyn Vault) -> Result<(), Failure>,
    ) -> Result<(), String> {
        let removed = match &self.vault {
            VaultAccess::Desktop(vault) | VaultAccess::LogoutOnly(vault) => remove(vault.as_ref()),
        };
        let rest = removed.err().map(logout_failure);
        self.piped = None;
        self.state = State::Out(rest.clone());
        rest.map_or(Ok(()), Err)
    }

    fn ready(&self) -> io::Result<()> {
        self.transport.ready()
    }

    /// Limit how often the user can start a sign-in. Automatic tries have their own waits.
    fn login(&mut self, now: Instant) -> io::Result<()> {
        if self.account().is_some() {
            return Err(io::Error::other("Sign out before changing accounts."));
        }
        if self.next_login.is_some_and(|next| now < next) {
            return Err(io::Error::other("Wait before starting another sign-in."));
        }
        self.detach();
        self.ready()?;
        self.next_login = Some(now + POLL);
        Ok(())
    }

    /// Make sure that a new sign-in can be saved, before the user approves it.
    pub(super) fn prepare(&self) -> io::Result<()> {
        match self.account() {
            Some(_) => Ok(()),
            None => self.vault()?.prepare().map_err(storage),
        }
    }

    pub(super) async fn begin(&mut self, now: Instant) -> io::Result<Link> {
        self.vault()?;
        self.login(now)?;
        let mut bytes = [0; 16];
        getrandom::fill(&mut bytes).map_err(|_| io::Error::other("Cannot start sign-in."))?;
        let ticket = format!("{:032x}", u128::from_be_bytes(bytes));
        let code = self
            .client
            .device_code(SYNC_DESKTOP, "put.io Sync")
            .await
            .map_err(remote)?;
        if code.code().len() != 6 || !code.code().bytes().all(|b| b.is_ascii_uppercase()) {
            return Err(io::Error::other("Invalid link code. Request a new link."));
        }
        let link = Link {
            ticket: ticket.clone(),
            code: code.code().to_owned(),
        };
        self.state.link(Pending {
            ticket,
            code,
            next: now + POLL,
            expires: now + LIFETIME,
        });
        Ok(link)
    }

    pub(super) async fn poll(&mut self, ticket: &str, now: Instant) -> io::Result<()> {
        let State::Linking(pending, _) = &mut self.state else {
            return Err(expired());
        };
        if pending.ticket != ticket {
            return Err(expired());
        }
        if now >= pending.expires {
            self.detach();
            self.state.unlink();
            return Err(expired());
        }
        if now < pending.next || self.client.rate_limit().is_some() {
            return Ok(());
        }
        pending.next = now + POLL;
        let result = self.client.check_code(&pending.code).await;
        if matches!(result, Ok(None)) {
            return Ok(());
        }
        self.detach();
        self.state.unlink();
        match result {
            Ok(Some(token)) => self.authenticate(token, None).await,
            Err(error)
                if error.kind == ErrorKind::Transport
                    || matches!(error.status, Some(500..=599)) =>
            {
                Err(io::Error::other(format!(
                    "Could not confirm the link: {} Request a fresh link.",
                    remote(error)
                )))
            }
            Err(error) if error.status != Some(404) => Err(remote(error)),
            _ => Err(expired()),
        }
    }

    /// Sign in with the saved credential because the user asks for it.
    pub(super) async fn restore(&mut self, now: Instant) -> io::Result<()> {
        if self.piped.is_none() {
            self.vault()?;
        }
        self.login(now)?;
        self.try_saved(now, |vault| vault.load()).await
    }

    /// Sign in with the saved credential, without a question to the user.
    pub(super) async fn sign_in(&mut self, now: Instant) -> io::Result<()> {
        self.try_saved(now, |vault| vault.load_quietly()).await
    }

    /// A refusal alone does not say what helps.
    fn advise(&self, error: io::Error) -> io::Error {
        match (&self.state, self.why()) {
            (State::Refused(_), Some(why)) => io::Error::other(why),
            _ => error,
        }
    }

    async fn try_saved(
        &mut self,
        now: Instant,
        load: impl Fn(&dyn Vault) -> Result<(Session, AccessToken), Failure>,
    ) -> io::Result<()> {
        let started = Instant::now();
        self.state.unlink();
        let result = match self.saved(load) {
            Ok((expected, token)) => self.authenticate(token, expected).await,
            Err(error) => Err(error),
        };
        if let Err(error) = &result {
            self.state.missed(error, now + started.elapsed());
        }
        if !self.state.hopeful() {
            self.piped = None;
        }
        result
    }

    fn saved(
        &self,
        load: impl Fn(&dyn Vault) -> Result<(Session, AccessToken), Failure>,
    ) -> io::Result<(Option<Session>, AccessToken)> {
        self.ready()?;
        if let Some(token) = &self.piped {
            let token = AccessToken::new(token.expose().to_owned()).map_err(remote)?;
            return Ok((None, token));
        }
        let (session, token) = load(self.vault()?).map_err(storage)?;
        Ok((Some(session), token))
    }

    async fn authenticate(
        &mut self,
        token: AccessToken,
        expected: Option<Session>,
    ) -> io::Result<()> {
        self.ready()?;
        let credential = AccessToken::new(token.expose().to_owned()).map_err(remote)?;
        let mut client = Client::new(self.transport.clone(), Some(credential));
        let result = client.validate().await;
        let session = result.map_err(remote)?;
        if let Some(expected) = expected {
            if expected != session {
                return Err(changed());
            }
        } else if let VaultAccess::Desktop(vault) = &self.vault {
            vault.save(&session, &token).map_err(storage)?;
        }
        self.listener = None;
        self.client = client;
        self.token = Some(token);
        self.state = State::Active(session);
        Ok(())
    }

    async fn verify(&mut self) -> io::Result<()> {
        let session = self.client.validate().await;
        self.confirm(session)
    }

    fn confirm(&mut self, session: putio_sdk::Result<Session>) -> io::Result<()> {
        let State::Active(expected) = &self.state else {
            return Err(signed_out());
        };
        match session {
            Ok(session) if &session == expected => Ok(()),
            Ok(_) => Err(self.refuse(changed())),
            Err(error) => Err(self.failure(error)),
        }
    }

    fn failure(&mut self, error: putio_sdk::Error) -> io::Error {
        if revoked(&error) {
            self.refuse(remote(error))
        } else if error.kind == ErrorKind::RateLimited
            && let Err(limited) = self.ready()
        {
            limited
        } else {
            remote(error)
        }
    }
}
