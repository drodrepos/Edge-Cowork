//! The OpenAI-compatible streaming client (reqwest + SSE).
//!
//! Tolerance rules, learned from real local servers:
//! - an unparseable `data:` payload is skipped, not fatal;
//! - tool-call fragments go through the accumulator and only surface once
//!   their arguments parse;
//! - a stream that ends without `[DONE]`/finish_reason is an error;
//! - `finish_reason` variants map onto [`StopReason`], with unknown values
//!   treated as end-of-turn.

use std::collections::VecDeque;

use eventsource_stream::Eventsource;
use futures_util::StreamExt;
use serde::Deserialize;
use serde_json::json;

use crate::protocol::{
    ChatMessage, ChatRequest, ProviderEvent, Role, StopReason, StreamFailure, Usage,
};
use crate::provider::accumulator::{DeltaToolCall, ToolCallAccumulator};
use crate::provider::think_tags::{Piece, ThinkTags};
use crate::provider::{EventStream, Provider, ProviderError};
use crate::storage::settings::{KEY_NEEDS_HTTPS, key_may_travel};

/// A base URL as requests use it: spaces and trailing slashes gone, and a
/// pasted `/chat/completions` taken off, since the request adds it.
pub fn base_url(input: &str) -> String {
    let mut url = input.trim().trim_end_matches('/');
    const ENDPOINT: &str = "/chat/completions";
    if url.len() >= ENDPOINT.len()
        && url.is_char_boundary(url.len() - ENDPOINT.len())
        && url[url.len() - ENDPOINT.len()..].eq_ignore_ascii_case(ENDPOINT)
    {
        url = url[..url.len() - ENDPOINT.len()].trim_end_matches('/');
    }
    url.to_string()
}

#[derive(Debug, Clone)]
pub struct OpenAiCompat {
    /// Base URL including the version segment, e.g. `http://127.0.0.1:11434/v1`.
    base_url: String,
    api_key: Option<String>,
    client: reqwest::Client,
}

impl OpenAiCompat {
    pub fn new(base_url: impl Into<String>, api_key: Option<String>) -> Self {
        let base_url = self::base_url(&base_url.into());
        // Connect and response-header timeouts only; no total timeout, since
        // a long generation is normal. A local runtime loading a large model
        // can take a while to answer, hence the generous header budget.
        let client = reqwest::Client::builder()
            .connect_timeout(std::time::Duration::from_secs(10))
            .read_timeout(std::time::Duration::from_secs(300))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            base_url,
            api_key,
            client,
        }
    }

    fn wire_messages(messages: &[ChatMessage]) -> Vec<serde_json::Value> {
        messages
            .iter()
            .map(|m| {
                let role = match m.role {
                    Role::System => "system",
                    Role::User => "user",
                    Role::Assistant => "assistant",
                    Role::Tool => "tool",
                };
                let mut obj = json!({"role": role});
                // Content may be omitted only on an assistant turn that
                // carries tool_calls instead; an assistant message with
                // neither is rejected by strict servers, so it gets "".
                if let Some(c) = &m.content {
                    obj["content"] = json!(c);
                } else if m.role != Role::Assistant || m.tool_calls.is_empty() {
                    obj["content"] = json!("");
                }
                if !m.tool_calls.is_empty() {
                    obj["tool_calls"] = json!(
                        m.tool_calls
                            .iter()
                            .map(|c| {
                                json!({
                                    "id": c.id,
                                    "type": "function",
                                    "function": {
                                        "name": c.name,
                                        "arguments": c.arguments.to_string(),
                                    }
                                })
                            })
                            .collect::<Vec<_>>()
                    );
                }
                if let Some(id) = &m.tool_call_id {
                    obj["tool_call_id"] = json!(id);
                }
                obj
            })
            .collect()
    }

    fn build_body(req: &ChatRequest) -> serde_json::Value {
        let mut body = json!({
            "model": req.model,
            "messages": Self::wire_messages(&req.messages),
            "stream": true,
        });
        if !req.tools.is_empty() {
            body["tools"] = json!(
                req.tools
                    .iter()
                    .map(|t| {
                        json!({
                            "type": "function",
                            "function": {
                                "name": t.name,
                                "description": t.description,
                                "parameters": t.parameters,
                            }
                        })
                    })
                    .collect::<Vec<_>>()
            );
            if req.text_only {
                body["tool_choice"] = json!("none");
            }
        }
        if let Some(t) = req.temperature {
            body["temperature"] = json!(t);
        }
        if let Some(effort) = &req.reasoning_effort {
            body["reasoning_effort"] = json!(effort);
        }
        body
    }
}

// ---- wire chunk shapes (all fields defensive/optional) ----

#[derive(Debug, Deserialize)]
struct StreamChunk {
    #[serde(default)]
    choices: Vec<WireChoice>,
    #[serde(default)]
    usage: Option<WireUsage>,
    /// Why the provider stopped the reply, when it says so inside the
    /// stream: an object with a message, or a plain string.
    #[serde(default)]
    error: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize)]
