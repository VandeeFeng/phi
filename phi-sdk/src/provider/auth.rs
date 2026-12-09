use std::fs::{File, FileTimes, Metadata, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use anyhow::Context;

use rig::completion::{CompletionRequest, CompletionResponse};
use rig::error::ProviderError as CompletionError;
use rig::providers::chatgpt;
use rig::providers::chatgpt::auth::{
    AuthSource, Authenticator, DeviceCodeHandler, MemoryTokenStore, SignInMethod, SignInPrompt,
    TokenStore,
};
use rig::streaming::CompletionStream;

use super::LoginPrompt;
use super::generation::GenerationModel;
use serde::{Deserialize, Serialize};

const LEASE_SECONDS: i64 = 30 * 24 * 60 * 60;
const STATE_VERSION: u32 = 1;
const LOCK_RETRY_INTERVAL: Duration = Duration::from_millis(10);
const LOCK_WAIT_TIMEOUT: Duration = Duration::from_secs(30);
const LOCK_STALE_AFTER: Duration = Duration::from_secs(30);
const LOCK_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(15);
const LOCK_HEARTBEAT_RETRY: Duration = Duration::from_secs(1);
const SIGN_IN_REQUIRED: &str =
    "Phi OAuth authorization required; sign in explicitly on this machine";

type Clock = Arc<dyn Fn() -> i64 + Send + Sync>;

#[derive(Clone, Serialize, Deserialize)]
struct Lease {
    issued_at: i64,
    deadline: i64,
    last_checked_at: i64,
}

impl Lease {
    fn new(now: i64) -> anyhow::Result<Self> {
        anyhow::ensure!(now >= 0, "invalid authorization clock");
        let deadline = now
            .checked_add(LEASE_SECONDS)
            .ok_or_else(|| anyhow::anyhow!("invalid authorization clock"))?;
        Ok(Self {
            issued_at: now,
            deadline,
            last_checked_at: now,
        })
    }

    fn validate(&self, now: i64) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.issued_at >= 0
                && self.issued_at.checked_add(LEASE_SECONDS) == Some(self.deadline)
                && self.last_checked_at >= self.issued_at
                && self.last_checked_at < self.deadline,
            "invalid Phi OAuth lease; {SIGN_IN_REQUIRED}"
        );
        anyhow::ensure!(
            now >= self.last_checked_at,
            "authorization clock moved backwards; restore the clock or sign in locally"
        );
        anyhow::ensure!(
            now < self.deadline,
            "Phi OAuth authorization expired; {SIGN_IN_REQUIRED}"
        );
        Ok(())
    }
}

#[derive(Serialize, Deserialize)]
struct AuthState {
    version: u32,
    lease: Lease,
    credentials: serde_json::Value,
}

impl AuthState {
    fn check(&mut self, now: i64) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.version == STATE_VERSION,
            "unsupported Phi OAuth state; {SIGN_IN_REQUIRED}"
        );
        self.lease.validate(now)?;
        validate_credentials(&self.credentials)?;
        self.lease.last_checked_at = now;
        Ok(())
    }
}

fn validate_credentials(credentials: &serde_json::Value) -> anyhow::Result<()> {
    anyhow::ensure!(
        credentials
            .get("access_token")
            .and_then(|value| value.as_str())
            .is_some_and(|token| !token.is_empty()),
        "invalid OAuth credentials; {SIGN_IN_REQUIRED}"
    );
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
struct LockStamp {
    modified: SystemTime,
    #[cfg(unix)]
    identity: (u64, u64),
}

impl LockStamp {
    fn read(path: &Path) -> io::Result<Self> {
        Self::from_metadata(std::fs::symlink_metadata(path)?)
    }

    fn from_metadata(metadata: Metadata) -> io::Result<Self> {
        if !metadata.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "OAuth lock is not a directory",
            ));
        }
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        Ok(Self {
            modified: metadata.modified()?,
            #[cfg(unix)]
            identity: (metadata.dev(), metadata.ino()),
        })
    }

    fn is_stale(&self) -> bool {
        self.modified
            .elapsed()
            .is_ok_and(|age| age > LOCK_STALE_AFTER)
    }

    fn check(&self, path: &Path) -> io::Result<()> {
        if *self == Self::read(path)? {
            Ok(())
        } else {
            Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "OAuth lock ownership changed",
            ))
        }
    }
}

#[derive(Debug)]
struct AuthLock {
    path: PathBuf,
    stamp: Arc<Mutex<Option<LockStamp>>>,
    heartbeat: tokio::task::JoinHandle<()>,
}

impl AuthLock {
    async fn acquire(path: PathBuf, timeout: Duration) -> anyhow::Result<Self> {
        let wait = async {
            loop {
                if let Some(lock) = Self::try_acquire(&path)? {
                    return Ok(lock);
                }
                tokio::time::sleep(LOCK_RETRY_INTERVAL).await;
            }
        };
        tokio::time::timeout(timeout, wait)
            .await
            .with_context(|| format!("OAuth lock wait timed out at {}", path.display()))?
    }

