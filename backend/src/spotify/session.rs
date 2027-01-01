// Adapted from spotatui, MIT. See THIRD_PARTY_NOTICES.md. Maintained locally.
//! The Spotify session: a librespot session with no player, connected on first
//! use from the cached login.

use super::api::SpotifyApiError;
use super::player::Observer;
use super::transport::NativeApi;
use super::{exit_hook, library, metadata, playlists, search};
use crate::private::{private_dir, write_private};
use anyhow::{Context, Result, anyhow};
use librespot_core::{authentication::Credentials, cache::Cache, session::Session};
use log::{info, warn};
use reqwest::StatusCode;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;

pub const DEFAULT_DEVICE_NAME: &str = "Spotify Engine";
const CREDENTIALS: &str = "credentials.json";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(35);
const RETRY_AFTER_FAILURE: Duration = Duration::from_secs(30);
/// The account type arrives in a packet right after the login.
const PRODUCT_INFO_WAIT: Duration = Duration::from_secs(3);
/// Callers hold the session slot meanwhile, so no request can go on.
const DEALER_CLOSE_WAIT: Duration = Duration::from_secs(3);
/// Far longer than a connect takes, so an older login folder has no owner.
const ABANDONED_AFTER: Duration = Duration::from_secs(3600);

/// Where the reusable login of this device lives, and how the session names
/// itself to Spotify.
#[derive(Clone, Debug)]
pub struct SessionConfig {
    pub state_dir: PathBuf,
    pub device_name: String,
}

/// A device name this engine passes on: 1 to 64 bytes with no control
/// character, so fewer characters when they are not ASCII.
pub fn valid_device_name(name: &str) -> Result<String> {
    let name = name.trim();
    if name.is_empty() || name.len() > 64 || name.chars().any(char::is_control) {
        anyhow::bail!("the device name must be 1 to 64 bytes long with no control character");
    }
    Ok(name.to_string())
}

/// What a session remembers of the account. Each session starts empty, so a
/// new login never sees the last account's data.
#[derive(Default)]
pub struct Caches {
    pub metadata: metadata::Cache,
    pub library: library::Cache,
    pub rootlist: playlists::RootlistCache,
    pub search: search::Cache,
}

pub struct SpotifySession {
    session: Session,
    http: reqwest::Client,
    device_name: String,
    observer: tokio::sync::OnceCell<Arc<Observer>>,
    caches: Caches,
    connected: Instant,
}

impl SpotifySession {
    pub fn api(&self) -> NativeApi {
        NativeApi::new(&self.session, &self.http)
    }
    pub fn session(&self) -> &Session {
        &self.session
    }
    pub fn caches(&self) -> &Caches {
        &self.caches
    }

    /// A session that never connected, for tests that must not reach Spotify.
    /// Its proxy is a closed loopback port, so librespot cannot either.
    #[cfg(test)]
    pub fn unconnected() -> Self {
        let config = librespot_core::config::SessionConfig {
            proxy: Some(url::Url::parse("http://127.0.0.1:1").expect("a valid address")),
            ..Default::default()
        };
        Self {
            session: Session::new(config, None),
            http: super::test_http(),
            device_name: DEFAULT_DEVICE_NAME.into(),
            observer: tokio::sync::OnceCell::new(),
            caches: Caches::default(),
            connected: Instant::now(),
        }
    }

    /// The connect-state observer, registered on first use.
    pub async fn observer(&self) -> Result<Arc<Observer>> {
        self.observer
            .get_or_try_init(|| {
                let start = Observer::start(&self.session, self.api(), self.device_name.clone());
                recycle_on_failure(&self.session, start)
            })
            .await
            .cloned()
    }

    /// The observer when an earlier request already registered it.
    pub fn started_observer(&self) -> Option<Arc<Observer>> {
        self.observer.get().cloned()
    }

    /// Puts `observer` where a registered one would be.
    #[cfg(test)]
    pub fn observe_with(&self, observer: Arc<Observer>) {
        assert!(self.observer.set(observer).is_ok(), "one observer only");
    }

    pub fn device_name(&self) -> &str {
        &self.device_name
    }

    pub fn username(&self) -> String {
        self.session.username()
    }

    pub fn country(&self) -> String {
        self.session.country()
    }

    /// Spotify refused this session's token. The next request connects again,
    /// which gets a new token or finds that the login itself is refused. A
    /// token refused right after a connect stays, so it cannot loop.
    pub fn token_refused(&self) {
        if self.connected.elapsed() >= RETRY_AFTER_FAILURE {
            self.session.shutdown();
        }
    }
}