struct WireChoice {
    #[serde(default)]
    delta: WireDelta,
    #[serde(default)]
    finish_reason: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct WireDelta {
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    reasoning_content: Option<serde_json::Value>,
    #[serde(default)]
    reasoning: Option<serde_json::Value>,
    #[serde(default)]
    tool_calls: Option<Vec<WireDeltaToolCall>>,
}

#[derive(Debug, Deserialize)]
struct WireDeltaToolCall {
    #[serde(default)]
    index: Option<u32>,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    function: Option<WireDeltaFn>,
}

#[derive(Debug, Deserialize)]
struct WireDeltaFn {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    arguments: Option<String>,
}

#[derive(Debug, Deserialize)]
struct WireUsage {
    #[serde(default)]
    prompt_tokens: u64,
    #[serde(default)]
    completion_tokens: u64,
}

/// Decoder state carried across SSE events.
struct Decode<S> {
    events: S,
    tags: ThinkTags,
    acc: Option<ToolCallAccumulator>,
    finish_reason: Option<String>,
    usage: Option<Usage>,
    out: VecDeque<ProviderEvent>,
    terminated: bool,
}

impl<S> Decode<S> {
    fn push_pieces(&mut self, pieces: Vec<Piece>) {
        for piece in pieces {
            self.out.push_back(match piece {
                Piece::Text(t) => ProviderEvent::TextDelta(t),
                Piece::Thinking(t) => ProviderEvent::ThinkingDelta(t),
            });
        }
    }

    /// Release content held back as a possible partial tag.
    fn flush_content(&mut self) {
        let pieces = self.tags.flush();
        self.push_pieces(pieces);
    }

    /// Emit terminal events once the stream concludes cleanly.
    fn conclude(&mut self) {
        self.flush_content();
        let acc = self.acc.take().unwrap_or_default();
        let had_calls = !acc.is_empty();
        if had_calls {
            match acc.finish() {
                Ok(calls) => {
                    for c in calls {
                        self.out.push_back(ProviderEvent::ToolCallReady(c));
                    }
                }
                // The length limit cut a call short: nothing in the step can
                // run, and the stop below says why.
                Err(_) if self.finish_reason.as_deref() == Some("length") => {}
                Err(e) => {
                    self.out
                        .push_back(ProviderEvent::Error(StreamFailure::UnreadableCall {
                            detail: super::capped(&e),
                        }));
                    self.terminated = true;
                    return;
                }
            }
        }
        if let Some(u) = self.usage.take() {
            self.out.push_back(ProviderEvent::Usage(u));
        }
        let stop = match self.finish_reason.as_deref() {
            Some("tool_calls") | Some("function_call") => StopReason::ToolCalls,
            Some("length") => StopReason::Length,
            // "stop", unknown variants, or a [DONE] with no finish_reason:
            // if tool calls accumulated, honor them.
            _ if had_calls => StopReason::ToolCalls,
            _ => StopReason::EndTurn,
        };
        self.out.push_back(ProviderEvent::Done(stop));
        self.terminated = true;
    }

