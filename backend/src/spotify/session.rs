// Adapted from spotatui, MIT. See THIRD_PARTY_NOTICES.md. Maintained locally.
//! The Spotify session: a librespot session with no player, connected on first
//! use from the cached login.

use super::api::SpotifyApiError;
use super::player::Observer;
use super::transport::NativeApi;
use super::{library, metadata, playlists, search};
use crate::private::private_dir;
use anyhow::{Result, anyhow};
use librespot_core::{authentication::Credentials, cache::Cache, session::Session};
use log::{info, warn};
use reqwest::StatusCode;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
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
/// stay; the refusal otherwise. `held` keeps the pending login until it is
/// decided.
async fn log_in(
    session: &Session,
    store: &CredentialStore,
    held: &mut OnDrop<impl FnOnce()>,
    credentials: Credentials,
    fresh_login: bool,
) -> Result<Option<Connected>> {
    let connected = tokio::time::timeout(CONNECT_TIMEOUT, session.connect(credentials, true))
        .await
        .map_err(|_| anyhow!("timed out after {}s", CONNECT_TIMEOUT.as_secs()))?;
    if let Err(error) = connected {
        let refused = refused_login(&error).ok_or(error)?;
        warn!("Spotify refused the login");
        return Ok(Some(refused));
    }
    if fresh_login {
        // An unverified new login must never be promoted by a dropped connect.
        held.disarm();
    }

    let started = Instant::now();
    while session.get_user_attribute("type").is_none() && started.elapsed() < PRODUCT_INFO_WAIT {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    decide(store, held, session.get_user_attribute("type").as_deref())
}

/// Keeps the login that Spotify took, unless the account is not Premium. A
/// late account type fails the connect, but the login stays for the next one.
fn decide(
    store: &CredentialStore,
    held: &mut OnDrop<impl FnOnce()>,
    account_type: Option<&str>,
) -> Result<Option<Connected>> {
    let checked = account_check(account_type);
    held.disarm();
    if matches!(checked, Ok(Some(_))) {
        warn!(
            "Spotify session refused: the account is not Premium ({})",
            account_type.unwrap_or("unknown")
        );
    } else {
        store.keep()?;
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

#[derive(Default)]
struct Slot {
    current: Option<Arc<SpotifySession>>,
    /// When the last connect failed, and what to answer until the next one.
    last_failure: Option<(Instant, Unavailable)>,
    not_premium: bool,
}

impl Slot {
    /// Shuts the session down and forgets how the last connect went.
    async fn end(&mut self) {
        if let Some(current) = self.current.take() {
            retire(&current.session).await;
        }
        *self = Self::default();
    }
}

enum Connected {
    Session(Arc<SpotifySession>),
    NoLogin,
    /// Spotify no longer takes the stored login.
    LoginRefused,
    NotPremium,
}

/// The login files of this device: `oauth/credentials.json`, and
/// `oauth/pending/` while a connect decides whether the login may stay.
struct CredentialStore {
    state_dir: PathBuf,
    dir: PathBuf,
    pending: PathBuf,
}

impl CredentialStore {
    fn new(state_dir: PathBuf) -> Self {
        let dir = state_dir.join("oauth");
        let pending = dir.join("pending");
        Self {
            state_dir,
            dir,
            pending,
        }
    }

    fn prepare(&self) -> Result<()> {
        private_dir(&self.state_dir)?;
        private_dir(&self.dir)?;
        private_dir(&self.pending)
    }

    fn clear(&self) {
        let _ = std::fs::remove_file(self.dir.join(CREDENTIALS));
        let _ = std::fs::remove_file(self.pending.join(CREDENTIALS));
    }

    /// librespot exits the process for a non-Premium account (`check_catalogue`),
    /// so during a connect the login waits in `pending`. The returned guard moves
    /// it back when the connect fails or is dropped; a crash leaves no login.
    fn hold(&self) -> std::io::Result<OnDrop<impl FnOnce() + '_>> {
        let missing_ok = |result: std::io::Result<()>| match result {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            other => other,
        };
        missing_ok(std::fs::remove_file(self.pending.join(CREDENTIALS)))?;
        missing_ok(std::fs::rename(
            self.dir.join(CREDENTIALS),
            self.pending.join(CREDENTIALS),
        ))?;
        Ok(OnDrop(Some(move || {
            let _ = self.keep();
        })))
    }

    fn keep(&self) -> Result<()> {
        let file = self.dir.join(CREDENTIALS);
        std::fs::rename(self.pending.join(CREDENTIALS), &file)?;
        std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o600))?;
        Ok(())
    }
}