/// librespot's dealer starts once per session, so a failed observer start
/// retires the session and the next request connects a fresh one.
async fn recycle_on_failure<T>(
    session: &Session,
    start: impl Future<Output = Result<T>>,
) -> Result<T> {
    let mut retire_now = OnDrop(Some(|| session.shutdown()));
    let started = start.await;
    if started.is_ok() {
        retire_now.disarm();
        return started;
    }
    drop(retire_now);
    retire(session).await;
    started
}

/// Runs `connect` and shuts `session` down unless it returns `Ok(None)`, the
/// session to keep. A failure, a refusal or a cancelled connect leaves no
/// librespot session running.
async fn shut_down_unless_kept(
    session: &Session,
    connect: impl Future<Output = Result<Option<Connected>>>,
) -> Result<Option<Connected>> {
    let mut close = OnDrop(Some(|| session.shutdown()));
    let outcome = connect.await;
    if matches!(outcome, Ok(None)) {
        close.disarm();
    }
    outcome
}

/// Logs `session` in and checks the account. `None` means the session may
/// stay; the refusal otherwise.
async fn log_in(
    session: &Session,
    store: &CredentialStore,
    pending: &Path,
    credentials: Credentials,
    fresh_login: bool,
) -> Result<Option<Connected>> {
    let _until_checked = OnDrop(Some(exit_hook::disarm));
    // A refused new login says nothing about the stored one.
    if !fresh_login {
        exit_hook::arm(store.dir.join(CREDENTIALS))?;
    }
    let connected = tokio::time::timeout(CONNECT_TIMEOUT, session.connect(credentials, true))
        .await
        .map_err(|_| anyhow!("timed out after {}s", CONNECT_TIMEOUT.as_secs()))?;
    if let Err(error) = connected {
        let refused = refused_login(&error).ok_or(error)?;
        warn!("Spotify refused the login");
        return Ok(Some(refused));
    }
    let account_type = async {
        loop {
            if let Some(found) = session.get_user_attribute("type") {
                return found;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    keep_checked(store, pending, fresh_login, account_type).await
}

/// Checks the account and only then stores the login in `pending`, so a
/// cancelled or refused login never replaces the stored one. A late account
/// type fails the connect, but the login stays for the next one.
async fn keep_checked(
    store: &CredentialStore,
    pending: &Path,
    fresh_login: bool,
    account_type: impl Future<Output = String>,
) -> Result<Option<Connected>> {
    let found = tokio::time::timeout(PRODUCT_INFO_WAIT, account_type).await;
    let checked = account_check(found.ok().as_deref());
    if matches!(checked, Ok(Some(_))) {
        return checked;
    }
    match store.keep(pending) {
        Err(error) if fresh_login => return Err(error),
        // Spotify just took the login that is stored.
        Err(error) => warn!("the renewed login was not stored: {error:#}"),
        Ok(()) => {}
    }
    checked
}

/// What a connect error says about the login itself; `None` when the failure
/// may pass. librespot does not export its error type, only the kind and text.
fn refused_login(error: &librespot_core::Error) -> Option<Connected> {
    if error.kind != librespot_core::error::ErrorKind::PermissionDenied {
        return None;
    }
    match error.error.to_string().as_str() {
        "Login failed with reason: Bad credentials" => Some(Connected::LoginRefused),
        "Login failed with reason: Premium account required" => Some(Connected::NotPremium),
        _ => None,
    }
}

/// Ends a session for good. The dealer's reconnect loop holds the session, so
/// it is closed too or both stay alive. A loop that is just connecting does
/// not see the close and may wait for the network without end, so it is
/// aborted after [`DEALER_CLOSE_WAIT`].
pub async fn retire(session: &Session) {
    session.shutdown();
    let closed = tokio::time::timeout(DEALER_CLOSE_WAIT, session.dealer().close()).await;
    if closed.is_err() {
        warn!("the dealer did not close in time; it was aborted");
    }
}

/// Runs its action when dropped unless disarmed, so a cancelled future still
/// cleans up. `exit(1)` skips it.
struct OnDrop<F: FnOnce()>(Option<F>);

impl<F: FnOnce()> OnDrop<F> {
    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl<F: FnOnce()> Drop for OnDrop<F> {
    fn drop(&mut self) {
        if let Some(action) = self.0.take() {
            action();
        }
    }
}

/// Why there is no session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unavailable {
    NoLogin,
    NotPremium,
    /// The connect failed; it is tried again after 30 s.
    Offline,
}

impl From<Unavailable> for SpotifyApiError {
    fn from(reason: Unavailable) -> Self {
        let (status, body) = match reason {
            Unavailable::NoLogin => (StatusCode::UNAUTHORIZED, "Not logged in to Spotify"),
            Unavailable::NotPremium => (StatusCode::FORBIDDEN, "Spotify Premium is required"),
            Unavailable::Offline => (
                StatusCode::SERVICE_UNAVAILABLE,
                "Could not connect to Spotify",
            ),
        };
        Self {
            status,
            body: body.into(),
        }
    }
}

/// Why a failed connect backs off before trying again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BackoffReason {
    NoLogin,
    Offline,
}

impl From<BackoffReason> for Unavailable {
    fn from(reason: BackoffReason) -> Self {
        match reason {
            BackoffReason::NoLogin => Self::NoLogin,
            BackoffReason::Offline => Self::Offline,
        }
    }
}

#[derive(Default)]
enum Slot {
    #[default]
    Empty,
    Connected(Arc<SpotifySession>),
    /// When the last connect failed, and what to answer until the next one.
    Failed {
        at: Instant,
        reason: BackoffReason,
    },
    NotPremium,
}

impl Slot {
    /// Shuts the session down and forgets how the last connect went.
    async fn end(&mut self) {
        if let Self::Connected(current) = std::mem::take(self) {
            retire(&current.session).await;
        }
    }

    /// The answer of the last failed connect until the next one is due.
    fn still_failed(&self, now: Instant) -> Option<Unavailable> {
        match self {
            Self::Failed { at, reason }
                if now.saturating_duration_since(*at) < RETRY_AFTER_FAILURE =>
            {
                Some((*reason).into())
            }
            _ => None,
        }
    }
}

enum Connected {
    Session(Arc<SpotifySession>),
    NoLogin,
    /// Spotify no longer takes the stored login.
    LoginRefused,
    NotPremium,
}

/// The login file of this device, `oauth/credentials.json`, and a folder next
/// to it for each connect, where librespot saves the login. librespot writes in
/// place, so a cut write there cannot damage the stored login, and another
/// engine on the same state directory has a folder of its own.
struct CredentialStore {
    state_dir: PathBuf,
    dir: PathBuf,
}

/// The folder of one connect, removed with what is in it.
struct Pending(PathBuf);

impl Drop for Pending {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

impl CredentialStore {
    fn new(state_dir: PathBuf) -> Self {
        let dir = state_dir.join("oauth");
        Self { state_dir, dir }
    }

    fn prepare(&self) -> Result<()> {
        private_dir(&self.state_dir)?;
        private_dir(&self.dir)
    }

    /// A new folder for one connect. A killed connect leaves its folder
    /// behind, so abandoned ones go first.
    fn pending(&self) -> Result<Pending> {
        for entry in std::fs::read_dir(&self.dir)?.flatten() {
            let changed = entry.metadata().and_then(|found| found.modified());
            let abandoned =
                changed.is_ok_and(|at| at.elapsed().is_ok_and(|age| age >= ABANDONED_AFTER));
            if abandoned && entry.file_name().to_string_lossy().starts_with("pending") {
                let _ = std::fs::remove_dir_all(entry.path());
            }
        }
        let name = format!("pending.{:016x}", rand::random::<u64>());
        let pending = Pending(self.dir.join(name));
        private_dir(&pending.0)?;
        Ok(pending)
    }

    /// Removes every login, those a killed process left behind too.
    fn clear(&self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }

    /// Puts the login that librespot saved in `pending` in place of the stored
    /// one, in one step that a power loss cannot cut in half.
    fn keep(&self, pending: &Path) -> Result<()> {
        let login = std::fs::read(pending.join(CREDENTIALS)).context("librespot saved no login")?;
        // The parser's own error could quote the login.
        serde_json::from_slice::<Credentials>(&login)
            .map_err(|_| anyhow!("librespot saved an unreadable login"))?;
        write_private(&self.dir.join(CREDENTIALS), &login)
    }
}

/// The one live session of this device, connected on demand.
pub struct Sessions {
    device_name: String,
    credentials: CredentialStore,
    librespot: librespot_core::config::SessionConfig,
    http: reqwest::Client,
    slot: Mutex<Slot>,
}

impl Sessions {
    pub fn new(config: SessionConfig, http: reqwest::Client) -> Self {
        Self {
            device_name: config.device_name,
            credentials: CredentialStore::new(config.state_dir),
            librespot: librespot_core::config::SessionConfig::default(),
            http,
            slot: Mutex::new(Slot::default()),
        }
    }

    /// The live session, connected from the cached login when there is none yet.
    pub async fn current(&self) -> Result<Arc<SpotifySession>, Unavailable> {
        let mut slot = self.slot.lock().await;
        match &*slot {
            Slot::Connected(session) if !session.session.is_invalid() => {
                return Ok(session.clone());
            }
            Slot::Connected(_) => {
                info!("Spotify session ended; reconnecting");
                slot.end().await;
            }
            Slot::NotPremium => return Err(Unavailable::NotPremium),
            Slot::Failed { .. } => {
                if let Some(reason) = slot.still_failed(Instant::now()) {
                    return Err(reason);
                }
            }
            Slot::Empty => {}
        }
        let connected = self.connect(None).await;
        self.drop_refused_login(install(&mut slot, connected))
    }

    /// Connects with the credentials of a fresh login; librespot caches reusable
    /// ones on success. A failure leaves the stored login as it was.
    pub async fn log_in(&self, credentials: Credentials) -> Result<(), Unavailable> {
        let mut slot = self.slot.lock().await;
        slot.end().await;
        let connected = self.connect(Some(credentials)).await;
        install(&mut slot, connected).map(|_| ())
    }

    /// Logs out: drops the session and the cached login.
    pub async fn forget(&self) {
        self.slot.lock().await.end().await;
        self.credentials.clear();
    }

    /// A stored login that is not Premium is not kept, so the next launch offers the login again.
    fn drop_refused_login(
        &self,
        result: Result<Arc<SpotifySession>, Unavailable>,
    ) -> Result<Arc<SpotifySession>, Unavailable> {
        if matches!(result, Err(Unavailable::NotPremium)) {
            self.credentials.clear();
        }
        result
    }

    /// Connects with `credentials`, or with the cached login when `None`.
    async fn connect(&self, credentials: Option<Credentials>) -> Result<Connected> {
        let store = &self.credentials;
        store.prepare()?;
        let cache = Cache::new(Some(&store.dir), None, None, None)?;
        let fresh_login = credentials.is_some();
        let Some(credentials) = credentials.or_else(|| cache.credentials()) else {
            return Ok(Connected::NoLogin);
        };
        let pending = store.pending()?;
        let session = Session::new(
            self.librespot.clone(),
            Some(Cache::new(Some(&pending.0), None, None, None)?),
        );
        let login = log_in(&session, store, &pending.0, credentials, fresh_login);
        if let Some(refused) = shut_down_unless_kept(&session, login).await? {
            return Ok(refused);
        }
        info!("Spotify session connected ({})", session.country());
        Ok(Connected::Session(Arc::new(SpotifySession {
            session,
            http: self.http.clone(),
            device_name: self.device_name.clone(),
            observer: tokio::sync::OnceCell::new(),
            caches: Caches::default(),
            connected: Instant::now(),
        })))
    }
}

fn install(
    slot: &mut Slot,
    connected: Result<Connected>,
) -> Result<Arc<SpotifySession>, Unavailable> {
    install_at(slot, connected, Instant::now())
}

fn install_at(
    slot: &mut Slot,
    connected: Result<Connected>,
    now: Instant,
) -> Result<Arc<SpotifySession>, Unavailable> {
    match connected {
        Ok(Connected::Session(session)) => {
            *slot = Slot::Connected(session.clone());
            Ok(session)
        }
        Ok(Connected::NoLogin) => {
            *slot = Slot::Empty;
            Err(Unavailable::NoLogin)
        }
        // The file stays: it costs one connect per retry, and a wrong refusal
        // must not sign the user out for good.
        Ok(Connected::LoginRefused) => {
            *slot = Slot::Failed {
                at: now,
                reason: BackoffReason::NoLogin,
            };
            Err(Unavailable::NoLogin)
        }
        Ok(Connected::NotPremium) => {
            *slot = Slot::NotPremium;
            Err(Unavailable::NotPremium)
        }
        Err(e) => {
            warn!("Spotify session failed to connect: {e:#}");
            *slot = Slot::Failed {
                at: now,
                reason: BackoffReason::Offline,
            };
            Err(Unavailable::Offline)
        }
    }
}

/// `Ok(None)` lets a Premium account through. No account type within
/// `PRODUCT_INFO_WAIT` is a failed connect, so the login stays.
fn account_check(account_type: Option<&str>) -> Result<Option<Connected>> {
    match account_type {
        Some("premium") => Ok(None),
        Some(other) => {
            warn!("Spotify session refused: the account is not Premium ({other})");
            Ok(Some(Connected::NotPremium))
        }
        None => Err(anyhow!(
            "Spotify sent no account type within {}s",
            PRODUCT_INFO_WAIT.as_secs()
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_recent_failure_blocks_a_new_connect() {
        let now = Instant::now();
        let empty = Slot::Empty;
        let offline = Slot::Failed {
            at: now,
            reason: BackoffReason::Offline,
        };
        assert_eq!(empty.still_failed(now), None);
        assert_eq!(
            offline.still_failed(now + Duration::from_secs(5)),
            Some(Unavailable::Offline)
        );
        assert_eq!(offline.still_failed(now + RETRY_AFTER_FAILURE), None);
    }

    #[test]
    fn a_login_spotify_refuses_reads_as_no_login_not_as_offline() {
        use librespot_core::Error;
        let now = Instant::now();
        let connected = |error: Error| {
            let mut slot = Slot::default();
            let outcome = refused_login(&error).ok_or(error).map_err(Into::into);
            let reason = install_at(&mut slot, outcome, now).err();
            let later = slot.still_failed(now);
            (reason, later)
        };
        let refused = |why| Error::permission_denied(format!("Login failed with reason: {why}"));
        let no_login = Some(Unavailable::NoLogin);
        assert_eq!(connected(refused("Bad credentials")), (no_login, no_login));
        assert_eq!(
            connected(refused("Premium account required")),
            (Some(Unavailable::NotPremium), None)
        );
        let offline = Some(Unavailable::Offline);
        for passing in [
            refused("Try another access point"),
            Error::unavailable("Login failed with reason: Bad credentials"),
        ] {
            assert_eq!(connected(passing), (offline, offline));
        }
    }

    #[tokio::test]
    async fn a_refused_token_ends_the_session_unless_it_is_new() {
        let mut session = SpotifySession::unconnected();
        session.token_refused();
        assert!(!session.session.is_invalid(), "a new session cannot loop");
        session.connected = Instant::now().checked_sub(RETRY_AFTER_FAILURE).unwrap();
        session.token_refused();
        assert!(session.session.is_invalid(), "the next request reconnects");
    }

    #[test]
    fn only_a_premium_account_gets_a_session() {
        assert!(matches!(account_check(Some("premium")), Ok(None)));
        assert!(matches!(
            account_check(Some("free")),
            Ok(Some(Connected::NotPremium))
        ));
        assert!(matches!(
            account_check(Some("open")),
            Ok(Some(Connected::NotPremium))
        ));
    }

    fn cached(dir: &Path) -> Cache {
        Cache::new(Some(dir), None, None, None).unwrap()
    }

    // The paused clock jumps to the next timer, so nothing really waits.
    #[tokio::test(start_paused = true)]
    async fn a_new_login_replaces_the_stored_one_only_after_the_account_check() {
        use futures::FutureExt;
        let root = crate::private::test_dir("checked");
        let store = CredentialStore::new(root.clone());
        store.prepare().unwrap();
        let old = Credentials::with_password("user", "old");
        let new = Credentials::with_password("user", "new");
        let late = std::future::pending::<String>;
        let start = || {
            cached(&store.dir).save_credentials(&old);
            let pending = store.pending().unwrap();
            cached(&pending.0).save_credentials(&new);
            pending
        };
        let stored = || cached(&store.dir).credentials();

        let pending = start();
        let mut cancelled = Box::pin(keep_checked(&store, &pending.0, true, late()));
        assert!(cancelled.as_mut().now_or_never().is_none());
        drop(cancelled);
        assert_eq!(stored(), Some(old.clone()), "cancelled during the check");

        let pending = start();
        let free = std::future::ready("free".to_string());
        let refused = keep_checked(&store, &pending.0, true, free).await;
        assert!(matches!(refused, Ok(Some(Connected::NotPremium))));
        assert_eq!(stored(), Some(old.clone()), "not Premium");

        let pending = start();
        let premium = std::future::ready("premium".to_string());
        let kept = keep_checked(&store, &pending.0, true, premium).await;
        assert!(matches!(kept, Ok(None)));
        assert_eq!(stored(), Some(new.clone()));

        let pending = start();
        let connected = keep_checked(&store, &pending.0, true, late()).await;
        let connected = connected.map(|_| Connected::NoLogin);
        let mut slot = Slot::default();
        let result = install(&mut slot, connected);
        assert_eq!(result.err(), Some(Unavailable::Offline));
        assert!(matches!(
            slot,
            Slot::Failed {
                reason: BackoffReason::Offline,
                ..
            }
        ));
        assert_eq!(stored(), Some(new), "a late account type");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn a_process_killed_during_a_connect_leaves_the_login_in_its_place() {
        let root = crate::private::test_dir("killed");
        let mut sessions = Sessions::new(
            SessionConfig {
                state_dir: root.clone(),
                device_name: DEFAULT_DEVICE_NAME.into(),
            },
            super::super::test_http(),
        );
        // A proxy that never answers keeps the connect waiting, off the network.
        let proxy = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}", proxy.local_addr().unwrap());
        sessions.librespot.proxy = Some(url::Url::parse(&address).unwrap());
        sessions.credentials.prepare().unwrap();
        let stored = || cached(&sessions.credentials.dir);
        let login = Credentials::with_password("user", "secret");
        stored().save_credentials(&login);

        let mut connecting = Box::pin(sessions.current());
        let _open = tokio::select! {
            _ = &mut connecting => panic!("the connect must wait for the proxy"),
            waiting = proxy.accept() => waiting.unwrap(),
        };
        // What the next start finds after SIGKILL or a power loss now. The
        // connect still runs: dropping it would clean up, which a kill does not.
        assert_eq!(stored().credentials(), Some(login));
        // No other test connects with a login, so the hook is this one's.
        let file = sessions.credentials.dir.join(CREDENTIALS);
        assert_eq!(exit_hook::armed(), Some(file), "for a librespot exit");
        drop(connecting);
        assert_eq!(exit_hook::armed(), None);

        let new = Credentials::with_password("user", "new");
        let mut connecting = Box::pin(sessions.log_in(new));
        let _open = tokio::select! {
            _ = &mut connecting => panic!("the connect must wait for the proxy"),
            waiting = proxy.accept() => waiting.unwrap(),
        };
        assert_eq!(exit_hook::armed(), None, "an exit blames the new login");
        drop(connecting);
        let left = std::fs::read_dir(&sessions.credentials.dir).unwrap();
        assert_eq!(left.count(), 1, "only the stored login");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_failed_connect_starts_the_retry_gap() {
        let mut slot = Slot::default();
        assert_eq!(
            install(&mut slot, Err(anyhow!("network down"))).err(),
            Some(Unavailable::Offline)
        );
        assert!(matches!(
            slot,
            Slot::Failed {
                reason: BackoffReason::Offline,
                ..
            }
        ));
    }

    #[test]
    fn a_non_premium_account_is_remembered_and_replaced_by_later_installs() {
        let mut slot = Slot::default();
        assert_eq!(
            install(&mut slot, Ok(Connected::NotPremium)).err(),
            Some(Unavailable::NotPremium)
        );
        assert!(matches!(slot, Slot::NotPremium));
        assert_eq!(
            install(&mut slot, Ok(Connected::NoLogin)).err(),
            Some(Unavailable::NoLogin)
        );
        assert!(
            matches!(slot, Slot::Empty),
            "install must not leave stale NotPremium"
        );
    }

    #[tokio::test]
    async fn installing_a_session_overwrites_not_premium_and_backoff() {
        let mut slot = Slot::NotPremium;
        let session = Arc::new(SpotifySession::unconnected());
        let installed = install(&mut slot, Ok(Connected::Session(session))).unwrap();
        assert!(matches!(slot, Slot::Connected(_)));
        assert_eq!(slot.still_failed(Instant::now()), None);
        drop(installed);
    }

    #[tokio::test]
    async fn a_connect_that_fails_or_is_cancelled_leaves_no_session_running() {
        let new = || Session::new(librespot_core::config::SessionConfig::default(), None);
        let session = new();
        let kept = shut_down_unless_kept(&session, async { Ok(None) }).await;
        assert!(kept.unwrap().is_none());
        assert!(!session.is_invalid(), "a kept session stays");

        let session = new();
        let failed = shut_down_unless_kept(&session, async { Err(anyhow!("keep failed")) });
        assert!(failed.await.is_err());
        assert!(session.is_invalid());

        let session = new();
        let refused = shut_down_unless_kept(&session, async { Ok(Some(Connected::NotPremium)) });
        assert!(matches!(refused.await, Ok(Some(Connected::NotPremium))));
        assert!(session.is_invalid());

        let session = new();
        let mut waiting = Box::pin(shut_down_unless_kept(
            &session,
            std::future::pending::<Result<Option<Connected>>>(),
        ));
        assert!(futures::FutureExt::now_or_never(waiting.as_mut()).is_none());
        drop(waiting);
        assert!(session.is_invalid(), "a cancelled connect shuts it down");
    }

    #[tokio::test]
    async fn a_failed_observer_start_retires_the_session() {
        let session = Session::new(librespot_core::config::SessionConfig::default(), None);
        let started =
            recycle_on_failure(&session, async { Err::<(), _>(anyhow!("register failed")) });
        assert!(started.await.is_err());
        assert!(session.is_invalid());

        let session = Session::new(librespot_core::config::SessionConfig::default(), None);
        let mut started = Box::pin(recycle_on_failure(
            &session,
            std::future::pending::<Result<()>>(),
        ));
        assert!(futures::FutureExt::now_or_never(started.as_mut()).is_none());
        drop(started);
        assert!(session.is_invalid());
    }

    #[test]
    fn only_a_whole_login_of_this_connect_replaces_the_stored_one() {
        use std::os::unix::fs::PermissionsExt;
        let root = crate::private::test_dir("login");
        let store = CredentialStore::new(root.clone());
        let old = Credentials::with_password("user", "old");
        let new = Credentials::with_password("user", "new");
        store.prepare().unwrap();
        cached(&store.dir).save_credentials(&old);
        let stored = || cached(&store.dir).credentials();

        // Two engines connect at the same time.
        let other = store.pending().unwrap();
        cached(&other.0).save_credentials(&new);
        let pending = store.pending().unwrap();
        assert!(store.keep(&pending.0).is_err(), "the other's login");
        std::fs::write(pending.0.join(CREDENTIALS), r#"{"username":"us"#).unwrap();
        assert!(store.keep(&pending.0).is_err(), "a cut write");
        assert_eq!(stored(), Some(old));
        drop(pending);

        let file = store.dir.join(CREDENTIALS);
        for login in ["another login", "the same login"] {
            let readable = std::fs::Permissions::from_mode(0o644);
            std::fs::set_permissions(&file, readable).unwrap();
            store.keep(&other.0).unwrap();
            assert_eq!(stored(), Some(new.clone()), "{login}");
            let mode = std::fs::metadata(&file).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "{login}");
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_login_left_by_a_killed_connect_goes_with_time_or_the_logout() {
        let root = crate::private::test_dir("left");
        let store = CredentialStore::new(root.clone());
        store.prepare().unwrap();
        let killed = |age| {
            let left = std::mem::ManuallyDrop::new(store.pending().unwrap());
            let folder = std::fs::File::open(&left.0).unwrap();
            let at = std::time::SystemTime::now() - age;
            folder.set_modified(at).unwrap();
            left.0.clone()
        };
        let running = killed(ABANDONED_AFTER / 2);
        let abandoned = killed(ABANDONED_AFTER);
        drop(store.pending().unwrap());
        assert!(running.exists(), "another engine may still connect");
        assert!(!abandoned.exists());

        store.clear();
        assert!(!store.dir.exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_device_name_is_trimmed_bounded_in_bytes_and_holds_no_control_character() {
        assert_eq!(valid_device_name("  Kitchen ").unwrap(), "Kitchen");
        assert!(valid_device_name(&"x".repeat(64)).is_ok());
        assert!(valid_device_name(&"ą".repeat(32)).is_ok(), "64 bytes");
        assert!(valid_device_name(&"ą".repeat(33)).is_err(), "66 bytes");
        assert!(valid_device_name(&"x".repeat(65)).is_err());
        assert!(valid_device_name(&format!(" {} ", "x".repeat(64))).is_ok());
        for refused in [
            "",
            " ",
            "\t",
            "a\nb",
            "a\0b",
            "a\u{7f}b",
            "a\u{1b}[31mb",
            "a\u{85}b",
        ] {
            assert!(valid_device_name(refused).is_err(), "{refused:?}");
        }
    }

    #[test]
    fn prop_valid_device_name_enforces_byte_limit_and_no_controls() {
        use crate::prop;
        use rand::Rng;

        const CLEAN_UTF8: &[char] = &['a', 'Z', '0', ' ', '-', '_', 'ą', 'ł', 'ż', '🎵'];
        prop::check("session_device_name", |rng, case| {
            // Half the cases have NO control characters and include multi-byte UTF-8
            // strings with <= 64 chars but > 64 bytes, so a char-count bug is caught.
            let raw = match rng.random_range(0..3) {
                0 => prop::string_from(rng, CLEAN_UTF8, 70),
                1 => {
                    let count = rng.random_range(17..=64);
                    let ch = *prop::pick(rng, &['ą', 'ł', 'ż', '🎵']);
                    ch.to_string().repeat(count)
                }
                _ => prop::hostile_string(rng, 80),
            };
            let trimmed = raw.trim();
            let expected_ok = !trimmed.is_empty()
                && trimmed.len() <= 64
                && !trimmed.chars().any(char::is_control);
            match valid_device_name(&raw) {
                Ok(name) => {
                    assert!(expected_ok, "case {case}: accepted {raw:?}");
                    assert_eq!(name, trimmed, "case {case}");
                    assert!(name.len() <= 64, "case {case}");
                }
                Err(_) => {
                    assert!(!expected_ok, "case {case}: rejected {raw:?}");
                }
            }
        });
    }

    #[test]
    fn prop_slot_backoff_and_account_check_invariants() {
        use crate::prop;
        use rand::Rng;

        const ACCOUNT_TYPES: &[&str] = &[
            "premium", "Premium", "PREMIUM", "premium ", "free", "open", "",
        ];
        prop::check("session_slot_and_account", |rng, case| {
            // `account_check`: only exact "premium" passes; missing product info is a
            // transient error (never NotPremium); anything else is NotPremium.
            assert!(
                matches!(account_check(Some("premium")), Ok(None)),
                "case {case}: exact premium must pass"
            );
            let raw_type = if rng.random_bool(0.5) {
                (*prop::pick(rng, ACCOUNT_TYPES)).to_string()
            } else {
                prop::hostile_string(rng, 12)
            };
            let checked = account_check(Some(&raw_type));
            if raw_type == "premium" {
                assert!(matches!(checked, Ok(None)), "case {case}");
            } else {
                assert!(
                    matches!(checked, Ok(Some(Connected::NotPremium))),
                    "case {case}: {raw_type:?}"
                );
            }
            assert!(account_check(None).is_err(), "case {case}");

            // `install_at` + `still_failed` transitions across arbitrary sequences:
            // every outcome completely replaces the prior slot state.
            let mut slot = Slot::default();
            let base = Instant::now();
            for step in 0u64..8 {
                let now = base + Duration::from_secs(step * 40);
                let kind = rng.random_range(0..4);
                let outcome = match kind {
                    0 => Ok(Connected::NoLogin),
                    1 => Ok(Connected::LoginRefused),
                    2 => Ok(Connected::NotPremium),
                    _ => Err(anyhow!("network error")),
                };
                let result = install_at(&mut slot, outcome, now);
                let elapsed = Duration::from_secs(rng.random_range(0..=90));
                match kind {
                    0 => {
                        assert!(
                            matches!(result, Err(Unavailable::NoLogin)),
                            "case {case} step {step}"
                        );
                        assert!(
                            matches!(slot, Slot::Empty),
                            "case {case} step {step}: NoLogin must leave slot Empty"
                        );
                        assert_eq!(
                            slot.still_failed(now + elapsed),
                            None,
                            "case {case} step {step}: NoLogin must not set backoff"
                        );
                    }
                    1 => {
                        assert!(
                            matches!(result, Err(Unavailable::NoLogin)),
                            "case {case} step {step}"
                        );
                        assert!(
                            matches!(
                                slot,
                                Slot::Failed {
                                    reason: BackoffReason::NoLogin,
                                    ..
                                }
                            ),
                            "case {case} step {step}"
                        );
                        assert_eq!(
                            slot.still_failed(now + elapsed),
                            (elapsed < RETRY_AFTER_FAILURE).then_some(Unavailable::NoLogin),
                            "case {case} step {step}"
                        );
                    }
                    2 => {
                        assert!(
                            matches!(result, Err(Unavailable::NotPremium)),
                            "case {case} step {step}"
                        );
                        assert!(matches!(slot, Slot::NotPremium), "case {case} step {step}");
                        assert_eq!(
                            slot.still_failed(now + elapsed),
                            None,
                            "case {case} step {step}"
                        );
                    }
                    _ => {
                        assert!(
                            matches!(result, Err(Unavailable::Offline)),
                            "case {case} step {step}"
                        );
                        assert!(
                            matches!(
                                slot,
                                Slot::Failed {
                                    reason: BackoffReason::Offline,
                                    ..
                                }
                            ),
                            "case {case} step {step}"
                        );
                        assert_eq!(
                            slot.still_failed(now + elapsed),
                            (elapsed < RETRY_AFTER_FAILURE).then_some(Unavailable::Offline),
                            "case {case} step {step}"
                        );
                    }
                }
            }
        });
    }
}
