//! The IPC surface. Commands are thin: they translate frontend requests
//! into `edge-core` calls and stream the engine's events back over a
//! per-run channel.

use std::sync::Arc;

use edge_core::agent::events::AgentEvent;
use edge_core::agent::runtime::{AnsweredQuestions, RunOutcome, RuntimeConfig, SessionRuntime};
use edge_core::keychain::{SecretStore, model_account, search_account};
use edge_core::permission::{PermissionGate, PermissionMode};
use edge_core::provider::discovery::{self, DiscoveredEndpoint, KNOWN_LOCAL_BASES};
use edge_core::provider::openai_compat::OpenAiCompat;
use edge_core::provider::tool_check;
use edge_core::sandbox::backup::BackupStore;
use edge_core::sandbox::{PathGuard, SystemTrasher};
use edge_core::search::{HttpSearch, SearchKind};
use edge_core::skills::{self, SkillSummary};
use edge_core::storage::grants::{self, GrantRecord};
use edge_core::storage::new_id;
use edge_core::storage::profiles::Profile;
use edge_core::storage::projects::{self, DamagedProject, Project, ProjectsListing};
use edge_core::storage::sessions::{self, SessionEntry, SessionMeta, SessionStatus};
use edge_core::storage::settings::{
    self, AppSettings, Appearance, KEY_NEEDS_HTTPS, KeyChange, ModelConfig, SearchProviderConfig,
    ToolUse, key_may_travel,
};
use edge_core::tools::interaction::AskUserArgs;
use edge_core::tools::{ToolCtx, ToolRegistry};
use serde::Serialize;
use tauri::ipc::Channel;
use tauri::{AppHandle, State};

use crate::state::{AppError, AppResult, AppState, SentMessage};
use crate::{appearance, notify};

/// A blocking task failing to join means the closure panicked; surface it
/// rather than pretending the work happened.
fn join_err(e: tokio::task::JoinError) -> AppError {
    AppError::Message(format!("background task failed: {e}"))
}

/// Canonicalize and vet a path for use as a working folder — a task's or a
/// project's, one rule. The app's own data root can never be in scope,
/// from either direction: a grant inside it, or an ancestor that contains
/// it, would let the model rewrite grants.json, settings.json, or the
/// session logs — the files this boundary is made of.
fn validate_working_folder(state: &State<'_, AppState>, path: &str) -> AppResult<String> {
    // Every refusal names the folder it refuses: the caller may be
    // validating a list, and "that folder" with no name sent the user
    // hunting (unit review).
    let canonical = std::fs::canonicalize(path)
        .map_err(|e| AppError::Message(format!("“{path}” can't be used: {e}")))?;
    if !canonical.is_dir() {
        return Err(AppError::Message(format!(
            "“{path}” isn't a folder — only folders can be working folders."
        )));
    }
    if overlaps_data_root(state, &canonical)? {
        return Err(AppError::Message(format!(
            "“{path}” contains Edge Cowork's own data, so it can't be a working folder. \
             Choose a more specific folder."
        )));
    }
    Ok(canonical.to_string_lossy().into_owned())
}

/// The task's sandbox is exactly the folders the user attached to it —
/// for its runs and for the rail's tree alike. A folder that has vanished
/// since (moved, renamed, volume ejected) fails loudly by name: silently
/// narrowing scope would leave the model believing it still has access
/// the sandbox no longer gives it. Re-checked at every use, not only at
/// grant time: the boundary this sandbox is made of must never be inside
/// it.
fn task_guard(state: &State<'_, AppState>, meta: &SessionMeta) -> AppResult<PathGuard> {
    let data_root = canonical_data_root(state)?;
    let states = folder_states(&meta.session_grants, &data_root);
    if let Some(problem) = states.iter().find_map(|f| f.state.as_ref().err().cloned()) {
        return Err(AppError::Message(problem));
    }
    PathGuard::new(usable_roots(&states)).map_err(|e| AppError::Message(e.to_string()))
}

fn canonical_data_root(state: &State<'_, AppState>) -> AppResult<std::path::PathBuf> {
    std::fs::canonicalize(state.root.root()).map_err(|e| AppError::Message(e.to_string()))
}

/// Whether `canonical` contains, or is inside, the app's own data root.
/// Checked when a folder is granted AND at every run (`build_runtime`):
/// a grant that was fine when it was made can contain the data root
/// later — the dev data dir moved under a granted repo, say — and nothing
/// else re-checks stored grants (fix-round review).
fn overlaps_data_root(state: &State<'_, AppState>, canonical: &std::path::Path) -> AppResult<bool> {
    Ok(overlaps(canonical, &canonical_data_root(state)?))
}

/// The rule behind [`overlaps_data_root`], on paths already resolved.
fn overlaps(canonical: &std::path::Path, data_root: &std::path::Path) -> bool {
    canonical.starts_with(data_root) || data_root.starts_with(canonical)
}

/// Everything the frontend needs on first paint, in one round trip.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Bootstrap {
    pub settings: AppSettings,
    pub profiles: Vec<Profile>,
    pub projects: Vec<Project>,
    /// Project folders whose file could not be read — shown so they can
    /// be removed, never silently skipped.
    pub damaged_projects: Vec<DamagedProject>,
    pub sessions: Vec<SessionMeta>,
    /// Persistent folder grants, most recently used first.
    pub grants: Vec<GrantRecord>,
    pub active_profile_id: String,
    pub app_version: String,
    /// The task a notification click asked for while the app was still
    /// launching; opened once the view is up.
    pub open_task: Option<String>,
    /// The disclaimer still to be agreed to.
    pub disclaimer: Option<Disclaimer>,
    pub updates: crate::updates::UpdateState,
}

#[derive(Debug, Serialize)]
pub struct Disclaimer {
    pub text: &'static str,
    pub version: &'static str,
}

/// What New task hands back: the fresh task, and the ids of any other
/// blank tasks it swept away (the sidebar drops those rows). The fresh
/// task may itself be a recycled blank under an id the sidebar already
/// shows — replace by id, never append blindly.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NewTask {
    pub session: SessionMeta,
    pub replaced: Vec<String>,
}

#[tauri::command]
pub fn get_bootstrap(app: AppHandle, state: State<'_, AppState>) -> AppResult<Bootstrap> {
    let listing = projects::scan(&state.root)?;
    let sessions = state.sessions.list()?;
    notify::set_badge(&app, state.seed_waiting(&sessions));
    state.mark_booted();
    let open_task = state.take_open();
    let settings = state.settings()?;
    let disclaimer = (!settings.agreed()).then(|| Disclaimer {
        text: edge_core::disclaimer::TEXT,
        version: edge_core::disclaimer::version(),
    });
    Ok(Bootstrap {
        settings,
        profiles: state.profiles()?,
        projects: listing.projects,
        damaged_projects: listing.damaged,
        sessions,
        grants: mru_grants(&state)?,
        active_profile_id: state.active_profile_id()?,
        app_version: app.package_info().version.to_string(),
        open_task,
        disclaimer,
        updates: crate::updates::snapshot(&app),
    })
}

// ------------------------------------------------------------- first run

#[tauri::command]
pub fn agree_to_disclaimer(state: State<'_, AppState>, version: String) -> AppResult<AppSettings> {
    let settings = state
        .update_settings(|s| {
            s.agree(&version, edge_core::storage::now_ms())
                .map(|()| s.clone())
        })?
        .map_err(|refused| AppError::Message(refused.into()))?;
    if settings.notifications {
        notify::request_permission();
    }
    Ok(settings)
}

#[tauri::command]
pub fn finish_tips(state: State<'_, AppState>) -> AppResult<()> {
    state.update_settings(|s| s.onboarded = true)
}

#[tauri::command]
pub fn quit_app(app: AppHandle) {
    app.exit(0);
}

// ------------------------------------------------------------- appearance

#[tauri::command]
pub fn set_appearance(
    app: AppHandle,
    state: State<'_, AppState>,
    appearance: Appearance,
) -> AppResult<()> {
    state.update_settings(|s| s.appearance = appearance)?;
    appearance::apply(&app, appearance);
    Ok(())
}

// ---------------------------------------------------------- notifications

/// Turning the toggle on asks macOS for permission if it has not been
/// asked yet; the answer is read back with [`notification_permission`].
#[tauri::command]
pub fn set_notifications(state: State<'_, AppState>, enabled: bool) -> AppResult<()> {
    state.update_settings(|s| s.notifications = enabled)?;
    if enabled {
        notify::request_permission();
    }
    Ok(())
}

#[tauri::command]
pub async fn notification_permission() -> AppResult<notify::Permission> {
    Ok(notify::permission().await)
}

#[tauri::command]
pub fn open_notification_settings() -> AppResult<()> {
    tauri_plugin_opener::open_url(notify::SYSTEM_SETTINGS_URL, None::<&str>)
        .map_err(|e| AppError::Message(format!("Could not open System Settings: {e}")))
}

// --------------------------------------------------------------- sessions