    fn try_acquire(path: &Path) -> io::Result<Option<Self>> {
        match private_directory(path) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                let stale = match LockStamp::read(path) {
                    Ok(stamp) if stamp.is_stale() => stamp,
                    Ok(_) => return Ok(None),
                    Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
                    Err(error) => return Err(error),
                };
                return match stale.check(path).and_then(|()| std::fs::remove_dir(path)) {
                    Ok(()) => Ok(None),
                    Err(error)
                        if matches!(
                            error.kind(),
                            io::ErrorKind::NotFound | io::ErrorKind::InvalidData
                        ) =>
                    {
                        Ok(None)
                    }
                    Err(error) => Err(error),
                };
            }
            Err(error) => return Err(error),
        }
        let directory = File::open(path)?;
        let stamp = LockStamp::from_metadata(directory.metadata()?)?;
        stamp.check(path)?;
        let stamp = Arc::new(Mutex::new(Some(stamp)));
        let heartbeat = tokio::spawn(Self::heartbeat(path.to_owned(), directory, stamp.clone()));
        Ok(Some(Self {
            path: path.to_owned(),
            stamp,
            heartbeat,
        }))
    }

    async fn heartbeat(path: PathBuf, directory: File, stamp: Arc<Mutex<Option<LockStamp>>>) {
        let mut last_update = tokio::time::Instant::now();
        let mut delay = LOCK_HEARTBEAT_INTERVAL;
        loop {
            tokio::time::sleep_until(last_update + delay).await;
            let mut stamp = stamp
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(current) = stamp.as_mut() else { break };
            let refreshed = current.check(&path).and_then(|()| {
                // Touch the held directory, never a successor at the same path.
                directory.set_times(FileTimes::new().set_modified(SystemTime::now()))?;
                LockStamp::from_metadata(directory.metadata()?)
            });
            match refreshed {
                Ok(updated) => {
                    *current = updated;
                    last_update = tokio::time::Instant::now();
                    delay = LOCK_HEARTBEAT_INTERVAL;
                }
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::InvalidData
                    ) || last_update.elapsed() >= LOCK_STALE_AFTER =>
                {
                    tracing::warn!(%error, path = %path.display(), "OAuth lock compromised");
                    *stamp = None;
                    break;
                }
                Err(_) => delay += LOCK_HEARTBEAT_RETRY,
            }
        }
    }

    fn while_owned(&self, action: impl FnOnce() -> io::Result<()>) -> io::Result<()> {
        let stamp = self
            .stamp
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let current = stamp
            .as_ref()
            .filter(|stamp| !stamp.is_stale())
            .ok_or_else(|| io::Error::other("OAuth lock compromised or stale"))?;
        current.check(&self.path)?;
        action()
    }
}

impl Drop for AuthLock {
    fn drop(&mut self) {
        self.heartbeat.abort();
        let _ = self.while_owned(|| {
            std::fs::remove_dir(&self.path).inspect_err(|error| {
                tracing::warn!(%error, path = %self.path.display(), "failed to remove OAuth lock directory");
            })
        });
    }
}

#[derive(Clone)]
pub(super) struct AuthStore {
    path: PathBuf,
    clock: Clock,
}

impl AuthStore {
    pub(super) fn new(path: PathBuf) -> Self {
        Self {
            path,
            clock: Arc::new(|| chrono::Utc::now().timestamp()),
        }
    }

    fn lock_path(&self) -> PathBuf {
        let mut path = self.path.as_os_str().to_os_string();
        path.push(".lock");
        path.into()
    }

    async fn lock(&self) -> anyhow::Result<AuthLock> {
        AuthLock::acquire(self.lock_path(), LOCK_WAIT_TIMEOUT).await
    }

    fn load(&self) -> anyhow::Result<AuthState> {
        ensure_regular_file(&self.path)?;
        let bytes = std::fs::read(&self.path).map_err(|_| anyhow::anyhow!(SIGN_IN_REQUIRED))?;
        serde_json::from_slice(&bytes)
            .map_err(|_| anyhow::anyhow!("legacy or malformed Phi OAuth state; {SIGN_IN_REQUIRED}"))
    }

    fn publish(&self, lock: &AuthLock, state: &AuthState) -> anyhow::Result<()> {
        let parent = File::open(
            self.path
                .parent()
                .ok_or_else(|| anyhow::anyhow!("auth path has no parent"))?,
        )?;
        parent.sync_all()?;
        let candidate = Candidate::new(&self.path)?;
        let mut file = private_file(&candidate.path)?;
        serde_json::to_writer(&mut file, state)?;
        file.sync_all()?;
        lock.while_owned(|| std::fs::rename(&candidate.path, &self.path))
            .context("failed to commit OAuth state under lock")?;
        // Rename is the commit point; a durability warning cannot report a failed login.
        if let Err(error) = parent.sync_all() {
            tracing::warn!(%error, "OAuth state committed but directory synchronization failed");
        }
        Ok(())
    }

    async fn maintain<F, Fut>(&self, login: bool, operation: F) -> anyhow::Result<serde_json::Value>
    where
        F: FnOnce(Arc<MemoryTokenStore>) -> Fut,
        Fut: std::future::Future<Output = anyhow::Result<()>>,
    {
        let lock = self.lock().await?;
        let mut state = self.prepare(&lock, login)?;
        // Rig only mutates this transaction's memory; Phi alone publishes the lease and tokens.
        let candidate = Arc::new(MemoryTokenStore::default());
        if let Some(state) = &state {
            candidate
                .save(
                    chatgpt::PROVIDER_NAME,
                    &serde_json::to_string(&state.credentials)?,
                )
                .await
                .map_err(anyhow::Error::from_boxed)?;
        }
        operation(candidate.clone()).await?;
        let record = candidate
            .load(chatgpt::PROVIDER_NAME)
            .await
            .map_err(anyhow::Error::from_boxed)?
            .ok_or_else(|| anyhow::anyhow!("missing OAuth candidate credentials"))?;
        let credentials = serde_json::from_str(&record)
            .map_err(|_| anyhow::anyhow!("invalid OAuth candidate credentials"))?;
        validate_credentials(&credentials).map_err(AuthorizationError)?;
        let state = self.finish(&mut state, credentials)?;
        self.publish(&lock, &state)?;
        Ok(state.credentials)
    }