    fn handle_payload(&mut self, data: &str) {
        if data.trim() == "[DONE]" {
            self.conclude();
            return;
        }
        let Ok(chunk) = serde_json::from_str::<StreamChunk>(data) else {
            tracing::warn!(
                bytes = data.len(),
                "skipping a stream chunk that is not JSON"
            );
            return;
        };
        let finished_in_error = chunk
            .choices
            .iter()
            .any(|c| c.finish_reason.as_deref() == Some("error"));
        if chunk.error.is_some() || finished_in_error {
            self.flush_content();
            self.out
                .push_back(ProviderEvent::Error(StreamFailure::Stopped {
                    said: chunk.error.as_ref().and_then(super::provider_said),
                }));
            self.terminated = true;
            return;
        }
        if let Some(u) = chunk.usage {
            self.usage = Some(Usage {
                input_tokens: u.prompt_tokens,
                output_tokens: u.completion_tokens,
            });
        }
        for choice in chunk.choices {
            let reasoning_fields = [choice.delta.reasoning_content, choice.delta.reasoning];
            match reasoning_fields
                .iter()
                .flatten()
                .find_map(|v| v.as_str().filter(|s| !s.is_empty()))
            {
                Some(reasoning) => self
                    .out
                    .push_back(ProviderEvent::ThinkingDelta(reasoning.to_string())),
                None => {
                    if reasoning_fields
                        .iter()
                        .flatten()
                        .any(|v| !v.is_string() && !v.is_null())
                    {
                        tracing::debug!("reasoning field ignored: not a string");
                    }
                }
            }
            if let Some(content) = choice.delta.content
                && !content.is_empty()
            {
                let pieces = self.tags.feed(&content);
                self.push_pieces(pieces);
            }
            if let Some(calls) = choice.delta.tool_calls {
                if self.acc.is_none() {
                    self.out.push_back(ProviderEvent::ToolCallsStarted);
                }
                let acc = self.acc.get_or_insert_with(ToolCallAccumulator::new);
                for c in calls {
                    let (name, arguments) = match c.function {
                        Some(f) => (f.name, f.arguments),
                        None => (None, None),
                    };
                    acc.push(DeltaToolCall {
                        index: c.index,
                        id: c.id,
                        name,
                        arguments,
                    });
                }
            }
            if let Some(reason) = choice.finish_reason
                && !reason.is_empty()
            {
                self.finish_reason = Some(reason);
            }
        }
    }
}

#[async_trait::async_trait]
impl Provider for OpenAiCompat {
    async fn chat_stream(&self, req: &ChatRequest) -> Result<EventStream, ProviderError> {
        if self.api_key.is_some() && !key_may_travel(&self.base_url) {
            return Err(ProviderError::Setup(KEY_NEEDS_HTTPS.into()));
        }
        let url = format!("{}/chat/completions", self.base_url);
        let mut request = self.client.post(&url).json(&Self::build_body(req));
        if let Some(key) = &self.api_key {
            request = request.bearer_auth(key);
        }
        let response = request
            .send()
            .await
            .map_err(|e| ProviderError::sending(e, &self.base_url))?;
        let status = response.status();
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            return Err(match status.as_u16() {
                404 => ProviderError::NoSuchModel { body },
                status @ (401 | 403) => ProviderError::Refused {
                    status,
                    key_sent: self.api_key.is_some(),
                    body,
                },
                status => ProviderError::Api { status, body },
            });
        }

        let events = response.bytes_stream().eventsource();
        let state = Decode {
            events,
            tags: ThinkTags::new(),
            acc: None,
            finish_reason: None,
            usage: None,
            out: VecDeque::new(),
            terminated: false,
        };

        let stream = futures_util::stream::unfold(state, |mut st| async move {
            loop {
                if let Some(ev) = st.out.pop_front() {
                    return Some((ev, st));
                }
                if st.terminated {
                    return None;
                }
                match st.events.next().await {
                    Some(Ok(event)) => st.handle_payload(&event.data),
                    Some(Err(e)) => {
                        st.flush_content();
                        st.out
                            .push_back(ProviderEvent::Error(StreamFailure::Dropped {
                                detail: Some(e.to_string()),
                            }));
                        st.terminated = true;
                    }
                    None => {
                        // Ended without [DONE]: if we saw a finish_reason the
                        // server just skipped the terminator (some do) —
                        // conclude normally. Otherwise the stream was cut.
                        if st.finish_reason.is_some() {
                            st.conclude();
                        } else {
                            st.flush_content();
                            st.out
                                .push_back(ProviderEvent::Error(StreamFailure::Dropped {
                                    detail: None,
                                }));
                            st.terminated = true;
                        }
                    }
                }
            }
        });

        Ok(Box::pin(stream))
    }
}

#[cfg(test)]
mod base_url_tests {
    use super::base_url;

    #[test]
    fn a_pasted_request_address_keeps_only_its_base() {
        // The first cloud-model run (2026-09-24): the settings field's hint
        // never said the app adds /chat/completions, and a pasted full
        // address doubles it.
        for given in [
            "https://openrouter.ai/api/v1",
            "https://openrouter.ai/api/v1/",
            " https://openrouter.ai/api/v1/chat/completions ",
            "https://openrouter.ai/api/v1/chat/completions/",
            "https://openrouter.ai/api/v1/Chat/Completions",
        ] {
            assert_eq!(base_url(given), "https://openrouter.ai/api/v1", "{given:?}");
        }
        assert_eq!(
            base_url("http://127.0.0.1:11434/v1"),
            "http://127.0.0.1:11434/v1"
        );
        assert_eq!(
            base_url("https://example.com/completions"),
            "https://example.com/completions"
        );
        assert_eq!(base_url("/chat/completions"), "");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hello() -> ChatRequest {
        ChatRequest {
            model: "m".into(),
            messages: vec![ChatMessage::user("hello".to_string())],
            tools: Vec::new(),
            temperature: None,
            reasoning_effort: None,
            text_only: false,
        }
    }

    #[tokio::test]
    async fn a_key_is_refused_before_it_could_cross_the_network_unencrypted() {
        for base in ["http://192.0.2.1/v1", "http://api.example.com/v1"] {
            let provider = OpenAiCompat::new(base, Some("k".into()));
            match provider.chat_stream(&hello()).await {
                Err(ProviderError::Setup(said)) => assert_eq!(said, KEY_NEEDS_HTTPS, "{base}"),
                Err(other) => panic!("{base}: {other}"),
                Ok(_) => panic!("{base}: sent"),
            }
        }
    }
}
