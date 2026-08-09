//! Shared app state: the data root, the stores it owns, and the live
//! session runtimes.
//!
//! Settings and profiles are cached behind a mutex because every command
//! touches them; sessions are not cached at all — their JSONL log is the
//! source of truth and re-reading it is what makes restart-resume correct.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use edge_core::keychain::{KeychainStore, SecretStore};
use edge_core::storage::grants::{self, GrantRecord};
use edge_core::storage::paths::DataRoot;
use edge_core::storage::profiles::{self, Profile};
use edge_core::storage::sessions::SessionStore;
use edge_core::storage::settings::{self, AppSettings, Appearance};
use tauri::{AppHandle, Runtime};
use tokio_util::sync::CancellationToken;

#[derive(Debug, thiserror::Error)]
pub enum AppError {
    #[error(transparent)]
    Storage(#[from] edge_core::storage::sessions::StorageError),
    #[error(transparent)]
    Runtime(#[from] edge_core::agent::runtime::RuntimeError),
    #[error("{0}")]
    Message(String),
}

/// Errors reach the frontend as plain strings; the UI decides how to word
/// them for the user.
impl serde::Serialize for AppError {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&self.to_string())
    }
}

pub type AppResult<T> = Result<T, AppError>;

/// Identifies one run so a finishing run can only release its own claim.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RunId(u64);

/// Runs currently in flight, by session id, tagged so a late finisher
/// cannot evict a newer run's handle.
type RunTable = Arc<Mutex<HashMap<String, (RunId, CancellationToken)>>>;

/// Proof that this run owns its session's slot in the run table. The claim
/// is released on drop, so no path out of a run — early return, `?`, panic
/// unwind — can leave the session stuck reporting "already working".
pub struct RunGuard {
    session_id: String,
    id: RunId,
    table: RunTable,
}

impl Drop for RunGuard {
    fn drop(&mut self) {
        if let Ok(mut table) = self.table.lock()
            && table.get(&self.session_id).map(|(id, _)| *id) == Some(self.id)
        {
            table.remove(&self.session_id);
        }
    }
}

pub struct AppState {
    pub root: DataRoot,
    pub sessions: SessionStore,
    pub secrets: Arc<dyn SecretStore>,
    settings: Mutex<AppSettings>,
    profiles: Mutex<Vec<Profile>>,
    grants: Mutex<Vec<GrantRecord>>,
    running: RunTable,
    next_run_id: AtomicU64,
}

impl AppState {
    pub fn bootstrap<R: Runtime>(_app: &AppHandle<R>) -> Result<Self, Box<dyn std::error::Error>> {
        let root = DataRoot::resolve()?;
        std::fs::create_dir_all(root.sessions_dir())?;
        std::fs::create_dir_all(root.tmp_dir())?;

        let settings = settings::load(&root)?;
        let profiles = profiles::load_or_init(&root)?;
        let grants = grants::load(&root)?;

        Ok(Self {
            sessions: SessionStore::new(root.clone()),
            secrets: Arc::new(KeychainStore),
            settings: Mutex::new(settings),
            profiles: Mutex::new(profiles),
            grants: Mutex::new(grants),
            running: Arc::new(Mutex::new(HashMap::new())),
            next_run_id: AtomicU64::new(1),
            root,
        })
    }

    pub fn settings(&self) -> AppResult<AppSettings> {
        Ok(self
            .settings
            .lock()
            .map_err(|_| AppError::Message("settings lock poisoned".into()))?
            .clone())
    }

    pub fn appearance(&self) -> AppResult<Appearance> {
        Ok(self
            .settings
            .lock()
            .map_err(|_| AppError::Message("settings lock poisoned".into()))?
            .appearance)
    }

    /// Mutate settings and persist in one step. The change is applied to a
    /// copy and only committed to the cache once the write succeeds, so a
    /// failed save leaves memory and disk agreeing rather than diverging.
    pub fn update_settings<F, T>(&self, f: F) -> AppResult<T>
    where
        F: FnOnce(&mut AppSettings) -> T,
    {
        let mut guard = self
            .settings
            .lock()
            .map_err(|_| AppError::Message("settings lock poisoned".into()))?;
        let mut candidate = guard.clone();
        let out = f(&mut candidate);
        settings::save(&self.root, &candidate)?;
        *guard = candidate;
        Ok(out)
    }

    pub fn profiles(&self) -> AppResult<Vec<Profile>> {
        Ok(self
            .profiles
            .lock()
            .map_err(|_| AppError::Message("profiles lock poisoned".into()))?
            .clone())
    }

    /// Same commit-after-write discipline as [`AppState::update_settings`].
    pub fn update_profiles<F, T>(&self, f: F) -> AppResult<T>
    where
        F: FnOnce(&mut Vec<Profile>) -> T,
    {
        let mut guard = self
            .profiles
            .lock()
            .map_err(|_| AppError::Message("profiles lock poisoned".into()))?;
        let mut candidate = guard.clone();
        let out = f(&mut candidate);
        profiles::save(&self.root, &candidate)?;
        *guard = candidate;
        Ok(out)
    }

    pub fn grants(&self) -> AppResult<Vec<GrantRecord>> {
        Ok(self
            .grants
            .lock()
            .map_err(|_| AppError::Message("grants lock poisoned".into()))?
            .clone())
    }

    /// Same commit-after-write discipline as [`AppState::update_settings`].
    pub fn update_grants<F, T>(&self, f: F) -> AppResult<T>
    where
        F: FnOnce(&mut Vec<GrantRecord>) -> T,
    {
        let mut guard = self
            .grants
            .lock()
            .map_err(|_| AppError::Message("grants lock poisoned".into()))?;
        let mut candidate = guard.clone();
        let out = f(&mut candidate);
        grants::save(&self.root, &candidate)?;
        *guard = candidate;
        Ok(out)
    }

    /// The profile new sessions belong to: the active one, else the first.
    pub fn active_profile_id(&self) -> AppResult<String> {
        let settings = self.settings()?;
        let profiles = self.profiles()?;
        Ok(settings
            .active_profile_id
            .filter(|id| profiles.iter().any(|p| &p.id == id))
            .or_else(|| profiles.first().map(|p| p.id.clone()))
            .unwrap_or_default())
    }

    /// Claim the right to run this session. Refuses when a run is already in
    /// flight: two runtimes on one session would interleave writes into the
    /// same log, and the second registration would orphan the first one's
    /// stop handle, leaving Stop dead. The returned guard releases the claim
    /// when dropped.
    pub fn register_run(&self, session_id: &str, token: CancellationToken) -> AppResult<RunGuard> {
        let mut guard = self
            .running
            .lock()
            .map_err(|_| AppError::Message("run table lock poisoned".into()))?;
        if guard.contains_key(session_id) {
            return Err(AppError::Message(
                "This task is already working. Wait for it to finish, or stop it first.".into(),
            ));
        }
        let id = RunId(self.next_run_id.fetch_add(1, Ordering::Relaxed));
        guard.insert(session_id.to_string(), (id, token));
        Ok(RunGuard {
            session_id: session_id.to_string(),
            id,
            table: Arc::clone(&self.running),
        })
    }

    /// Cancel an in-flight run. Returns false when nothing was running.
    pub fn cancel_run(&self, session_id: &str) -> bool {
        let Ok(guard) = self.running.lock() else {
            return false;
        };
        match guard.get(session_id) {
            Some((_, token)) => {
                token.cancel();
                true
            }
            None => false,
        }
    }
}
