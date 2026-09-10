//! Notifications: a task that parks or finishes while the app is out of
//! view raises a system notification, a click on it opens the task, and
//! the Dock badge counts the tasks waiting on the user.

use std::cell::RefCell;
use std::ptr::NonNull;
use std::sync::Mutex;

use block2::{DynBlock, RcBlock};
use edge_core::agent::events::AgentEvent;
use edge_core::permission::RiskTier;
use edge_core::storage::sessions::{SessionMeta, SessionStatus, SessionStore};
use objc2::rc::Retained;
use objc2::runtime::{Bool, NSObjectProtocol, ProtocolObject};
use objc2::{AllocAnyThread, DefinedClass, MainThreadMarker, define_class, msg_send};
use objc2_app_kit::NSApplication;
use objc2_foundation::{NSArray, NSBundle, NSDictionary, NSError, NSObject, NSString};
use objc2_user_notifications::{
    UNAuthorizationOptions, UNAuthorizationStatus, UNMutableNotificationContent,
    UNNotificationRequest, UNNotificationResponse, UNNotificationSettings, UNNotificationSound,
    UNUserNotificationCenter, UNUserNotificationCenterDelegate,
};
use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager};

use crate::state::{AppResult, AppState};

pub const SYSTEM_SETTINGS_URL: &str =
    "x-apple.systempreferences:com.apple.Notifications-Settings.extension";

const SESSION_KEY: &str = "session_id";
const MAIN_WINDOW: &str = "main";

/// What the run showed on its way out, kept for the notification's text.
#[derive(Debug, Clone, Copy, Default)]
pub struct Seen {
    tier: Option<RiskTier>,
    failed: bool,
}

impl Seen {
    pub fn note(&mut self, event: &AgentEvent) {
        match event {
            AgentEvent::PermissionRequest { tier, .. } => self.tier = Some(*tier),
            AgentEvent::Error {
                recoverable: false, ..
            } => self.failed = true,
            _ => {}
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ending {
    NeedsApproval(Option<RiskTier>),
    NeedsAnswer,
    Finished,
    Failed,
    Stopped,
}

impl Ending {
    pub fn of(outcome: &AppResult<SessionStatus>, seen: Seen, stopped: bool) -> Self {
        match outcome {
            Ok(SessionStatus::AwaitingApproval) => Self::NeedsApproval(seen.tier),
            Ok(SessionStatus::AwaitingAnswer) => Self::NeedsAnswer,
            Ok(SessionStatus::Idle) if stopped => Self::Stopped,
            Ok(SessionStatus::Idle) if seen.failed => Self::Failed,
            Ok(SessionStatus::Idle) => Self::Finished,
            Ok(SessionStatus::Running | SessionStatus::Interrupted) => Self::Stopped,
            Err(_) => Self::Failed,
        }
    }

    /// The notification's second line; `None` when nothing is sent.
    pub fn body(self) -> Option<&'static str> {
        Some(match self {
            Self::NeedsApproval(Some(RiskTier::Shell)) => "Needs your approval to run a command",
            Self::NeedsApproval(Some(RiskTier::Write)) => "Needs your approval to change files",
            Self::NeedsApproval(Some(RiskTier::Delete)) => "Needs your approval to delete files",
            Self::NeedsApproval(Some(RiskTier::Network)) => "Needs your approval to use the web",
            Self::NeedsApproval(Some(RiskTier::Read)) => "Needs your approval to read files",
            Self::NeedsApproval(Some(RiskTier::Interaction) | None) => "Needs your approval",
            Self::NeedsAnswer => "Has a question for you",
            Self::Finished => "Finished",
            Self::Failed => "Stopped with an error",
            Self::Stopped => return None,
        })
    }
}

/// Where macOS stands on notifications from this app.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Permission {
    Granted,
    Denied,
    Undetermined,
    /// Not running from an app bundle: macOS delivers nothing.
    Unavailable,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct TaskEnded {
    session_id: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct OpenTask {
    session_id: String,
}

/// The Dock badge: tasks stopped on a card or a question.
pub fn badge_count(sessions: &[SessionMeta]) -> usize {
    sessions
        .iter()
        .filter(|m| {
            matches!(
                m.status,
                SessionStatus::AwaitingApproval | SessionStatus::AwaitingAnswer
            )
        })
        .count()
}

pub fn set_badge(app: &AppHandle, count: usize) {
    let Some(window) = app.get_webview_window(MAIN_WINDOW) else {
        tracing::warn!("badge not set: no main window");
        return;
    };
    match window.set_badge_count((count > 0).then_some(count as i64)) {
        Ok(()) => tracing::info!(count, "dock badge set"),
        Err(e) => tracing::warn!(count, error = %e, "dock badge not set"),
    }
}

/// Recount from disk off the calling thread and set the badge.
pub fn refresh_badge(app: &AppHandle, sessions: SessionStore) {
    let app = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        if let Ok(list) = sessions.list() {
            set_badge(&app, badge_count(&list));
        }
    });
}

/// Running from an `.app` bundle. macOS delivers notifications only to
/// bundled apps; the bare dev binary asks for nothing and sends nothing.
fn bundled() -> bool {
    NSBundle::mainBundle()
        .bundlePath()
        .to_string()
        .ends_with(".app")
}

struct Ivars {
    app: AppHandle,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[name = "EdgeCoworkNotificationDelegate"]
    #[ivars = Ivars]
    struct Delegate;