/// List sessions for the sidebar. On a blocking thread: this reads and parses
/// every session's meta.json, and the frontend re-runs it on each run-state
/// change — doing that on the main thread stutters the window mid-stream.
#[tauri::command]
pub async fn list_sessions(state: State<'_, AppState>) -> AppResult<Vec<SessionMeta>> {
    let sessions = state.sessions.clone();
    tokio::task::spawn_blocking(move || Ok(sessions.list()?))
        .await
        .map_err(join_err)?
}

#[tauri::command]
pub fn create_session(
    state: State<'_, AppState>,
    title: Option<String>,
    project_id: Option<String>,
) -> AppResult<NewTask> {
    let settings = state.settings()?;
    let model_id = settings.active_model().map(|m| m.id.clone());
    // A task born in a project starts with the project's folders. A
    // folder that has vanished since it was added fails HERE, blaming the
    // project and naming where to fix it — the first-run failure blamed
    // the task's folders, so every next task in the project broke
    // identically with nothing pointing at the source (unit review).
    let seed_grants = match project_id.as_deref() {
        Some(id) => {
            let project = projects::get(&state.root, id)?;
            for folder in &project.grants {
                if !std::path::Path::new(folder).is_dir() {
                    // Both exits are named: fix the project, or step out
                    // of it — with a project window open, the sidebar's
                    // New task creates in that project too (user ruling),
                    // so this must not read as a wall (fix-round review).
                    return Err(AppError::Message(format!(
                        "A folder in the “{}” project no longer exists: {folder}. \
                         Fix the project's folders (its Edit button) before starting new tasks in it, \
                         or close the project window to start a task outside it.",
                        project.name
                    )));
                }
            }
            project.grants
        }
        None => Vec::new(),
    };
    let profile_id = state.active_profile_id()?;
    let title = title.as_deref().unwrap_or(sessions::DEFAULT_TITLE);
    // New task never leaves a blank task behind (user ruling, 2026-08-27):
    // the store recycles the newest blank in ANY profile under its own id
    // — nothing set on it carries over, folders included — and sweeps the
    // rest only once the fresh task exists, each re-judged under the
    // lock. A blank has never run, so there is nothing to cancel.
    let (session, replaced) = state.sessions.fresh_task(
        &profile_id,
        title,
        settings.last_permission_mode,
        model_id.as_deref(),
        project_id,
        seed_grants,
    )?;
    let session = match settings
        .last_search_provider_id
        .clone()
        .filter(|id| settings.search_provider(id).is_some())
    {
        Some(id) => state.sessions.update_meta(&session.id, |m| {
            m.search_provider_id = Some(id.clone());
            true
        })?,
        None => session,
    };
    Ok(NewTask { session, replaced })
}

#[tauri::command]
pub fn rename_session(
    state: State<'_, AppState>,
    session_id: String,
    title: String,
) -> AppResult<SessionMeta> {
    Ok(state.sessions.rename(&session_id, &title)?)
}

#[tauri::command]
pub fn delete_session(
    app: AppHandle,
    state: State<'_, AppState>,
    session_id: String,
) -> AppResult<()> {
    state.cancel_run(&session_id);
    state.sessions.delete(&session_id)?;
    state.forget_session(&session_id);
    notify::forget(&app, &state, &session_id);
    Ok(())
}

/// Branch: a new session holding the parent's history up to and including
/// `entry_id`, linked back to it. On a blocking thread for the same reason
/// as [`get_transcript`] — it reads (and copies) the whole parent log.
#[tauri::command]
pub async fn branch_session(
    state: State<'_, AppState>,
    session_id: String,
    entry_id: String,
    title: String,
) -> AppResult<SessionMeta> {
    let sessions = state.sessions.clone();
    tokio::task::spawn_blocking(move || Ok(sessions.branch(&session_id, &entry_id, &title)?))
        .await
        .map_err(join_err)?
}

/// A session's log, with the engine's own account of which step answered
/// each user message — so the transcript draws a queued message where the
/// model met it without re-deriving replay's placement rule (queueing
/// unit review: two definitions of one rule, in two languages).
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Transcript {
    pub entries: Vec<SessionEntry>,
    /// User entry id → the assistant entry that answered it. A queued
    /// message absent here is still waiting.
    pub answered: std::collections::HashMap<String, String>,
    /// Assistant entry id → what each of its calls' rows says, by the
    /// call's position in the step.
    pub labels: std::collections::HashMap<String, Vec<String>>,
    /// The log holds an open interaction — replay's pending, the same
    /// fact the send decision reads — so a message sent now queues
    /// behind it. The view draws the card when the log lets it; when it
    /// cannot (a decision with no result, a question it cannot parse),
    /// this is what tells it to offer Continue instead of an idle
    /// composer over a queue nothing will drain.
    pub waiting: bool,
    /// The files this task has changed, as the log's accepted calls name
    /// them, and the count of tool results in the log that produced the
    /// list: the engine's file-changed events carry the same pair, and the
    /// view keeps whichever it saw with the higher count.
    pub changed: Vec<String>,
    pub changed_version: u64,
    /// Finished reply's entry id → the files the task changed since the
    /// finished reply before it: the reply's file cards.
    pub files: std::collections::HashMap<String, Vec<CardFile>>,
}

/// One file on a reply's cards.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CardFile {
    pub path: String,
    /// Whether its kind is one a card opens and pictures; any other is
    /// listed with Reveal in Finder alone.
    pub opens: bool,
    /// What kind of file it is, in the words a card shows.
    pub kind: String,
    /// Changed in an earlier turn that did not finish, not in the turn
    /// this reply closed.
    pub earlier: bool,
}

/// A reply's files as its cards need them.
fn card_files(files: Vec<edge_core::agent::changes::ReplyFile>) -> Vec<CardFile> {
    files
        .into_iter()
        .map(|file| {
            let path = std::path::Path::new(&file.path);
            CardFile {
                opens: crate::thumbnail::opens(path),
                kind: crate::thumbnail::kind(path),
                path: file.path,
                earlier: file.earlier,
            }
        })
        .collect()
}

/// Read a session's full log. On a blocking thread because transcripts grow
/// without bound and this runs on every session open — a synchronous command
/// would do that file read on the main thread.
#[tauri::command]
pub async fn get_transcript(
    state: State<'_, AppState>,
    session_id: String,
) -> AppResult<Transcript> {
    let sessions = state.sessions.clone();
    tokio::task::spawn_blocking(move || {
        let entries = sessions.entries(&session_id)?;
        let replayed = edge_core::storage::replay::replay(&entries);
        let logged = edge_core::agent::changes::from_log(&entries, &ToolRegistry::standard());
        let labels = ToolRegistry::wording().action_labels(&entries);
        Ok(Transcript {
            entries,
            waiting: replayed.pending.is_some(),
            answered: replayed.answered,
            labels,
            changed: logged.list,
            changed_version: logged.version,
            files: logged
                .by_reply
                .into_iter()
                .map(|(reply, paths)| (reply, card_files(paths)))
                .collect(),
        })
    })
    .await
    .map_err(join_err)?
}

// ------------------------------------------------------------------- runs

/// Append a user message. The reply says whether it is queued — behind a
/// run live in this process or an open card — or a fresh message the
/// caller now drives; the decision is the appender's, under the session
/// lock, and reads the log (no runtime is built, no keychain touched).
/// The file work runs on a blocking thread.
#[tauri::command]
pub async fn send_message(
    state: State<'_, AppState>,
    session_id: String,
    content: String,
) -> AppResult<SentMessage> {
    // Refused before the message is saved: a saved message with no run
    // behind it offers no Continue, so it would have to be sent again.
    let meta = state.sessions.load_meta(&session_id)?;
    let settings = state.settings()?;
    settings
        .check_agreed()
        .map_err(|refused| AppError::Message(refused.into()))?;
    crate::updates::check_floor(&settings)?;
    settings
        .sendable_model(meta.model_id.as_deref())
        .map_err(|reason| AppError::Message(reason.into()))?;
    let appender = state.appender();
    let sessions = state.sessions.clone();
    tokio::task::spawn_blocking(move || {
        let sent = appender.append_user(&session_id, &content)?;
        // An unnamed session takes its title from the first thing the user
        // asked for. Interim until agent-authored titles land; a failure
        // here must not fail the send.
        let _ = sessions.auto_title(&session_id, &sessions::derive_title(&content));
        Ok(sent)
    })
    .await
    .map_err(join_err)?
}

/// Drive the session until it goes idle or parks on an interaction,
/// streaming engine events to the caller's channel as they happen.
#[tauri::command]
pub async fn run_turn(
    app: AppHandle,
    state: State<'_, AppState>,
    session_id: String,
    on_event: Channel<AgentEvent>,
) -> AppResult<SessionStatus> {
    drive(&app, &state, &session_id, on_event, Drive::Continue).await
}

/// Answer a parked approval card and carry the run on from there.
#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn resolve_approval(
    app: AppHandle,
    state: State<'_, AppState>,
    session_id: String,
    request_id: String,
    approved: bool,
    message: Option<String>,
    remember: bool,
    on_event: Channel<AgentEvent>,
) -> AppResult<SessionStatus> {
    drive(
        &app,
        &state,
        &session_id,
        on_event,
        Drive::Approval {
            request_id,
            approved,
            message,
            remember,
        },
    )
    .await
}

