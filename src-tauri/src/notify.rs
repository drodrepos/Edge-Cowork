//! Notifications: a task that parks or finishes while the app is out of
//! view raises a system notification, a click on it opens the task, and
//! the Dock badge counts the tasks waiting on the user.

use std::cell::RefCell;
use std::ptr::NonNull;
use std::sync::Mutex;

use block2::{DynBlock, RcBlock};
use edge_core::agent::events::AgentEvent;
use edge_core::permission::RiskTier;
use edge_core::storage::sessions::SessionStatus;
use objc2::rc::Retained;
use objc2::runtime::{Bool, NSObjectProtocol, ProtocolObject};
use objc2::{AllocAnyThread, DefinedClass, MainThreadMarker, define_class, msg_send};
use objc2_app_kit::NSApplication;
use objc2_foundation::{NSArray, NSBundle, NSDictionary, NSError, NSObject, NSString};
use objc2_user_notifications::{
    UNAuthorizationOptions, UNAuthorizationStatus, UNMutableNotificationContent, UNNotification,
    UNNotificationPresentationOptions, UNNotificationRequest, UNNotificationResponse,
    UNNotificationSettings, UNNotificationSound, UNUserNotificationCenter,
    UNUserNotificationCenterDelegate,
};
use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager};

use crate::state::AppState;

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
    /// Every error the engine announces ends a run; a turn starting after
    /// one is a new run, driven for a queued message.
    pub fn note(&mut self, event: &AgentEvent) {
        match event {
            AgentEvent::TurnStarted { .. } => *self = Self::default(),
            AgentEvent::PermissionRequest { tier, .. } => self.tier = Some(*tier),
            AgentEvent::Error { .. } => self.failed = true,
            _ => {}
        }
    }
}