/// The one live session of this device, connected on demand.
pub struct Sessions {
    device_name: String,
    credentials: CredentialStore,
    http: reqwest::Client,
    slot: Mutex<Slot>,
}

impl Sessions {
    pub fn new(config: SessionConfig, http: reqwest::Client) -> Self {
        Self {
            device_name: config.device_name,
            credentials: CredentialStore::new(config.state_dir),
            http,
            slot: Mutex::new(Slot::default()),
        }
    }

    /// The live session, connected from the cached login when there is none yet.
    pub async fn current(&self) -> Result<Arc<SpotifySession>, Unavailable> {
        let mut slot = self.slot.lock().await;
        if let Some(session) = &slot.current {
            if !session.session.is_invalid() {
                return Ok(session.clone());
            }
            info!("Spotify session ended; reconnecting");
            slot.end().await;
        }
        if slot.not_premium {
            return Err(Unavailable::NotPremium);
        }
        if let Some(reason) = still_failed(slot.last_failure, Instant::now()) {
            return Err(reason);
        }
        let connected = self.connect(None).await;
        self.drop_refused_login(install(&mut slot, connected))
    }

    /// Connects with the credentials of a fresh login; librespot caches reusable
    /// ones on success.
    pub async fn log_in(&self, credentials: Credentials) -> Result<(), Unavailable> {
        let mut slot = self.slot.lock().await;
        slot.end().await;
        let connected = self.connect(Some(credentials)).await;
        self.drop_refused_login(install(&mut slot, connected))
            .map(|_| ())
    }

    /// Logs out: drops the session and the cached login.
    pub async fn forget(&self) {
        self.slot.lock().await.end().await;
        self.credentials.clear();
    }

    /// A non-Premium login is not kept, so the next launch offers the login again.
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
        let session = Session::new(
            librespot_core::config::SessionConfig::default(),
            Some(Cache::new(Some(&store.pending), None, None, None)?),
        );
        let mut held = store.hold()?;
        let login = log_in(&session, store, &mut held, credentials, fresh_login);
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
    match connected {
        Ok(Connected::Session(session)) => {
            slot.current = Some(session.clone());
            slot.last_failure = None;
            Ok(session)
        }
        Ok(Connected::NoLogin) => Err(Unavailable::NoLogin),
        // The file stays: it costs one connect per retry, and a wrong refusal
        // must not sign the user out for good.
        Ok(Connected::LoginRefused) => {
            slot.last_failure = Some((Instant::now(), Unavailable::NoLogin));
            Err(Unavailable::NoLogin)
        }
        Ok(Connected::NotPremium) => {
            slot.not_premium = true;
            Err(Unavailable::NotPremium)
        }
        Err(e) => {
            warn!("Spotify session failed to connect: {e:#}");
            slot.last_failure = Some((Instant::now(), Unavailable::Offline));
            Err(Unavailable::Offline)
        }
    }
}

/// The answer of the last failed connect until the next one is due.
fn still_failed(last_failure: Option<(Instant, Unavailable)>, now: Instant) -> Option<Unavailable> {
    last_failure
        .filter(|(at, _)| now.duration_since(*at) < RETRY_AFTER_FAILURE)
        .map(|(_, reason)| reason)
}