/// Answer (or skip) a parked question card and carry the run on from there.
/// `call_id` and `questions` name the card being answered — the id AND
/// the exact question set displayed, because models reuse call ids — so
/// a submit that races a card swap cannot answer questions the user has
/// not seen. `answers` maps each question's text to the chosen label or
/// free text; `None` means the user skipped.
#[tauri::command]
pub async fn answer_question(
    app: AppHandle,
    state: State<'_, AppState>,
    session_id: String,
    call_id: String,
    questions: AskUserArgs,
    answers: Option<serde_json::Value>,
    on_event: Channel<AgentEvent>,
) -> AppResult<SessionStatus> {
    drive(
        &app,
        &state,
        &session_id,
        on_event,
        Drive::Answer {
            call_id,
            questions,
            answers,
        },
    )
    .await
}

/// How to get the session moving: continue from wherever it is, or first
/// settle the interaction it is parked on.
enum Drive {
    Continue,
    Approval {
        /// The card this decision answers. The engine rejects a stale id,
        /// so a click aimed at a superseded card cannot answer the
        /// replacement the user has not seen.
        request_id: String,
        approved: bool,
        message: Option<String>,
        remember: bool,
    },
    Answer {
        /// The card this submit answers: the ask_user call id AND the
        /// question set the user saw (models reuse call ids, so the id
        /// alone cannot name a card; mirrors `Approval::request_id`).
        call_id: String,
        questions: AskUserArgs,
        answers: Option<serde_json::Value>,
    },
}

/// The one place a run is started. Owns the run claim and the event
/// forwarder; the returned status serializes to the same snake_case string
/// the frontend's SessionStatus union switches on.
///
/// The end of the run is decided under the run-table lock: a quiet log is
/// re-read there, and either the run drives on (a message landed after its
/// last read — queued behind it, so it must be answered by it) or it is
/// finished and its claim released in the same critical section. A send
/// takes that lock to decide "queued", so no message can be queued behind
/// a run that will not come back for it.
async fn drive(
    app: &AppHandle,
    state: &State<'_, AppState>,
    session_id: &str,
    on_event: Channel<AgentEvent>,
    how: Drive,
) -> AppResult<SessionStatus> {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<AgentEvent>();
    let mut runtime = build_runtime(state, session_id, Some(tx))?;

    // Claim the session before doing any work; a refusal here means another
    // run is already live and this one must not touch the log.
    let claim = state.register_run(session_id, runtime.cancel_token())?;
    notify::run_started(app, state, session_id);

    // Forward engine events as they arrive rather than batching at the end —
    // the transcript streams. What the run showed on its way (the last card's
    // tier, an error) comes back with the forwarder for the notification.
    let rows = app.clone();
    let forwarder = tokio::spawn(async move {
        let mut seen = notify::Seen::default();
        let mut announced: Option<SessionStatus> = None;
        while let Some(event) = rx.recv().await {
            seen.note(&event);
            let status_changed = match event {
                AgentEvent::TaskState { state } if announced != Some(state) => {
                    announced = Some(state);
                    true
                }
                _ => false,
            };
            let _ = on_event.send(event);
            if status_changed {
                notify::rows_changed(&rows);
            }
        }
        seen
    });

    let mut how = Some(how);
    let outcome = loop {
        // The first pass settles the interaction the call is about; every
        // later pass (a message found at the end) just continues.
        let stepped = match how.take().unwrap_or(Drive::Continue) {
            Drive::Continue => runtime.resume_step().await,
            Drive::Approval {
                request_id,
                approved,
                message,
                remember,
            } => {
                runtime
                    .resolve_approval_step(Some(&request_id), approved, message, remember)
                    .await
            }
            Drive::Answer {
                call_id,
                questions,
                answers,
            } => {
                runtime
                    .answer_question_step(
                        Some(AnsweredQuestions {
                            call_id: &call_id,
                            questions: &questions,
                        }),
                        answers,
                    )
                    .await
            }
        };
        let ended = match stepped {
            Ok(RunOutcome::Quiet) => state.end_run(&claim, || {
                if runtime.needs_turn()? {
                    Ok(None)
                } else {
                    Ok(Some(runtime.finish_run()?))
                }
            }),
            // Parked, or finished inside by a stop or an error: the status
            // is on disk. A message sent AFTER the run ended — newer than
            // the one the engine's finish recorded — was marked queued
            // only because this claim was still listed: drive on for it
            // rather than release and leave it queued behind a run that is
            // gone. Everything the finish already saw waits for the next
            // send, as a Stop promises; and each finish records anew, so
            // a reply that keeps failing cannot loop on the same message.
            // A Stop spent the token: the run drives on under a fresh one,
            // handed to the run table; an error left it live, and it stays.
            Ok(RunOutcome::Ended(status)) => state.end_run(&claim, || {
                if status != SessionStatus::Idle || runtime.user_sent_after_finish()?.is_none() {
                    return Ok(Some(status));
                }
                if runtime.cancel_token().is_cancelled() {
                    state.renew_token(&claim, || runtime.restart_cancel())?;
                }
                Ok(None)
            }),
            Err(e) => {
                let _ = state.end_run(&claim, || Ok(Some(SessionStatus::Idle)));
                // A `running` this run leaves behind is a cut-off run.
                let settled = state.sessions.update_meta(session_id, |m| {
                    if m.status == SessionStatus::Running {
                        m.status = SessionStatus::Interrupted;
                        true
                    } else {
                        false
                    }
                });
                if let Err(write) = settled {
                    tracing::warn!(task = %session_id, error = %write, "a cut-off run could not be marked interrupted");
                }
                break Err(AppError::from(e));
            }
        };
        match ended {
            Ok(None) => continue,
            Ok(Some(status)) => break Ok(status),
            Err(e) => break Err(e),
        }
    };

    drop(claim); // already released under the lock; the guard's drop is a no-op
    let stopped = runtime.cancel_token().is_cancelled();
    drop(runtime); // closes the sender so the forwarder can finish
    let seen = forwarder.await.unwrap_or_default();
    notify::after_run(app, state, session_id, outcome.is_err(), seen, stopped);

    outcome
}

#[tauri::command]
pub fn stop_task(state: State<'_, AppState>, session_id: String) -> AppResult<bool> {
    Ok(state.cancel_run(&session_id))
}

/// The provider a model's requests go through, its key read from the
/// keychain. Blocks while the keychain answers.
fn model_provider(
    secrets: &dyn SecretStore,
    model: &ModelConfig,
) -> Arc<dyn edge_core::provider::Provider> {
    if !model.has_api_key {
        return Arc::new(OpenAiCompat::new(model.base_url.clone(), None));
    }
    if !key_may_travel(&model.base_url) {
        return Arc::new(edge_core::provider::Unavailable(KEY_NEEDS_HTTPS.into()));
    }
    match secrets.get(&model_account(&model.id)) {
        Ok(key) => Arc::new(OpenAiCompat::new(model.base_url.clone(), Some(key))),
        Err(e) => Arc::new(edge_core::provider::Unavailable(format!(
            "The API key for {} could not be read from your keychain ({e}). \
             Replace it in Settings › Models.",
            model.label
        ))),
    }
}

