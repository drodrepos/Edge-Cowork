//! Scriptable response sequences for the mock server.
//!
//! A [`MockTurn`] is what the server streams back for one
//! `POST /v1/chat/completions`; consecutive requests consume consecutive
//! turns (the last turn repeats if requests keep coming).

use serde_json::json;

/// One SSE frame (or control action) in a scripted turn.
#[derive(Debug, Clone)]
pub enum SseChunk {
    /// A `delta.content` text fragment.
    Text(String),
    /// A `delta.tool_calls[..]` fragment. Any field may be absent to simulate
    /// real-world quirks (missing index, id only on the first fragment,
    /// arguments split mid-JSON-token).
    ToolCallDelta {
        index: Option<u32>,
        id: Option<String>,
        name: Option<String>,
        args_fragment: String,
    },
    /// A chunk carrying only `finish_reason`.
    FinishReason(String),
    /// A usage-bearing chunk (OpenAI-style `usage` on the final chunk).
    Usage {
        prompt_tokens: u64,
        completion_tokens: u64,
    },
    /// Raw `data:` payload sent verbatim — for malformed-JSON tests.
    Raw(String),
    /// Pause before emitting the next chunk (for cancellation tests).
    DelayMs(u64),
    /// Abort the connection mid-stream without `[DONE]`.
    DropConnection,
    /// The `data: [DONE]` terminator.
    Done,
}

impl SseChunk {
    /// Serialize this chunk to the `data:` payload it represents, if any.
    /// Control chunks (delay/drop) return `None`.
    pub fn to_payload(&self) -> Option<String> {
        match self {
            SseChunk::Text(t) => Some(
                json!({
                    "id": "chatcmpl-mock",
                    "object": "chat.completion.chunk",
                    "choices": [{"index": 0, "delta": {"content": t}, "finish_reason": null}]
                })
                .to_string(),
            ),
            SseChunk::ToolCallDelta { index, id, name, args_fragment } => {
                let mut call = serde_json::Map::new();
                if let Some(i) = index {
                    call.insert("index".into(), json!(i));
                }
                if let Some(id) = id {
                    call.insert("id".into(), json!(id));
                    call.insert("type".into(), json!("function"));
                }
                let mut function = serde_json::Map::new();
                if let Some(n) = name {
                    function.insert("name".into(), json!(n));
                }
                function.insert("arguments".into(), json!(args_fragment));
                call.insert("function".into(), serde_json::Value::Object(function));
                Some(
                    json!({
                        "id": "chatcmpl-mock",
                        "object": "chat.completion.chunk",
                        "choices": [{"index": 0, "delta": {"tool_calls": [serde_json::Value::Object(call)]}, "finish_reason": null}]
                    })
                    .to_string(),
                )
            }
            SseChunk::FinishReason(r) => Some(
                json!({
                    "id": "chatcmpl-mock",
                    "object": "chat.completion.chunk",
                    "choices": [{"index": 0, "delta": {}, "finish_reason": r}]
                })
                .to_string(),
            ),
            SseChunk::Usage { prompt_tokens, completion_tokens } => Some(
                json!({
                    "id": "chatcmpl-mock",
                    "object": "chat.completion.chunk",
                    "choices": [],
                    "usage": {"prompt_tokens": prompt_tokens, "completion_tokens": completion_tokens}
                })
                .to_string(),
            ),
            SseChunk::Raw(s) => Some(s.clone()),
            SseChunk::DelayMs(_) | SseChunk::DropConnection => None,
            SseChunk::Done => Some("[DONE]".to_string()),
        }
    }
}

/// A scripted response for one chat-completions request.
#[derive(Debug, Clone, Default)]
pub struct MockTurn {
    pub chunks: Vec<SseChunk>,
}

impl MockTurn {
    /// A plain text reply split across a few content deltas.
    pub fn text(content: &str) -> Self {
        let mut chunks = Vec::new();
        let mid = content.len() / 2;
        // Split on a char boundary near the middle.
        let split = (0..=mid)
            .rev()
            .find(|i| content.is_char_boundary(*i))
            .unwrap_or(0);
        let (a, b) = content.split_at(split);
        if !a.is_empty() {
            chunks.push(SseChunk::Text(a.to_string()));
        }
        if !b.is_empty() {
            chunks.push(SseChunk::Text(b.to_string()));
        }
        chunks.push(SseChunk::FinishReason("stop".into()));
        chunks.push(SseChunk::Done);
        Self { chunks }
    }

