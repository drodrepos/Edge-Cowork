//! Updates: the opt-in answer, the daily check, the download, the
//! restart, and the safe version floor. The engine holds every fact the
//! screens show and hands them over whole on each change.

use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use edge_core::storage::settings::AppSettings;
use semver::Version;
use serde::Serialize;
use tauri::{AppHandle, Emitter as _, Manager as _};
use tauri_plugin_updater::{Error as UpdaterError, Update, Updater, UpdaterExt as _};
use tokio::sync::Notify;

use crate::state::{AppError, AppResult, AppState};

const EVENT: &str = "updates://state";
const DAY_MS: u64 = 24 * 60 * 60 * 1000;
const TICK: Duration = Duration::from_secs(60 * 60);
const TIMEOUT: Duration = Duration::from_secs(30);
const PROGRESS_EVERY: Duration = Duration::from_millis(150);
const MANIFEST_SUFFIX: &str = "/latest/download/latest.json";
#[cfg(debug_assertions)]
const ENDPOINT_ENV: &str = "EDGE_UPDATE_ENDPOINT";

pub const OFFLINE: &str = "Couldn't reach GitHub. Check your internet connection and try again.";
pub const BLOCKED: &str = "Edge Cowork needs to update before it can continue.";

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum Status {
    Unknown,
    UpToDate,
    Available {
        version: String,
    },
    Downloading {
        version: String,
        done: u64,
        total: Option<u64>,
    },
    Ready {
        version: String,
    },
    Installing {
        version: String,
    },
}