/// Assemble a runtime for a session from current settings. Rebuilt per call
/// so a model or mode change takes effect on the next turn, and so parked
/// state always comes from the log rather than memory.
fn build_runtime(
    state: &State<'_, AppState>,
    session_id: &str,
    events: Option<tokio::sync::mpsc::UnboundedSender<AgentEvent>>,
) -> AppResult<SessionRuntime> {
    let settings = state.settings()?;
    settings
        .check_agreed()
        .map_err(|refused| AppError::Message(refused.into()))?;
    crate::updates::check_floor(&settings)?;
    let meta = state.sessions.load_meta(session_id)?;

    let model = settings
        .task_model(meta.model_id.as_deref())
        .map_err(|reason| AppError::Message(reason.into()))?;

    // A key that cannot be read stops the run at its first model call, not
    // here: approvals and answers build this runtime too, and a card must
    // stay answerable while the key is unreadable.
    // A model selected before its check found that its server refuses
    // tools: the run says so at its first model call.
    let model_provider = if model.tool_use == ToolUse::Unsupported {
        Arc::new(edge_core::provider::Unavailable(settings::NO_TOOLS.into()))
    } else {
        model_provider(state.secrets.as_ref(), model)
    };

    let guard = task_guard(state, &meta)?;
    // Clone-before-first-mutation backups live and die with the session.
    let backup = Arc::new(BackupStore::new(
        state.root.session_dir(session_id),
        guard.roots().to_vec(),
    ));
    // TMPDIR is per session, not app-global: a confined command's card
    // promises reads and writes only in this task's folders, so two tasks
    // must not share a scratch space one could stage data into for the
    // other to pick up. Lives and dies with the session dir.
    let tmp_dir = state.root.session_dir(session_id).join("tmp");
    std::fs::create_dir_all(&tmp_dir).map_err(|e| AppError::Message(e.to_string()))?;
    let ctx = ToolCtx {
        guard,
        trasher: Arc::new(SystemTrasher),
        backup,
        tmp_dir,
        pdf: state.pdf(),
    };

    // Same rule as the profile: the session's own project. A DELETED
    // project simply stops contributing (its delete dialog said so); a
    // project whose file cannot be READ is different — running without
    // its standing instructions would silently drop rules like "never
    // touch X", so that run refuses by name (fix-round review).
    let project_instructions = match meta.project_id.as_deref() {
        None => String::new(),
        Some(id) => match projects::get(&state.root, id) {
            Ok(project) => project.effective_instructions(),
            Err(sessions::StorageError::NotFound(_)) => String::new(),
            Err(e) => {
                // Plain remedy first, file path for anyone repairing it,
                // parser detail last (live run, 2026-08-23: the detail
                // led, and "the project's file" named nothing).
                let file = state.root.project_dir(id).join("project.json");
                return Err(AppError::Message(format!(
                    "This task's project can't be read, so its instructions can't be applied. \
                     It appears in the sidebar's Projects list as an unreadable project — remove it there \
                     to keep working (its tasks stay), or repair its file: {} ({e}).",
                    file.display()
                )));
            }
        },
    };

    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let events = events.unwrap_or(tx);

    let mut registry = ToolRegistry::standard().with_skills(state.skills.clone());
    if let Some(engine) = state.docengine() {
        registry = registry.with_docengine(engine);
    }
    let provider = meta
        .search_provider_id
        .as_deref()
        .and_then(|id| settings.search_provider(id))
        .cloned();
    if let (false, Some(provider)) = (model.searches_web, provider) {
        let key = state
            .secrets
            .get(&search_account(&provider.id))
            .map_err(|e| {
                AppError::Message(format!(
                    "The API key for {} could not be read from your keychain ({e}). \
                     Replace it in Settings › Web search, or set this task's search to Off.",
                    provider.kind.display_name()
                ))
            })?;
        registry = registry.with_web(Arc::new(HttpSearch::new(provider.kind, key)));
    }

    Ok(SessionRuntime::load(
        session_id,
        state.sessions.clone(),
        model_provider,
        Arc::new(registry),
        ctx,
        PermissionGate::new(meta.permission_mode),
        RuntimeConfig {
            model: model.model.clone(),
            temperature: Some(model.temperature),
            // The session's own profile, not whichever is active now: a
            // task keeps the instructions it was started under.
            profile_instructions: state
                .profiles()?
                .iter()
                .find(|p| p.id == meta.profile_id)
                .map(|p| p.effective_instructions())
                .unwrap_or_default(),
            project_instructions,
            model_searches_web: model.searches_web,
            thinking: model.thinking,
            skills: state.skills.clone(),
        },
        events,
    )?)
}

// --------------------------------------------------------------- profiles

// ------------------------------------------------------------- projects

/// Create or update a project. Folder paths are vetted here with the same
/// rules as attaching a folder to a task, and stored canonical — the
/// project's folders become new tasks' sandboxes verbatim.
#[tauri::command]
pub fn save_project(
    state: State<'_, AppState>,
    mut project: Project,
) -> AppResult<ProjectsListing> {
    // Folders already stored on the project pass through verbatim — they
    // were vetted when they were added, and re-vetting them here let a
    // temporarily unmounted volume block an unrelated rename (unit
    // review). Only paths NEW to the project are vetted, with the same
    // rules as attaching a folder to a task, and stored canonical.
    let existing = projects::get(&state.root, &project.id)
        .map(|p| p.grants)
        .unwrap_or_default();
    let mut grants: Vec<String> = Vec::new();
    for path in &project.grants {
        let canonical = if existing.contains(path) {
            path.clone()
        } else {
            validate_working_folder(&state, path)?
        };
        if !grants.contains(&canonical) {
            grants.push(canonical);
        }
    }
    project.grants = grants;
    projects::save(&state.root, &project)?;
    Ok(projects::scan(&state.root)?)
}

/// Delete a project. Its tasks stay — history intact, their `project_id`
/// simply stops resolving — and their future runs no longer receive the
/// project's instructions. The UI's dialog states exactly that (user
/// ruling, 2026-08-23).
#[tauri::command]
pub fn delete_project(
    state: State<'_, AppState>,
    project_id: String,
) -> AppResult<ProjectsListing> {
    // Works for a damaged project too — the id gate and the directory
    // are all deletion needs, so the sidebar's "unreadable project" row
    // can remove it.
    projects::delete(&state.root, &project_id)?;
    Ok(projects::scan(&state.root)?)
}

// ------------------------------------------------------------- profiles

#[tauri::command]
pub fn list_profiles(state: State<'_, AppState>) -> AppResult<Vec<Profile>> {
    state.profiles()
}

#[tauri::command]
pub fn save_profile(state: State<'_, AppState>, profile: Profile) -> AppResult<Vec<Profile>> {
    state.update_profiles(|profiles| {
        match profiles.iter_mut().find(|p| p.id == profile.id) {
            Some(existing) => *existing = profile,
            None => profiles.push(profile),
        }
        profiles.clone()
    })
}

/// What a profile move hands back in one reply: the profiles as they
/// stand, every task (the moved ones changed owner in place, keeping
/// their order), the active profile — removing the active one re-aims
/// it at the profile that took its tasks — and, when the move could not
/// finish, the problem in the user's words. The reply carries the
/// outcome EVEN THEN (third round): the lists are what disk has, so the
/// frontend never re-reads to work out what a failure left behind. The
/// command fails outright only when nothing changed (a refused request)
/// or when the final read of the lists itself failed.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProfileChange {
    pub profiles: Vec<Profile>,
    pub sessions: Vec<SessionMeta>,
    pub active_profile_id: String,
    pub problem: Option<String>,
}

/// The reply after a move. The session list is a full read of every
/// meta.json, so it happens on a blocking thread like `list_sessions`.
async fn profile_change(
    state: &State<'_, AppState>,
    problem: Option<String>,
) -> AppResult<ProfileChange> {
    let sessions = state.sessions.clone();
    let listed = tokio::task::spawn_blocking(move || sessions.list())
        .await
        .map_err(join_err)??;
    Ok(ProfileChange {
        profiles: state.profiles()?,
        sessions: listed,
        active_profile_id: state.active_profile_id()?,
        problem,
    })
}

/// A move that could not finish, in the user's terms: what moved, what
/// could not, what was kept, and what to do. Every arm says whether the
/// profile survived.
fn explain_move(e: sessions::StorageError, target: &str, kept: Option<&str>) -> String {
    let kept_line = kept
        .map(|name| format!(" The “{name}” profile was kept."))
        .unwrap_or_default();
    match e {
        sessions::StorageError::MoveIncomplete {
            moved,
            total,
            failed,
            title,
            source,
        } => {
            let others = match failed {
                1 => String::new(),
                2 => " and 1 other".to_string(),
                n => format!(" and {} others", n - 1),
            };
            let noun = if total == 1 { "task" } else { "tasks" };
            let those = if failed == 1 {
                "that task can be"
            } else {
                "those tasks can be"
            };
            format!(
                "Moved {moved} of {total} {noun} to “{target}”; couldn't update “{title}”{others}: {source}.\
                 {kept_line} Try again once {those} written."
            )
        }
        other => format!("Nothing was moved: {other}.{kept_line} Try again."),
    }
}

/// Remove a profile, moving its tasks to another one first (user ruling,
/// 2026-08-23: the dialog names the count and offers a destination —
/// never silent orphaning). The tasks move BEFORE the profile goes, so a
/// move that cannot finish keeps the profile; the reply says what moved
/// and what did not. The move itself runs on a blocking thread: it reads
/// and rewrites every one of the profile's meta.json files.
#[tauri::command]
pub async fn delete_profile(
    state: State<'_, AppState>,
    profile_id: String,
    move_tasks_to: String,
) -> AppResult<ProfileChange> {
    let profiles = state.profiles()?;
    // The app always keeps at least one profile so sessions have an owner.
    if profiles.len() <= 1 {
        return Err(AppError::Message(
            "There has to be at least one profile.".into(),
        ));
    }
    let Some(removed) = profiles.iter().find(|p| p.id == profile_id) else {
        return Err(AppError::Message("That profile no longer exists.".into()));
    };
    let Some(target) = profiles
        .iter()
        .find(|p| p.id == move_tasks_to && p.id != profile_id)
    else {
        return Err(AppError::Message(
            "Choose a different profile to move its tasks to.".into(),
        ));
    };
    let sessions = state.sessions.clone();
    let (from, to) = (profile_id.clone(), target.id.clone());
    let moved =
        tokio::task::spawn_blocking(move || sessions.move_tasks(|m| m.profile_id == from, &to))
            .await
            .map_err(join_err)?;
    let problem = match moved {
        Err(e) => Some(explain_move(e, &target.name, Some(&removed.name))),
        Ok(_) => match state.remove_profile_record(&profile_id, &move_tasks_to) {
            Ok(None) => None,
            // Removed and moved; only the switch of the active profile
            // failed. Say exactly that.
            Ok(Some(e)) => Some(format!(
                "“{}” was removed and its tasks moved to “{}”, but the active profile could not be switched: {e}.",
                removed.name, target.name
            )),
            // The tasks are already the target's; a failure HERE must say
            // so, or the user reads "nothing happened" over a profile that
            // now owns nothing.
            Err(e) => Some(format!(
                "Its tasks were moved to “{}”, but the “{}” profile could not be removed: {e}. Try again.",
                target.name, removed.name
            )),
        },
    };
    profile_change(&state, problem).await
}