fn parked(status: SessionStatus) -> bool {
    matches!(
        status,
        SessionStatus::AwaitingApproval | SessionStatus::AwaitingAnswer
    )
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
    /// What the task's file says is the truth; `failed` only tells a
    /// drive that returned an error apart from one that finished. A drive
    /// that failed while the file still holds a card announces nothing:
    /// the card stands.
    pub fn of(failed: bool, on_disk: SessionStatus, seen: Seen, stopped: bool) -> Self {
        match (failed, on_disk) {
            (true, status) if parked(status) => Self::Stopped,
            (true, _) => Self::Failed,
            (false, SessionStatus::AwaitingApproval) => Self::NeedsApproval(seen.tier),
            (false, SessionStatus::AwaitingAnswer) => Self::NeedsAnswer,
            (false, SessionStatus::Idle) if stopped => Self::Stopped,
            (false, SessionStatus::Idle) if seen.failed => Self::Failed,
            (false, SessionStatus::Idle) => Self::Finished,
            (false, SessionStatus::Running | SessionStatus::Interrupted) => Self::Stopped,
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
struct OpenTask {
    session_id: String,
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

/// Running from an `.app` bundle. macOS delivers notifications only to
/// bundled apps; the bare dev binary asks for nothing and sends nothing.
fn bundled() -> bool {
    NSBundle::mainBundle()
        .bundlePath()
        .to_string()
        .ends_with(".app")
}

const SHOWN_IN_FRONT: UNNotificationPresentationOptions = UNNotificationPresentationOptions(
    UNNotificationPresentationOptions::Banner.0
        | UNNotificationPresentationOptions::Sound.0
        | UNNotificationPresentationOptions::List.0,
);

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
        #[unsafe(method(userNotificationCenter:willPresentNotification:withCompletionHandler:))]
        fn will_present(
            &self,
            _center: &UNUserNotificationCenter,
            _notification: &UNNotification,
            completion: &DynBlock<dyn Fn(UNNotificationPresentationOptions)>,
        ) {
            completion.call((SHOWN_IN_FRONT,));
        }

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

/// A click on a task's notification. Before the frontend has booted (the
/// click launched the app) the task is handed over with the bootstrap
/// reply instead of an event no page is listening for yet.
fn open_task(app: &AppHandle, session_id: &str) {
    if let Some(window) = app.get_webview_window(MAIN_WINDOW) {
        let _ = window.unminimize();
        let _ = window.show();
        let _ = window.set_focus();
    }
    match app.try_state::<AppState>() {
        Some(state) if !state.booted() => state.stash_open(session_id),
        _ => {
            let _ = app.emit(
                "notification://open",
                OpenTask {
                    session_id: session_id.to_string(),
                },
            );
        }
    }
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
    let task = session_id.to_string();
    let done = RcBlock::new(move |error: *mut NSError| match unsafe { error.as_ref() } {
        Some(e) => tracing::warn!(
            task = %task,
            error = %e.localizedDescription(),
            "notification not delivered"
        ),
        None => tracing::info!(task = %task, "notification delivered"),
    });
    UNUserNotificationCenter::currentNotificationCenter()
        .addNotificationRequest_withCompletionHandler(&request, Some(&done));
}

fn remove_delivered(session_id: &str) {
    let id = NSString::from_str(session_id);
    let ids = NSArray::from_slice(&[&*id]);
    UNUserNotificationCenter::currentNotificationCenter()
        .removeDeliveredNotificationsWithIdentifiers(&ids);
}

/// Main thread only: the app is frontmost, its main window can be seen,
/// and the Help window is not the one in front of it. A dialog open on the
/// main window still counts as the main window in view.
fn in_view(app: &AppHandle) -> bool {
    let Some(mtm) = MainThreadMarker::new() else {
        return true;
    };
    let active = NSApplication::sharedApplication(mtm).isActive();
    let shown = app
        .get_webview_window(MAIN_WINDOW)
        .map(|w| w.is_visible().unwrap_or(true) && !w.is_minimized().unwrap_or(false))
        .unwrap_or(false);
    let reading_help = app
        .get_webview_window(crate::help::LABEL)
        .and_then(|w| w.is_focused().ok())
        .unwrap_or(false);
    active && shown && !reading_help
}

/// A task's row changed on disk — its status, and with it its order and
/// mark. Fired after every status the engine writes, and at every
/// run's end, so the sidebar re-reads the list only after the write it
/// is meant to show.
pub fn rows_changed(app: &AppHandle) {
    let _ = app.emit("task://changed", ());
}

/// A run began: whatever the task was waiting on has been answered.
pub fn run_started(app: &AppHandle, state: &AppState, session_id: &str) {
    set_badge(app, state.mark_waiting(session_id, false));
}

/// Every run's end, read from the task's file first: gone means nothing
/// counted and nothing said; a card on disk counts whatever the drive
/// returned. Then the list event, and the notification when the user
/// cannot see the app. A task whose run ended in view, was stopped, or
/// is gone loses any notification still showing for it.
pub fn after_run(
    app: &AppHandle,
    state: &AppState,
    session_id: &str,
    failed: bool,
    seen: Seen,
    stopped: bool,
) {
    let meta = match state.sessions.load_meta(session_id) {
        Ok(meta) => Some(meta),
        Err(_) if !state.root.session_dir(session_id).exists() => None,
        Err(e) => {
            tracing::warn!(task = %session_id, error = %e, "task file unreadable at the run's end; nothing announced");
            None
        }
    };
    let waiting = meta.as_ref().is_some_and(|m| parked(m.status));
    set_badge(app, state.mark_waiting(session_id, waiting));
    rows_changed(app);
    if !bundled() {
        return;
    }
    let enabled = state.settings().map(|s| s.notifications).unwrap_or(true);
    let body = meta
        .as_ref()
        .and_then(|m| Ending::of(failed, m.status, seen, stopped).body())
        .filter(|_| enabled);
    let (Some(body), Some(meta)) = (body, meta) else {
        remove_delivered(session_id);
        return;
    };
    let handle = app.clone();
    let session_id = session_id.to_string();
    let _ = app.run_on_main_thread(move || {
        if in_view(&handle) {
            remove_delivered(&session_id);
        } else {
            deliver(&session_id, &meta.title, body);
        }
    });
}

/// A deleted task: its notification goes with it, and it stops counting.
pub fn forget(app: &AppHandle, state: &AppState, session_id: &str) {
    set_badge(app, state.mark_waiting(session_id, false));
    if bundled() {
        remove_delivered(session_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seen(tier: Option<RiskTier>, failed: bool) -> Seen {
        Seen { tier, failed }
    }

    #[test]
    fn the_ending_follows_the_status_on_disk() {
        use SessionStatus::*;
        assert_eq!(
            Ending::of(false, Idle, seen(None, false), false),
            Ending::Finished
        );
        assert_eq!(
            Ending::of(false, Idle, seen(None, true), false),
            Ending::Failed
        );
        assert_eq!(
            Ending::of(false, Idle, seen(None, false), true),
            Ending::Stopped,
            "a run the user stopped announces nothing"
        );
        assert_eq!(
            Ending::of(
                false,
                AwaitingApproval,
                seen(Some(RiskTier::Shell), false),
                false
            ),
            Ending::NeedsApproval(Some(RiskTier::Shell))
        );
        assert_eq!(
            Ending::of(false, AwaitingAnswer, seen(None, false), false),
            Ending::NeedsAnswer
        );
        assert_eq!(
            Ending::of(false, Interrupted, seen(None, false), false),
            Ending::Stopped
        );
    }

    /// A drive that returned an error: the file decides. A card still on
    /// disk (a stale click) stands and announces nothing; anything else
    /// is a failed run.
    #[test]
    fn a_failed_drive_defers_to_the_card_still_on_disk() {
        use SessionStatus::*;
        assert_eq!(
            Ending::of(true, AwaitingApproval, seen(None, false), false),
            Ending::Stopped
        );
        assert_eq!(
            Ending::of(true, AwaitingAnswer, seen(None, false), false),
            Ending::Stopped
        );
        assert_eq!(
            Ending::of(true, Interrupted, seen(None, false), false),
            Ending::Failed
        );
        assert_eq!(
            Ending::of(true, Idle, seen(None, false), false),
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

    /// The engine marks every error it announces as recoverable, and every
    /// one of them ends the run: an error event is how the run failed. A
    /// turn that starts afterwards is a new run.
    #[test]
    fn what_the_run_showed_is_noted_from_its_events() {
        let mut seen = Seen::default();
        seen.note(&AgentEvent::TextDelta { delta: "hi".into() });
        assert_eq!(seen.tier, None);
        assert!(!seen.failed);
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
            preview: None,
            paths: Vec::new(),
        });
        assert_eq!(seen.tier, Some(RiskTier::Shell));
        seen.note(&AgentEvent::Error {
            message: "model stream ended unexpectedly".into(),
            recoverable: true,
        });
        assert!(seen.failed);
        seen.note(&AgentEvent::TurnStarted {
            turn_id: "t2".into(),
            answers_through: None,
        });
        assert!(
            !seen.failed && seen.tier.is_none(),
            "a turn after the error is a new run, driven for a queued message"
        );
    }
}
