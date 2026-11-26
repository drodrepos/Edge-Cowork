//! Shared app state: the data root, the stores it owns, and the live
//! session runtimes.
//!
//! Settings and profiles are cached behind a mutex because every command
//! touches them; sessions are not cached at all — their JSONL log is the
//! source of truth and re-reading it is what makes restart-resume correct.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use edge_core::keychain::{KeychainStore, SecretStore, model_account};
use edge_core::skills::SkillDirs;
use edge_core::storage::grants::{self, GrantRecord};
use edge_core::storage::paths::DataRoot;
use edge_core::storage::profiles::{self, Profile};
use edge_core::storage::sessions::{SessionEntry, SessionMeta, SessionStatus, SessionStore};
use edge_core::storage::settings::{self, AppSettings, Appearance, KeyChange, ModelConfig};
use tauri::{AppHandle, Manager, Runtime};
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

/// One lock per session for the two things that must not interleave on
/// a session: appending a message and deciding whether it is queued, and
/// a run's final look at the log before its claim is released. Per
/// session, so the log read at the end of one task's turn never stalls
/// Stop or a send in another (queueing unit review: the run-table mutex
/// used to be held across the read). Lock order is always the session
/// lock first, then the run table, briefly.
type SessionLocks = Arc<Mutex<HashMap<String, Arc<Mutex<()>>>>>;

fn session_lock(locks: &SessionLocks, session_id: &str) -> AppResult<Arc<Mutex<()>>> {
    let mut map = locks
        .lock()
        .map_err(|_| AppError::Message("session lock table poisoned".into()))?;
    Ok(Arc::clone(
        map.entry(session_id.to_string())
            .or_insert_with(|| Arc::new(Mutex::new(()))),
    ))
}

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

/// What a send hands back: the entry's id, and whether the message is
/// queued — behind a run live in this process, or behind a parked card —
/// rather than the start of a run. The caller drives only when it is not.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SentMessage {
    pub id: String,
    pub queued: bool,
}

/// The pieces a send needs, detached from [`AppState`] so the file work
/// can run on a blocking thread.
#[derive(Clone)]
pub struct Appender {
    running: RunTable,
    locks: SessionLocks,
    sessions: SessionStore,
    skills: SkillDirs,
}

impl Appender {
    /// Append a user message, deciding under the session's lock whether it
    /// is queued. Behind a run live in this process it is: the run's own
    /// final check ([`AppState::end_run`]) takes the same lock, so a run
    /// that is still listed will read the log again before it ends and
    /// find the message. Behind an open card it is too: nothing runs
    /// until the card is answered, and the message joins the turn after
    /// it. Whether a card is open is read from the LOG — replay's pending
    /// interaction, the same reading the engine wakes up with — never
    /// from the meta status, which is the sidebar's word and can lag the
    /// log around a crash; five review rounds chased the cases where the
    /// two disagreed. Anything else — idle, interrupted, a "running" left
    /// behind by a crash — is a fresh message, and the caller starts the
    /// run.
    pub fn append_user(&self, session_id: &str, content: &str) -> AppResult<SentMessage> {
        // Read before the lock: the skills folder is nothing the lock guards.
        let skill_hints = edge_core::skills::load(&self.skills).hints_for(content);
        let lock = session_lock(&self.locks, session_id)?;
        let _held = lock.lock().unwrap_or_else(|p| p.into_inner());
        let live = self
            .running
            .lock()
            .map_err(|_| AppError::Message("run table lock poisoned".into()))?
            .contains_key(session_id);
        let queued = live
            || edge_core::storage::replay::replay(&self.sessions.entries(session_id)?)
                .pending
                .is_some();
        let id = edge_core::storage::new_id();
        self.sessions.append(
            session_id,
            &SessionEntry::User {
                id: id.clone(),
                ts: edge_core::storage::now_ms(),
                content: content.to_string(),
                queued,
                skill_hints,
            },
        )?;
        Ok(SentMessage { id, queued })
    }
}

pub struct AppState {
    pub root: DataRoot,
    pub sessions: SessionStore,
    pub secrets: Arc<dyn SecretStore>,
    /// The app's own skills, read where they ship, and the user's.
    pub skills: SkillDirs,
    settings: Mutex<AppSettings>,
    profiles: Mutex<Vec<Profile>>,
    grants: Mutex<Vec<GrantRecord>>,
    running: RunTable,
    locks: SessionLocks,
    /// Tasks deleted while a run of theirs was in flight: that run drops
    /// the task's lock entry on its way out, since the delete could not
    /// (the run takes the lock once more before it ends). Recorded by the
    /// delete, never inferred from the disk.
    deleted_mid_run: Mutex<HashSet<String>>,
    next_run_id: AtomicU64,
    /// Tasks stopped on a card or a question: the Dock badge. Seeded from
    /// disk at boot, then kept by the hooks at every run start, run end,
    /// and delete.
    waiting: Mutex<HashSet<String>>,
    /// A task a notification click asked for before the frontend booted.
    pending_open: Mutex<Option<String>>,
    booted: AtomicBool,
    /// The window that builds new files, set once at setup.
    docengine: std::sync::OnceLock<Arc<dyn edge_core::docengine::DocEngine>>,
    /// The platform's PDF side, set once at setup.
    pdf: std::sync::OnceLock<Arc<dyn edge_core::office::pdf::Pdf>>,
}

