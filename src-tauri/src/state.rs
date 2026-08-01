//! Shared app state: the data root, the stores it owns, and the live
//! session runtimes.
//!
//! Settings and profiles are cached behind a mutex because every command
//! touches them; sessions are not cached at all — their JSONL log is the
//! source of truth and re-reading it is what makes restart-resume correct.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use edge_core::secrets::{KeychainStore, SecretStore};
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

pub struct AppState {
    pub root: DataRoot,
    pub sessions: SessionStore,
    pub secrets: Arc<dyn SecretStore>,
    settings: Mutex<AppSettings>,
    profiles: Mutex<Vec<Profile>>,
    /// Cancellation handles for runs currently in flight, by session id.
    running: Mutex<HashMap<String, CancellationToken>>,
}

impl AppState {
    pub fn bootstrap<R: Runtime>(_app: &AppHandle<R>) -> Result<Self, Box<dyn std::error::Error>> {
        let root = DataRoot::resolve()?;
        std::fs::create_dir_all(root.sessions_dir())?;
        std::fs::create_dir_all(root.tmp_dir())?;

        let settings = settings::load(&root)?;
        let profiles = profiles::load_or_init(&root)?;

        Ok(Self {
            sessions: SessionStore::new(root.clone()),
            secrets: Arc::new(KeychainStore),
            settings: Mutex::new(settings),
            profiles: Mutex::new(profiles),
            running: Mutex::new(HashMap::new()),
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

    pub fn appearance(&self) -> Result<Appearance, Box<dyn std::error::Error>> {
        Ok(self
            .settings
            .lock()
            .map_err(|_| "settings lock poisoned")?
            .appearance)
    }

    /// Mutate settings and persist in one step, so memory and disk cannot
    /// drift apart.
    pub fn update_settings<F, T>(&self, f: F) -> AppResult<T>
    where
        F: FnOnce(&mut AppSettings) -> T,
    {
        let mut guard = self
            .settings
            .lock()
            .map_err(|_| AppError::Message("settings lock poisoned".into()))?;
        let out = f(&mut guard);
        settings::save(&self.root, &guard)?;
        Ok(out)
    }

    pub fn profiles(&self) -> AppResult<Vec<Profile>> {
        Ok(self
            .profiles
            .lock()
            .map_err(|_| AppError::Message("profiles lock poisoned".into()))?
            .clone())
    }

    pub fn update_profiles<F, T>(&self, f: F) -> AppResult<T>
    where
        F: FnOnce(&mut Vec<Profile>) -> T,
    {
        let mut guard = self
            .profiles
            .lock()
            .map_err(|_| AppError::Message("profiles lock poisoned".into()))?;
        let out = f(&mut guard);
        profiles::save(&self.root, &guard)?;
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

    pub fn register_run(&self, session_id: &str, token: CancellationToken) -> AppResult<()> {
        self.running
            .lock()
            .map_err(|_| AppError::Message("run table lock poisoned".into()))?
            .insert(session_id.to_string(), token);
        Ok(())
    }

    pub fn finish_run(&self, session_id: &str) {
        if let Ok(mut guard) = self.running.lock() {
            guard.remove(session_id);
        }
    }

    /// Cancel an in-flight run. Returns false when nothing was running.
    pub fn cancel_run(&self, session_id: &str) -> bool {
        let Ok(guard) = self.running.lock() else {
            return false;
        };
        match guard.get(session_id) {
            Some(token) => {
                token.cancel();
                true
            }
            None => false,
        }
    }
}