/// Adopt every task whose profile no longer exists into `profile_id`. A
/// task can lose its profile without anyone deleting one — a lost
/// profiles.json (the 2026-08-28 /tmp purge left six such tasks) — and
/// those rows sit in the sidebar marked "Unknown profile" until the
/// user says where they belong. User-driven from the Profiles pane,
/// never automatic: which profile inherits them is their call.
#[tauri::command]
pub async fn adopt_orphaned_tasks(
    state: State<'_, AppState>,
    profile_id: String,
) -> AppResult<ProfileChange> {
    let profiles = state.profiles()?;
    let Some(target) = profiles.iter().find(|p| p.id == profile_id) else {
        return Err(AppError::Message("That profile no longer exists.".into()));
    };
    let known: std::collections::HashSet<String> = profiles.iter().map(|p| p.id.clone()).collect();
    let sessions = state.sessions.clone();
    let to = target.id.clone();
    let moved = tokio::task::spawn_blocking(move || {
        sessions.move_tasks(|m| !known.contains(&m.profile_id), &to)
    })
    .await
    .map_err(join_err)?;
    let problem = moved.err().map(|e| explain_move(e, &target.name, None));
    profile_change(&state, problem).await
}

#[tauri::command]
pub fn set_active_profile(state: State<'_, AppState>, profile_id: String) -> AppResult<()> {
    state.update_settings(|s| s.active_profile_id = Some(profile_id))
}

// --------------------------------------------------------------- settings

#[tauri::command]
pub fn get_settings(state: State<'_, AppState>) -> AppResult<AppSettings> {
    state.settings()
}

/// Switch a task's supervision mode from the composer chip. Applies from
/// the next drive (the gate is rebuilt from meta per call) and becomes the
/// default new tasks start on.
#[tauri::command]
pub fn set_permission_mode(
    state: State<'_, AppState>,
    session_id: String,
    mode: PermissionMode,
) -> AppResult<SessionMeta> {
    let meta = state.sessions.update_meta(&session_id, |m| {
        if m.permission_mode == mode {
            false
        } else {
            m.permission_mode = mode;
            true
        }
    })?;
    state.update_settings(|s| s.last_permission_mode = mode)?;
    Ok(meta)
}

// ---------------------------------------------------------------- backups

/// The Settings backups line: the size figure, and the retention window
/// so the copy can never drift from what the GC actually enforces.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BackupStats {
    pub total_bytes: u64,
    pub retention_days: u32,
}

fn stats_for(sessions_dir: &std::path::Path) -> BackupStats {
    BackupStats {
        total_bytes: edge_core::sandbox::backup::total_bytes(sessions_dir),
        retention_days: (edge_core::sandbox::backup::RETENTION.as_secs() / 86_400) as u32,
    }
}

/// On a blocking thread: this walks every session's backup tree, which can
/// hold real gigabytes on non-APFS volumes.
#[tauri::command]
pub async fn backup_stats(state: State<'_, AppState>) -> AppResult<BackupStats> {
    let dir = state.root.sessions_dir();
    tokio::task::spawn_blocking(move || stats_for(&dir))
        .await
        .map_err(join_err)
}

/// The Settings "Clear now": every session's backups, gone at once.
/// Sessions themselves are untouched. Blocking thread for the same reason
/// as the stats walk.
#[tauri::command]
pub async fn clear_backups(state: State<'_, AppState>) -> AppResult<BackupStats> {
    let dir = state.root.sessions_dir();
    tokio::task::spawn_blocking(move || {
        edge_core::sandbox::backup::clear(&dir);
        stats_for(&dir)
    })
    .await
    .map_err(join_err)
}

/// Open a session's backups folder in Finder — restore is Finder-level by
/// design (copy the file back out). Opened, not revealed: revealing selects
/// the folder inside the session directory, stranding the user among
/// meta.json and session.jsonl, clicks away from their files.
#[tauri::command]
pub fn reveal_backups(state: State<'_, AppState>, session_id: String) -> AppResult<()> {
    // Ensure the session exists; never mint directories for arbitrary ids.
    state.sessions.load_meta(&session_id)?;
    let dir = state.root.session_dir(&session_id).join("backups");
    std::fs::create_dir_all(&dir).map_err(|e| AppError::Message(e.to_string()))?;
    tauri_plugin_opener::open_path(&dir, None::<&str>).map_err(|e| AppError::Message(e.to_string()))
}

/// The name the save panel suggests for a task's transcript.
fn transcript_file_name(title: &str) -> String {
    const MAX_BYTES: usize = 251;
    let cleaned: String = title
        .chars()
        .map(|c| {
            if c == '/' || c == ':' || c.is_control() {
                ' '
            } else {
                c
            }
        })
        .collect();
    let joined = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    let visible = joined.trim_start_matches(['.', ' ']);
    let mut end = visible.len().min(MAX_BYTES);
    while !visible.is_char_boundary(end) {
        end -= 1;
    }
    let stem = visible[..end].trim_end();
    format!("{}.md", if stem.is_empty() { "Transcript" } else { stem })
}

/// Ask where to save a task's transcript and write it there. False when
/// the user cancels.
#[tauri::command]
pub async fn export_transcript(
    window: tauri::Window,
    title: String,
    text: String,
) -> AppResult<bool> {
    use tauri_plugin_dialog::DialogExt as _;
    let name = transcript_file_name(&title);
    tokio::task::spawn_blocking(move || {
        let Some(chosen) = window
            .dialog()
            .file()
            .set_parent(&window)
            .set_title("Export transcript")
            .set_file_name(name)
            .add_filter("Markdown", &["md"])
            .blocking_save_file()
        else {
            return Ok(false);
        };
        let path = chosen
            .into_path()
            .map_err(|e| AppError::Message(e.to_string()))?;
        std::fs::write(&path, text).map_err(|e| AppError::Message(e.to_string()))?;
        Ok(true)
    })
    .await
    .map_err(join_err)?
}

// ----------------------------------------------------------------- skills

#[tauri::command]
pub async fn list_skills(state: State<'_, AppState>) -> AppResult<Vec<SkillSummary>> {
    let dirs = state.skills.clone();
    tokio::task::spawn_blocking(move || skills::listing(&dirs))
        .await
        .map_err(join_err)
}

/// "Duplicate to My Skills": the bundled skill's folder copied into the
/// user's, where it can be edited and is used in its place.
#[tauri::command]
pub async fn duplicate_skill(
    state: State<'_, AppState>,
    name: String,
) -> AppResult<Vec<SkillSummary>> {
    let dirs = state.skills.clone();
    tokio::task::spawn_blocking(move || {
        skills::duplicate_bundled(&dirs, &name).map_err(AppError::Message)?;
        Ok(skills::listing(&dirs))
    })
    .await
    .map_err(join_err)?
}

/// One listed skill, whole, for the Skills pane to show.
#[tauri::command]
pub async fn read_skill(
    state: State<'_, AppState>,
    origin: skills::Origin,
    name: String,
) -> AppResult<skills::SkillText> {
    let dirs = state.skills.clone();
    tokio::task::spawn_blocking(move || {
        skills::shown(&dirs, origin, &name).map_err(AppError::Message)
    })
    .await
    .map_err(join_err)?
}

/// Select one of the user's own skills in Finder, to edit it.
#[tauri::command]
pub async fn reveal_skill(
    app: AppHandle,
    state: State<'_, AppState>,
    name: String,
) -> AppResult<()> {
    let dir =
        skills::folder_of(&state.skills, skills::Origin::User, &name).map_err(AppError::Message)?;
    reveal_in_finder(&app, dir).await
}

/// Open the user's skills folder in Finder, making it first if needed.
#[tauri::command]
pub fn reveal_skills_folder(state: State<'_, AppState>) -> AppResult<()> {
    let dir = &state.skills.user;
    std::fs::create_dir_all(dir).map_err(|e| AppError::Message(e.to_string()))?;
    tauri_plugin_opener::open_path(dir, None::<&str>).map_err(|e| AppError::Message(e.to_string()))
}

// ----------------------------------------------------------------- grants

fn mru_grants(state: &State<'_, AppState>) -> AppResult<Vec<GrantRecord>> {
    let mut list = state.grants()?;
    grants::sort_mru(&mut list);
    Ok(list)
}