impl Status {
    fn version(&self) -> Option<&str> {
        match self {
            Status::Unknown | Status::UpToDate => None,
            Status::Available { version }
            | Status::Downloading { version, .. }
            | Status::Ready { version }
            | Status::Installing { version } => Some(version),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateState {
    pub status: Status,
    pub checking: bool,
    pub error: Option<String>,
    pub checks: Option<bool>,
    pub last_checked: Option<u64>,
    pub floor: Option<String>,
    pub notes_url: Option<String>,
    pub releases_url: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum RestartOutcome {
    Restarting,
    TaskRunning,
    Failed,
}

struct Inner {
    status: Status,
    checking: bool,
    error: Option<String>,
    update: Option<Update>,
    bytes: Option<Vec<u8>>,
}

pub struct Updates {
    inner: Mutex<Inner>,
    busy: tokio::sync::Mutex<()>,
    wake: Notify,
}

impl Updates {
    pub fn new(settings: &AppSettings) -> Self {
        Self {
            inner: Mutex::new(Inner {
                status: resting_status(settings, &running()),
                checking: false,
                error: None,
                update: None,
                bytes: None,
            }),
            busy: tokio::sync::Mutex::new(()),
            wake: Notify::new(),
        }
    }

    fn guard(&self) -> MutexGuard<'_, Inner> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

static RUNNING: OnceLock<Version> = OnceLock::new();

/// Records the version the updater compares against, from the app's
/// configuration, so the screens and the floor use the same one.
pub fn set_running(version: Version) {
    let _ = RUNNING.set(version);
}

fn running() -> Version {
    RUNNING.get().cloned().unwrap_or_else(|| {
        Version::parse(env!("CARGO_PKG_VERSION")).expect("the app's own version is semver")
    })
}

fn now_ms() -> u64 {
    edge_core::storage::now_ms()
}

fn newer(version: &str, than: &Version) -> bool {
    Version::parse(version).is_ok_and(|v| v > *than)
}

/// A check is due a day after the last one that succeeded, or at once
/// when there was none or the clock has gone back past it.
pub fn due(last: Option<u64>, now: u64) -> bool {
    match last {
        None => true,
        Some(at) => now < at || now - at >= DAY_MS,
    }
}

/// The floor the running copy is below, if any.
fn floor_above(settings: &AppSettings, running: &Version) -> Option<String> {
    settings
        .update_floor
        .as_ref()
        .filter(|floor| newer(floor, running))
        .cloned()
}

pub fn check_floor(settings: &AppSettings) -> AppResult<()> {
    match floor_above(settings, &running()) {
        Some(_) => Err(AppError::Message(BLOCKED.into())),
        None => Ok(()),
    }
}

pub fn blocked(settings: &AppSettings) -> bool {
    floor_above(settings, &running()).is_some()
}

/// The floor kept after a check: the higher of the one held and the one
/// reported, where a reported floor above the version on offer is ignored,
/// since no update could clear it.
fn raised_floor(held: Option<&str>, reported: Option<&str>, offered: &str) -> Option<String> {
    let held_version = held.and_then(|h| Version::parse(h).ok());
    let reported = reported.and_then(|r| {
        let version = Version::parse(r).ok()?;
        let offered = Version::parse(offered).ok()?;
        (version <= offered).then_some((r, version))
    });
    match (held_version, reported) {
        (Some(h), Some((r, v))) if v > h => Some(r.to_string()),
        (None, Some((r, _))) => Some(r.to_string()),
        _ => held.map(str::to_string),
    }
}

fn resting_status(settings: &AppSettings, running: &Version) -> Status {
    match &settings.update_found {
        Some(found) if newer(found, running) => Status::Available {
            version: found.clone(),
        },
        _ if settings.last_update_check.is_some() => Status::UpToDate,
        _ => Status::Unknown,
    }
}

fn release_base_from(endpoint: &str) -> Option<String> {
    endpoint.strip_suffix(MANIFEST_SUFFIX).map(str::to_string)
}

fn endpoint(app: &AppHandle) -> Option<String> {
    #[cfg(debug_assertions)]
    if let Ok(url) = std::env::var(ENDPOINT_ENV) {
        return Some(url);
    }
    app.config()
        .plugins
        .0
        .get("updater")?
        .get("endpoints")?
        .get(0)?
        .as_str()
        .map(str::to_string)
}

fn updater(app: &AppHandle) -> tauri_plugin_updater::Result<Updater> {
    #[allow(unused_mut)]
    let mut builder = app.updater_builder().timeout(TIMEOUT);
    #[cfg(debug_assertions)]
    if let Ok(url) = std::env::var(ENDPOINT_ENV) {
        builder = builder.endpoints(vec![url.parse()?])?;
    }
    builder.build()
}

pub fn snapshot(app: &AppHandle) -> UpdateState {
    let settings = app.state::<AppState>().settings().unwrap_or_default();
    let updates = app.state::<Updates>();
    let inner = updates.guard();
    let base = endpoint(app).as_deref().and_then(release_base_from);
    let notes_url = match (&base, inner.status.version()) {
        (Some(base), Some(version)) => Some(format!("{base}/tag/v{version}")),
        _ => None,
    };
    UpdateState {
        status: inner.status.clone(),
        checking: inner.checking,
        error: inner.error.clone(),
        checks: settings.update_checks,
        last_checked: settings.last_update_check,
        floor: floor_above(&settings, &running()),
        notes_url,
        releases_url: base,
    }
}

fn emit(app: &AppHandle) {
    let _ = app.emit_to("main", EVENT, snapshot(app));
}

fn set(app: &AppHandle, change: impl FnOnce(&mut Inner)) {
    change(&mut app.state::<Updates>().guard());
    emit(app);
}

fn check_message(error: &UpdaterError) -> String {
    match error {
        UpdaterError::Reqwest(_)
        | UpdaterError::Network(_)
        | UpdaterError::ReleaseNotFound
        | UpdaterError::EmptyEndpoints => OFFLINE.into(),
        other => format!("Couldn't check for updates: {other}."),
    }
}

fn download_message(error: &UpdaterError) -> String {
    match error {
        UpdaterError::Reqwest(_) | UpdaterError::Network(_) => {
            "The download stopped. Check your internet connection and try again.".into()
        }
        UpdaterError::Minisign(_)
        | UpdaterError::SignedVersionMismatch { .. }
        | UpdaterError::MissingSignedVersion => {
            "The download did not pass its signature check, so it was not installed.".into()
        }
        other => format!("The download failed: {other}."),
    }
}

fn install_message(error: &impl std::fmt::Display) -> String {
    format!(
        "Couldn't install the update: {error}. If Edge Cowork is not in your Applications folder, move it there and try again."
    )
}

fn record(app: &AppHandle, found: Option<Update>) {
    let version = found.as_ref().map(|u| u.version.clone());
    let reported = found
        .as_ref()
        .and_then(|u| u.raw_json.get("minimum_safe_version"))
        .and_then(|v| v.as_str())
        .map(str::to_string);
    let now = now_ms();
    if let Err(e) = app.state::<AppState>().update_settings(|s| {
        s.last_update_check = Some(now);
        s.update_found = version.clone();
        if let Some(offered) = &version {
            s.update_floor = raised_floor(s.update_floor.as_deref(), reported.as_deref(), offered);
        }
    }) {
        tracing::warn!(error = %e, "update check result not saved");
    }
    let updates = app.state::<Updates>();
    let mut inner = updates.guard();
    match found {
        Some(update) => {
            let same = inner.status.version() == Some(update.version.as_str())
                && !matches!(inner.status, Status::Available { .. });
            if !same {
                inner.status = Status::Available {
                    version: update.version.clone(),
                };
                inner.bytes = None;
            }
            inner.update = Some(update);
        }
        None => {
            inner.status = Status::UpToDate;
            inner.update = None;
            inner.bytes = None;
        }
    }
}

/// Runs one check with the busy lock held. A failure leaves the record of
/// the last good check as it was.
async fn check_locked(app: &AppHandle) -> Result<(), String> {
    let result = match updater(app) {
        Ok(updater) => updater.check().await,
        Err(e) => Err(e),
    };
    match result {
        Ok(found) => {
            record(app, found);
            Ok(())
        }
        Err(e) => {
            tracing::info!(error = %e, "update check failed");
            Err(check_message(&e))
        }
    }
}

async fn download_locked(app: &AppHandle) -> Result<(), String> {
    let held = app.state::<Updates>().guard().update.clone();
    let update = match held {
        Some(update) => update,
        None => {
            check_locked(app).await?;
            app.state::<Updates>()
                .guard()
                .update
                .clone()
                .ok_or_else(|| "Edge Cowork is up to date.".to_string())?
        }
    };
    let version = update.version.clone();
    set(app, |inner| {
        inner.status = Status::Downloading {
            version: version.clone(),
            done: 0,
            total: None,
        }
    });
    let mut done = 0u64;
    let mut shown = Instant::now();
    let result = update
        .download(
            |chunk, total| {
                done += chunk as u64;
                if shown.elapsed() >= PROGRESS_EVERY {
                    shown = Instant::now();
                    set(app, |inner| {
                        inner.status = Status::Downloading {
                            version: version.clone(),
                            done,
                            total,
                        }
                    });
                }
            },
            || {},
        )
        .await;
    let updates = app.state::<Updates>();
    let mut inner = updates.guard();
    match result {
        Ok(bytes) => {
            inner.bytes = Some(bytes);
            inner.status = Status::Ready { version };
            Ok(())
        }
        Err(e) => {
            tracing::info!(error = %e, "update download failed");
            inner.status = Status::Available { version };
            Err(download_message(&e))
        }
    }
}

/// Installs the downloaded update and restarts into it. Returns only on
/// failure; the update stays ready to try again.
async fn install_locked(app: &AppHandle) -> Result<(), String> {
    let (update, bytes) = {
        let updates = app.state::<Updates>();
        let inner = updates.guard();
        (inner.update.clone(), inner.bytes.clone())
    };
    let (Some(update), Some(bytes)) = (update, bytes) else {
        return Err("The update has not been downloaded.".into());
    };
    let version = update.version.clone();
    set(app, |inner| {
        inner.status = Status::Installing {
            version: version.clone(),
        }
    });
    let installed = tauri::async_runtime::spawn_blocking(move || {
        update.install(&bytes).map_err(|e| install_message(&e))
    })
    .await
    .unwrap_or_else(|e| Err(install_message(&e)));
    match installed {
        Ok(()) => {
            app.request_restart();
            Ok(())
        }
        Err(message) => {
            tracing::warn!(%message, "update install failed");
            app.state::<Updates>().guard().status = Status::Ready { version };
            Err(message)
        }
    }
}

fn finish(app: &AppHandle, outcome: Result<(), String>) -> UpdateState {
    set(app, |inner| {
        inner.checking = false;
        inner.error = outcome.err();
    });
    snapshot(app)
}

fn checks_wanted(app: &AppHandle) -> bool {
    app.state::<AppState>().settings().is_ok_and(|s| {
        s.agreed() && s.update_checks == Some(true) && due(s.last_update_check, now_ms())
    })
}

/// Looks at launch and every hour; checks when checks are on and a day
/// has passed since the last good one, so a failed check is tried again
/// within the hour.
pub async fn schedule(app: AppHandle) {
    loop {
        if checks_wanted(&app) {
            let updates = app.state::<Updates>();
            if let Ok(_busy) = updates.busy.try_lock() {
                let quiet = matches!(
                    updates.guard().status,
                    Status::Unknown | Status::UpToDate | Status::Available { .. }
                );
                if quiet && checks_wanted(&app) && check_locked(&app).await.is_ok() {
                    emit(&app);
                }
            }
        }
        let updates = app.state::<Updates>();
        tokio::select! {
            _ = tokio::time::sleep(TICK) => {}
            _ = updates.wake.notified() => {}
        }
    }
}

#[tauri::command]
pub fn get_update_state(app: AppHandle) -> UpdateState {
    snapshot(&app)
}

#[tauri::command]
pub fn set_update_checks(app: AppHandle, enabled: bool) -> AppResult<UpdateState> {
    app.state::<AppState>()
        .update_settings(|s| s.update_checks = Some(enabled))?;
    if enabled {
        app.state::<Updates>().wake.notify_one();
    }
    emit(&app);
    Ok(snapshot(&app))
}

#[tauri::command]
pub async fn check_for_updates(app: AppHandle) -> AppResult<UpdateState> {
    let updates = app.state::<Updates>();
    let _busy = updates.busy.lock().await;
    set(&app, |inner| {
        inner.checking = true;
        inner.error = None;
    });
    let outcome = check_locked(&app).await;
    Ok(finish(&app, outcome))
}

#[tauri::command]
pub async fn download_update(app: AppHandle) -> AppResult<UpdateState> {
    let updates = app.state::<Updates>();
    let _busy = updates.busy.lock().await;
    set(&app, |inner| inner.error = None);
    let outcome = download_locked(&app).await;
    Ok(finish(&app, outcome))
}

#[tauri::command]
pub async fn restart_to_update(app: AppHandle, force: bool) -> AppResult<RestartOutcome> {
    if !force && app.state::<AppState>().any_running() {
        return Ok(RestartOutcome::TaskRunning);
    }
    let updates = app.state::<Updates>();
    let _busy = updates.busy.lock().await;
    set(&app, |inner| inner.error = None);
    let outcome = install_locked(&app).await;
    let failed = outcome.is_err();
    finish(&app, outcome);
    Ok(if failed {
        RestartOutcome::Failed
    } else {
        RestartOutcome::Restarting
    })
}

/// The floor's one button: download, install and restart, whatever is
/// running.
#[tauri::command]
pub async fn update_now(app: AppHandle) -> AppResult<UpdateState> {
    let updates = app.state::<Updates>();
    let _busy = updates.busy.lock().await;
    set(&app, |inner| inner.error = None);
    let ready = matches!(updates.guard().status, Status::Ready { .. });
    let outcome = async {
        if !ready {
            download_locked(&app).await?;
        }
        install_locked(&app).await
    }
    .await;
    Ok(finish(&app, outcome))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(s: &str) -> Version {
        Version::parse(s).unwrap()
    }

    #[test]
    fn a_check_is_due_a_day_after_the_last_good_one() {
        assert!(due(None, 0));
        assert!(!due(Some(1_000), 1_000 + DAY_MS - 1));
        assert!(due(Some(1_000), 1_000 + DAY_MS));
        assert!(due(Some(5_000), 4_000));
    }

    #[test]
    fn the_floor_only_rises_and_never_past_the_offered_version() {
        assert_eq!(
            raised_floor(None, Some("1.0.1"), "1.0.2"),
            Some("1.0.1".into())
        );
        assert_eq!(
            raised_floor(Some("1.0.1"), Some("1.0.0"), "1.0.2"),
            Some("1.0.1".into())
        );
        assert_eq!(
            raised_floor(Some("1.0.1"), Some("1.0.2"), "1.0.2"),
            Some("1.0.2".into())
        );
        assert_eq!(
            raised_floor(Some("1.0.1"), Some("1.0.3"), "1.0.2"),
            Some("1.0.1".into())
        );
        assert_eq!(raised_floor(None, Some("1.0.3"), "1.0.2"), None);
        assert_eq!(raised_floor(None, None, "1.0.2"), None);
        assert_eq!(raised_floor(None, Some("not a version"), "1.0.2"), None);
    }

    #[test]
    fn only_a_floor_above_the_running_version_blocks() {
        let mut settings = AppSettings::default();
        assert_eq!(floor_above(&settings, &v("1.0.0")), None);
        settings.update_floor = Some("1.0.0".into());
        assert_eq!(floor_above(&settings, &v("1.0.0")), None);
        settings.update_floor = Some("1.0.1".into());
        assert_eq!(floor_above(&settings, &v("1.0.0")), Some("1.0.1".into()));
        assert_eq!(floor_above(&settings, &v("1.0.1")), None);
    }

    #[test]
    fn a_relaunch_remembers_what_the_last_check_found() {
        let mut settings = AppSettings::default();
        assert_eq!(resting_status(&settings, &v("1.0.0")), Status::Unknown);
        settings.last_update_check = Some(1);
        assert_eq!(resting_status(&settings, &v("1.0.0")), Status::UpToDate);
        settings.update_found = Some("1.0.1".into());
        assert_eq!(
            resting_status(&settings, &v("1.0.0")),
            Status::Available {
                version: "1.0.1".into()
            }
        );
        assert_eq!(resting_status(&settings, &v("1.0.1")), Status::UpToDate);
    }

    #[test]
    fn release_pages_come_from_the_manifest_address() {
        assert_eq!(
            release_base_from("https://github.com/o/r/releases/latest/download/latest.json"),
            Some("https://github.com/o/r/releases".into())
        );
        assert_eq!(release_base_from("http://127.0.0.1:9/latest.json"), None);
    }
}
