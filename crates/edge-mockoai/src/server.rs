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
    /// Wrap back to the first turn when the script runs out, instead of
    /// holding on the last one. Tests script exact turn counts and want the
    /// hold; the standalone server cycles for open-ended manual driving.
    looping: bool,
    /// Answer the app's tool-use check with the call it asks for, outside
    /// the script, so adding the model does not shift the script's turns.
    answers_checks: bool,
    counter: AtomicUsize,
    requests: Mutex<Vec<serde_json::Value>>,
    rejections: Mutex<Vec<String>>,
}

/// Which scripted turn answers request `n`.
fn turn_index(len: usize, n: usize, looping: bool) -> usize {
    if len == 0 {
        return 0;
    }
    if looping { n % len } else { n.min(len - 1) }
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
        Self::bind(0, turns, false, false).await
    }

    /// Start on a fixed port — for driving a real app build against it.
    pub async fn start_on(port: u16, turns: Vec<MockTurn>) -> Self {
        Self::bind(port, turns, false, false).await
    }

    /// Like [`MockServer::start_on`], but the script wraps around forever —
    /// for manual sessions that outlive a fixed turn count.
    pub async fn start_on_looping(port: u16, turns: Vec<MockTurn>, answers_checks: bool) -> Self {
        Self::bind(port, turns, true, answers_checks).await
    }

    async fn bind(port: u16, turns: Vec<MockTurn>, looping: bool, answers_checks: bool) -> Self {
        let state = Arc::new(ServerState {
            turns,
            looping,
            answers_checks,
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
    // The standalone server is a debugging aid: show what the app actually
    // put on the wire, so prompt assembly can be checked against a running
    // app rather than only in tests. Tests use the non-looping mode and stay
    // quiet.
    if state.looping
        && let Some(system) = body["messages"]
            .as_array()
            .and_then(|m| m.first())
            .filter(|m| m["role"] == "system")
            .and_then(|m| m["content"].as_str())
    {
        println!(
            "--- system prompt ({} chars) ---\n{system}\n---",
            system.len()
        );
    }
    let tools = body["tools"].as_array().cloned().unwrap_or_default();
    let is_check = tools.len() == 1 && tools[0]["function"]["name"] == "say_ready";
    state.requests.lock().await.push(body);
    if state.answers_checks && is_check {
        return stream(MockTurn::tool_call(
            "call_check",
            "say_ready",
            &json!({"word": "ready"}),
        ));
    }
    let n = state.counter.fetch_add(1, Ordering::SeqCst);
    let mut turn = state
        .turns
        .get(turn_index(state.turns.len(), n, state.looping))
        .cloned()
        .unwrap_or_else(|| MockTurn::text("(unscripted)"));

    // A looping script replays the same turns forever, so its tool-call ids
    // would repeat — something no real provider does, and which makes two
    // different calls indistinguishable in the session log. Freshen them per
    // request. Non-looping scripts play each turn once and keep the exact
    // ids their author wrote, which tests assert on.
    if state.looping {
        for chunk in &mut turn.chunks {
            if let SseChunk::ToolCallDelta { id: Some(id), .. } = chunk {
                id.push_str(&format!("-{n}"));
            }
        }
    }

    stream(turn)
}

fn stream(turn: MockTurn) -> Response {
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

#[cfg(test)]
mod tests {
    use super::turn_index;

    /// The standalone server promised "a repeating script" and instead held
    /// on the last turn forever — a manual session could never see the
    /// approval turn twice. Wrap and hold are now both explicit.
    #[test]
    fn looping_wraps_and_default_holds_on_last() {
        // Hold (tests script exact turn counts).
        assert_eq!(turn_index(4, 0, false), 0);
        assert_eq!(turn_index(4, 3, false), 3);
        assert_eq!(turn_index(4, 9, false), 3);
        // Wrap (manual driving).
        assert_eq!(turn_index(4, 4, true), 0);
        assert_eq!(turn_index(4, 9, true), 1);
        // Empty script never indexes.
        assert_eq!(turn_index(0, 7, true), 0);
        assert_eq!(turn_index(0, 7, false), 0);
    }
}
