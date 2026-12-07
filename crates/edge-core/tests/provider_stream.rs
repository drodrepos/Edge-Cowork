//! Integration: the OpenAI-compat streaming client against the scriptable
//! mock server, including the quirk/failure scripts.

use edge_core::protocol::{ChatMessage, ChatRequest, ProviderEvent, StopReason, ToolDef};
use edge_core::provider::openai_compat::OpenAiCompat;
use edge_core::provider::{Provider, discovery};
use edge_mockoai::{MockServer, MockTurn, SseChunk};
use futures_util::StreamExt;
use serde_json::json;

fn request() -> ChatRequest {
    ChatRequest {
        model: "mock-model".into(),
        messages: vec![
            ChatMessage::system("You are the assistant in Edge Cowork."),
            ChatMessage::user("do the thing"),
        ],
        tools: vec![ToolDef {
            name: "write_file".into(),
            description: "Write a file".into(),
            parameters: json!({"type": "object", "properties": {"path": {"type": "string"}}}),
        }],
        temperature: Some(0.7),
        reasoning_effort: None,
        text_only: false,
    }
}

async fn collect(server: &MockServer) -> Vec<ProviderEvent> {
    let provider = OpenAiCompat::new(server.base_url.clone(), None);
    let mut stream = provider
        .chat_stream(&request())
        .await
        .expect("stream opens");
    let mut events = Vec::new();
    while let Some(e) = stream.next().await {
        events.push(e);
    }
    events
}

fn joined_text(events: &[ProviderEvent]) -> String {
    events
        .iter()
        .filter_map(|e| match e {
            ProviderEvent::TextDelta(t) => Some(t.as_str()),
            _ => None,
        })
        .collect()
}

fn joined_thinking(events: &[ProviderEvent]) -> String {
    events
        .iter()
        .filter_map(|e| match e {
            ProviderEvent::ThinkingDelta(t) => Some(t.as_str()),
            _ => None,
        })
        .collect()
}

/// A chunk carrying reasoning in a named delta field.
fn reasoning_chunk(field: &str, text: &str) -> SseChunk {
    SseChunk::Raw(
        json!({
            "id": "chatcmpl-mock",
            "object": "chat.completion.chunk",
            "choices": [{"index": 0, "delta": {field: text}, "finish_reason": null}]
        })
        .to_string(),
    )
}

#[tokio::test]
async fn reasoning_fields_stream_as_thinking_not_text() {
    let server = MockServer::start(vec![MockTurn {
        chunks: vec![
            reasoning_chunk("reasoning_content", "one "),
            reasoning_chunk("reasoning", "two"),
            SseChunk::Text("prose".into()),
            SseChunk::FinishReason("stop".into()),
            SseChunk::Done,
        ],
    }])
    .await;
    let events = collect(&server).await;
    assert_eq!(joined_thinking(&events), "one two");
    assert_eq!(joined_text(&events), "prose");
    assert_eq!(
        events.last(),
        Some(&ProviderEvent::Done(StopReason::EndTurn))
    );
}

#[tokio::test]
async fn inline_think_tags_stream_as_thinking_and_held_text_is_released_before_done() {
    let server = MockServer::start(vec![MockTurn {
        chunks: vec![
            SseChunk::Text("<thi".into()),
            SseChunk::Text("nk>plan</think>\n\nanswer <".into()),
            SseChunk::FinishReason("stop".into()),
            SseChunk::Done,
        ],
    }])
    .await;
    let events = collect(&server).await;
    assert_eq!(joined_thinking(&events), "plan");
    assert_eq!(joined_text(&events), "answer <");
    assert_eq!(
        events.last(),
        Some(&ProviderEvent::Done(StopReason::EndTurn))
    );
}

#[tokio::test]
async fn a_reasoning_field_that_is_not_a_string_is_ignored_not_fatal() {
    let server = MockServer::start(vec![MockTurn {
        chunks: vec![
            SseChunk::Raw(
                json!({
                    "id": "chatcmpl-mock",
                    "object": "chat.completion.chunk",
                    "choices": [{"index": 0, "delta": {"content": "Here ", "reasoning": {"text": "x"}}, "finish_reason": null}]
                })
                .to_string(),
            ),
            SseChunk::Text("we go".into()),
            SseChunk::FinishReason("stop".into()),
            SseChunk::Done,
        ],
    }])
    .await;
    let events = collect(&server).await;
    assert_eq!(joined_text(&events), "Here we go", "{events:?}");
    assert_eq!(joined_thinking(&events), "");
}

