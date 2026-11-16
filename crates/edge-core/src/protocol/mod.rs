//! Wire types shared across the provider client, agent loop, and storage.
//!
//! The canonical wire protocol is OpenAI-compatible chat completions with
//! native tool calling; these types are protocol-shaped but engine-owned, so
//! the rest of the crate never touches raw provider JSON.

use serde::{Deserialize, Serialize};

/// A tool definition advertised to the model.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ToolDef {
    pub name: String,
    pub description: String,
    /// JSON Schema for the arguments object.
    pub parameters: serde_json::Value,
}

/// A tool call the model asked for. `arguments` is already parsed; the
/// provider layer is responsible for tolerating fragmented/partial JSON and
/// only yielding calls whose arguments parse.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, ts_rs::TS)]
#[ts(export, export_to = "../../../src/ipc/generated/")]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    #[ts(type = "unknown")]
    pub arguments: serde_json::Value,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    System,
    User,
    Assistant,
    Tool,
}

/// One message in the conversation sent to the model.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ChatMessage {
    pub role: Role,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ToolCall>,
    /// Set on `Role::Tool` messages: which call this result answers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
}

impl ChatMessage {
    pub fn system(content: impl Into<String>) -> Self {
        Self {
            role: Role::System,
            content: Some(content.into()),
            tool_calls: Vec::new(),
            tool_call_id: None,
        }
    }
    pub fn user(content: impl Into<String>) -> Self {
        Self {
            role: Role::User,
            content: Some(content.into()),
            tool_calls: Vec::new(),
            tool_call_id: None,
        }
    }
    pub fn assistant(content: Option<String>, tool_calls: Vec<ToolCall>) -> Self {
        Self {
            role: Role::Assistant,
            content,
            tool_calls,
            tool_call_id: None,
        }
    }
    pub fn tool_result(call_id: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            role: Role::Tool,
            content: Some(content.into()),
            tool_calls: Vec::new(),
            tool_call_id: Some(call_id.into()),
        }
    }
}

/// A request to stream one model response.
#[derive(Debug, Clone)]
pub struct ChatRequest {
    pub model: String,
    pub messages: Vec<ChatMessage>,
    pub tools: Vec<ToolDef>,
    pub temperature: Option<f64>,
    /// Sent as `reasoning_effort` when set.
    pub reasoning_effort: Option<String>,
    /// Ask for text only (`tool_choice: none`). The tools stay listed: the
    /// history holds calls to them, and some providers refuse a history
    /// whose tools are not defined.
    pub text_only: bool,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq, ts_rs::TS)]
#[ts(export, export_to = "../../../src/ipc/generated/")]
pub struct Usage {
    #[ts(type = "number")]
    pub input_tokens: u64,
    #[ts(type = "number")]
    pub output_tokens: u64,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, ts_rs::TS)]
#[serde(rename_all = "snake_case")]
#[ts(export, export_to = "../../../src/ipc/generated/")]
pub enum StopReason {
    /// Normal end of a text-only response.
    EndTurn,
    /// The model requested tool calls.
    ToolCalls,
    /// Output truncated by the provider (length/max tokens).
    Length,
}

/// Why a reply's stream failed. Each screen words it for itself.
#[derive(Debug, Clone, PartialEq)]
pub enum StreamFailure {
    /// The connection ended before the reply did, with the transport's
    /// words when there are any.
    Dropped { detail: Option<String> },
    /// The provider sent an error inside the reply, with its own words
    /// when it gave any.
    Stopped { said: Option<String> },
    /// The model sent a tool call that could not be read.
    UnreadableCall { detail: String },
}

/// Events yielded by a provider stream, already normalized/tolerant.
#[derive(Debug, Clone, PartialEq)]
pub enum ProviderEvent {
    TextDelta(String),
    /// Reasoning text: kept for the transcript's disclosure, never prose.
    ThinkingDelta(String),
    /// The first tool-call fragment arrived; the calls follow, complete,
    /// once the stream concludes.
    ToolCallsStarted,
    /// A complete tool call whose arguments parsed as JSON.
    ToolCallReady(ToolCall),
    Usage(Usage),
    Done(StopReason),
    /// Terminal: the stream failed.
    Error(StreamFailure),
}