    fn prepare(&self, lock: &AuthLock, login: bool) -> anyhow::Result<Option<AuthState>> {
        if login {
            return Ok(None);
        }
        let mut state = self.load().map_err(AuthorizationError)?;
        state.check((self.clock)()).map_err(AuthorizationError)?;
        self.publish(lock, &state)?;
        Ok(Some(state))
    }

    fn finish(
        &self,
        state: &mut Option<AuthState>,
        credentials: serde_json::Value,
    ) -> anyhow::Result<AuthState> {
        let now = (self.clock)();
        let lease = match state {
            Some(state) => {
                state.check(now).map_err(AuthorizationError)?;
                state.lease.clone()
            }
            None => Lease::new(now)?,
        };
        Ok(AuthState {
            version: STATE_VERSION,
            lease,
            credentials,
        })
    }

    async fn credentials(&self) -> anyhow::Result<serde_json::Value> {
        self.maintain(false, |store| async move {
            Authenticator::new(
                AuthSource::OAuth,
                store,
                DeviceCodeHandler::default(),
                false,
            )
            .auth_context(&rig::http_client::ReqwestClient::default())
            .await?;
            Ok(())
        })
        .await
    }

    pub(super) async fn login<F>(&self, method: SignInMethod, on_prompt: F) -> anyhow::Result<()>
    where
        F: Fn(LoginPrompt) + Send + Sync + 'static,
    {
        self.login_with_transport(
            method,
            on_prompt,
            rig::http_client::ReqwestClient::default(),
        )
        .await
    }

    async fn login_with_transport<F, H>(
        &self,
        method: SignInMethod,
        on_prompt: F,
        http: H,
    ) -> anyhow::Result<()>
    where
        F: Fn(LoginPrompt) + Send + Sync + 'static,
        H: rig::http_client::HttpClientExt + 'static,
    {
        let on_prompt = Arc::new(on_prompt);
        self.maintain(true, |store| async move {
            let device_prompt = on_prompt.clone();
            let handler = DeviceCodeHandler::new(move |prompt| {
                device_prompt(LoginPrompt::DeviceCode {
                    url: prompt.verification_uri,
                    code: prompt.user_code,
                });
            });
            Authenticator::new(AuthSource::OAuth, store, handler, true)
                .sign_in(&http, method, move |prompt| {
                    on_prompt(match prompt {
                        SignInPrompt::Browser(page) => LoginPrompt::Browser {
                            url: page.authorize_url,
                            launched: page.browser_launched,
                        },
                        SignInPrompt::BrowserUnavailable(reason) => {
                            LoginPrompt::BrowserUnavailable { reason }
                        }
                    });
                })
                .await?;
            Ok(())
        })
        .await?;
        Ok(())
    }
}

fn ensure_regular_file(path: &Path) -> anyhow::Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) => anyhow::ensure!(
            metadata.file_type().is_file(),
            "auth state must be a regular file"
        ),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

fn private_file(path: &Path) -> anyhow::Result<File> {
    ensure_regular_file(path)?;
    let mut options = OpenOptions::new();
    options.read(true).write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    Ok(options.open(path)?)
}

fn private_directory(path: &Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path)
}

struct Candidate {
    directory: PathBuf,
    path: PathBuf,
}

impl Candidate {
    fn new(destination: &Path) -> anyhow::Result<Self> {
        let parent = destination
            .parent()
            .ok_or_else(|| anyhow::anyhow!("auth path has no parent"))?;
        let directory = parent.join(format!(".oauth-{}", uuid::Uuid::new_v4()));
        private_directory(&directory)?;
        Ok(Self {
            path: directory.join("auth.json"),
            directory,
        })
    }
}

impl Drop for Candidate {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}

#[derive(Clone)]
pub(super) struct ChatGPTClient {
    store: AuthStore,
    http_retries: u32,
}

impl ChatGPTClient {
    pub(super) fn new(path: PathBuf, http_retries: u32) -> Self {
        Self {
            store: AuthStore::new(path),
            http_retries,
        }
    }

    pub(super) fn completion_model(&self, model: impl Into<String>) -> ChatGPTModel {
        ChatGPTModel {
            store: self.store.clone(),
            model: model.into(),
            transport: super::transport::ProviderTransport::codex()
                .with_http_retries(self.http_retries),
            #[cfg(test)]
            base_url: None,
        }
    }
}

#[derive(Clone)]
pub(crate) struct ChatGPTModel {
    store: AuthStore,
    model: String,
    transport: super::transport::ProviderTransport,
    #[cfg(test)]
    base_url: Option<String>,
}