#[tokio::test]
async fn reasoning_under_both_field_names_streams_once() {
    let server = MockServer::start(vec![MockTurn {
        chunks: vec![
            SseChunk::Raw(
                json!({
                    "id": "chatcmpl-mock",
                    "object": "chat.completion.chunk",
                    "choices": [{"index": 0, "delta": {"reasoning_content": "Let me weigh ", "reasoning": "Let me weigh "}, "finish_reason": null}]
                })
                .to_string(),
            ),
            SseChunk::Text("ok".into()),
            SseChunk::FinishReason("stop".into()),
            SseChunk::Done,
        ],
    }])
    .await;
    let events = collect(&server).await;
    assert_eq!(joined_thinking(&events), "Let me weigh ");
}

#[tokio::test]
async fn the_first_tool_call_fragment_is_marked_before_the_calls_arrive() {
    let args = json!({"path": "/g/notes.md", "content": "hello"});
    let mut turn = MockTurn::tool_call("call_9", "write_file", &args);
    turn.chunks
        .insert(0, reasoning_chunk("reasoning_content", "plan"));
    let server = MockServer::start(vec![turn]).await;
    let events = collect(&server).await;
    let kinds: Vec<&str> = events
        .iter()
        .map(|e| match e {
            ProviderEvent::ThinkingDelta(_) => "thinking",
            ProviderEvent::ToolCallsStarted => "calls-started",
            ProviderEvent::ToolCallReady(_) => "call",
            ProviderEvent::Done(_) => "done",
            _ => "other",
        })
        .collect();
    assert_eq!(kinds, vec!["thinking", "calls-started", "call", "done"]);
}

#[tokio::test]
async fn plain_text_turn_streams_and_ends() {
    let server = MockServer::start(vec![MockTurn::text("Hello there, world.")]).await;
    let events = collect(&server).await;
    assert_eq!(joined_text(&events), "Hello there, world.");
    assert_eq!(
        events.last(),
        Some(&ProviderEvent::Done(StopReason::EndTurn))
    );
}

#[tokio::test]
async fn well_formed_tool_call_parses() {
    let args = json!({"path": "/g/notes.md", "content": "hello"});
    let server = MockServer::start(vec![MockTurn::tool_call("call_9", "write_file", &args)]).await;
    let events = collect(&server).await;

    let calls: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            ProviderEvent::ToolCallReady(c) => Some(c),
            _ => None,
        })
        .collect();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].id, "call_9");
    assert_eq!(calls[0].name, "write_file");
    assert_eq!(calls[0].arguments, args);
    assert_eq!(
        events.last(),
        Some(&ProviderEvent::Done(StopReason::ToolCalls))
    );
}

#[tokio::test]
async fn quirky_tool_call_still_parses() {
    let args = json!({"path": "/g/data.csv", "content": "a,b,c\n1,2,3"});
    let server =
        MockServer::start(vec![MockTurn::tool_call_quirky("q1", "write_file", &args)]).await;
    let events = collect(&server).await;
    let call = events
        .iter()
        .find_map(|e| match e {
            ProviderEvent::ToolCallReady(c) => Some(c),
            _ => None,
        })
        .expect("tool call surfaced despite quirks");
    assert_eq!(call.arguments, args);
    assert_eq!(
        events.last(),
        Some(&ProviderEvent::Done(StopReason::ToolCalls))
    );
}