#[tauri::command]
pub fn list_grants(state: State<'_, AppState>) -> AppResult<Vec<GrantRecord>> {
    mru_grants(&state)
}

/// Remove a persistent grant. Existing sessions that attached this folder
/// keep their access — the user granted it to them explicitly; what revoking
/// removes is the no-dialog shortcut for future attaches.
#[tauri::command]
pub fn revoke_grant(state: State<'_, AppState>, path: String) -> AppResult<Vec<GrantRecord>> {
    state.update_grants(|g| {
        grants::revoke(g, &path);
    })?;
    mru_grants(&state)
}

/// What an attach returns: the task's new scope plus the refreshed
/// persistent-grant list, in one round trip — two calls would give the
/// frontend a window in which the two disagree.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AttachOutcome {
    pub meta: SessionMeta,
    /// Most recently used first.
    pub grants: Vec<GrantRecord>,
}

/// Attach a folder to a task — the only way any folder enters any sandbox.
/// `persist` is the dialog's "Always allow": it additionally records the
/// folder in grants.json so future attaches skip the dialog.
#[tauri::command]
pub fn attach_folder(
    state: State<'_, AppState>,
    session_id: String,
    path: String,
    persist: bool,
) -> AppResult<AttachOutcome> {
    let canonical = validate_working_folder(&state, &path)?;

    // Session must exist before anything is persisted anywhere.
    state.sessions.load_meta(&session_id)?;

    // grants.json is written first: it is the fallible step, and it must
    // fail *before* the sandbox widens, not after — a task whose scope grew
    // while the command reported an error would leave the model with access
    // the chip never showed.
    state.update_grants(|g| {
        if persist {
            grants::upsert(g, &canonical);
        } else {
            // Quick-picking an already-persisted folder counts as use; a
            // session-only attach must never create a standing grant.
            grants::touch(g, &canonical);
        }
    })?;
    let meta = state.sessions.update_meta(&session_id, |meta| {
        if meta.session_grants.contains(&canonical) {
            false
        } else {
            meta.session_grants.push(canonical.clone());
            true
        }
    })?;
    Ok(AttachOutcome {
        meta,
        grants: mru_grants(&state)?,
    })
}

/// Remove a folder from a task's scope. The next turn's sandbox and prompt
/// no longer include it; grants.json is untouched. A detach of a folder
/// that isn't attached writes nothing — it must not bump the task in the
/// recency-ordered sidebar.
#[tauri::command]
pub fn detach_folder(
    state: State<'_, AppState>,
    session_id: String,
    path: String,
) -> AppResult<SessionMeta> {
    state
        .sessions
        .update_meta(&session_id, |meta| {
            let before = meta.session_grants.len();
            meta.session_grants.retain(|p| p != &path);
            meta.session_grants.len() != before
        })
        .map_err(Into::into)
}

// -------------------------------------------------------------- rail

#[tauri::command]
pub fn set_rail_open(state: State<'_, AppState>, open: bool) -> AppResult<()> {
    state.update_settings(|s| s.rail_open = open)
}

/// One of a task's stored folders as it stands: its real path when it can
/// be read through, or the sentence that says why not — it has vanished,
/// or it contains the app's own data. One set of sentences for the run and
/// the rail, computed once per request.
struct FolderState {
    stored: String,
    state: Result<std::path::PathBuf, String>,
}

fn folder_states(grants: &[String], data_root: &std::path::Path) -> Vec<FolderState> {
    grants
        .iter()
        .map(|folder| {
            let state = if !std::path::Path::new(folder).is_dir() {
                Err(format!(
                    "A working folder for this task no longer exists: {folder}. \
                     Restore it, or remove it from the task's folders."
                ))
            } else {
                match std::fs::canonicalize(folder) {
                    Err(e) => Err(format!("“{folder}” can't be used: {e}")),
                    Ok(canonical) if overlaps(&canonical, data_root) => Err(format!(
                        "A working folder for this task contains Edge Cowork's own data: {folder}. \
                         Remove it from the task's folders — and from its project, if it came from one."
                    )),
                    Ok(canonical) => Ok(canonical),
                }
            };
            FolderState {
                stored: folder.clone(),
                state,
            }
        })
        .collect()
}

/// The stored folder `raw` is or sits beneath, by the folder's stored path
/// or its real one — the model is given the real one — ranked by the length
/// of the path that matched, so a folder attached inside another is judged
/// as itself and a long alias for a parent cannot outrank it. None for a
/// path no folder holds.
fn folder_of<'a>(states: &'a [FolderState], raw: &str) -> Option<&'a FolderState> {
    let under = |root: &str| {
        raw == root
            || raw
                .strip_prefix(root)
                .is_some_and(|rest| rest.starts_with('/'))
    };
    states
        .iter()
        .filter_map(|f| {
            if under(&f.stored) {
                return Some((f, f.stored.len()));
            }
            let real = f.state.as_ref().ok()?.to_string_lossy();
            under(&real).then(|| (f, real.len()))
        })
        .max_by_key(|(_, matched)| *matched)
        .map(|(f, _)| f)
}

/// The folders the rail may read through: every attached folder that is in
/// place and clear of the app's data, by its real path. A run needs all of
/// them ([`task_guard`]); a glance needs whichever are there, so a folder
/// that has vanished takes nothing else with it, a link from one folder
/// into another still resolves, and a folder whose path has since come to
/// run through a link is still known by where it really is.
fn usable_roots(states: &[FolderState]) -> Vec<std::path::PathBuf> {
    states
        .iter()
        .filter_map(|f| f.state.as_ref().ok().cloned())
        .collect()
}

/// The rail's guard for one request: the stored folder `raw` sits in must
/// be showable, and the guard spans every usable folder. Pure, and run on
/// the blocking task with the listing: every path resolution here is disk
/// work that must not sit on the command runtime's thread.
fn rail_guard(grants: &[String], data_root: &std::path::Path, raw: &str) -> AppResult<PathGuard> {
    let states = folder_states(grants, data_root);
    let Some(folder) = folder_of(&states, raw) else {
        return Err(AppError::Message(format!(
            "“{raw}” isn't in this task's folders."
        )));
    };
    if let Err(problem) = &folder.state {
        return Err(AppError::Message(problem.clone()));
    }
    PathGuard::new(usable_roots(&states)).map_err(|e| AppError::Message(e.to_string()))
}

/// What Reveal selects: the entry as the guard resolves it — a link is
/// followed, and refused when it leads out of the task's folders — and it
/// must exist, since Finder is asked to select it.
fn reveal_target(guard: &PathGuard, raw: &str) -> AppResult<std::path::PathBuf> {
    let target = guard
        .resolve(raw)
        .map_err(|e| AppError::Message(e.to_string()))?;
    std::fs::metadata(&target).map_err(|e| {
        AppError::Message(match e.kind() {
            std::io::ErrorKind::NotFound => "This file is no longer here.".to_string(),
            _ => format!("{raw}: {e}"),
        })
    })?;
    Ok(target)
}

/// Select an entry of the task's folders in Finder. Same guard as the
/// listing: nothing outside the task's folders can be reached from here,
/// through a link included.
#[tauri::command]
pub async fn reveal_path(
    app: AppHandle,
    state: State<'_, AppState>,
    session_id: String,
    path: String,
) -> AppResult<()> {
    let target = task_file(&state, &session_id, path).await?;
    reveal_in_finder(&app, target).await
}

/// An entry of the task's folders, as the guard resolves it.
async fn task_file(
    state: &State<'_, AppState>,
    session_id: &str,
    path: String,
) -> AppResult<std::path::PathBuf> {
    let meta = state.sessions.load_meta(session_id)?;
    let data_root = canonical_data_root(state)?;
    tokio::task::spawn_blocking(move || {
        let guard = rail_guard(&meta.session_grants, &data_root, &path)?;
        reveal_target(&guard, &path)
    })
    .await
    .map_err(join_err)?
}

/// Select `target` in Finder: an AppKit call, made where AppKit expects it.
async fn reveal_in_finder(app: &AppHandle, target: std::path::PathBuf) -> AppResult<()> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    app.run_on_main_thread(move || {
        let _ = tx.send(
            tauri_plugin_opener::reveal_item_in_dir(&target)
                .map_err(|e| AppError::Message(e.to_string())),
        );
    })
    .map_err(|e| AppError::Message(e.to_string()))?;
    rx.await
        .map_err(|_| AppError::Message("the reveal was dropped before it ran".into()))?
}

/// The first page of one file on a reply's cards, as the file is now, or
/// nothing when the card already holds it (`have` is the mark of the
/// picture it holds). Same guard as Reveal.
#[tauri::command]
pub async fn file_picture(
    state: State<'_, AppState>,
    session_id: String,
    path: String,
    have: Option<String>,
) -> AppResult<Option<crate::thumbnail::Picture>> {
    let target = task_file(&state, &session_id, path).await?;
    tokio::task::spawn_blocking(move || {
        if !(target.is_file() && crate::thumbnail::opens(&target)) {
            return Ok(Some(crate::thumbnail::Picture {
                picture: None,
                awaits_results: false,
                mark: String::new(),
            }));
        }
        crate::thumbnail::picture(&target, have.as_deref())
            .map_err(|e| AppError::Message(e.to_string()))
    })
    .await
    .map_err(join_err)?
}