    unsafe impl NSObjectProtocol for Delegate {}

    unsafe impl UNUserNotificationCenterDelegate for Delegate {
        #[unsafe(method(userNotificationCenter:didReceiveNotificationResponse:withCompletionHandler:))]
        fn did_receive(
            &self,
            _center: &UNUserNotificationCenter,
            response: &UNNotificationResponse,
            completion: &DynBlock<dyn Fn()>,
        ) {
            if let Some(session_id) = session_of(response) {
                open_task(&self.ivars().app, &session_id);
            }
            completion.call(());
        }
    }
);

impl Delegate {
    fn new(app: AppHandle) -> Retained<Self> {
        let this = Self::alloc().set_ivars(Ivars { app });
        unsafe { msg_send![super(this), init] }
    }
}

thread_local! {
    /// The delegate for the app's life; the center holds it weakly.
    static DELEGATE: RefCell<Option<Retained<Delegate>>> = const { RefCell::new(None) };
}

fn session_of(response: &UNNotificationResponse) -> Option<String> {
    let info = response.notification().request().content().userInfo();
    let key = NSString::from_str(SESSION_KEY);
    let value = info.objectForKey(key.as_ref())?;
    Some(value.downcast::<NSString>().ok()?.to_string())
}

fn open_task(app: &AppHandle, session_id: &str) {
    if let Some(window) = app.get_webview_window(MAIN_WINDOW) {
        let _ = window.unminimize();
        let _ = window.show();
        let _ = window.set_focus();
    }
    let _ = app.emit(
        "notification://open",
        OpenTask {
            session_id: session_id.to_string(),
        },
    );
}

/// Main thread, at setup: the click handler, and the permission prompt
/// when the toggle is on.
pub fn install(app: &AppHandle, enabled: bool) {
    if !bundled() {
        tracing::info!("notifications: not running from an app bundle, none will be shown");
        return;
    }
    let delegate = Delegate::new(app.clone());
    UNUserNotificationCenter::currentNotificationCenter()
        .setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
    DELEGATE.with(|slot| *slot.borrow_mut() = Some(delegate));
    if enabled {
        request_permission();
    }
}

/// Asks macOS once; a later call with the answer already given returns
/// it without a prompt.
pub fn request_permission() {
    if !bundled() {
        return;
    }
    let handler = RcBlock::new(|granted: Bool, error: *mut NSError| {
        let error = unsafe { error.as_ref() }.map(|e| e.localizedDescription().to_string());
        tracing::info!(
            granted = granted.as_bool(),
            error = error.as_deref().unwrap_or("none"),
            "notification permission answered"
        );
    });
    UNUserNotificationCenter::currentNotificationCenter()
        .requestAuthorizationWithOptions_completionHandler(
            UNAuthorizationOptions::Alert
                | UNAuthorizationOptions::Sound
                | UNAuthorizationOptions::Badge,
            &handler,
        );
}

pub async fn permission() -> Permission {
    if !bundled() {
        return Permission::Unavailable;
    }
    let (tx, rx) = tokio::sync::oneshot::channel();
    {
        let tx = Mutex::new(Some(tx));
        let handler = RcBlock::new(move |settings: NonNull<UNNotificationSettings>| {
            let settings = unsafe { settings.as_ref() };
            let status = settings.authorizationStatus();
            tracing::info!(
                status = status.0,
                badge = settings.badgeSetting().0,
                "notification authorization status"
            );
            if let Some(tx) = tx.lock().ok().and_then(|mut slot| slot.take()) {
                let _ = tx.send(status);
            }
        });
        UNUserNotificationCenter::currentNotificationCenter()
            .getNotificationSettingsWithCompletionHandler(&handler);
    }
    match rx.await {
        Ok(status) if status == UNAuthorizationStatus::Denied => Permission::Denied,
        Ok(status) if status == UNAuthorizationStatus::NotDetermined => Permission::Undetermined,
        Ok(_) => Permission::Granted,
        Err(_) => Permission::Undetermined,
    }
}

fn deliver(session_id: &str, title: &str, body: &str) {
    let content = UNMutableNotificationContent::new();
    content.setTitle(&NSString::from_str(title));
    content.setBody(&NSString::from_str(body));
    content.setSound(Some(&UNNotificationSound::defaultSound()));
    let key = NSString::from_str(SESSION_KEY);
    let value = NSString::from_str(session_id);
    let info = NSDictionary::from_slices(&[&*key], &[&*value]);
    unsafe { content.setUserInfo(&Retained::cast_unchecked::<NSDictionary>(info)) };
    let request = UNNotificationRequest::requestWithIdentifier_content_trigger(
        &NSString::from_str(session_id),
        &content,
        None,
    );
    UNUserNotificationCenter::currentNotificationCenter()
        .addNotificationRequest_withCompletionHandler(&request, None);
}

fn remove_delivered(session_id: &str) {
    let id = NSString::from_str(session_id);
    let ids = NSArray::from_slice(&[&*id]);
    UNUserNotificationCenter::currentNotificationCenter()
        .removeDeliveredNotificationsWithIdentifiers(&ids);
}

/// Main thread only: the app is frontmost and its window can be seen.
fn in_view(app: &AppHandle) -> bool {
    let Some(mtm) = MainThreadMarker::new() else {
        return true;
    };
    let active = NSApplication::sharedApplication(mtm).isActive();
    let shown = app
        .get_webview_window(MAIN_WINDOW)
        .map(|w| w.is_visible().unwrap_or(true) && !w.is_minimized().unwrap_or(false))
        .unwrap_or(false);
    active && shown
}

/// Every run's end: the badge, the list event, and the notification when
/// the user cannot see the app. A task whose run ended in view, or was
/// stopped, loses any notification still showing for it.
pub fn after_run(app: &AppHandle, state: &AppState, session_id: &str, ending: Ending) {
    refresh_badge(app, state.sessions.clone());
    let _ = app.emit(
        "task://ended",
        TaskEnded {
            session_id: session_id.to_string(),
        },
    );
    if !bundled() {
        return;
    }
    let enabled = state.settings().map(|s| s.notifications).unwrap_or(true);
    let Some(body) = ending.body().filter(|_| enabled) else {
        remove_delivered(session_id);
        return;
    };
    let title = state
        .sessions
        .load_meta(session_id)
        .map(|m| m.title)
        .unwrap_or_else(|_| "Task".to_string());
    let handle = app.clone();
    let session_id = session_id.to_string();
    let _ = app.run_on_main_thread(move || {
        if in_view(&handle) {
            remove_delivered(&session_id);
        } else {
            deliver(&session_id, &title, body);
        }
    });
}

/// A deleted task: its notification goes with it, and the badge recounts.
pub fn forget(app: &AppHandle, state: &AppState, session_id: &str) {
    refresh_badge(app, state.sessions.clone());
    if bundled() {
        remove_delivered(session_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::AppError;
    use edge_core::permission::PermissionMode;

    fn seen(tier: Option<RiskTier>, failed: bool) -> Seen {
        Seen { tier, failed }
    }

    #[test]
    fn the_ending_follows_the_status_the_run_settled_on() {
        let idle: AppResult<SessionStatus> = Ok(SessionStatus::Idle);
        assert_eq!(
            Ending::of(&idle, seen(None, false), false),
            Ending::Finished
        );
        assert_eq!(Ending::of(&idle, seen(None, true), false), Ending::Failed);
        assert_eq!(
            Ending::of(&idle, seen(None, false), true),
            Ending::Stopped,
            "a run the user stopped announces nothing"
        );
        assert_eq!(
            Ending::of(
                &Ok(SessionStatus::AwaitingApproval),
                seen(Some(RiskTier::Shell), false),
                false
            ),
            Ending::NeedsApproval(Some(RiskTier::Shell))
        );
        assert_eq!(
            Ending::of(&Ok(SessionStatus::AwaitingAnswer), seen(None, false), false),
            Ending::NeedsAnswer
        );
        assert_eq!(
            Ending::of(&Ok(SessionStatus::Interrupted), seen(None, false), false),
            Ending::Stopped
        );
        let refused: AppResult<SessionStatus> = Err(AppError::Message("no".into()));
        assert_eq!(
            Ending::of(&refused, seen(None, false), false),
            Ending::Failed
        );
    }

    #[test]
    fn the_body_names_what_is_needed_in_plain_words() {
        let cases = [
            (
                Some(RiskTier::Shell),
                "Needs your approval to run a command",
            ),
            (Some(RiskTier::Write), "Needs your approval to change files"),
            (
                Some(RiskTier::Delete),
                "Needs your approval to delete files",
            ),
            (
                Some(RiskTier::Network),
                "Needs your approval to use the web",
            ),
            (Some(RiskTier::Read), "Needs your approval to read files"),
            (None, "Needs your approval"),
        ];
        for (tier, body) in cases {
            assert_eq!(Ending::NeedsApproval(tier).body(), Some(body));
        }
        assert_eq!(Ending::NeedsAnswer.body(), Some("Has a question for you"));
        assert_eq!(Ending::Finished.body(), Some("Finished"));
        assert_eq!(Ending::Failed.body(), Some("Stopped with an error"));
        assert_eq!(Ending::Stopped.body(), None);
    }

    #[test]
    fn what_the_run_showed_is_noted_from_its_events() {
        let mut seen = Seen::default();
        seen.note(&AgentEvent::TextDelta { delta: "hi".into() });
        assert_eq!(seen.tier, None);
        seen.note(&AgentEvent::PermissionRequest {
            request_id: "r".into(),
            call_id: "c".into(),
            tool: "run_command".into(),
            tier: RiskTier::Shell,
            summary: "Run: ls".into(),
            args: serde_json::json!({}),
            destructive: false,
            can_remember: false,
            paused_after: None,
            backup_error: None,
            backup_rearm: false,
            escalation: None,
            trash_detail: None,
        });
        assert_eq!(seen.tier, Some(RiskTier::Shell));
        seen.note(&AgentEvent::Error {
            message: "retrying".into(),
            recoverable: true,
        });
        assert!(!seen.failed, "a recoverable error is not how the run ended");
        seen.note(&AgentEvent::Error {
            message: "gone".into(),
            recoverable: false,
        });
        assert!(seen.failed);
    }

    #[test]
    fn the_badge_counts_tasks_waiting_on_the_user() {
        let tmp = tempfile::TempDir::new().unwrap();
        let store = SessionStore::new(edge_core::storage::paths::DataRoot::at(tmp.path().into()));
        let meta = |status: SessionStatus| {
            let mut meta = store
                .create(
                    "t",
                    "p",
                    PermissionMode::AskEveryTime,
                    "m",
                    None,
                    Vec::new(),
                )
                .unwrap();
            meta.status = status;
            meta
        };
        let list = [
            meta(SessionStatus::AwaitingApproval),
            meta(SessionStatus::AwaitingAnswer),
            meta(SessionStatus::Running),
            meta(SessionStatus::Idle),
            meta(SessionStatus::Interrupted),
        ];
        assert_eq!(badge_count(&list), 2);
        assert_eq!(badge_count(&[]), 0);
    }
}