#[tokio::test]
async fn two_interleaved_tool_calls_both_surface_in_order() {
    let a = json!({"path": "/g/a.txt"});
    let b = json!({"path": "/g"});
    let server = MockServer::start(vec![MockTurn::two_tool_calls(
        ("ca", "read_file", &a),
        ("cb", "list_dir", &b),
    )])
    .await;
    let events = collect(&server).await;
    let calls: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            ProviderEvent::ToolCallReady(c) => Some((c.name.as_str(), c.arguments.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(calls, vec![("read_file", a), ("list_dir", b)]);
}

#[tokio::test]
async fn malformed_chunk_is_skipped_not_fatal() {
    let server = MockServer::start(vec![MockTurn::malformed_then_text("still fine")]).await;
    let events = collect(&server).await;
    assert_eq!(joined_text(&events), "still fine");
    assert_eq!(
        events.last(),
        Some(&ProviderEvent::Done(StopReason::EndTurn))
    );
}

#[tokio::test]
async fn dropped_stream_surfaces_error_not_hang() {
    let server = MockServer::start(vec![MockTurn::dropped_mid_stream("partial answer")]).await;
    let events = collect(&server).await;
    assert_eq!(joined_text(&events), "partial answer");
    assert!(
        matches!(events.last(), Some(ProviderEvent::Error(_))),
        "expected terminal error, got {:?}",
        events.last()
    );
}

#[tokio::test]
async fn usage_chunk_is_reported() {
    let mut turn = MockTurn::text("ok");
    // Insert a usage chunk before the terminator.
    let done = turn.chunks.pop().unwrap(); // Done
    turn.chunks.push(SseChunk::Usage {
        prompt_tokens: 42,
        completion_tokens: 7,
    });
    turn.chunks.push(done);
    let server = MockServer::start(vec![turn]).await;
    let events = collect(&server).await;
    assert!(events.iter().any(|e| matches!(
        e,
        ProviderEvent::Usage(u) if u.input_tokens == 42 && u.output_tokens == 7
    )));
}

#[tokio::test]
async fn request_body_carries_model_messages_and_tools() {
    let server = MockServer::start(vec![MockTurn::text("hi")]).await;
    let _ = collect(&server).await;
    let requests = server.requests().await;
    assert_eq!(requests.len(), 1);
    let body = &requests[0];
    assert_eq!(body["model"], "mock-model");
    assert_eq!(body["stream"], true);
    assert_eq!(body["temperature"], 0.7);
    assert_eq!(body["messages"][0]["role"], "system");
    assert_eq!(body["messages"][1]["role"], "user");
    assert_eq!(body["tools"][0]["function"]["name"], "write_file");
}

#[tokio::test]
async fn discovery_lists_models_and_probe_finds_endpoint() {
    let server = MockServer::start(vec![]).await;
    let models = discovery::list_models(&server.base_url).await.unwrap();
    assert_eq!(models, vec!["mock-model".to_string()]);

    let found = discovery::probe(&[
        server.base_url.clone(),
        "http://127.0.0.1:1/v1".to_string(), // nothing listens here
    ])
    .await;
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].base_url, server.base_url);
    assert_eq!(found[0].model_ids, vec!["mock-model".to_string()]);
}

#[tokio::test]
async fn the_effort_word_is_sent_only_when_set() {
    let server = MockServer::start(vec![MockTurn::text("ok"), MockTurn::text("ok")]).await;
    let provider = OpenAiCompat::new(server.base_url.clone(), None);

    let mut plain = provider.chat_stream(&request()).await.unwrap();
    while plain.next().await.is_some() {}

    let mut req = request();
    req.reasoning_effort = Some("high".into());
    let mut shaped = provider.chat_stream(&req).await.unwrap();
    while shaped.next().await.is_some() {}

    let requests = server.requests().await;
    assert!(
        requests[0].get("reasoning_effort").is_none(),
        "nothing sent by default: {}",
        requests[0]
    );
    assert_eq!(requests[1]["reasoning_effort"], "high");
}

/// The error a stream ends with, if it ends with one.
fn final_error(events: &[ProviderEvent]) -> Option<String> {
    match events.last() {
        Some(ProviderEvent::Error(e)) => Some(e.transcript()),
        _ => None,
    }
}

/// The review's reproduction: a model writing a long report through a tool
/// hits its limit inside the call's arguments. That is a length stop, not an
/// error, and nothing of the half-written call can run.
#[tokio::test]
async fn a_call_the_length_limit_cut_is_a_length_stop_with_nothing_to_run() {
    let server = MockServer::start(vec![MockTurn {
        chunks: vec![
            SseChunk::Text("Writing it now.".into()),
            SseChunk::ToolCallDelta {
                index: Some(0),
                id: Some("w1".into()),
                name: Some("write_file".into()),
                args_fragment: r#"{"path":"/g/report.md","content":"The first ha"#.into(),
            },
            SseChunk::FinishReason("length".into()),
            SseChunk::Done,
        ],
    }])
    .await;
    let events = collect(&server).await;
    assert_eq!(final_error(&events), None);
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, ProviderEvent::ToolCallReady(_)))
    );
    assert!(matches!(
        events.last(),
        Some(ProviderEvent::Done(StopReason::Length))
    ));
}