    /// Text preceded by a delay before every fragment (for cancellation tests).
    pub fn slow_text(content: &str, delay_ms: u64) -> Self {
        let mut turn = Self::text(content);
        let mut chunks = Vec::with_capacity(turn.chunks.len() * 2);
        for c in turn.chunks.drain(..) {
            chunks.push(SseChunk::DelayMs(delay_ms));
            chunks.push(c);
        }
        Self { chunks }
    }

    /// A single well-formed tool call: id/name on the first fragment,
    /// arguments split across two fragments on a char boundary.
    pub fn tool_call(call_id: &str, name: &str, args: &serde_json::Value) -> Self {
        let args_str = args.to_string();
        let mid = args_str.len() / 2;
        let split = (0..=mid)
            .rev()
            .find(|i| args_str.is_char_boundary(*i))
            .unwrap_or(0);
        let (a, b) = args_str.split_at(split);
        Self {
            chunks: vec![
                SseChunk::ToolCallDelta {
                    index: Some(0),
                    id: Some(call_id.into()),
                    name: Some(name.into()),
                    args_fragment: a.to_string(),
                },
                SseChunk::ToolCallDelta {
                    index: Some(0),
                    id: None,
                    name: None,
                    args_fragment: b.to_string(),
                },
                SseChunk::FinishReason("tool_calls".into()),
                SseChunk::Done,
            ],
        }
    }

    /// A tool call exhibiting real local-server quirks: no `index` anywhere,
    /// id only on the first fragment, arguments split mid-token into three.
    pub fn tool_call_quirky(call_id: &str, name: &str, args: &serde_json::Value) -> Self {
        let args_str = args.to_string();
        let third = args_str.len() / 3;
        let s1 = (0..=third)
            .rev()
            .find(|i| args_str.is_char_boundary(*i))
            .unwrap_or(0);
        let s2 = (s1..=third * 2)
            .rev()
            .find(|i| args_str.is_char_boundary(*i))
            .unwrap_or(s1);
        let (a, rest) = args_str.split_at(s1);
        let (b, c) = rest.split_at(s2 - s1);
        Self {
            chunks: vec![
                SseChunk::ToolCallDelta {
                    index: None,
                    id: Some(call_id.into()),
                    name: Some(name.into()),
                    args_fragment: a.to_string(),
                },
                SseChunk::ToolCallDelta {
                    index: None,
                    id: None,
                    name: None,
                    args_fragment: b.to_string(),
                },
                SseChunk::ToolCallDelta {
                    index: None,
                    id: None,
                    name: None,
                    args_fragment: c.to_string(),
                },
                SseChunk::FinishReason("tool_calls".into()),
                SseChunk::Done,
            ],
        }
    }

    /// Two tool calls in one turn (distinct indices, interleaved fragments).
    pub fn two_tool_calls(
        (id_a, name_a, args_a): (&str, &str, &serde_json::Value),
        (id_b, name_b, args_b): (&str, &str, &serde_json::Value),
    ) -> Self {
        Self {
            chunks: vec![
                SseChunk::ToolCallDelta {
                    index: Some(0),
                    id: Some(id_a.into()),
                    name: Some(name_a.into()),
                    args_fragment: String::new(),
                },
                SseChunk::ToolCallDelta {
                    index: Some(1),
                    id: Some(id_b.into()),
                    name: Some(name_b.into()),
                    args_fragment: String::new(),
                },
                SseChunk::ToolCallDelta {
                    index: Some(0),
                    id: None,
                    name: None,
                    args_fragment: args_a.to_string(),
                },
                SseChunk::ToolCallDelta {
                    index: Some(1),
                    id: None,
                    name: None,
                    args_fragment: args_b.to_string(),
                },
                SseChunk::FinishReason("tool_calls".into()),
                SseChunk::Done,
            ],
        }
    }

    /// A stream that emits some text then drops the connection (no `[DONE]`).
    /// The short delay lets the text frame flush before the reset, matching
    /// how a real server dies mid-response.
    pub fn dropped_mid_stream(content: &str) -> Self {
        Self {
            chunks: vec![
                SseChunk::Text(content.to_string()),
                SseChunk::DelayMs(30),
                SseChunk::DropConnection,
            ],
        }
    }

    /// A stream containing an unparseable data payload before valid text.
    pub fn malformed_then_text(content: &str) -> Self {
        Self {
            chunks: vec![
                SseChunk::Raw("{not json at all".into()),
                SseChunk::Text(content.to_string()),
                SseChunk::FinishReason("stop".into()),
                SseChunk::Done,
            ],
        }
    }
}