/// `Ok(None)` lets a Premium account through. No account type within
/// `PRODUCT_INFO_WAIT` is a failed connect, so the login stays.
fn account_check(account_type: Option<&str>) -> Result<Option<Connected>> {
    match account_type {
        Some("premium") => Ok(None),
        Some(_) => Ok(Some(Connected::NotPremium)),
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
        let offline = Some((now, Unavailable::Offline));
        assert_eq!(still_failed(None, now), None);
        assert_eq!(
            still_failed(offline, now + Duration::from_secs(5)),
            Some(Unavailable::Offline)
        );
        assert_eq!(still_failed(offline, now + RETRY_AFTER_FAILURE), None);
    }

    #[test]
    fn a_login_spotify_refuses_reads_as_no_login_not_as_offline() {
        use librespot_core::Error;
        let connected = |error: Error| {
            let mut slot = Slot::default();
            let outcome = refused_login(&error).ok_or(error).map_err(Into::into);
            let reason = install(&mut slot, outcome).err();
            let later = still_failed(slot.last_failure, Instant::now());
            (reason, later)
        };
        let refused = |why| Error::permission_denied(format!("Login failed with reason: {why}"));
        let no_login = Some(Unavailable::NoLogin);
        assert_eq!(connected(refused("Bad credentials")), (no_login, no_login));
        assert_eq!(
            connected(refused("Premium account required")).0,
            Some(Unavailable::NotPremium)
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
    fn a_new_login_stays_when_its_account_type_is_late() {
        let root = crate::private::test_dir("fresh-login");
        let store = CredentialStore::new(root.clone());
        let cached = |dir: &std::path::Path| Cache::new(Some(dir), None, None, None).unwrap();
        let login = Credentials::with_password("user", "secret");
        for (account_type, kept) in [(None, Some(login.clone())), (Some("free"), None)] {
            store.clear();
            store.prepare().unwrap();
            let mut held = store.hold().unwrap();
            cached(&store.pending).save_credentials(&login);
            // What `log_in` does once Spotify took a new login.
            held.disarm();
            let decided = decide(&store, &mut held, account_type);
            assert_eq!(decided.is_err(), account_type.is_none());
            drop(held);
            assert_eq!(cached(&store.dir).credentials(), kept, "{account_type:?}");
        }
        std::fs::remove_dir_all(root).unwrap();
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

    #[test]
    fn a_late_account_type_keeps_the_login() {
        let root = crate::private::test_dir("product-info");
        let sessions = Sessions::new(
            SessionConfig {
                state_dir: root.clone(),
                device_name: DEFAULT_DEVICE_NAME.into(),
            },
            reqwest::Client::new(),
        );
        let store = &sessions.credentials;
        store.prepare().unwrap();
        let login = Credentials::with_password("user", "secret");
        Cache::new(Some(&store.dir), None, None, None)
            .unwrap()
            .save_credentials(&login);

        let mut slot = Slot::default();
        let connected = account_check(None).map(|refused| refused.unwrap_or(Connected::NoLogin));
        let result = sessions.drop_refused_login(install(&mut slot, connected));
        assert_eq!(result.err(), Some(Unavailable::Offline));
        assert!(!slot.not_premium);
        let cache = Cache::new(Some(&store.dir), None, None, None).unwrap();
        assert_eq!(cache.credentials(), Some(login));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_failed_connect_starts_the_retry_gap() {
        let mut slot = Slot::default();
        assert_eq!(
            install(&mut slot, Err(anyhow!("network down"))).err(),
            Some(Unavailable::Offline)
        );
        assert!(slot.last_failure.is_some());
        assert!(slot.current.is_none());
    }

    #[test]
    fn a_non_premium_account_is_remembered() {
        let mut slot = Slot::default();
        assert_eq!(
            install(&mut slot, Ok(Connected::NotPremium)).err(),
            Some(Unavailable::NotPremium)
        );
        assert!(slot.not_premium);
        assert_eq!(
            install(&mut slot, Ok(Connected::NoLogin)).err(),
            Some(Unavailable::NoLogin)
        );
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
    fn a_login_stays_off_disk_until_the_account_is_premium() {
        let root = crate::private::test_dir("login");
        let store = CredentialStore::new(root.clone());
        let (path, pending) = (&store.dir, &store.pending);
        let cached = |dir: &std::path::Path| Cache::new(Some(dir), None, None, None).unwrap();
        let login = Credentials::with_password("user", "secret");
        cached(path).save_credentials(&login);
        cached(pending).save_credentials(&Credentials::with_password("stale", "old"));

        let mut held = store.hold().unwrap();
        assert_eq!(cached(path).credentials(), None);
        assert_eq!(cached(pending).credentials(), Some(login.clone()));
        held.disarm();
        drop(held);
        assert_eq!(cached(path).credentials(), None);

        store.keep().unwrap();
        assert_eq!(cached(path).credentials(), Some(login.clone()));
        let mode = std::fs::metadata(path.join(CREDENTIALS))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);

        drop(store.hold().unwrap());
        assert_eq!(cached(path).credentials(), Some(login));

        cached(pending).save_credentials(&Credentials::with_password("stale", "old"));
        store.clear();
        assert_eq!(cached(path).credentials(), None);
        assert_eq!(cached(pending).credentials(), None);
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
}
