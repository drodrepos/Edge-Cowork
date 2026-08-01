//! The IPC surface. Commands are thin: they translate frontend requests
//! into `edge-core` calls and stream the engine's events back over a
//! per-run channel.

use std::sync::Arc;

use edge_core::agent::events::AgentEvent;
use edge_core::agent::runtime::{RuntimeConfig, SessionRuntime};
use edge_core::permission::PermissionGate;
use edge_core::provider::discovery::{self, DiscoveredEndpoint, KNOWN_LOCAL_BASES};
use edge_core::provider::openai_compat::OpenAiCompat;
use edge_core::sandbox::{PathGuard, SystemTrasher};
use edge_core::secrets::model_account;
use edge_core::storage::profiles::Profile;
use edge_core::storage::sessions::{SessionEntry, SessionMeta};
use edge_core::storage::settings::{AppSettings, Appearance, ModelConfig};
use edge_core::tools::{ToolCtx, ToolRegistry};
use serde::Serialize;
use tauri::ipc::Channel;
use tauri::{AppHandle, State};

use crate::appearance;
use crate::state::{AppError, AppResult, AppState};

/// Everything the frontend needs on first paint, in one round trip.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Bootstrap {
    pub settings: AppSettings,
    pub profiles: Vec<Profile>,
    pub sessions: Vec<SessionMeta>,
    pub active_profile_id: String,
    pub app_version: String,
}

