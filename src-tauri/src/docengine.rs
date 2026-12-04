//! The document engine's window: a hidden webview that runs the libraries
//! which build new files. It is handed a spec and hands back bytes; its
//! capability grants it only the three commands below, so it can reach
//! no file, no folder, and no other part of the app. The core writes what
//! comes back, after checking it.

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use edge_core::docengine::DocEngine;
use serde_json::{Value, json};
use tauri::ipc::{InvokeBody, Request};
use tauri::{
    AppHandle, Emitter as _, Manager as _, State, Webview, WebviewUrl, WebviewWindowBuilder,
};
use tokio::sync::{Notify, oneshot};

pub const LABEL: &str = "docengine";
const REQUEST_EVENT: &str = "docengine://request";
const READY_WAIT: Duration = Duration::from_secs(20);
const REPLY_WAIT: Duration = Duration::from_secs(60);
const MAX_REPLY_BYTES: usize = 100 * 1024 * 1024;

type Reply = Result<Vec<u8>, String>;

#[derive(Default)]
struct Shared {
    ready: bool,
    pending: HashMap<u64, oneshot::Sender<Reply>>,
}

pub struct WindowEngine {
    app: AppHandle,
    shared: Mutex<Shared>,
    ready: Notify,
    next: AtomicU64,
}

/// Takes a request out of the table however its wait ends: a reply, a
/// time-out, or the caller being dropped by Stop.
struct Waiting<'e> {
    engine: &'e WindowEngine,
    id: u64,
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        self.engine.lock().pending.remove(&self.id);
    }
}

