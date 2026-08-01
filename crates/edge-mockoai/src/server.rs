//! The mock HTTP server: OpenAI-compatible `/v1/chat/completions` (SSE) and
//! `/v1/models`, driven by a scripted list of [`MockTurn`]s.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::body::Body;
use axum::extract::State;
use axum::http::header;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::json;
use tokio::sync::Mutex;
use tokio::task::JoinHandle;

use crate::script::{MockTurn, SseChunk};

struct ServerState {
    turns: Vec<MockTurn>,
    counter: AtomicUsize,
    requests: Mutex<Vec<serde_json::Value>>,
    rejections: Mutex<Vec<String>>,
}

/// The message-shape rules OpenAI-compatible servers actually enforce:
/// every assistant `tool_calls` must be answered by `tool` messages that
/// follow it immediately, every `tool` message must answer an announced
/// call, and an assistant message needs content or tool_calls.
fn validate_messages(body: &serde_json::Value) -> Result<(), String> {
    let Some(messages) = body.get("messages").and_then(|m| m.as_array()) else {
        return Err("messages must be an array".into());
    };
    let mut awaiting: Vec<String> = Vec::new();
    for (i, m) in messages.iter().enumerate() {
        let role = m.get("role").and_then(|r| r.as_str()).unwrap_or("");
        match role {
            "assistant" => {
                if !awaiting.is_empty() {
                    return Err(format!(
                        "an assistant message with tool_calls must be followed by tool messages; tool_call_ids did not have response messages: {}",
                        awaiting.join(", ")
                    ));
                }
                let calls = m.get("tool_calls").and_then(|c| c.as_array());
                let has_content = m.get("content").map(|c| !c.is_null()).unwrap_or(false);
                if calls.is_none() && !has_content {
                    return Err(format!(
                        "message {i}: an assistant message must provide either content or tool_calls"
                    ));
                }
                if let Some(calls) = calls {
                    awaiting = calls
                        .iter()
                        .filter_map(|c| c.get("id").and_then(|id| id.as_str()))
                        .map(String::from)
                        .collect();
                }
            }
            "tool" => {
                let id = m
                    .get("tool_call_id")
                    .and_then(|c| c.as_str())
                    .unwrap_or_default();
                match awaiting.iter().position(|a| a == id) {
                    Some(pos) => {
                        awaiting.remove(pos);
                    }
                    None => {
                        return Err(format!(
                            "message {i}: tool message for '{id}' does not answer a preceding assistant tool_call"
                        ));
                    }
                }
            }
            _ => {
                if !awaiting.is_empty() {
                    return Err(format!(
                        "message {i}: a '{role}' message interrupts tool results; tool_call_ids did not have response messages: {}",
                        awaiting.join(", ")
                    ));
                }
            }
        }
    }
    if !awaiting.is_empty() {
        return Err(format!(
            "tool_call_ids did not have response messages: {}",
            awaiting.join(", ")
        ));
    }
    Ok(())
}

/// A running mock server. Dropping it aborts the accept loop.
pub struct MockServer {
    pub base_url: String,
    state: Arc<ServerState>,
    handle: JoinHandle<()>,
}

impl MockServer {
    /// Start on an ephemeral localhost port with the given script.
    pub async fn start(turns: Vec<MockTurn>) -> Self {
        Self::bind(0, turns).await
    }

    /// Start on a fixed port — for driving a real app build against it.
    pub async fn start_on(port: u16, turns: Vec<MockTurn>) -> Self {
        Self::bind(port, turns).await
    }

    async fn bind(port: u16, turns: Vec<MockTurn>) -> Self {
        let state = Arc::new(ServerState {
            turns,
            counter: AtomicUsize::new(0),
            requests: Mutex::new(Vec::new()),
            rejections: Mutex::new(Vec::new()),
        });

        let app = Router::new()
            .route("/v1/chat/completions", post(chat_completions))
            .route("/v1/models", get(models))
            .with_state(state.clone());

        let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
            .await
            .expect("bind mock server");
        let addr = listener.local_addr().expect("mock server addr");
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        Self {
            base_url: format!("http://{addr}/v1"),
            state,
            handle,
        }
    }

    /// Request bodies received so far (for asserting on what the agent sent).
    pub async fn requests(&self) -> Vec<serde_json::Value> {
        self.state.requests.lock().await.clone()
    }

    /// Number of chat-completions requests served.
    pub fn request_count(&self) -> usize {
        self.state.counter.load(Ordering::SeqCst)
    }

    /// Requests rejected for invalid message shape — assert this is empty in
    /// tests that exercise history construction.
    pub async fn rejections(&self) -> Vec<String> {
        self.state.rejections.lock().await.clone()
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

async fn models() -> impl IntoResponse {
    Json(json!({
        "object": "list",
        "data": [{"id": "mock-model", "object": "model", "owned_by": "edge-mockoai"}]
    }))
}

async fn chat_completions(
    State(state): State<Arc<ServerState>>,
    Json(body): Json<serde_json::Value>,
) -> Response {
    // Behave like a strict server: reject histories real providers reject,
    // so ordering bugs fail loudly in tests instead of silently passing.
    if let Err(message) = validate_messages(&body) {
        state.rejections.lock().await.push(message.clone());
        return (
            axum::http::StatusCode::BAD_REQUEST,
            Json(json!({"error": {"message": message, "type": "invalid_request_error"}})),
        )
            .into_response();
    }
    state.requests.lock().await.push(body);
    let n = state.counter.fetch_add(1, Ordering::SeqCst);
    let turn = state
        .turns
        .get(n)
        .or_else(|| state.turns.last())
        .cloned()
        .unwrap_or_else(|| MockTurn::text("(unscripted)"));

    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Vec<u8>, std::io::Error>>(16);
    tokio::spawn(async move {
        for chunk in turn.chunks {
            match chunk {
                SseChunk::DelayMs(ms) => {
                    tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
                }
                SseChunk::DropConnection => {
                    // Simulate a transport failure mid-body: surface an error
                    // into the hyper body so the client sees an abrupt end.
                    let _ = tx
                        .send(Err(std::io::Error::new(
                            std::io::ErrorKind::ConnectionReset,
                            "dropped",
                        )))
                        .await;
                    return;
                }
                other => {
                    if let Some(payload) = other.to_payload() {
                        let frame = format!("data: {payload}\n\n");
                        if tx.send(Ok(frame.into_bytes())).await.is_err() {
                            return; // client went away (cancellation)
                        }
                    }
                }
            }
        }
    });

    let stream = futures_util::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|item| (item, rx))
    });

    Response::builder()
        .header(header::CONTENT_TYPE, "text/event-stream")
        .header(header::CACHE_CONTROL, "no-cache")
        .body(Body::from_stream(stream))
        .expect("build SSE response")
}