/// Open a file of the task's folders in its own program. Only the kinds
/// a card opens: a default program would run a script.
#[tauri::command]
pub async fn open_file(
    state: State<'_, AppState>,
    session_id: String,
    path: String,
) -> AppResult<()> {
    let target = task_file(&state, &session_id, path.clone()).await?;
    tokio::task::spawn_blocking(move || {
        if !(target.is_file() && crate::thumbnail::opens(&target)) {
            return Err(AppError::Message(format!(
                "“{path}” isn't a kind of file the app opens. Use Reveal in Finder."
            )));
        }
        tauri_plugin_opener::open_path(&target, None::<&str>)
            .map_err(|e| AppError::Message(e.to_string()))
    })
    .await
    .map_err(join_err)?
}

/// The key goes to the keychain; settings hold only whether one exists.
#[tauri::command]
pub async fn save_model_config(
    state: State<'_, AppState>,
    config: ModelConfig,
    key: KeyChange,
) -> AppResult<AppSettings> {
    state.save_model(config, key).await
}

/// Delete a model config, dropping its key with it rather than orphaning it
/// in the keychain. Async because keychain calls can block on the OS, and a
/// synchronous command would take that wait on the main thread.
#[tauri::command]
pub async fn delete_model_config(
    state: State<'_, AppState>,
    config_id: String,
) -> AppResult<AppSettings> {
    let secrets = state.secrets.clone();
    let account = model_account(&config_id);
    tokio::task::spawn_blocking(move || {
        let _ = secrets.delete(&account);
    })
    .await
    .map_err(join_err)?;
    state.update_settings(|s| {
        s.remove_model(&config_id);
        s.clone()
    })
}

#[tauri::command]
pub fn choose_model(
    state: State<'_, AppState>,
    session_id: Option<String>,
    config_id: String,
) -> AppResult<Option<SessionMeta>> {
    state.choose_model(session_id.as_deref(), &config_id)
}

static ONE_CHECK_AT_A_TIME: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Check whether a model can call the app's tools and store what was
/// found. An error is the reason the check could not tell; nothing is
/// stored then. Checks wait for one another, so adding several models
/// does not load them all at once.
#[tauri::command]
pub async fn check_tool_use(
    state: State<'_, AppState>,
    config_id: String,
) -> AppResult<AppSettings> {
    let _turn = ONE_CHECK_AT_A_TIME.lock().await;
    let settings = state.settings()?;
    let Some(model) = settings
        .model_configs
        .iter()
        .find(|m| m.id == config_id)
        .cloned()
    else {
        return Ok(settings);
    };
    let secrets = state.secrets.clone();
    let for_provider = model.clone();
    let provider =
        tokio::task::spawn_blocking(move || model_provider(secrets.as_ref(), &for_provider))
            .await
            .map_err(join_err)?;
    let result = tool_check::check_tool_use(
        provider.as_ref(),
        &model.model,
        model.temperature,
        model.thinking,
        tool_check::CHECK_LIMIT,
    )
    .await
    .map_err(|e| AppError::Message(e.to_string()))?;
    state.update_settings(|s| {
        s.record_tool_use(&model.id, &model.base_url, &model.model, result);
        s.clone()
    })
}

// ------------------------------------------------------------ web search

#[tauri::command]
pub async fn add_search_provider(
    state: State<'_, AppState>,
    kind: SearchKind,
    api_key: String,
) -> AppResult<AppSettings> {
    let key = api_key.trim().to_string();
    if key.is_empty() {
        return Err(AppError::Message("Enter the provider's API key.".into()));
    }
    if state.settings()?.search_provider_of_kind(kind).is_some() {
        return Err(AppError::Message(format!(
            "{} is already set up. Replace its key instead of adding it again.",
            kind.display_name()
        )));
    }
    let id = new_id();
    let account = search_account(&id);
    let secrets = state.secrets.clone();
    tokio::task::spawn_blocking(move || {
        secrets
            .set(&account, &key)
            .map_err(|e| AppError::Message(e.to_string()))
    })
    .await
    .map_err(join_err)??;
    state.update_settings(|s| {
        s.search_providers.push(SearchProviderConfig {
            id: id.clone(),
            kind,
        });
        s.clone()
    })
}

#[tauri::command]
pub async fn set_search_api_key(
    state: State<'_, AppState>,
    provider_id: String,
    api_key: String,
) -> AppResult<AppSettings> {
    let key = api_key.trim().to_string();
    if key.is_empty() {
        return Err(AppError::Message("Enter the provider's API key.".into()));
    }
    if state.settings()?.search_provider(&provider_id).is_none() {
        return Err(AppError::Message(
            "This search provider is no longer set up.".into(),
        ));
    }
    let account = search_account(&provider_id);
    let secrets = state.secrets.clone();
    tokio::task::spawn_blocking(move || {
        secrets
            .set(&account, &key)
            .map_err(|e| AppError::Message(e.to_string()))
    })
    .await
    .map_err(join_err)??;
    state.settings()
}

#[tauri::command]
pub async fn delete_search_provider(
    state: State<'_, AppState>,
    provider_id: String,
) -> AppResult<AppSettings> {
    let account = search_account(&provider_id);
    let secrets = state.secrets.clone();
    tokio::task::spawn_blocking(move || {
        let _ = secrets.delete(&account);
    })
    .await
    .map_err(join_err)?;
    state.update_settings(|s| {
        s.remove_search_provider(&provider_id);
        s.clone()
    })
}

#[tauri::command]
pub fn set_search_provider(
    state: State<'_, AppState>,
    session_id: String,
    provider_id: Option<String>,
) -> AppResult<SessionMeta> {
    if let Some(id) = provider_id.as_deref()
        && state.settings()?.search_provider(id).is_none()
    {
        return Err(AppError::Message(
            "That search provider is no longer set up. Pick another, or add one in Settings › Web search."
                .into(),
        ));
    }
    let meta = state.sessions.update_meta(&session_id, |m| {
        if m.search_provider_id == provider_id {
            false
        } else {
            m.search_provider_id = provider_id.clone();
            true
        }
    })?;
    state.update_settings(|s| s.last_search_provider_id = provider_id)?;
    Ok(meta)
}

// ---------------------------------------------------------------- models

