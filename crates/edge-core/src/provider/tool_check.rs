//! Whether a model can call the app's tools: one short request offering a
//! single tool. Nothing the model asks for is run.

use std::time::Duration;

use futures_util::StreamExt;

use super::{EventStream, Provider, ProviderError};
use crate::protocol::{ChatMessage, ChatRequest, ProviderEvent, StreamFailure, ToolDef};
use crate::storage::settings::{Thinking, ToolUse};

pub const CHECK_TOOL: &str = "say_ready";

pub const CHECK_LIMIT: Duration = Duration::from_secs(180);

const TOO_SLOW: &str = "The model didn't answer within 3 minutes. Check again later; for a model on this Mac, make sure its server is running.";

const DROPPED: &str = "The connection dropped during the check. Check again.";

fn request(
    model: &str,
    temperature: Option<f64>,
    thinking: Thinking,
    with_tool: bool,
) -> ChatRequest {
    let tools = if with_tool {
        vec![ToolDef {
            name: CHECK_TOOL.into(),
            description: "Says one word back to the app.".into(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {"word": {"type": "string"}},
                "required": ["word"],
            }),
        }]
    } else {
        Vec::new()
    };
    ChatRequest {
        model: model.into(),
        messages: vec![ChatMessage::user(format!(
            "This is a short test from the app. Use the {CHECK_TOOL} tool to say the word ready."
        ))],
        tools,
        temperature,
        reasoning_effort: thinking.effort().map(String::from),
        text_only: false,
    }
}

/// `Err` means the check could not tell, and carries the reason. A
/// request the server refuses as a bad request, or answers with 404 as
/// OpenRouter does for a model without tool support, is sent again
/// without the tool: if that one is answered, the tool was what the
/// server refused. A busy server, a timeout, or a fault on its side is not
/// retried, since the second request could then succeed for another
/// reason.
pub async fn check_tool_use(
    provider: &dyn Provider,
    model: &str,
    temperature: Option<f64>,
    thinking: Thinking,
    limit: Duration,
) -> Result<ToolUse, ProviderError> {
    let check = async {
        let refused = match provider
            .chat_stream(&request(model, temperature, thinking, true))
            .await
        {
            Ok(stream) => return with_tool(stream).await,
            Err(e) => e,
        };
        match refused {
            ProviderError::NoSuchModel { .. } => {}
            ProviderError::Api { status, .. }
                if (400..500).contains(&status) && status != 408 && status != 429 => {}
            other => return Err(other),
        }
        let stream = provider
            .chat_stream(&request(model, temperature, thinking, false))
            .await?;
        answered(stream).await?;
        Ok(ToolUse::Unsupported)
    };
    tokio::time::timeout(limit, check)
        .await
        .unwrap_or_else(|_| Err(ProviderError::Setup(TOO_SLOW.into())))
}

/// A reply that failed partway, worded for Settings: the transcript's own
/// sentences speak of a conversation.
fn broke_off(failure: Option<StreamFailure>) -> ProviderError {
    ProviderError::Setup(match failure {
        None | Some(StreamFailure::Dropped { detail: None }) => DROPPED.into(),
        Some(StreamFailure::Dropped {
            detail: Some(detail),
        }) => format!("{DROPPED}\n{detail}"),
        Some(stopped @ StreamFailure::Stopped { .. }) => stopped.transcript(),
        Some(StreamFailure::UnreadableCall { detail }) => {
            format!("The model sent a tool call the app couldn't read. Check again.\n{detail}")
        }
    })
}

async fn with_tool(mut stream: EventStream) -> Result<ToolUse, ProviderError> {
    loop {
        match stream.next().await {
            Some(ProviderEvent::ToolCallReady(call)) if call.name == CHECK_TOOL => {
                return Ok(ToolUse::Works);
            }
            Some(ProviderEvent::Done(_)) => return Ok(ToolUse::AnswersInText),
            Some(ProviderEvent::Error(failure)) => return Err(broke_off(Some(failure))),
            Some(_) => {}
            None => return Err(broke_off(None)),
        }
    }
}