#[tauri::command]
pub fn get_bootstrap(state: State<'_, AppState>) -> AppResult<Bootstrap> {
    Ok(Bootstrap {
        settings: state.settings()?,
        profiles: state.profiles()?,
        sessions: state.sessions.list()?,
        active_profile_id: state.active_profile_id()?,
        app_version: env!("CARGO_PKG_VERSION").to_string(),
    })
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

// --------------------------------------------------------------- sessions

#[tauri::command]
pub fn list_sessions(state: State<'_, AppState>) -> AppResult<Vec<SessionMeta>> {
    Ok(state.sessions.list()?)
}

#[tauri::command]
pub fn create_session(state: State<'_, AppState>, title: Option<String>) -> AppResult<SessionMeta> {
    let settings = state.settings()?;
    let model_label = settings
        .active_model()
        .map(|m| m.label.clone())
        .unwrap_or_else(|| "(no model configured)".to_string());
    Ok(state.sessions.create(
        title.as_deref().unwrap_or("New task"),
        &state.active_profile_id()?,
        settings.last_permission_mode,
        &model_label,
        None,
    )?)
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
pub fn delete_session(state: State<'_, AppState>, session_id: String) -> AppResult<()> {
    state.cancel_run(&session_id);
    Ok(state.sessions.delete(&session_id)?)
}

#[tauri::command]
pub fn get_transcript(
    state: State<'_, AppState>,
    session_id: String,
) -> AppResult<Vec<SessionEntry>> {
    Ok(state.sessions.entries(&session_id)?)
}

// ------------------------------------------------------------------- runs

#[tauri::command]
pub fn send_message(
    state: State<'_, AppState>,
    session_id: String,
    content: String,
) -> AppResult<()> {
    let mut runtime = build_runtime(&state, &session_id, None)?;
    runtime.send_message(&content)?;
    Ok(())
}

/// Drive the session until it goes idle or parks on an interaction,
/// streaming engine events to the caller's channel as they happen.
#[tauri::command]
pub async fn run_turn(
    state: State<'_, AppState>,
    session_id: String,
    on_event: Channel<AgentEvent>,
) -> AppResult<String> {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<AgentEvent>();
    let mut runtime = build_runtime(&state, &session_id, Some(tx))?;

    state.register_run(&session_id, runtime.cancel_token())?;

    // Forward engine events to the frontend as they arrive rather than
    // batching at the end — the transcript streams.
    let forwarder = tokio::spawn(async move {
        while let Some(event) = rx.recv().await {
            let _ = on_event.send(event);
        }
    });

    let outcome = runtime.run_until_blocked().await;
    state.finish_run(&session_id);
    drop(runtime); // closes the sender so the forwarder can finish
    let _ = forwarder.await;

    let status = outcome?;
    Ok(serde_json::to_value(status)
        .ok()
        .and_then(|v| v.as_str().map(String::from))
        .unwrap_or_else(|| "idle".into()))
}

#[tauri::command]
pub fn stop_task(state: State<'_, AppState>, session_id: String) -> AppResult<bool> {
    Ok(state.cancel_run(&session_id))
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
    let meta = state.sessions.load_meta(session_id)?;

    let model = settings.active_model().ok_or_else(|| {
        AppError::Message("No model is configured yet. Add one in Settings.".into())
    })?;

    let api_key = if model.has_api_key {
        state.secrets.get(&model_account(&model.id)).ok()
    } else {
        None
    };

    // M2 grants no folders yet; the folder-scoped task flow lands in M3, and
    // until then the sandbox simply has nothing in scope.
    let guard = PathGuard::new([]).map_err(|e| AppError::Message(e.to_string()))?;
    let ctx = ToolCtx {
        guard,
        trasher: Arc::new(SystemTrasher),
    };

    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let events = events.unwrap_or(tx);

    Ok(SessionRuntime::load(
        session_id,
        state.sessions.clone(),
        Arc::new(OpenAiCompat::new(model.base_url.clone(), api_key)),
        Arc::new(ToolRegistry::standard()),
        ctx,
        PermissionGate::new(meta.permission_mode),
        RuntimeConfig {
            model: model.model.clone(),
            temperature: Some(model.temperature),
        },
        events,
    )?)
}

// --------------------------------------------------------------- profiles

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

#[tauri::command]
pub fn delete_profile(state: State<'_, AppState>, profile_id: String) -> AppResult<Vec<Profile>> {
    // The app always keeps at least one profile so sessions have an owner.
    if state.profiles()?.len() <= 1 {
        return Err(AppError::Message(
            "There has to be at least one profile.".into(),
        ));
    }
    let remaining = state.update_profiles(|profiles| {
        profiles.retain(|p| p.id != profile_id);
        profiles.clone()
    })?;
    state.update_settings(|s| {
        if s.active_profile_id.as_deref() == Some(profile_id.as_str()) {
            s.active_profile_id = remaining.first().map(|p| p.id.clone());
        }
    })?;
    Ok(remaining)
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

#[tauri::command]
pub fn save_model_config(
    state: State<'_, AppState>,
    config: ModelConfig,
) -> AppResult<AppSettings> {
    state.update_settings(|s| {
        s.upsert_model(config);
        s.clone()
    })
}

#[tauri::command]
pub fn delete_model_config(
    state: State<'_, AppState>,
    config_id: String,
) -> AppResult<AppSettings> {
    // Drop the key with the config it belonged to, rather than orphaning it
    // in the keychain.
    let _ = state.secrets.delete(&model_account(&config_id));
    state.update_settings(|s| {
        s.remove_model(&config_id);
        s.clone()
    })
}

#[tauri::command]
pub fn set_active_model(state: State<'_, AppState>, config_id: String) -> AppResult<()> {
    state.update_settings(|s| s.active_model_id = Some(config_id))
}

/// Store (or clear) a model's API key. The key goes straight to the
/// keychain; only the "a key exists" flag is written to settings.
#[tauri::command]
pub fn set_model_api_key(
    state: State<'_, AppState>,
    config_id: String,
    api_key: Option<String>,
) -> AppResult<AppSettings> {
    let account = model_account(&config_id);
    let stored = match api_key.as_deref().map(str::trim) {
        Some(key) if !key.is_empty() => {
            state
                .secrets
                .set(&account, key)
                .map_err(|e| AppError::Message(e.to_string()))?;
            true
        }
        _ => {
            let _ = state.secrets.delete(&account);
            false
        }
    };
    state.update_settings(|s| {
        if let Some(model) = s.model_configs.iter_mut().find(|m| m.id == config_id) {
            model.has_api_key = stored;
        }
        s.clone()
    })
}

// ---------------------------------------------------------------- models

#[tauri::command]
pub async fn detect_local_servers(
    state: State<'_, AppState>,
) -> AppResult<Vec<DiscoveredEndpoint>> {
    let mut bases: Vec<String> = KNOWN_LOCAL_BASES.iter().map(|s| s.to_string()).collect();
    bases.extend(state.settings()?.custom_endpoints);
    bases.sort();
    bases.dedup();
    Ok(discovery::probe(&bases).await)
}

#[tauri::command]
pub async fn add_custom_endpoint(
    state: State<'_, AppState>,
    base_url: String,
) -> AppResult<Vec<String>> {
    let base = base_url.trim().trim_end_matches('/').to_string();
    if base.is_empty() {
        return Err(AppError::Message("Enter a base URL.".into()));
    }
    // Probe before saving so a typo surfaces immediately instead of showing
    // up later as an empty model list.
    discovery::list_models(&base)
        .await
        .map_err(|e| AppError::Message(format!("Could not reach {base}: {e}")))?;
    state.update_settings(|s| {
        if !s.custom_endpoints.contains(&base) {
            s.custom_endpoints.push(base.clone());
        }
        s.custom_endpoints.clone()
    })
}