impl AppState {
    pub fn bootstrap<R: Runtime>(app: &AppHandle<R>) -> Result<Self, Box<dyn std::error::Error>> {
        let root = DataRoot::resolve()?;
        let bundled = app
            .path()
            .resolve("resources/skills", tauri::path::BaseDirectory::Resource)
            .ok()
            .filter(|dir| dir.is_dir());
        if bundled.is_none() {
            tracing::warn!("the app's own skills were not found among its resources");
        }
        let skills = SkillDirs {
            bundled,
            user: root.skills_dir(),
        };
        std::fs::create_dir_all(root.sessions_dir())?;
        std::fs::create_dir_all(root.tmp_dir())?;
        let sessions = SessionStore::new(root.clone());
        // Nothing is running yet: a `running` left on disk was cut off.
        match sessions.interrupt_cut_off_runs() {
            Ok(0) => {}
            Ok(n) => tracing::info!(count = n, "cut-off runs marked interrupted"),
            Err(e) => tracing::warn!(error = %e, "could not settle cut-off runs"),
        }

        let settings = settings::load(&root)?;
        let profiles = profiles::load_or_init(&root)?;
        // Never propagates: a corrupt shortcut list must not brick launch.
        let grants = grants::load_or_set_aside(&root);

        // The 30-day backup GC — old backup files only, never sessions.
        // Off the main thread: launch must not wait on a directory walk.
        {
            let sessions_dir = root.sessions_dir();
            std::thread::spawn(move || {
                let deleted = edge_core::sandbox::backup::gc(
                    &sessions_dir,
                    edge_core::sandbox::backup::RETENTION,
                );
                if deleted > 0 {
                    tracing::info!("backup GC removed {deleted} expired files");
                }
            });
        }

        Ok(Self {
            sessions,
            secrets: Arc::new(KeychainStore),
            skills,
            settings: Mutex::new(settings),
            profiles: Mutex::new(profiles),
            grants: Mutex::new(grants),
            running: Arc::new(Mutex::new(HashMap::new())),
            locks: Arc::new(Mutex::new(HashMap::new())),
            deleted_mid_run: Mutex::new(HashSet::new()),
            next_run_id: AtomicU64::new(1),
            waiting: Mutex::new(HashSet::new()),
            pending_open: Mutex::new(None),
            booted: AtomicBool::new(false),
            docengine: std::sync::OnceLock::new(),
            pdf: std::sync::OnceLock::new(),
            root,
        })
    }

    /// Read one cached store (settings, profiles, grants share the shape).
    fn read_store<T: Clone>(cache: &Mutex<T>, what: &str) -> AppResult<T> {
        Ok(cache
            .lock()
            .map_err(|_| AppError::Message(format!("{what} lock poisoned")))?
            .clone())
    }

    /// Mutate-and-persist with commit-after-write: the change is applied to
    /// a copy and only committed to the cache once the save succeeds, so a
    /// failed save leaves memory and disk agreeing rather than diverging.
    /// A closure that changes nothing writes nothing — a no-op must not
    /// create or rewrite the file on disk.
    fn update_store<T, F, R>(
        cache: &Mutex<T>,
        what: &str,
        save: impl FnOnce(&T) -> AppResult<()>,
        mutate: F,
    ) -> AppResult<R>
    where
        T: Clone + PartialEq,
        F: FnOnce(&mut T) -> R,
    {
        let mut guard = cache
            .lock()
            .map_err(|_| AppError::Message(format!("{what} lock poisoned")))?;
        let mut candidate = guard.clone();
        let out = mutate(&mut candidate);
        if candidate != *guard {
            save(&candidate)?;
            *guard = candidate;
        }
        Ok(out)
    }

    pub fn set_docengine(&self, engine: Arc<dyn edge_core::docengine::DocEngine>) {
        let _ = self.docengine.set(engine);
    }

    pub fn docengine(&self) -> Option<Arc<dyn edge_core::docengine::DocEngine>> {
        self.docengine.get().cloned()
    }

    pub fn set_pdf(&self, pdf: Arc<dyn edge_core::office::pdf::Pdf>) {
        let _ = self.pdf.set(pdf);
    }

    /// The PDF side, or one that says PDFs cannot be read here.
    pub fn pdf(&self) -> Arc<dyn edge_core::office::pdf::Pdf> {
        self.pdf
            .get()
            .cloned()
            .unwrap_or_else(|| Arc::new(edge_core::office::pdf::NoPdf))
    }

    pub fn settings(&self) -> AppResult<AppSettings> {
        Self::read_store(&self.settings, "settings")
    }

    /// A model chosen from a task's chip or from Settings: it becomes the
    /// task's model, when a task is open, and the Active model new tasks
    /// start with. A refused choice changes neither.
    pub fn choose_model(
        &self,
        session_id: Option<&str>,
        config_id: &str,
    ) -> AppResult<Option<SessionMeta>> {
        self.settings()?
            .check_choice(config_id)
            .map_err(|refused| AppError::Message(refused.into()))?;
        let meta = match session_id {
            Some(id) => Some(self.sessions.update_meta(id, |m| {
                if m.model_id.as_deref() == Some(config_id) {
                    false
                } else {
                    m.model_id = Some(config_id.to_string());
                    true
                }
            })?),
            None => None,
        };
        self.update_settings(|s| s.select_model(config_id))?
            .map_err(|refused| AppError::Message(refused.into()))?;
        Ok(meta)
    }

    pub async fn save_model(&self, config: ModelConfig, key: KeyChange) -> AppResult<AppSettings> {
        let key = key.tidy();
        let config = self
            .settings()?
            .model_to_save(config, &key)
            .map_err(|problem| AppError::Message(problem.into()))?;
        let key_changed = !matches!(key, KeyChange::Keep);
        let account = model_account(&config.id);
        let secrets = self.secrets.clone();
        tokio::task::spawn_blocking(move || match key {
            KeyChange::Keep => Ok(()),
            KeyChange::Set(key) => secrets
                .set(&account, &key)
                .map_err(|e| AppError::Message(e.to_string())),
            KeyChange::Clear => {
                let _ = secrets.delete(&account);
                Ok(())
            }
        })
        .await
        .map_err(|e| AppError::Message(format!("background task failed: {e}")))??;
        self.update_settings(|s| {
            let (id, has_api_key) = (config.id.clone(), config.has_api_key);
            s.upsert_model(config);
            if key_changed {
                s.key_changed(&id, has_api_key);
            }
            s.clone()
        })
    }

    pub fn appearance(&self) -> AppResult<Appearance> {
        Ok(self.settings()?.appearance)
    }

    pub fn update_settings<F, T>(&self, f: F) -> AppResult<T>
    where
        F: FnOnce(&mut AppSettings) -> T,
    {
        Self::update_store(
            &self.settings,
            "settings",
            |s| Ok(settings::save(&self.root, s)?),
            f,
        )
    }