async fn answered(mut stream: EventStream) -> Result<(), ProviderError> {
    loop {
        match stream.next().await {
            Some(
                ProviderEvent::TextDelta(_)
                | ProviderEvent::ThinkingDelta(_)
                | ProviderEvent::Done(_),
            ) => return Ok(()),
            Some(ProviderEvent::Error(failure)) => return Err(broke_off(Some(failure))),
            Some(_) => {}
            None => return Err(broke_off(None)),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use async_trait::async_trait;

    use super::*;
    use crate::protocol::{StopReason, ToolCall};

    enum Reply {
        Events(Vec<ProviderEvent>),
        Status(u16),
        NoSuchModel,
        Never,
    }

    struct Scripted {
        replies: Mutex<Vec<Reply>>,
        seen: Mutex<Vec<ChatRequest>>,
    }

    impl Scripted {
        fn new(replies: Vec<Reply>) -> Self {
            Self {
                replies: Mutex::new(replies),
                seen: Mutex::new(Vec::new()),
            }
        }

        fn tools_sent(&self) -> Vec<usize> {
            self.seen
                .lock()
                .unwrap()
                .iter()
                .map(|r| r.tools.len())
                .collect()
        }
    }

    #[async_trait]
    impl Provider for Scripted {
        async fn chat_stream(&self, req: &ChatRequest) -> Result<EventStream, ProviderError> {
            self.seen.lock().unwrap().push(req.clone());
            let reply = self.replies.lock().unwrap().remove(0);
            match reply {
                Reply::Events(events) => Ok(Box::pin(futures_util::stream::iter(events))),
                Reply::Status(status) => Err(ProviderError::Api {
                    status,
                    body: "said no".into(),
                }),
                Reply::NoSuchModel => Err(ProviderError::NoSuchModel {
                    body: "model not found".into(),
                }),
                Reply::Never => Ok(Box::pin(futures_util::stream::pending())),
            }
        }
    }

    fn call(name: &str) -> ProviderEvent {
        ProviderEvent::ToolCallReady(ToolCall {
            id: "c1".into(),
            name: name.into(),
            arguments: serde_json::json!({"word": "ready"}),
        })
    }

    fn text(s: &str) -> ProviderEvent {
        ProviderEvent::TextDelta(s.into())
    }

    async fn run(provider: &Scripted) -> Result<ToolUse, ProviderError> {
        check_tool_use(
            provider,
            "m",
            Some(0.7),
            Thinking::High,
            Duration::from_millis(200),
        )
        .await
    }

    #[tokio::test]
    async fn a_call_to_the_offered_tool_passes_and_the_request_is_a_runs_own() {
        let provider = Scripted::new(vec![Reply::Events(vec![
            ProviderEvent::ThinkingDelta("I should call it.".into()),
            ProviderEvent::ToolCallsStarted,
            call(CHECK_TOOL),
            ProviderEvent::Done(StopReason::ToolCalls),
        ])]);
        assert_eq!(run(&provider).await.unwrap(), ToolUse::Works);
        let seen = provider.seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        let req = &seen[0];
        assert_eq!(req.model, "m");
        assert_eq!(req.tools.len(), 1);
        assert_eq!(req.tools[0].name, CHECK_TOOL);
        assert_eq!(req.temperature, Some(0.7));
        assert_eq!(req.reasoning_effort.as_deref(), Some("high"));
        assert!(!req.text_only);
    }

    /// The 3B in the plan's note wrote its call as JSON text.
    #[tokio::test]
    async fn a_call_written_as_text_or_to_another_tool_answers_in_text() {
        let as_text = Scripted::new(vec![Reply::Events(vec![
            text(r#"{"name": "say_ready", "arguments": {"word": "ready"}}"#),
            ProviderEvent::Done(StopReason::EndTurn),
        ])]);
        assert_eq!(run(&as_text).await.unwrap(), ToolUse::AnswersInText);

        let other_tool = Scripted::new(vec![Reply::Events(vec![
            call("write_file"),
            ProviderEvent::Done(StopReason::ToolCalls),
        ])]);
        assert_eq!(run(&other_tool).await.unwrap(), ToolUse::AnswersInText);
    }

    /// Ollama answers a model without tool support with a 400 before it
    /// loads the model, and the same request without tools is answered.
    #[tokio::test]
    async fn a_refusal_that_goes_away_without_the_tool_means_tools_are_unsupported() {
        let provider = Scripted::new(vec![
            Reply::Status(400),
            Reply::Events(vec![
                text("```python"),
                ProviderEvent::Done(StopReason::EndTurn),
            ]),
        ]);
        assert_eq!(run(&provider).await.unwrap(), ToolUse::Unsupported);
        assert_eq!(provider.tools_sent(), vec![1, 0]);
    }

    #[tokio::test]
    async fn a_refusal_that_stays_without_the_tool_is_not_a_result() {
        let provider = Scripted::new(vec![Reply::Status(400), Reply::Status(400)]);
        let err = run(&provider).await.unwrap_err();
        assert!(matches!(err, ProviderError::Api { status: 400, .. }));
        assert_eq!(provider.tools_sent(), vec![1, 0]);
    }

    #[tokio::test]
    async fn a_busy_or_failing_server_is_not_retried_and_is_not_a_result() {
        for status in [408, 429, 500, 503] {
            let provider = Scripted::new(vec![
                Reply::Status(status),
                Reply::Events(vec![text("hi"), ProviderEvent::Done(StopReason::EndTurn)]),
            ]);
            let err = run(&provider).await.unwrap_err();
            assert!(matches!(err, ProviderError::Api { status: s, .. } if s == status));
            assert_eq!(provider.tools_sent(), vec![1]);
        }
    }

    /// OpenRouter answers a model without tool support with a 404: "No
    /// endpoints found that support tool use."
    #[tokio::test]
    async fn a_404_that_goes_away_without_the_tool_means_tools_are_unsupported() {
        let provider = Scripted::new(vec![
            Reply::NoSuchModel,
            Reply::Events(vec![
                text("Hello"),
                ProviderEvent::Done(StopReason::EndTurn),
            ]),
        ]);
        assert_eq!(run(&provider).await.unwrap(), ToolUse::Unsupported);
        assert_eq!(provider.tools_sent(), vec![1, 0]);
    }

    #[tokio::test]
    async fn a_wrong_model_name_is_tried_without_the_tool_and_is_not_a_result() {
        let provider = Scripted::new(vec![Reply::NoSuchModel, Reply::NoSuchModel]);
        let err = run(&provider).await.unwrap_err();
        assert!(matches!(err, ProviderError::NoSuchModel { .. }));
        assert_eq!(provider.tools_sent(), vec![1, 0]);
    }

    /// The reason is shown in Settings, so it never speaks of a transcript
    /// ("kept above", "send a message to continue"), and a provider's own
    /// reason for stopping leads rather than hiding under Details.
    #[tokio::test]
    async fn each_kind_of_stream_failure_is_worded_for_settings() {
        let reason = |failure: StreamFailure| async move {
            let provider = Scripted::new(vec![Reply::Events(vec![ProviderEvent::Error(failure)])]);
            run(&provider).await.unwrap_err().to_string()
        };
        let dropped = reason(StreamFailure::Dropped {
            detail: Some("error decoding response body".into()),
        })
        .await;
        assert_eq!(
            dropped,
            "The connection dropped during the check. Check again.\nerror decoding response body"
        );
        assert!(!dropped.contains("send a message") && !dropped.contains("kept above"));

        assert_eq!(
            reason(StreamFailure::Stopped {
                said: Some("Insufficient credits".into())
            })
            .await,
            "The provider stopped the reply: Insufficient credits"
        );
        assert_eq!(
            reason(StreamFailure::UnreadableCall {
                detail: "tool call 'say_ready' has unparseable arguments".into()
            })
            .await,
            "The model sent a tool call the app couldn't read. Check again.\ntool call 'say_ready' has unparseable arguments"
        );

        let ended = Scripted::new(vec![Reply::Events(vec![text("Sure")])]);
        assert_eq!(
            run(&ended).await.unwrap_err().to_string(),
            "The connection dropped during the check. Check again."
        );
        let retry_ended = Scripted::new(vec![Reply::Status(400), Reply::Events(vec![])]);
        assert_eq!(
            run(&retry_ended).await.unwrap_err().to_string(),
            "The connection dropped during the check. Check again."
        );
    }

    #[tokio::test]
    async fn a_model_that_never_answers_stops_at_the_limit() {
        let provider = Scripted::new(vec![Reply::Never]);
        let reason = run(&provider).await.unwrap_err().to_string();
        assert_eq!(reason, TOO_SLOW);
        assert!(
            reason.contains("on this Mac"),
            "a cloud model has no server to start"
        );
    }
}