#[tauri::command]
pub async fn detect_local_servers() -> AppResult<Vec<DiscoveredEndpoint>> {
    let bases: Vec<String> = KNOWN_LOCAL_BASES.iter().map(|s| s.to_string()).collect();
    Ok(discovery::probe(&bases).await)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    struct UnreadKeychain;

    impl SecretStore for UnreadKeychain {
        fn get(&self, _: &str) -> Result<String, edge_core::keychain::SecretError> {
            panic!("the keychain was read");
        }
        fn set(&self, _: &str, _: &str) -> Result<(), edge_core::keychain::SecretError> {
            panic!("the keychain was written");
        }
        fn delete(&self, _: &str) -> Result<(), edge_core::keychain::SecretError> {
            panic!("the keychain was written");
        }
    }

    #[tokio::test]
    async fn a_saved_key_for_a_plain_address_elsewhere_is_never_read_or_sent() {
        let mut model = ModelConfig::new_local("C", "http://192.0.2.1/v1", "m");
        model.kind = settings::ModelKind::Cloud;
        model.has_api_key = true;
        let provider = model_provider(&UnreadKeychain, &model);
        let request = edge_core::protocol::ChatRequest {
            model: "m".into(),
            messages: vec![edge_core::protocol::ChatMessage::user("hello")],
            tools: Vec::new(),
            temperature: None,
            reasoning_effort: None,
            text_only: false,
        };
        match provider.chat_stream(&request).await {
            Err(edge_core::provider::ProviderError::Setup(said)) => {
                assert_eq!(said, KEY_NEEDS_HTTPS)
            }
            Err(other) => panic!("{other}"),
            Ok(_) => panic!("sent"),
        }
    }

    fn guard_for(roots: &[&std::path::Path]) -> PathGuard {
        PathGuard::new(roots.iter().map(|r| r.to_path_buf())).unwrap()
    }

    /// The sentence a stored folder gives for `raw`, when it has one.
    fn folder_problem(states: &[FolderState], raw: &str) -> Option<String> {
        folder_of(states, raw)?.state.as_ref().err().cloned()
    }

    #[test]
    fn a_transcript_is_suggested_under_its_title_with_what_a_file_name_cannot_hold_taken_out() {
        assert_eq!(transcript_file_name("Budget review"), "Budget review.md");
        assert_eq!(transcript_file_name("Q1/Q2: totals"), "Q1 Q2 totals.md");
        assert_eq!(
            transcript_file_name("  line\none\ttwo  "),
            "line one two.md"
        );
        assert_eq!(transcript_file_name("..hidden"), "hidden.md");
        assert_eq!(transcript_file_name(". . notes"), "notes.md");
        assert_eq!(transcript_file_name(" / : "), "Transcript.md");
        for long in ["é".repeat(200), "表".repeat(100), "😀".repeat(80)] {
            let name = transcript_file_name(&long);
            assert!(name.len() <= 255, "{} bytes", name.len());
            assert!(long.starts_with(name.trim_end_matches(".md")));
        }
    }

    /// Reveal follows a link inside the task's folders to its target and
    /// refuses one that leads out of them, to nothing, or to no entry.
    #[test]
    fn reveal_follows_a_link_inside_the_folders_and_refuses_the_rest() {
        let tmp = TempDir::new().unwrap();
        let inside = tmp.path().join("inside");
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(inside.join("2026-q3")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(inside.join("2026-q3").join("notes.md"), "hello").unwrap();
        std::os::unix::fs::symlink(inside.join("2026-q3/notes.md"), inside.join("latest.md"))
            .unwrap();
        std::os::unix::fs::symlink(&outside, inside.join("archive")).unwrap();
        std::os::unix::fs::symlink(inside.join("gone"), inside.join("dangling")).unwrap();
        let guard = guard_for(&[&inside]);
        let canonical = std::fs::canonicalize(&inside).unwrap();
        assert_eq!(
            reveal_target(&guard, inside.join("latest.md").to_str().unwrap()).unwrap(),
            canonical.join("2026-q3").join("notes.md")
        );
        assert_eq!(
            reveal_target(&guard, inside.to_str().unwrap()).unwrap(),
            canonical
        );
        assert!(reveal_target(&guard, inside.join("archive").to_str().unwrap()).is_err());
        assert!(reveal_target(&guard, inside.join("dangling").to_str().unwrap()).is_err());
        assert!(reveal_target(&guard, inside.join("nothing-here").to_str().unwrap()).is_err());
        assert!(reveal_target(&guard, outside.to_str().unwrap()).is_err());
    }

    /// Reviewers' cases: the model is given a folder's real path, so a file
    /// it wrote is found by the stored spelling or the real one, and Reveal
    /// resolves it either way; and the match is ranked by the path that
    /// matched, so a long alias for a parent cannot outrank the nested
    /// folder that owns a path — a vanished nested folder still names
    /// itself.
    #[test]
    fn a_path_is_found_by_its_folder_s_stored_or_real_path_and_the_longest_match_wins() {
        let tmp = TempDir::new().unwrap();
        let data_root = tmp.path().join("data");
        std::fs::create_dir_all(&data_root).unwrap();
        let data_root = std::fs::canonicalize(&data_root).unwrap();
        let ok = tmp.path().join("ok");
        std::fs::create_dir_all(&ok).unwrap();
        let alias = tmp.path().join("a-long-alias-name-for-the-same-folder");
        std::os::unix::fs::symlink(&ok, &alias).unwrap();
        std::fs::write(ok.join("notes.md"), "n").unwrap();
        let aliased: Vec<String> = vec![alias.to_string_lossy().into_owned()];
        let real = std::fs::canonicalize(&ok).unwrap();
        let by_real = format!("{}/notes.md", real.display());
        let by_alias = format!("{}/notes.md", alias.display());
        let guard = rail_guard(&aliased, &data_root, &by_real).unwrap();
        assert_eq!(
            reveal_target(&guard, &by_real).unwrap(),
            real.join("notes.md")
        );
        let guard = rail_guard(&aliased, &data_root, &by_alias).unwrap();
        assert_eq!(
            reveal_target(&guard, &by_alias).unwrap(),
            real.join("notes.md")
        );

        let vanished = real.join("app");
        let both: Vec<String> = vec![
            alias.to_string_lossy().into_owned(),
            vanished.to_string_lossy().into_owned(),
        ];
        let message = rail_guard(
            &both,
            &data_root,
            &format!("{}/notes.md", vanished.display()),
        )
        .unwrap_err()
        .to_string();
        assert!(
            message.contains("no longer exists")
                && message.contains(vanished.to_string_lossy().as_ref()),
            "{message}"
        );
    }

    /// Reviewers' cases across two rounds: the rail's guard is built from
    /// the folders that are there and clear of the app's data; a stored
    /// folder that is not names its own problem for itself and for every
    /// path beneath it; and a folder attached inside another is judged as
    /// itself, never as its parent.
    #[test]
    fn the_rail_reads_through_the_usable_folders_and_a_bad_one_names_itself_for_its_paths() {
        let tmp = TempDir::new().unwrap();
        let data_root = tmp.path().join("data");
        let ok = tmp.path().join("ok");
        let gone = tmp.path().join("gone");
        let inner = data_root.join("inner");
        std::fs::create_dir_all(&ok).unwrap();
        std::fs::create_dir_all(&inner).unwrap();
        let data_root = std::fs::canonicalize(&data_root).unwrap();
        let grants: Vec<String> = [&ok, &gone, &inner]
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        let states = folder_states(&grants, &data_root);

        assert_eq!(
            usable_roots(&states),
            vec![std::fs::canonicalize(&ok).unwrap()]
        );
        assert!(folder_problem(&states, &grants[0]).is_none());
        assert!(
            folder_problem(&states, &grants[1])
                .unwrap()
                .contains("no longer exists")
        );
        let nested = format!("{}/2026/q3.md", grants[1]);
        assert!(
            folder_problem(&states, &nested)
                .unwrap()
                .contains(&grants[1]),
            "a path beneath a vanished folder names that folder"
        );
        let lookalike = format!("{}x/y", grants[1]);
        assert!(folder_problem(&states, &lookalike).is_none());
        assert!(folder_problem(&states, &format!("{}/sub", grants[0])).is_none());
        assert!(
            folder_problem(&states, &grants[2])
                .unwrap()
                .contains("own data")
        );
        assert!(folder_problem(&states, "/elsewhere").is_none());

        let guard = rail_guard(&grants, &data_root, &grants[0]).unwrap();
        assert!(guard.resolve(&grants[0]).is_ok());
        assert!(
            guard.resolve(&grants[1]).is_err(),
            "a vanished folder is no root"
        );
        assert!(
            rail_guard(&grants, &data_root, &nested)
                .unwrap_err()
                .to_string()
                .contains("no longer exists")
        );
        assert!(
            rail_guard(&grants, &data_root, &grants[2])
                .unwrap_err()
                .to_string()
                .contains("own data")
        );
        assert!(
            rail_guard(&grants, &data_root, "/elsewhere/notes.md")
                .unwrap_err()
                .to_string()
                .contains("“/elsewhere/notes.md” isn't in this task's folders"),
            "a path no folder holds is named"
        );
        // A folder attached inside another: the nested one has vanished,
        // the parent is fine. The nested folder and its paths name the
        // nested folder; the parent's other paths are fine; and the run's
        // whole-task check names the nested folder too.
        let app = tmp.path().join("app");
        std::fs::create_dir_all(app.join("other")).unwrap();
        let docs = app.join("docs");
        let nested_grants: Vec<String> = [&app, &docs]
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        let nested_states = folder_states(&nested_grants, &data_root);
        assert!(
            folder_problem(&nested_states, &nested_grants[1])
                .unwrap()
                .contains(&nested_grants[1])
        );
        assert!(
            folder_problem(&nested_states, &format!("{}/x.md", nested_grants[1]))
                .unwrap()
                .contains(&nested_grants[1])
        );
        assert!(folder_problem(&nested_states, &format!("{}/other", nested_grants[0])).is_none());
        assert!(
            nested_states
                .iter()
                .find_map(|f| f.state.as_ref().err().cloned())
                .unwrap()
                .contains(&nested_grants[1])
        );
    }

    /// The transcript reply spells its fields the way the view reads them.
    /// The version arrived as `changed_version` once, and the view, reading
    /// `changedVersion`, never took a list from a reopened task.
    #[test]
    fn the_transcript_reply_spells_its_fields_as_the_view_reads_them() {
        let reply = Transcript {
            entries: Vec::new(),
            answered: std::collections::HashMap::new(),
            labels: [("a1".to_string(), vec!["Read a.txt".to_string()])].into(),
            waiting: false,
            changed: vec!["/g/check.txt".into()],
            changed_version: 3,
            files: [(
                "a9".to_string(),
                card_files(vec![
                    edge_core::agent::changes::ReplyFile {
                        path: "/g/check.txt".into(),
                        earlier: false,
                    },
                    edge_core::agent::changes::ReplyFile {
                        path: "/g/run.sh".into(),
                        earlier: true,
                    },
                ]),
            )]
            .into(),
        };
        let json = serde_json::to_value(&reply).unwrap();
        assert_eq!(json["changedVersion"], 3);
        assert_eq!(json["labels"]["a1"][0], "Read a.txt");
        assert_eq!(json["changed"][0], "/g/check.txt");
        assert!(json.get("changed_version").is_none());
        assert_eq!(
            json["files"]["a9"],
            serde_json::json!([
                {"path": "/g/check.txt", "opens": true, "kind": "Text", "earlier": false},
                {"path": "/g/run.sh", "opens": false, "kind": "SH file", "earlier": true},
            ])
        );
    }
}