    pub fn profiles(&self) -> AppResult<Vec<Profile>> {
        Self::read_store(&self.profiles, "profiles")
    }

    pub fn update_profiles<F, T>(&self, f: F) -> AppResult<T>
    where
        F: FnOnce(&mut Vec<Profile>) -> T,
    {
        Self::update_store(
            &self.profiles,
            "profiles",
            |p| Ok(profiles::save(&self.root, p)?),
            f,
        )
    }

    pub fn grants(&self) -> AppResult<Vec<GrantRecord>> {
        Self::read_store(&self.grants, "grants")
    }

    pub fn update_grants<F, T>(&self, f: F) -> AppResult<T>
    where
        F: FnOnce(&mut Vec<GrantRecord>) -> T,
    {
        Self::update_store(
            &self.grants,
            "grants",
            |g| Ok(grants::save(&self.root, g)?),
            f,
        )
    }

    /// Drop a profile from the list and, if it was the active one — by
    /// choice OR by default (settings may never have recorded a choice,
    /// in which case the first profile stands in) — make `move_to`, the
    /// profile that took its tasks, the active one. The tasks themselves
    /// are moved by the caller beforehand.
    ///
    /// Two writes, and the removal goes first (third round): it is the
    /// change that matters, so a failure there leaves EVERYTHING as it
    /// was — the setting included — and "could not be removed" is true.
    /// The write refuses to empty the list, so the invariant ("the app
    /// always keeps at least one profile so sessions have an owner")
    /// holds where the list changes, not only in a guard ahead of an
    /// .await. A re-aim that fails after a real removal comes back as
    /// `Ok(Some(error))` for the caller to report as a problem on a
    /// removal that happened — never as a failure of the removal.
    pub fn remove_profile_record(
        &self,
        profile_id: &str,
        move_to: &str,
    ) -> AppResult<Option<String>> {
        let was_active = self.active_profile_id()? == profile_id;
        let removed = self.update_profiles(|profiles| {
            if profiles.len() <= 1 {
                return false;
            }
            profiles.retain(|p| p.id != profile_id);
            true
        })?;
        if !removed {
            return Err(AppError::Message(
                "There has to be at least one profile.".into(),
            ));
        }
        if !was_active {
            return Ok(None);
        }
        Ok(self
            .update_settings(|s| s.active_profile_id = Some(move_to.to_string()))
            .err()
            .map(|e| e.to_string()))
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

    /// Replace the waiting set with what disk says; returns the count.
    pub fn seed_waiting(&self, list: &[SessionMeta]) -> usize {
        let mut waiting = self.waiting.lock().unwrap_or_else(|p| p.into_inner());
        waiting.clear();
        waiting.extend(
            list.iter()
                .filter(|m| {
                    matches!(
                        m.status,
                        SessionStatus::AwaitingApproval | SessionStatus::AwaitingAnswer
                    )
                })
                .map(|m| m.id.clone()),
        );
        waiting.len()
    }

    /// Record whether a task is stopped on the user; returns the count.
    pub fn mark_waiting(&self, session_id: &str, waiting: bool) -> usize {
        let mut set = self.waiting.lock().unwrap_or_else(|p| p.into_inner());
        if waiting {
            set.insert(session_id.to_string());
        } else {
            set.remove(session_id);
        }
        set.len()
    }

    pub fn booted(&self) -> bool {
        self.booted.load(Ordering::Acquire)
    }

    pub fn mark_booted(&self) {
        self.booted.store(true, Ordering::Release);
    }

    pub fn stash_open(&self, session_id: &str) {
        if let Ok(mut slot) = self.pending_open.lock() {
            *slot = Some(session_id.to_string());
        }
    }

    pub fn take_open(&self) -> Option<String> {
        self.pending_open
            .lock()
            .ok()
            .and_then(|mut slot| slot.take())
    }

    pub fn appender(&self) -> Appender {
        Appender {
            running: Arc::clone(&self.running),
            locks: Arc::clone(&self.locks),
            sessions: self.sessions.clone(),
            skills: self.skills.clone(),
        }
    }

    /// The end of a drive, under the session's lock. `decide` reads the
    /// log again and finishes the run when nothing is left, returning the
    /// status to report — or `None` to keep the claim and drive on,
    /// because a message landed after the run's last read. The claim is
    /// released in the same critical section as the finish (an error
    /// releases it too), so a message appended afterwards is decided
    /// against a table that no longer lists this run — never queued behind
    /// a run that will not come back for it.
    pub fn end_run(
        &self,
        claim: &RunGuard,
        decide: impl FnOnce() -> AppResult<Option<SessionStatus>>,
    ) -> AppResult<Option<SessionStatus>> {
        let lock = session_lock(&self.locks, &claim.session_id)?;
        let _held = lock.lock().unwrap_or_else(|p| p.into_inner());
        let decided = decide();
        if !matches!(decided, Ok(None)) {
            let mut table = self
                .running
                .lock()
                .map_err(|_| AppError::Message("run table lock poisoned".into()))?;
            if table.get(&claim.session_id).map(|(id, _)| *id) == Some(claim.id) {
                table.remove(&claim.session_id);
            }
            // A task deleted while this run worked: its lock entry goes
            // with the run (see `forget_session`).
            let deleted = self
                .deleted_mid_run
                .lock()
                .map(|mut set| set.remove(&claim.session_id))
                .unwrap_or(false);
            if deleted && let Ok(mut locks) = self.locks.lock() {
                locks.remove(&claim.session_id);
            }
        }
        decided
    }

    /// Hand the run table a fresh stop handle for a claim that drives on
    /// after a Stop: the old token is spent, and Stop must still reach the
    /// run. The token is minted under the table lock, so a Stop cannot
    /// land between the mint and the hand-over and cancel a token about
    /// to be discarded. A claim the table no longer lists (a newer run
    /// took the slot) mints nothing.
    pub fn renew_token(
        &self,
        claim: &RunGuard,
        fresh: impl FnOnce() -> CancellationToken,
    ) -> AppResult<()> {
        let mut table = self
            .running
            .lock()
            .map_err(|_| AppError::Message("run table lock poisoned".into()))?;
        if let Some(entry) = table.get_mut(&claim.session_id)
            && entry.0 == claim.id
        {
            entry.1 = fresh();
        }
        Ok(())
    }

    /// A task was deleted: drop its lock entry, now if no run of it is
    /// in flight, else when that run ends — it takes the lock once more
    /// on its way out. Decided under the run-table lock, so a run cannot
    /// slip in between the look and the choice.
    pub fn forget_session(&self, session_id: &str) {
        // The table guard is held across the look and the choice: end_run
        // consults the deleted set under the same guard, so the two cannot
        // interleave and leave both entries behind. A poisoned table
        // cannot say whether a run is live; the entry goes now rather than
        // leak.
        match self.running.lock() {
            Ok(table) if table.contains_key(session_id) => {
                if let Ok(mut set) = self.deleted_mid_run.lock() {
                    set.insert(session_id.to_string());
                }
            }
            _ => {
                if let Ok(mut map) = self.locks.lock() {
                    map.remove(session_id);
                }
            }
        }
    }

    /// Whether any task has a run in flight. A table that cannot be read
    /// answers yes, so a restart asks first.
    pub fn any_running(&self) -> bool {
        self.running
            .lock()
            .map(|table| !table.is_empty())
            .unwrap_or(true)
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

#[cfg(test)]
mod tests {
    use super::*;
    use edge_core::keychain::InMemoryStore;
    use edge_core::storage::grants;
    use edge_core::storage::settings::{ModelConfig, ToolUse};
    use tempfile::TempDir;

    fn state_at(tmp: &TempDir) -> AppState {
        let root = DataRoot::at(tmp.path().into());
        AppState {
            sessions: SessionStore::new(root.clone()),
            secrets: Arc::new(InMemoryStore::new()),
            skills: SkillDirs {
                bundled: None,
                user: root.skills_dir(),
            },
            settings: Mutex::new(AppSettings::default()),
            profiles: Mutex::new(Vec::new()),
            grants: Mutex::new(Vec::new()),
            running: Arc::new(Mutex::new(HashMap::new())),
            locks: Arc::new(Mutex::new(HashMap::new())),
            deleted_mid_run: Mutex::new(HashSet::new()),
            next_run_id: AtomicU64::new(1),
            waiting: Mutex::new(HashSet::new()),
            pending_open: Mutex::new(None),
            booted: AtomicBool::new(false),
            docengine: std::sync::OnceLock::new(),
            pdf: std::sync::OnceLock::new(),
            root,
        }
    }

    fn with_models(state: &AppState) -> (String, String) {
        let a = ModelConfig::new_local("A", "http://127.0.0.1:1/v1", "a");
        let b = ModelConfig::new_local("B", "http://127.0.0.1:2/v1", "b");
        let ids = (a.id.clone(), b.id.clone());
        state
            .update_settings(|s| {
                s.upsert_model(a);
                s.upsert_model(b);
            })
            .unwrap();
        ids
    }

    #[test]
    fn choosing_a_model_switches_the_open_task_and_makes_it_active() {
        let tmp = TempDir::new().unwrap();
        let state = state_at(&tmp);
        let (a, b) = with_models(&state);
        let open = task(&state);
        let other = task(&state);

        let meta = state.choose_model(Some(&open), &b).unwrap().unwrap();
        assert_eq!(meta.model_id.as_deref(), Some(b.as_str()));
        assert_eq!(
            state.settings().unwrap().active_model_id.as_deref(),
            Some(b.as_str())
        );
        assert_eq!(
            state
                .sessions
                .load_meta(&other)
                .unwrap()
                .model_id
                .as_deref(),
            Some("m"),
            "another task keeps its model"
        );

        assert!(state.choose_model(None, &a).unwrap().is_none());
        assert_eq!(
            state.settings().unwrap().active_model_id.as_deref(),
            Some(a.as_str())
        );
        assert_eq!(
            state.sessions.load_meta(&open).unwrap().model_id.as_deref(),
            Some(b.as_str()),
            "with no task open only Active moves"
        );
    }

    #[test]
    fn a_refused_model_changes_neither_the_task_nor_active() {
        let tmp = TempDir::new().unwrap();
        let state = state_at(&tmp);
        let (a, b) = with_models(&state);
        let open = task(&state);
        state.choose_model(Some(&open), &a).unwrap();
        state
            .update_settings(|s| {
                let m = s.model(&b).unwrap().clone();
                s.record_tool_use(&b, &m.base_url, &m.model, ToolUse::Unsupported)
            })
            .unwrap();

        assert!(state.choose_model(Some(&open), &b).is_err());
        assert!(state.choose_model(Some(&open), "removed").is_err());
        assert_eq!(
            state.sessions.load_meta(&open).unwrap().model_id.as_deref(),
            Some(a.as_str())
        );
        assert_eq!(
            state.settings().unwrap().active_model_id.as_deref(),
            Some(a.as_str())
        );
    }

    /// Fix-round review (profiles unit): removing the profile that was
    /// active only by DEFAULT — settings never recorded one, so the first
    /// profile stood in — left the setting untouched, and the footer
    /// fell to whichever profile was first afterwards rather than the one
    /// that took the tasks. The effective active profile is what counts.
    #[test]
    fn removing_the_profile_active_by_default_re_aims_at_the_taker() {
        let tmp = TempDir::new().unwrap();
        let state = state_at(&tmp);
        let (a, b, c) = (
            Profile::new("Personal"),
            Profile::new("Work"),
            Profile::new("Archive"),
        );
        state
            .update_profiles(|p| p.extend([a.clone(), b.clone(), c.clone()]))
            .unwrap();
        assert_eq!(state.settings().unwrap().active_profile_id, None);
        assert_eq!(state.active_profile_id().unwrap(), a.id);

        state.remove_profile_record(&a.id, &c.id).unwrap();

        assert_eq!(state.active_profile_id().unwrap(), c.id);
        assert!(state.profiles().unwrap().iter().all(|p| p.id != a.id));

        // Removing a profile that is NOT active leaves the choice alone.
        state
            .update_settings(|s| s.active_profile_id = Some(c.id.clone()))
            .unwrap();
        state.remove_profile_record(&b.id, &c.id).unwrap();
        assert_eq!(state.active_profile_id().unwrap(), c.id);
    }

    /// Third round: the removal is the change that matters, so it goes
    /// first and is guarded; a removal that fails leaves everything as
    /// it was — the setting included — and the message "could not be
    /// removed" is true. (The second round re-aimed first, and a failed
    /// removal then switched the user off the profile the error said was
    /// kept.)
    #[test]
    fn a_failed_removal_leaves_the_profile_and_the_setting_in_place() {
        let tmp = TempDir::new().unwrap();
        let state = state_at(&tmp);
        let (a, b) = (Profile::new("Personal"), Profile::new("Work"));
        state
            .update_profiles(|p| p.extend([a.clone(), b.clone()]))
            .unwrap();
        state
            .update_settings(|s| s.active_profile_id = Some(a.id.clone()))
            .unwrap();
        // Make the profiles save fail and nothing else: an atomic write
        // renames a temp file onto profiles.json, which cannot land on a
        // directory.
        let profiles_path = state.root.root().join("profiles.json");
        std::fs::remove_file(&profiles_path).unwrap();
        std::fs::create_dir(&profiles_path).unwrap();

        assert!(state.remove_profile_record(&a.id, &b.id).is_err());
        assert!(
            state.profiles().unwrap().iter().any(|p| p.id == a.id),
            "a removal that failed must leave the profile in place"
        );
        assert_eq!(
            state.settings().unwrap().active_profile_id.as_deref(),
            Some(a.id.as_str()),
            "and must not have switched the user away from it"
        );
    }

    /// The re-aim comes second, and its failure is reported as a
    /// problem on a removal that DID happen — never as "could not be
    /// removed". The active profile still resolves to one that exists.
    #[test]
    fn a_failed_re_aim_reports_a_problem_on_a_real_removal() {
        let tmp = TempDir::new().unwrap();
        let state = state_at(&tmp);
        let (a, b) = (Profile::new("Personal"), Profile::new("Work"));
        state
            .update_profiles(|p| p.extend([a.clone(), b.clone()]))
            .unwrap();
        state
            .update_settings(|s| s.active_profile_id = Some(a.id.clone()))
            .unwrap();
        let settings_path = state.root.root().join("settings.json");
        std::fs::remove_file(&settings_path).unwrap();
        std::fs::create_dir(&settings_path).unwrap();

        let problem = state.remove_profile_record(&a.id, &b.id).unwrap();
        assert!(problem.is_some(), "the failed re-aim must be reported");
        assert!(state.profiles().unwrap().iter().all(|p| p.id != a.id));
        assert_eq!(state.active_profile_id().unwrap(), b.id);
    }

    /// Fix-round review (second round): the "at least one profile" guard
    /// lived only in the command, ahead of an .await; the write itself
    /// must refuse to empty the list.
    #[test]
    fn the_last_profile_cannot_be_removed_at_the_write() {
        let tmp = TempDir::new().unwrap();
        let state = state_at(&tmp);
        let only = Profile::new("Personal");
        state.update_profiles(|p| p.push(only.clone())).unwrap();
        let err = state
            .remove_profile_record(&only.id, "someone-else")
            .unwrap_err();
        assert!(err.to_string().contains("at least one profile"), "{err}");
        assert_eq!(state.profiles().unwrap().len(), 1);
        // A refusal writes nothing — the setting must not point at a
        // profile that does not exist (third round).
        assert!(!state.root.root().join("settings.json").exists());
    }

    /// Reviewer reproduction (2026-08-09): every session-only attach ran
    /// grants::touch (a no-op for unpersisted folders) and still rewrote —
    /// and first created — grants.json for users who never chose "Always
    /// allow".
    fn task(state: &AppState) -> String {
        state
            .sessions
            .create(
                "t",
                "p",
                edge_core::permission::PermissionMode::AskEveryTime,
                Some("m"),
                None,
                Vec::new(),
            )
            .unwrap()
            .id
    }

    fn queued_flag(state: &AppState, id: &str) -> Vec<bool> {
        state
            .sessions
            .entries(id)
            .unwrap()
            .iter()
            .filter_map(|e| match e {
                SessionEntry::User { queued, .. } => Some(*queued),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn the_badge_count_follows_the_tasks_stopped_on_the_user() {
        let tmp = TempDir::new().unwrap();
        let state = state_at(&tmp);
        let (a, b, c) = (task(&state), task(&state), task(&state));
        let mut list = state.sessions.list().unwrap();
        for meta in &mut list {
            meta.status = match meta.id.as_str() {
                id if id == a => SessionStatus::AwaitingApproval,
                id if id == b => SessionStatus::AwaitingAnswer,
                _ => SessionStatus::Running,
            };
        }
        assert_eq!(state.seed_waiting(&list), 2, "seeded from disk at boot");

        assert_eq!(state.mark_waiting(&a, false), 1, "a's card was answered");
        assert_eq!(state.mark_waiting(&c, true), 2, "c parked");
        assert_eq!(state.mark_waiting(&c, true), 2, "parking twice counts once");
        assert_eq!(state.mark_waiting(&b, false), 1, "b deleted");
        assert_eq!(state.mark_waiting(&a, false), 1, "already gone: unchanged");
        assert_eq!(state.seed_waiting(&[]), 0, "a new seed replaces the set");
    }

    #[test]
    fn a_click_before_boot_is_handed_over_once() {
        let tmp = TempDir::new().unwrap();
        let state = state_at(&tmp);
        assert!(!state.booted());
        state.stash_open("t1");
        state.stash_open("t2");
        state.mark_booted();
        assert!(state.booted());
        assert_eq!(
            state.take_open().as_deref(),
            Some("t2"),
            "the latest click wins"
        );
        assert_eq!(state.take_open(), None, "taken once");
    }

    /// A message behind a live run is queued; the run's end sees it (the
    /// decision says "drive on") and keeps its claim; once the run is
    /// released the next message is fresh.
    #[test]
    fn a_message_behind_a_live_run_is_queued_until_the_run_is_released() {
        let tmp = TempDir::new().unwrap();
        let state = state_at(&tmp);
        let id = task(&state);
        let claim = state.register_run(&id, CancellationToken::new()).unwrap();

        let sent = state.appender().append_user(&id, "also this").unwrap();
        assert!(sent.queued, "a run is live in this process");
        assert_eq!(sent.id.len(), 26, "the entry's own id comes back");

        // The run's final check finds the message: it drives on, claim kept.
        let kept = state.end_run(&claim, || Ok(None)).unwrap();
        assert_eq!(kept, None);
        assert!(
            state.register_run(&id, CancellationToken::new()).is_err(),
            "the claim is still held"
        );

        // Now the run really ends: released in the same critical section.
        let done = state
            .end_run(&claim, || Ok(Some(SessionStatus::Idle)))
            .unwrap();
        assert_eq!(done, Some(SessionStatus::Idle));
        let sent = state.appender().append_user(&id, "and now").unwrap();
        assert!(!sent.queued, "nothing is live: the caller starts the run");
        assert_eq!(queued_flag(&state, &id), vec![true, false]);
        drop(claim);
        assert!(state.register_run(&id, CancellationToken::new()).is_ok());
    }

    /// A message is logged with the skills whose keywords it mentions,
    /// as the skills folder stood at that moment; its text is kept as
    /// typed.
    #[test]
    fn a_sent_message_records_the_skills_it_mentions() {
        let tmp = TempDir::new().unwrap();
        let state = state_at(&tmp);
        let id = task(&state);
        let notes = state.skills.user.join("notes");
        std::fs::create_dir_all(&notes).unwrap();
        std::fs::write(
            notes.join("SKILL.md"),
            "---\nname: notes\ndescription: Meeting notes.\nmetadata:\n  keywords: meeting notes\n---\nBody\n",
        )
        .unwrap();
        state
            .appender()
            .append_user(&id, "Tidy my Meeting Notes")
            .unwrap();
        state.appender().append_user(&id, "thanks").unwrap();
        state
            .appender()
            .append_user(&id, "/notes for these")
            .unwrap();
        let hints: Vec<(String, Vec<String>)> = state
            .sessions
            .entries(&id)
            .unwrap()
            .into_iter()
            .filter_map(|e| match e {
                SessionEntry::User {
                    content,
                    skill_hints,
                    ..
                } => Some((content, skill_hints.mentioned)),
                _ => None,
            })
            .collect();
        assert_eq!(
            hints,
            vec![
                (
                    "Tidy my Meeting Notes".to_string(),
                    vec!["notes".to_string()]
                ),
                ("thanks".to_string(), vec![]),
                ("/notes for these".to_string(), vec![]),
            ]
        );
        let last = state.sessions.entries(&id).unwrap().pop();
        assert!(matches!(
            last,
            Some(SessionEntry::User { skill_hints, .. }) if skill_hints.named == ["notes"]
        ));
    }

    /// Whether a card is open is read from the log, whatever the meta
    /// status says: a parked status over a settled log never queues (that
    /// was the wedge), and an open card — undecided, or decided with no
    /// result, the crash window — queues under any status.
    #[test]
    fn a_message_queues_behind_a_card_the_log_holds_open_whatever_the_status_says() {
        use edge_core::permission::RiskTier;
        use edge_core::protocol::ToolCall;
        use edge_core::storage::sessions::{ApprovalOutcome, ToolResultStatus};
        let tmp = TempDir::new().unwrap();
        let state = state_at(&tmp);
        let id = task(&state);
        let append = |e: &SessionEntry| state.sessions.append(&id, e).unwrap();
        append(&SessionEntry::User {
            id: "u1".into(),
            ts: 1,
            content: "write it".into(),
            queued: false,
            skill_hints: Default::default(),
        });
        append(&SessionEntry::Assistant {
            id: "a1".into(),
            ts: 2,
            content: None,
            tool_calls: vec![ToolCall {
                id: "c1".into(),
                name: "write_file".into(),
                arguments: serde_json::json!({"path": "/g/a.md", "content": "x"}),
            }],
            model: "m".into(),
            usage: None,
            stop: None,
            interrupted: false,
            thinking: None,
            thinking_ms: None,
            answers_through: Some("u1".into()),
        });
        append(&SessionEntry::ApprovalRequest {
            id: "r1".into(),
            ts: 3,
            call_id: "c1".into(),
            tool: "write_file".into(),
            summary: "Write a.md".into(),
            risk: RiskTier::Write,
            paused_after: None,
            backup_id: None,
            backup_fresh: false,
            backup_error: None,
            backup_rearm: false,
            escalation: None,
            target_digest: None,
            trash_detail: None,
            can_remember: false,
            preview: None,
            paths: Vec::new(),
        });
        // An undecided card: queued under every status, "running" included.
        for status in [
            SessionStatus::Running,
            SessionStatus::Idle,
            SessionStatus::AwaitingApproval,
        ] {
            state.sessions.set_status(&id, status).unwrap();
            assert!(
                state
                    .appender()
                    .append_user(&id, "while the card is up")
                    .unwrap()
                    .queued,
                "{status:?}: the log holds an open card"
            );
        }
        // The crash window — decided, no result: still an open card.
        append(&SessionEntry::ApprovalDecision {
            request_id: "r1".into(),
            ts: 4,
            decision: ApprovalOutcome::Approved,
            message: None,
            remember: false,
        });
        state
            .sessions
            .set_status(&id, SessionStatus::Running)
            .unwrap();
        assert!(
            state
                .appender()
                .append_user(&id, "after the quit")
                .unwrap()
                .queued
        );
        // Settled: the result landed. A parked status left on disk queues
        // nothing — the log says nothing is waiting.
        append(&SessionEntry::Tool {
            call_id: "c1".into(),
            ts: 5,
            name: "write_file".into(),
            status: ToolResultStatus::Ok,
            result: serde_json::json!({}),
        });
        for status in [
            SessionStatus::AwaitingApproval,
            SessionStatus::AwaitingAnswer,
        ] {
            state.sessions.set_status(&id, status).unwrap();
            assert!(
                !state.appender().append_user(&id, "fresh").unwrap().queued,
                "{status:?} over a settled log: a fresh message starts a run"
            );
        }
        // An unanswered question is an open card too.
        append(&SessionEntry::Assistant {
            id: "a2".into(),
            ts: 6,
            content: None,
            tool_calls: vec![ToolCall {
                id: "q1".into(),
                name: "ask_user".into(),
                arguments: serde_json::json!({"questions": []}),
            }],
            model: "m".into(),
            usage: None,
            stop: None,
            interrupted: false,
            thinking: None,
            thinking_ms: None,
            answers_through: None,
        });
        state.sessions.set_status(&id, SessionStatus::Idle).unwrap();
        assert!(
            state
                .appender()
                .append_user(&id, "while the question is up")
                .unwrap()
                .queued,
            "an unanswered question queues the message"
        );
    }

    /// An error in the decision releases the claim too: a run that failed
    /// is over, and nothing must queue behind it.
    #[test]
    fn a_failed_decision_still_releases_the_claim() {
        let tmp = TempDir::new().unwrap();
        let state = state_at(&tmp);
        let id = task(&state);
        let claim = state.register_run(&id, CancellationToken::new()).unwrap();
        let err = state.end_run(&claim, || Err(AppError::Message("log gone".into())));
        assert!(err.is_err());
        assert!(!state.appender().append_user(&id, "next").unwrap().queued);
    }

    /// A late finisher's end_run must not evict a newer run's claim.
    #[test]
    fn a_late_finisher_does_not_release_a_newer_claim() {
        let tmp = TempDir::new().unwrap();
        let state = state_at(&tmp);
        let id = task(&state);
        let old = state.register_run(&id, CancellationToken::new()).unwrap();
        state
            .end_run(&old, || Ok(Some(SessionStatus::Idle)))
            .unwrap();
        let _new = state.register_run(&id, CancellationToken::new()).unwrap();
        state
            .end_run(&old, || Ok(Some(SessionStatus::Idle)))
            .unwrap();
        assert!(
            state
                .appender()
                .append_user(&id, "still live")
                .unwrap()
                .queued,
            "the newer run is still listed"
        );
    }

    /// A run that drives on after a Stop gets a fresh stop handle in the
    /// table; a claim that lost its slot cannot re-arm the newer run.
    #[test]
    fn a_renewed_token_is_what_stop_cancels() {
        let tmp = TempDir::new().unwrap();
        let state = state_at(&tmp);
        let id = task(&state);
        let spent = CancellationToken::new();
        let claim = state.register_run(&id, spent.clone()).unwrap();
        spent.cancel();
        let fresh = CancellationToken::new();
        let handed = fresh.clone();
        state.renew_token(&claim, move || handed).unwrap();
        assert!(state.cancel_run(&id), "the run is still listed");
        assert!(fresh.is_cancelled(), "Stop reached the renewed token");

        // A late claim cannot re-arm a newer run.
        state
            .end_run(&claim, || Ok(Some(SessionStatus::Idle)))
            .unwrap();
        let newer_token = CancellationToken::new();
        let _newer = state.register_run(&id, newer_token.clone()).unwrap();
        let stray = CancellationToken::new();
        let minted = std::cell::Cell::new(false);
        state
            .renew_token(&claim, || {
                minted.set(true);
                stray.clone()
            })
            .unwrap();
        assert!(!minted.get(), "a lost claim mints nothing");
        assert!(state.cancel_run(&id));
        assert!(newer_token.is_cancelled() && !stray.is_cancelled());
    }

    /// One task's end-of-run decision (a log read) must not stall a send
    /// in another task: the locks are per session.
    #[test]
    fn a_slow_finish_in_one_task_does_not_block_a_send_in_another() {
        let tmp = TempDir::new().unwrap();
        let state = Arc::new(state_at(&tmp));
        let a = task(&state);
        let b = task(&state);
        let claim = state.register_run(&a, CancellationToken::new()).unwrap();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let finishing = {
            let state = Arc::clone(&state);
            std::thread::spawn(move || {
                state
                    .end_run(&claim, || {
                        started_tx.send(()).unwrap();
                        release_rx.recv().unwrap();
                        Ok(Some(SessionStatus::Idle))
                    })
                    .unwrap();
            })
        };
        started_rx.recv().unwrap();
        // A's decision is in progress; B's send goes through at once.
        let sent = state.appender().append_user(&b, "hello from b").unwrap();
        assert!(!sent.queued);
        release_tx.send(()).unwrap();
        finishing.join().unwrap();
        assert!(!state.appender().append_user(&a, "after").unwrap().queued);
    }

    #[test]
    fn a_deleted_task_s_lock_entry_is_dropped_at_once_when_nothing_runs() {
        let tmp = TempDir::new().unwrap();
        let state = state_at(&tmp);
        let id = task(&state);
        state.appender().append_user(&id, "hello").unwrap();
        assert_eq!(state.locks.lock().unwrap().len(), 1);
        state.forget_session(&id);
        assert!(state.locks.lock().unwrap().is_empty());
        assert!(state.deleted_mid_run.lock().unwrap().is_empty());
    }

    /// Deleted while its run worked: the delete records it, and the run's
    /// own end drops the entry it re-took on the way out — the fact comes
    /// from the delete, not from a look at the disk (third-round review).
    #[test]
    fn a_run_ending_after_its_task_was_deleted_leaves_no_lock_entry() {
        let tmp = TempDir::new().unwrap();
        let state = state_at(&tmp);
        let id = task(&state);
        state.appender().append_user(&id, "hello").unwrap();
        let claim = state.register_run(&id, CancellationToken::new()).unwrap();
        state.cancel_run(&id);
        state.sessions.delete(&id).unwrap();
        state.forget_session(&id);
        assert_eq!(
            state.locks.lock().unwrap().len(),
            1,
            "kept for the run still in flight"
        );
        state
            .end_run(&claim, || Ok(Some(SessionStatus::Idle)))
            .unwrap();
        assert!(state.locks.lock().unwrap().is_empty());
        assert!(state.deleted_mid_run.lock().unwrap().is_empty());
    }

    /// A poisoned run table still lets a delete drop its lock entry.
    #[test]
    fn a_delete_drops_the_lock_entry_even_with_a_poisoned_run_table() {
        let tmp = TempDir::new().unwrap();
        let state = state_at(&tmp);
        let id = task(&state);
        state.appender().append_user(&id, "hello").unwrap();
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _held = state.running.lock().unwrap();
            panic!("poison the run table");
        }));
        assert!(state.running.lock().is_err(), "the table is poisoned");
        state.forget_session(&id);
        assert!(state.locks.lock().unwrap().is_empty());
    }

    #[test]
    fn update_grants_skips_the_write_when_nothing_changed() {
        let tmp = TempDir::new().unwrap();
        let state = state_at(&tmp);
        let path = state.root.root().join("grants.json");

        state
            .update_grants(|g| {
                grants::touch(g, "/session-only");
            })
            .unwrap();
        assert!(!path.exists(), "a no-op must not create the file");

        state.update_grants(|g| grants::upsert(g, "/kept")).unwrap();
        assert!(path.exists());

        // A no-op revoke afterwards leaves the file untouched.
        let before = std::fs::read(&path).unwrap();
        state
            .update_grants(|g| {
                grants::revoke(g, "/never-granted");
            })
            .unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }

    struct NoKeychain;

    impl SecretStore for NoKeychain {
        fn get(&self, account: &str) -> Result<String, edge_core::keychain::SecretError> {
            Err(edge_core::keychain::SecretError::Missing(account.into()))
        }
        fn set(&self, _: &str, _: &str) -> Result<(), edge_core::keychain::SecretError> {
            Err(edge_core::keychain::SecretError::Backend("locked".into()))
        }
        fn delete(&self, _: &str) -> Result<(), edge_core::keychain::SecretError> {
            Ok(())
        }
    }

    fn cloud(base_url: &str) -> ModelConfig {
        let mut config = ModelConfig::new_local("C", base_url, "m");
        config.kind = edge_core::storage::settings::ModelKind::Cloud;
        config
    }

    fn set(key: &str) -> KeyChange {
        KeyChange::Set(key.into())
    }

    #[tokio::test]
    async fn a_refused_save_writes_neither_the_key_nor_the_model() {
        let tmp = TempDir::new().unwrap();
        let state = state_at(&tmp);
        let new = cloud("http://192.0.2.1/v1");
        let refused = state
            .save_model(new.clone(), set("sk-1"))
            .await
            .unwrap_err();
        assert_eq!(refused.to_string(), settings::KEY_NEEDS_HTTPS);
        assert!(state.settings().unwrap().model_configs.is_empty());
        assert!(state.secrets.get(&model_account(&new.id)).is_err());
    }

    #[tokio::test]
    async fn a_kept_key_refuses_a_plain_address_and_clearing_it_lets_the_save_through() {
        let tmp = TempDir::new().unwrap();
        let state = state_at(&tmp);
        let model = cloud("https://api.example.com/v1");
        let account = model_account(&model.id);
        let saved = state
            .save_model(model.clone(), set(" sk-1 "))
            .await
            .unwrap();
        assert!(saved.model_configs[0].has_api_key);
        assert_eq!(state.secrets.get(&account).unwrap(), "sk-1");

        let mut moved = model.clone();
        moved.base_url = "http://192.0.2.1/v1".into();
        let refused = state
            .save_model(moved.clone(), KeyChange::Keep)
            .await
            .unwrap_err();
        assert_eq!(refused.to_string(), settings::KEY_NEEDS_HTTPS);
        let stored = &state.settings().unwrap().model_configs[0];
        assert_eq!(stored.base_url, "https://api.example.com/v1");
        assert_eq!(state.secrets.get(&account).unwrap(), "sk-1");

        let saved = state.save_model(moved, KeyChange::Clear).await.unwrap();
        assert_eq!(saved.model_configs[0].base_url, "http://192.0.2.1/v1");
        assert!(!saved.model_configs[0].has_api_key);
        assert!(state.secrets.get(&account).is_err());
    }

    #[tokio::test]
    async fn a_new_key_clears_the_last_check_and_a_rename_keeps_it_and_the_key() {
        let tmp = TempDir::new().unwrap();
        let state = state_at(&tmp);
        let model = cloud("https://api.example.com/v1");
        state.save_model(model.clone(), set("sk-1")).await.unwrap();
        state
            .update_settings(|s| s.record_tool_use(&model.id, &model.base_url, "m", ToolUse::Works))
            .unwrap();

        let mut renamed = model.clone();
        renamed.label = "Renamed".into();
        renamed.has_api_key = false;
        let saved = state.save_model(renamed, KeyChange::Keep).await.unwrap();
        assert_eq!(saved.model_configs[0].label, "Renamed");
        assert!(saved.model_configs[0].has_api_key);
        assert_eq!(saved.model_configs[0].tool_use, ToolUse::Works);

        let saved = state.save_model(model.clone(), set("sk-2")).await.unwrap();
        assert_eq!(saved.model_configs[0].tool_use, ToolUse::NotChecked);
        assert_eq!(
            state.secrets.get(&model_account(&model.id)).unwrap(),
            "sk-2"
        );
    }

    #[tokio::test]
    async fn a_key_the_keychain_refuses_leaves_the_model_unsaved() {
        let tmp = TempDir::new().unwrap();
        let mut state = state_at(&tmp);
        state.secrets = Arc::new(NoKeychain);
        let refused = state
            .save_model(cloud("https://api.example.com/v1"), set("sk-1"))
            .await
            .unwrap_err();
        assert!(refused.to_string().contains("locked"), "{refused}");
        assert!(state.settings().unwrap().model_configs.is_empty());
    }
}
