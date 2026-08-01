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
        context_window: None,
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