/// The same broken call with no length limit behind it is a real failure,
/// said in a sentence, with a bounded detail beneath.
#[tokio::test]
async fn a_call_the_app_cannot_read_is_said_plainly_and_kept_to_a_length() {
    let long = "x".repeat(36_000);
    let server = MockServer::start(vec![MockTurn {
        chunks: vec![
            SseChunk::ToolCallDelta {
                index: Some(0),
                id: Some("w1".into()),
                name: Some("write_file".into()),
                args_fragment: format!(r#"{{"content":"{long}"#),
            },
            SseChunk::FinishReason("tool_calls".into()),
            SseChunk::Done,
        ],
    }])
    .await;
    let events = collect(&server).await;
    let error = final_error(&events).expect("an error");
    let (sentence, detail) = error.split_once('\n').expect("a detail");
    assert_eq!(
        sentence,
        "The model sent an action the app couldn't read. Try asking again."
    );
    assert!(detail.chars().count() <= 401, "{}", detail.chars().count());
}

/// Live run of the PDF tools, 2026-09-30: replies cut off within a second,
/// empty, over and over in one task, and all anyone saw was "stream ended
/// unexpectedly". A provider that stops a reply sends its reason inside
/// the stream before closing it; the reason is what the user sees.
#[tokio::test]
async fn an_error_the_provider_sends_inside_the_stream_is_shown_in_its_words() {
    let server = MockServer::start(vec![MockTurn {
        chunks: vec![SseChunk::Raw(
            json!({
                "error": {
                    "message": "Provider returned error",
                    "code": 400,
                    "metadata": {"raw": "messages: an assistant message must not be empty"}
                }
            })
            .to_string(),
        )],
    }])
    .await;
    let events = collect(&server).await;
    assert_eq!(
        final_error(&events).as_deref(),
        Some(
            "The provider stopped the reply: Provider returned error (code 400): messages: an assistant message must not be empty"
        )
    );
}

#[tokio::test]
async fn an_error_given_as_plain_text_or_beside_a_finish_is_shown_too() {
    let server = MockServer::start(vec![
        MockTurn {
            chunks: vec![SseChunk::Raw(
                json!({"error": "Rate limit exceeded"}).to_string(),
            )],
        },
        MockTurn {
            chunks: vec![
                SseChunk::Text("partial".into()),
                SseChunk::Raw(
                    json!({
                        "choices": [{"index": 0, "delta": {}, "finish_reason": "error"}],
                        "error": {"message": "Upstream timed out", "code": "timeout"}
                    })
                    .to_string(),
                ),
                SseChunk::Done,
            ],
        },
    ])
    .await;
    let first = collect(&server).await;
    assert_eq!(
        final_error(&first).as_deref(),
        Some("The provider stopped the reply: Rate limit exceeded")
    );
    let second = collect(&server).await;
    assert_eq!(joined_text(&second), "partial");
    assert_eq!(
        final_error(&second).as_deref(),
        Some("The provider stopped the reply: Upstream timed out (code timeout)")
    );
}

#[tokio::test]
async fn a_finish_marked_error_with_no_reason_still_ends_as_an_error() {
    let server = MockServer::start(vec![MockTurn {
        chunks: vec![SseChunk::FinishReason("error".into()), SseChunk::Done],
    }])
    .await;
    let events = collect(&server).await;
    assert_eq!(
        final_error(&events).as_deref(),
        Some("The provider stopped the reply and gave no reason.")
    );
}

async fn check(server: &MockServer) -> edge_core::storage::settings::ToolUse {
    use edge_core::provider::tool_check::{CHECK_LIMIT, check_tool_use};
    let provider = OpenAiCompat::new(server.base_url.clone(), None);
    check_tool_use(
        &provider,
        "mock-model",
        Some(0.7),
        edge_core::storage::settings::Thinking::Default,
        CHECK_LIMIT,
    )
    .await
    .expect("the check gets an answer")
}

#[tokio::test]
async fn the_tool_use_check_reads_a_streamed_call_and_a_streamed_text_reply() {
    use edge_core::storage::settings::ToolUse;
    let calls = MockServer::start(vec![MockTurn::tool_call(
        "c1",
        "say_ready",
        &json!({"word": "ready"}),
    )])
    .await;
    assert_eq!(check(&calls).await, ToolUse::Works);

    let writes = MockServer::start(vec![MockTurn::text(
        r#"{"name": "say_ready", "arguments": {"word": "ready"}}"#,
    )])
    .await;
    assert_eq!(check(&writes).await, ToolUse::AnswersInText);
}

/// Adding the standalone mock as a model runs the check against it; its
/// script must still open with the approval card the checklists expect.
#[tokio::test]
async fn the_standalone_mock_answers_the_check_without_spending_a_turn() {
    use edge_core::storage::settings::ToolUse;
    let script = vec![MockTurn::tool_call(
        "call_write_1",
        "write_file",
        &json!({"path": "/tmp/x.md", "content": "hello"}),
    )];
    let answering = MockServer::start_on_looping(0, script.clone(), true).await;
    assert_eq!(check(&answering).await, ToolUse::Works);
    let events = collect(&answering).await;
    assert!(
        events
            .iter()
            .any(|e| matches!(e, ProviderEvent::ToolCallReady(c) if c.name == "write_file")),
        "{events:?}"
    );

    let text_only =
        MockServer::start_on_looping(0, vec![MockTurn::text("no tools here")], false).await;
    assert_eq!(check(&text_only).await, ToolUse::AnswersInText);
}