impl WindowEngine {
    pub fn new(app: AppHandle) -> Self {
        Self {
            app,
            shared: Mutex::new(Shared::default()),
            ready: Notify::new(),
            next: AtomicU64::new(1),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Shared> {
        self.shared.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn open_window(&self) -> Result<(), String> {
        if self.app.get_webview_window(LABEL).is_some() {
            return Ok(());
        }
        WebviewWindowBuilder::new(&self.app, LABEL, WebviewUrl::App("docengine.html".into()))
            .visible(false)
            .focused(false)
            .build()
            .map(|_| ())
            .map_err(|e| format!("the document engine could not start ({e})"))
    }

    async fn wait_ready(&self) -> Result<(), String> {
        let deadline = tokio::time::Instant::now() + READY_WAIT;
        loop {
            let notified = self.ready.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.lock().ready {
                return Ok(());
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                self.reset();
                return Err("the document engine did not start in time".into());
            }
        }
    }

    /// Close the window and fail whatever it was working on; the next
    /// request opens a fresh one.
    fn reset(&self) {
        let pending: Vec<_> = {
            let mut shared = self.lock();
            shared.ready = false;
            shared.pending.drain().map(|(_, tx)| tx).collect()
        };
        for tx in pending {
            let _ = tx.send(Err("the document engine was restarted".into()));
        }
        if let Some(window) = self.app.get_webview_window(LABEL) {
            let _ = window.destroy();
        }
    }

    fn settle(&self, id: u64, reply: Reply) {
        if let Some(tx) = self.lock().pending.remove(&id) {
            let _ = tx.send(reply);
        }
    }

    async fn request(&self, op: &str, spec: &Value) -> Reply {
        self.open_window()?;
        self.wait_ready().await?;
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.lock().pending.insert(id, tx);
        let _waiting = Waiting { engine: self, id };
        self.app
            .emit_to(
                LABEL,
                REQUEST_EVENT,
                json!({"id": id.to_string(), "op": op, "spec": spec}),
            )
            .map_err(|e| format!("the document engine could not be reached ({e})"))?;
        match tokio::time::timeout(REPLY_WAIT, rx).await {
            Ok(Ok(reply)) => reply,
            Ok(Err(_)) => Err("the document engine stopped before it answered".into()),
            Err(_) => {
                self.reset();
                Err(format!(
                    "the document engine did not finish within {} seconds",
                    REPLY_WAIT.as_secs()
                ))
            }
        }
    }
}

#[async_trait]
impl DocEngine for WindowEngine {
    async fn xlsx_create(&self, spec: &Value) -> Result<Vec<u8>, String> {
        self.request("xlsx_create", spec).await
    }
    async fn docx_create(&self, spec: &Value) -> Result<Vec<u8>, String> {
        self.request("docx_create", spec).await
    }
    async fn pptx_create(&self, spec: &Value) -> Result<Vec<u8>, String> {
        self.request("pptx_create", spec).await
    }
}

fn from_engine(webview: &Webview) -> Result<(), String> {
    if webview.label() == LABEL {
        Ok(())
    } else {
        Err("not the document engine".into())
    }
}

#[tauri::command]
pub fn docengine_ready(
    webview: Webview,
    engine: State<'_, std::sync::Arc<WindowEngine>>,
) -> Result<(), String> {
    from_engine(&webview)?;
    engine.lock().ready = true;
    engine.ready.notify_waiters();
    Ok(())
}

#[tauri::command]
pub fn docengine_reply(
    webview: Webview,
    request: Request<'_>,
    engine: State<'_, std::sync::Arc<WindowEngine>>,
) -> Result<(), String> {
    from_engine(&webview)?;
    let id = request
        .headers()
        .get("x-request")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok())
        .ok_or("the reply names no request")?;
    let reply = match request.body() {
        InvokeBody::Raw(bytes) if bytes.len() > MAX_REPLY_BYTES => Err(format!(
            "the new file would be over {} MB",
            MAX_REPLY_BYTES / (1024 * 1024)
        )),
        InvokeBody::Raw(bytes) => Ok(bytes.clone()),
        InvokeBody::Json(_) => Err(
            "the document engine's reply arrived in the wrong form; this is a fault in the app, not in the request, so sending it again will not help"
                .into(),
        ),
    };
    engine.settle(id, reply);
    Ok(())
}

#[tauri::command]
pub fn docengine_fail(
    webview: Webview,
    id: String,
    message: String,
    engine: State<'_, std::sync::Arc<WindowEngine>>,
) -> Result<(), String> {
    from_engine(&webview)?;
    let id = id
        .parse::<u64>()
        .map_err(|_| "the failure names no request")?;
    engine.settle(
        id,
        Err(format!("the document engine could not build it: {message}")),
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    fn names(text: &str, pattern: &str) -> BTreeSet<String> {
        text.match_indices(pattern)
            .map(|(at, _)| {
                text[at + pattern.len()..]
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                    .collect()
            })
            .collect()
    }

    fn grants(json: &str) -> (Vec<String>, BTreeSet<String>) {
        let v: serde_json::Value = serde_json::from_str(json).unwrap();
        let windows = v["windows"]
            .as_array()
            .unwrap()
            .iter()
            .map(|w| w.as_str().unwrap().to_string())
            .collect();
        let permissions = v["permissions"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|p| p.as_str())
            .map(str::to_string)
            .collect();
        (windows, permissions)
    }

    fn allow(command: &str) -> String {
        format!("allow-{}", command.replace('_', "-"))
    }

    fn assert_reaches_ipc(policy: &str) {
        let connect = policy
            .split(';')
            .map(str::trim)
            .find(|d| d.starts_with("connect-src"))
            .unwrap_or_else(|| panic!("no connect-src in {policy}"));
        assert!(connect.split_whitespace().any(|s| s == "ipc:"), "{connect}");
        assert!(
            connect
                .split_whitespace()
                .any(|s| s == "http://ipc.localhost"),
            "{connect}"
        );
    }

    /// Packaged builds enforce the app's policy on top of the page's, and a blocked `ipc:` turns the reply's raw bytes into JSON.
    #[test]
    fn the_engine_page_may_reach_the_ipc_channel() {
        let page = include_str!("../../docengine.html");
        let page_policy = page
            .split("content=\"")
            .nth(1)
            .and_then(|rest| rest.split('"').next())
            .unwrap();
        assert_reaches_ipc(page_policy);

        let config: serde_json::Value =
            serde_json::from_str(include_str!("../tauri.conf.json")).unwrap();
        let app_policy = config["app"]["security"]["csp"].as_str().unwrap();
        assert_reaches_ipc(app_policy);

        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        for entry in std::fs::read_dir(dir).unwrap() {
            let name = entry.unwrap().file_name().into_string().unwrap();
            if name.starts_with("tauri.") && name.ends_with(".json") && name != "tauri.conf.json" {
                let overlay: serde_json::Value =
                    serde_json::from_str(&std::fs::read_to_string(dir.join(&name)).unwrap())
                        .unwrap();
                assert!(
                    overlay["app"]["security"]["csp"].is_null(),
                    "{name} sets its own csp; the check above reads only tauri.conf.json"
                );
            }
        }
    }

    #[test]
    fn every_command_is_declared_and_each_window_is_granted_only_its_own() {
        let lib = include_str!("lib.rs");
        let handler = &lib[lib.find("generate_handler![").unwrap()..];
        let handler = &handler[..handler.find("])").unwrap()];
        let registered: BTreeSet<String> = names(handler, "commands::")
            .into_iter()
            .chain(names(handler, "docengine::"))
            .chain(names(handler, "updates::"))
            .collect();
        let build = include_str!("../build.rs");
        let declared = names(build, "\n    \"");
        assert_eq!(
            registered, declared,
            "build.rs must list every registered command"
        );

        let (engine_only, app): (BTreeSet<String>, BTreeSet<String>) = registered
            .iter()
            .cloned()
            .partition(|c| c.starts_with("docengine_"));
        assert_eq!(engine_only.len(), 3);

        let (windows, main) = grants(include_str!("../capabilities/default.json"));
        assert_eq!(windows, ["main"]);
        for c in &app {
            assert!(
                main.contains(&allow(c)),
                "the main window is not granted {c}"
            );
        }
        for c in &engine_only {
            assert!(!main.contains(&allow(c)), "the main window is granted {c}");
        }

        let (windows, engine) = grants(include_str!("../capabilities/docengine.json"));
        assert_eq!(windows, [super::LABEL]);
        let expected: BTreeSet<String> = engine_only
            .iter()
            .map(|c| allow(c))
            .chain([
                "core:event:allow-listen".into(),
                "core:event:allow-unlisten".into(),
            ])
            .collect();
        assert_eq!(engine, expected);
    }
}
