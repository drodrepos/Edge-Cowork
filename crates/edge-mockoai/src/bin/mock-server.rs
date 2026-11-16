//! Standalone mock model server for manual and scripted app testing.
//!
//!   `cargo run -p edge-mockoai --bin mock-server -- [port] [text]`
//!
//! Serves a repeating script: a short reply, then a deliberately slow one
//! (so Stop can be exercised), then a markdown-formatted reply. The app's
//! tool-use check is answered with the call it asks for, outside the
//! script. With `text`, every reply is text, the check's included, as
//! from a model that cannot call tools.

use edge_mockoai::{MockServer, MockTurn, SseChunk};

/// A reply that dribbles out word by word, long enough to press Stop.
fn very_slow_text(text: &str, per_word_ms: u64) -> MockTurn {
    let mut chunks = Vec::new();
    for word in text.split_inclusive(' ') {
        chunks.push(SseChunk::DelayMs(per_word_ms));
        chunks.push(SseChunk::Text(word.to_string()));
    }
    chunks.push(SseChunk::FinishReason("stop".into()));
    chunks.push(SseChunk::Done);
    MockTurn { chunks }
}

#[tokio::main]
async fn main() {
    let port: u16 = std::env::args()
        .nth(1)
        .and_then(|a| a.parse().ok())
        .unwrap_or(8765);

    let text_only = std::env::args().nth(2).as_deref() == Some("text");
    let script = if text_only {
        vec![MockTurn::text(
            r#"{"name": "say_ready", "arguments": {"word": "ready"}}"#,
        )]
    } else {
        vec![
            // A write-tier call, so the run parks on an approval card.
            MockTurn::tool_call(
                "call_write_1",
                "write_file",
                &serde_json::json!({"path": "/tmp/edge-mock-demo/notes.md", "content": "hello"}),
            ),
            // Directly after the approval: ~15s of streaming, so both "the view
            // follows a resumed run" and Stop are observable in one sequence.
            very_slow_text(
                "This reply arrives slowly, one word at a time, so that a stop can comfortably land somewhere in the middle of it rather than after it has already finished.",
                550,
            ),
            MockTurn::text("Hello — I'm the mock model. Everything here is scripted."),
            MockTurn::text(
                "Here is **formatted** output:\n\n- first item\n- second item\n\n| Column | Value |\n| --- | --- |\n| rows | render |\n",
            ),
        ]
    };

    let server = MockServer::start_on_looping(port, script, !text_only).await;
    println!("mock model server listening on {}", server.base_url);
    println!("model id: mock-model");
    // Serve until killed.
    std::future::pending::<()>().await;
}