impl ChatGPTModel {
    async fn authorized_model(
        &self,
    ) -> Result<rig::driver::DynModel<rig::operation::Completion>, CompletionError> {
        use rig::providers::openai::{OpenAIConfig, wire::CallerIdentity};

        let credentials = self.store.credentials().await.map_err(auth_error)?;
        let token = credentials["access_token"].as_str().unwrap().to_owned();
        // Authentication has settled under the store lock; requests cannot refresh again.
        let mut config = OpenAIConfig::with_key(&chatgpt::DIALECT, token);
        config.account_id = credentials
            .get("account_id")
            .and_then(|value| value.as_str())
            .map(ToOwned::to_owned);
        config.identity = Some(CallerIdentity {
            originator: "phi".into(),
            user_agent: format!("phi/{}", env!("CARGO_PKG_VERSION")),
        });
        #[cfg(test)]
        if let Some(base_url) = &self.base_url {
            config = config.with_base_url(base_url);
        }
        Ok(config
            .connect(self.transport.clone())
            .responses(self.model.clone())
            .erase())
    }
}

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
struct AuthorizationError(#[source] anyhow::Error);

fn auth_error(error: impl Into<anyhow::Error>) -> CompletionError {
    match error.into().downcast::<AuthorizationError>() {
        Ok(error) => CompletionError::request(error),
        Err(error) => CompletionError::Provider(error.to_string()),
    }
}

pub(crate) fn is_authorization_error(error: &CompletionError) -> bool {
    matches!(error, CompletionError::Request(source) if source.is::<AuthorizationError>())
}

impl GenerationModel for ChatGPTModel {
    async fn completion(
        &self,
        request: CompletionRequest,
    ) -> Result<CompletionResponse, CompletionError> {
        self.authorized_model().await?.call(request).await
    }

    async fn stream(
        &self,
        request: CompletionRequest,
    ) -> Result<CompletionStream, CompletionError> {
        self.authorized_model().await?.stream(request)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lease() -> Lease {
        Lease {
            issued_at: 1_000,
            deadline: 1_000 + LEASE_SECONDS,
            last_checked_at: 1_100,
        }
    }

    #[test]
    fn lease_enforces_exact_deadline_and_clock_rollback() {
        let lease = lease();
        assert!(lease.validate(lease.deadline - 1).is_ok());
        assert!(lease.validate(lease.deadline).is_err());
        assert!(lease.validate(lease.deadline + 1).is_err());
        assert!(lease.validate(lease.last_checked_at - 1).is_err());
        assert!(lease.validate(lease.last_checked_at).is_ok());
    }

    struct Fixture {
        directory: PathBuf,
        store: AuthStore,
        now: Arc<std::sync::atomic::AtomicI64>,
    }

    impl Fixture {
        fn new() -> Self {
            let directory =
                std::env::temp_dir().join(format!("phi-oauth-test-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir(&directory).unwrap();
            let now = Arc::new(std::sync::atomic::AtomicI64::new(1_100));
            let clock = now.clone();
            let store = AuthStore {
                path: directory.join("codex.json"),
                clock: Arc::new(move || clock.load(std::sync::atomic::Ordering::SeqCst)),
            };
            Self {
                directory,
                store,
                now,
            }
        }

        fn set_time(&self, now: i64) {
            self.now.store(now, std::sync::atomic::Ordering::SeqCst);
        }

        fn seed(&self) {
            let lock = AuthLock::try_acquire(&self.store.lock_path())
                .unwrap()
                .unwrap();
            self.store
                .publish(
                    &lock,
                    &AuthState {
                        version: STATE_VERSION,
                        lease: lease(),
                        credentials: credentials("original"),
                    },
                )
                .unwrap();
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.directory);
        }
    }

    fn credentials(token: &str) -> serde_json::Value {
        serde_json::json!({ "access_token": token, "refresh_token": "refresh", "expires_at": 9_999_999_999_i64, "account_id": "account" })
    }

    async fn write_credentials(store: Arc<MemoryTokenStore>, token: &str) -> anyhow::Result<()> {
        store
            .save(
                chatgpt::PROVIDER_NAME,
                &serde_json::to_string(&credentials(token))?,
            )
            .await
            .map_err(anyhow::Error::from_boxed)
    }

    #[tokio::test]
    async fn login_uses_fresh_candidate_and_failed_login_preserves_state() {
        let fixture = Fixture::new();
        fixture.seed();
        let original = std::fs::read(&fixture.store.path).unwrap();
        let failed = fixture
            .store
            .maintain(true, |path| async move {
                assert!(path.load(chatgpt::PROVIDER_NAME).await.unwrap().is_none());
                write_credentials(path, "failed").await?;
                anyhow::bail!("failed login")
            })
            .await;
        assert!(failed.is_err());
        assert_eq!(std::fs::read(&fixture.store.path).unwrap(), original);
        assert_eq!(std::fs::read_dir(&fixture.directory).unwrap().count(), 1);
        fixture.set_time(2_000);
        fixture
            .store
            .maintain(true, |path| async move {
                assert!(path.load(chatgpt::PROVIDER_NAME).await.unwrap().is_none());
                write_credentials(path, "new-login").await
            })
            .await
            .unwrap();
        let state = fixture.store.load().unwrap();
        assert_eq!(state.lease.issued_at, 2_000);
        assert_eq!(state.lease.deadline, 2_000 + LEASE_SECONDS);
        assert_eq!(state.credentials["access_token"], "new-login");
        assert_eq!(std::fs::read_dir(&fixture.directory).unwrap().count(), 1);
    }

    #[tokio::test]
    async fn refresh_preserves_lease_across_reconstruction_and_clock_rollback() {
        let fixture = Fixture::new();
        fixture.seed();
        fixture.set_time(2_000);
        fixture
            .store
            .maintain(false, |path| write_credentials(path, "refreshed"))
            .await
            .unwrap();
        let state = fixture.store.load().unwrap();
        assert_eq!(state.lease.issued_at, lease().issued_at);
        assert_eq!(state.lease.deadline, lease().deadline);
        assert_eq!(state.lease.last_checked_at, 2_000);
        let reconstructed = AuthStore {
            path: fixture.store.path.clone(),
            clock: fixture.store.clock.clone(),
        };
        fixture.set_time(1_999);
        assert!(
            reconstructed
                .credentials()
                .await
                .unwrap_err()
                .to_string()
                .contains("backwards")
        );
        fixture.set_time(2_000);
        assert_eq!(
            reconstructed.credentials().await.unwrap()["access_token"],
            "refreshed"
        );
    }

    #[tokio::test]
    async fn legacy_missing_malformed_and_expired_state_never_reaches_rig() {
        let fixture = Fixture::new();
        for contents in [
            None,
            Some("{}"),
            Some("broken"),
            Some(r#"{"access_token":"legacy"}"#),
        ] {
            if let Some(contents) = contents {
                std::fs::write(&fixture.store.path, contents).unwrap();
            }
            let error = fixture
                .store
                .maintain(false, |_| async {
                    panic!("unauthorized credentials reached Rig")
                })
                .await
                .unwrap_err();
            assert!(
                error.to_string().contains("authorization")
                    || error.to_string().contains("OAuth state")
            );
        }
        fixture.seed();
        fixture.set_time(lease().deadline);
        assert!(
            fixture
                .store
                .maintain(false, |_| async { panic!("expired lease reached Rig") })
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn revocation_and_expiry_during_refresh_cannot_publish_or_renew() {
        let fixture = Fixture::new();
        fixture.seed();
        fixture.set_time(2_000);
        assert!(
            fixture
                .store
                .maintain(false, |_| async { anyhow::bail!("invalid_grant") })
                .await
                .is_err()
        );
        assert_eq!(
            fixture.store.load().unwrap().lease.deadline,
            lease().deadline
        );
        assert_eq!(
            fixture.store.load().unwrap().credentials["access_token"],
            "original"
        );
        let clock = fixture.now.clone();
        assert!(
            fixture
                .store
                .maintain(false, |path| async move {
                    write_credentials(path, "too-late").await?;
                    clock.store(lease().deadline, std::sync::atomic::Ordering::SeqCst);
                    Ok(())
                })
                .await
                .is_err()
        );
        assert_eq!(
            fixture.store.load().unwrap().credentials["access_token"],
            "original"
        );
    }

    #[tokio::test]
    async fn rig_maintenance_does_not_fall_back_to_device_login() {
        let fixture = Fixture::new();
        fixture.seed();
        let mut state = fixture.store.load().unwrap();
        state.credentials = serde_json::json!({"access_token": "expired", "expires_at": 1});
        {
            let lock = fixture.store.lock().await.unwrap();
            fixture.store.publish(&lock, &state).unwrap();
        }
        let error = fixture.store.credentials().await.unwrap_err().to_string();
        assert!(error.contains("sign-in required"), "{error}");
        assert_eq!(
            fixture.store.load().unwrap().lease.deadline,
            lease().deadline
        );
    }

    #[tokio::test]
    async fn all_model_request_paths_check_the_live_lease() {
        let fixture = Fixture::new();
        fixture.seed();
        let client = ChatGPTClient {
            store: fixture.store.clone(),
            http_retries: 0,
        };
        let model = client.completion_model("test");
        let request = CompletionRequest::new("test");
        let completion =
            crate::provider::generation::PreparedGeneration::new(model.clone(), request.clone())
                .unwrap();
        let stream =
            crate::provider::generation::PreparedGeneration::new(model.clone(), request.clone())
                .unwrap();
        fixture.set_time(lease().deadline);
        let scope = crate::provider::transport::ResponseScope::new(1);
        scope
            .run(async {
                let completion_error = completion.complete().await.unwrap_err();
                let stream_error = stream
                    .start_with_cache_fallback(None, || unreachable!())
                    .await
                    .err()
                    .unwrap();
                for error in [completion_error, stream_error] {
                    assert!(error.to_string().contains("expired"));
                    assert!(is_authorization_error(&error));
                    assert_eq!(
                        crate::provider::error_facts(&error).kind,
                        crate::provider::ProviderErrorKind::Authentication
                    );
                    assert!(std::error::Error::source(&error).is_some());
                    assert_eq!(error.provider_response_status(), None);
                }
                fixture.set_time(lease().last_checked_at - 1);
                let error = model.stream(request).await.err().unwrap();
                assert!(is_authorization_error(&error));
                assert_eq!(error.provider_response_status(), None);
            })
            .await;
        assert_eq!(scope.exceeded_status(), None);
    }

    #[tokio::test]
    async fn codex_responses_sends_explicit_agent_strict_false() {
        use crate::agent::{custom::AgentCatalog, tools::AgentTool};
        use futures::StreamExt;
        use rig::{completion::ToolDefinition, tool::Tool};
        use serde_json::{Value, json};
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

        let fixture = Fixture::new();
        fixture.seed();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = ChatGPTClient {
            store: fixture.store.clone(),
            http_retries: 0,
        };
        let mut model = client.completion_model("test-codex");
        model.transport = super::super::transport::ProviderTransport::default();
        model.base_url = Some(format!(
            "http://{}/backend-api/codex",
            listener.local_addr().unwrap()
        ));

        let agent = AgentTool::new(
            tokio::sync::mpsc::unbounded_channel().0,
            &AgentCatalog::new(Vec::new()),
            None,
        );
        let parameters = agent.parameters();
        let request = CompletionRequest::new("Inspect.").tools(vec![
            ToolDefinition {
                name: rig::message::ToolName::new(AgentTool::NAME).unwrap(),
                description: agent.description(),
                parameters: parameters.clone(),
                annotations: Default::default(),
            },
            ToolDefinition {
                name: rig::message::ToolName::new("Task").unwrap(),
                description: "Track work".into(),
                parameters: json!({"type": "object", "properties": {}}),
                annotations: Default::default(),
            },
        ]);

        for streaming in [false, true] {
            let capture = async {
                let (stream, _) = listener.accept().await.unwrap();
                let mut stream = BufReader::new(stream);
                let mut line = String::new();
                stream.read_line(&mut line).await.unwrap();
                assert_eq!(line, "POST /backend-api/codex/responses HTTP/1.1\r\n");
                let mut headers = std::collections::HashMap::new();
                loop {
                    line.clear();
                    assert_ne!(stream.read_line(&mut line).await.unwrap(), 0);
                    if line == "\r\n" {
                        break;
                    }
                    let (name, value) = line.split_once(':').unwrap();
                    headers.insert(name.to_ascii_lowercase(), value.trim().to_owned());
                }
                assert_eq!(headers["authorization"], "Bearer original");
                assert_eq!(headers["chatgpt-account-id"], "account");
                let mut body = vec![0; headers["content-length"].parse().unwrap()];
                stream.read_exact(&mut body).await.unwrap();
                stream
                    .get_mut()
                    .write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    .await
                    .unwrap();
                serde_json::from_slice::<Value>(&body).unwrap()
            };
            let run = async {
                if streaming {
                    // Rig opens the HTTP connection only when the stream is polled.
                    model
                        .stream(request.clone())
                        .await
                        .unwrap()
                        .next()
                        .await
                        .unwrap()
                        .err()
                        .unwrap()
                } else {
                    model.completion(request.clone()).await.unwrap_err()
                }
            };
            let (error, wire) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
                tokio::join!(run, capture)
            })
            .await
            .expect("Codex request did not finish against the local mock");
            assert_eq!(
                error.provider_response_status().map(|s| s.as_u16()),
                Some(400)
            );
            assert_eq!(wire["model"], "test-codex");
            let tools = wire["tools"].as_array().unwrap();
            let tool = |name: &str| tools.iter().find(|tool| tool["name"] == name).unwrap();
            let agent = tool("Agent");
            assert_eq!(agent.get("strict"), Some(&json!(false)));
            assert_eq!(agent["parameters"], parameters);
            assert_eq!(tool("Task").get("strict"), Some(&json!(false)));
        }
    }

    #[derive(Clone, Default)]
    struct LoginTransport(Arc<std::sync::Mutex<Vec<rig::http_client::Request<bytes::Bytes>>>>);

    impl rig::http_client::HttpClientExt for LoginTransport {
        fn send<T, U>(
            &self,
            request: rig::http_client::Request<T>,
        ) -> impl Future<
            Output = rig::http_client::Result<
                rig::http_client::Response<rig::http_client::LazyBody<U>>,
            >,
        > + Send
        + 'static
        where
            T: Into<bytes::Bytes> + Send,
            U: From<bytes::Bytes> + Send + 'static,
        {
            let request = request.map(Into::into);
            let response = match request.uri().path() {
                "/api/accounts/deviceauth/usercode" => serde_json::json!({
                    "device_auth_id": "device", "user_code": "TEST-CODE", "interval": 1
                }),
                "/api/accounts/deviceauth/token" => serde_json::json!({
                    "authorization_code": "device-code", "code_verifier": "device-verifier"
                }),
                "/oauth/token" => serde_json::json!({
                    "access_token": "signed-in", "refresh_token": "refresh"
                }),
                other => panic!("unexpected authentication endpoint: {other}"),
            };
            self.0.lock().unwrap().push(request);
            async move {
                let bytes = bytes::Bytes::from(serde_json::to_vec(&response).unwrap());
                let body: rig::http_client::LazyBody<U> =
                    Box::pin(async move { Ok(U::from(bytes)) });
                Ok(rig::http_client::Response::new(body))
            }
        }

        fn send_multipart<U>(
            &self,
            _request: rig::http_client::Request<rig::http_client::MultipartForm>,
        ) -> impl Future<
            Output = rig::http_client::Result<
                rig::http_client::Response<rig::http_client::LazyBody<U>>,
            >,
        > + Send
        + 'static
        where
            U: From<bytes::Bytes> + Send + 'static,
        {
            async { panic!("authentication must not use multipart") }
        }

        fn send_streaming<T>(
            &self,
            _request: rig::http_client::Request<T>,
        ) -> impl Future<Output = rig::http_client::Result<rig::http_client::StreamingResponse>> + Send
        where
            T: Into<bytes::Bytes> + Send,
        {
            async { panic!("authentication must not use a streaming response") }
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn browser_login_commits_only_success_and_falls_back_on_occupied_ports() {
        use base64::Engine;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        const CHILD_FLAG: &str = "PHI_TEST_BROWSER_LOGIN";
        if std::env::var_os(CHILD_FLAG).is_none() {
            let output = tokio::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "provider::auth::tests::browser_login_commits_only_success_and_falls_back_on_occupied_ports", "--nocapture"])
                .env(CHILD_FLAG, "1")
                .env("PATH", "/nonexistent-phi-browser-test")
                .output()
                .await
                .unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }

        let first_port = std::net::TcpListener::bind("127.0.0.1:1455").unwrap();
        let available = std::net::TcpListener::bind("127.0.0.1:1457").unwrap();
        drop(available);
        let fixture = Fixture::new();
        fixture.seed();
        fixture.set_time(2_000);
        let transport = LoginTransport::default();

        for outcome in ["denied", "cancelled", "success"] {
            let original = std::fs::read(&fixture.store.path).unwrap();
            let store = fixture.store.clone();
            let http = transport.clone();
            let (sender, mut prompts) = tokio::sync::mpsc::unbounded_channel();
            let login = tokio::spawn(async move {
                store
                    .login_with_transport(
                        SignInMethod::Browser,
                        move |prompt| {
                            let _ = sender.send(prompt);
                        },
                        http,
                    )
                    .await
            });
            let LoginPrompt::Browser { url, launched } = prompts.recv().await.unwrap() else {
                panic!("browser authorization must be the default flow");
            };
            assert!(!launched, "test must not launch a real browser");
            let url = reqwest::Url::parse(&url).unwrap();
            let query = url
                .query_pairs()
                .into_owned()
                .collect::<std::collections::HashMap<_, _>>();
            assert_eq!(query["code_challenge_method"], "S256");
            assert!(!query["state"].is_empty());
            let expected_challenge = query["code_challenge"].clone();
            let mut callback = reqwest::Url::parse(&query["redirect_uri"]).unwrap();
            assert_eq!(callback.port(), Some(1457));
            if outcome == "cancelled" {
                login.abort();
                assert!(login.await.unwrap_err().is_cancelled());
            } else {
                let query = if outcome == "denied" {
                    format!("error=access_denied&state={}", query["state"])
                } else {
                    format!("code=browser-code&state={}", query["state"])
                };
                callback.set_query(Some(&query));
                let mut socket = tokio::net::TcpStream::connect("127.0.0.1:1457")
                    .await
                    .unwrap();
                socket
                    .write_all(
                        format!(
                            "GET {}?{} HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
                            callback.path(),
                            callback.query().unwrap()
                        )
                        .as_bytes(),
                    )
                    .await
                    .unwrap();
                let mut response = Vec::new();
                socket.read_to_end(&mut response).await.unwrap();
                let result = login.await.unwrap();
                if outcome == "denied" {
                    assert!(result.is_err());
                } else {
                    result.unwrap();
                    let requests = transport.0.lock().unwrap();
                    assert_eq!(requests.len(), 1);
                    let body = String::from_utf8(requests[0].body().to_vec()).unwrap();
                    let form = reqwest::Url::parse(&format!("http://localhost/?{body}")).unwrap();
                    let form = form
                        .query_pairs()
                        .into_owned()
                        .collect::<std::collections::HashMap<_, _>>();
                    assert_eq!(form["code"], "browser-code");
                    let challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(
                        <sha2::Sha256 as sha2::Digest>::digest(form["code_verifier"].as_bytes()),
                    );
                    assert_eq!(challenge, expected_challenge);
                }
            }
            tokio::time::timeout(std::time::Duration::from_secs(2), async {
                loop {
                    if let Ok(listener) = std::net::TcpListener::bind("127.0.0.1:1457") {
                        drop(listener);
                        break;
                    }
                    tokio::time::sleep(LOCK_RETRY_INTERVAL).await;
                }
            })
            .await
            .unwrap();
            assert!(!fixture.store.lock_path().exists());
            if outcome != "success" {
                assert_eq!(std::fs::read(&fixture.store.path).unwrap(), original);
                assert!(transport.0.lock().unwrap().is_empty());
            }
        }
        let state = fixture.store.load().unwrap();
        assert_eq!(state.credentials["access_token"], "signed-in");
        assert_eq!(state.lease.issued_at, 2_000);
        assert_eq!(state.lease.deadline, 2_000 + LEASE_SECONDS);

        let second_port = std::net::TcpListener::bind("127.0.0.1:1457").unwrap();
        let (sender, mut prompts) = tokio::sync::mpsc::unbounded_channel();
        fixture
            .store
            .login_with_transport(
                SignInMethod::Browser,
                move |prompt| {
                    let _ = sender.send(prompt);
                },
                transport,
            )
            .await
            .unwrap();
        assert!(matches!(
            prompts.recv().await,
            Some(LoginPrompt::BrowserUnavailable { .. })
        ));
        assert!(
            matches!(prompts.recv().await, Some(LoginPrompt::DeviceCode { code, .. }) if code == "TEST-CODE")
        );
        drop((first_port, second_port));
    }

    #[test]
    fn credential_io_failures_are_not_authorization_rejections() {
        let error = auth_error(std::io::Error::other("credential store unavailable"));
        assert!(!is_authorization_error(&error));
        assert_eq!(
            crate::provider::error_facts(&error).kind,
            crate::provider::ProviderErrorKind::Unknown
        );
        assert_eq!(error.provider_response_status(), None);
    }

    #[tokio::test]
    async fn independent_stores_serialize_refresh_and_new_login() {
        let fixture = Fixture::new();
        fixture.seed();
        let first = fixture.store.clone();
        let second = AuthStore {
            path: first.path.clone(),
            clock: first.clock.clone(),
        };
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let refresh = tokio::spawn(async move {
            first
                .maintain(false, |path| async move {
                    entered_tx.send(()).unwrap();
                    release_rx.await?;
                    write_credentials(path, "refreshed").await
                })
                .await
        });
        entered_rx.await.unwrap();
        let login = tokio::spawn(async move {
            second
                .maintain(true, |path| write_credentials(path, "new-login"))
                .await
        });
        assert_eq!(
            fixture.store.load().unwrap().credentials["access_token"],
            "original"
        );
        release_tx.send(()).unwrap();
        refresh.await.unwrap().unwrap();
        login.await.unwrap().unwrap();
        assert_eq!(
            fixture.store.load().unwrap().credentials["access_token"],
            "new-login"
        );
        assert!(std::fs::read_dir(&fixture.directory).unwrap().all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".oauth-")
        }));
    }

    #[tokio::test]
    async fn cancelled_authentication_discards_candidate_and_releases_lock() {
        let fixture = Fixture::new();
        fixture.seed();
        let original = std::fs::read(&fixture.store.path).unwrap();
        let store = fixture.store.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(async move {
            store
                .maintain(true, |path| async move {
                    write_credentials(path, "cancelled-login").await?;
                    tx.send(()).unwrap();
                    std::future::pending().await
                })
                .await
        });
        rx.await.unwrap();
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert_eq!(std::fs::read(&fixture.store.path).unwrap(), original);
        fixture.store.credentials().await.unwrap();
        assert_eq!(std::fs::read_dir(&fixture.directory).unwrap().count(), 1);
    }

    #[tokio::test]
    async fn auth_lock_serializes_processes_and_waiting_is_cancellable() {
        const CHILD_PATH: &str = "PHI_TEST_AUTH_LOCK_PATH";
        if let Some(path) = std::env::var_os(CHILD_PATH) {
            let path = PathBuf::from(path);
            let store = AuthStore::new(path.clone());
            assert_eq!(
                private_directory(&store.lock_path()).unwrap_err().kind(),
                std::io::ErrorKind::AlreadyExists
            );
            std::fs::write(path.with_extension("ready"), "ready").unwrap();
            let _lock = store.lock().await.unwrap();
            std::fs::write(path.with_extension("acquired"), "acquired").unwrap();
            return;
        }
        let fixture = Fixture::new();
        let lock = fixture.store.lock().await.unwrap();
        let mut child = tokio::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "provider::auth::tests::auth_lock_serializes_processes_and_waiting_is_cancellable",
                "--nocapture",
            ])
            .env(CHILD_PATH, &fixture.store.path)
            .kill_on_drop(true)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while !fixture.store.path.with_extension("ready").exists() {
                tokio::time::sleep(LOCK_RETRY_INTERVAL).await;
            }
        })
        .await
        .unwrap();
        assert!(!fixture.store.path.with_extension("acquired").exists());
        let store = fixture.store.clone();
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let waiting = tokio::spawn(async move {
            entered_tx.send(()).unwrap();
            store.lock().await
        });
        entered_rx.await.unwrap();
        waiting.abort();
        assert!(waiting.await.unwrap_err().is_cancelled());
        assert!(fixture.store.lock_path().is_dir());
        drop(lock);
        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(5), child.wait())
                .await
                .unwrap()
                .unwrap()
                .success()
        );
        assert!(fixture.store.path.with_extension("acquired").exists());
        assert!(!fixture.store.lock_path().exists());
    }

    #[tokio::test]
    async fn auth_lock_timeout_preserves_the_owner_and_allows_later_acquisition() {
        let fixture = Fixture::new();
        let path = fixture.store.lock_path();
        let owner = fixture.store.lock().await.unwrap();
        let error = AuthLock::acquire(path.clone(), std::time::Duration::from_millis(20))
            .await
            .err()
            .unwrap();
        assert!(error.to_string().contains("timed out"));
        assert!(path.is_dir());
        drop(owner);
        assert!(!path.exists());
        drop(fixture.store.lock().await.unwrap());
        assert!(!path.exists());
        private_directory(&path).unwrap();
        assert!(
            AuthLock::acquire(path.clone(), std::time::Duration::from_millis(20))
                .await
                .is_err()
        );
        assert!(path.is_dir());
    }

    #[tokio::test(start_paused = true)]
    async fn auth_lock_heartbeat_refreshes_mtime() {
        let fixture = Fixture::new();
        let path = fixture.store.lock_path();
        let lock = fixture.store.lock().await.unwrap();
        let initial_mtime = {
            let mut stamp = lock.stamp.lock().unwrap();
            let directory = File::open(&path).unwrap();
            let now = SystemTime::now();
            directory
                .set_times(FileTimes::new().set_modified(now - LOCK_HEARTBEAT_INTERVAL))
                .unwrap();
            let aged = LockStamp::read(&path).unwrap();
            let initial_mtime = aged.modified;
            *stamp = Some(aged);
            initial_mtime
        };
        tokio::task::yield_now().await;
        tokio::time::sleep(LOCK_HEARTBEAT_INTERVAL + Duration::from_secs(1)).await;
        assert!(LockStamp::read(&path).unwrap().modified > initial_mtime);
        drop(lock);
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn stale_auth_lock_is_reclaimed() {
        let fixture = Fixture::new();
        let path = fixture.store.lock_path();
        private_directory(&path).unwrap();
        age_lock(&path);
        let lock = fixture.store.lock().await.unwrap();
        assert!(path.is_dir());
        drop(lock);
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn displaced_auth_owner_cannot_publish_or_release_successor() {
        let fixture = Fixture::new();
        fixture.seed();
        let path = fixture.store.lock_path();
        let store = fixture.store.clone();
        let (entered, waiting) = tokio::sync::oneshot::channel();
        let (resume, paused) = tokio::sync::oneshot::channel();
        let login = tokio::spawn(async move {
            store
                .maintain(true, |candidate| async move {
                    write_credentials(candidate, "displaced-login").await?;
                    entered.send(()).unwrap();
                    paused.await.unwrap();
                    Ok(())
                })
                .await
        });
        waiting.await.unwrap();
        age_lock(&path);
        let successor = fixture.store.lock().await.unwrap();
        resume.send(()).unwrap();
        assert!(login.await.unwrap().is_err());
        assert_eq!(
            fixture.store.load().unwrap().credentials["access_token"],
            "original"
        );
        assert!(path.is_dir());
        drop(successor);
        assert!(!path.exists());
    }

    fn age_lock(path: &Path) {
        let old = SystemTime::now() - 2 * LOCK_STALE_AFTER;
        File::open(path)
            .unwrap()
            .set_times(FileTimes::new().set_modified(old))
            .unwrap();
    }

    #[test]
    fn malformed_lease_never_grants_authorization() {
        for invalid in [
            Lease {
                deadline: lease().deadline + 1,
                ..lease()
            },
            Lease {
                last_checked_at: 999,
                ..lease()
            },
            Lease {
                last_checked_at: lease().deadline,
                ..lease()
            },
        ] {
            assert!(invalid.validate(1_100).is_err());
        }
    }
}
