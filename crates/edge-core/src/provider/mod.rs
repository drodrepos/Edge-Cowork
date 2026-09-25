//! Model providers. One protocol — OpenAI-compatible chat completions with
//! tool calling — covers local runtimes and cloud vendors alike; the
//! [`Provider`] trait is the seam for any future native adapters.

pub mod accumulator;
pub mod discovery;
pub mod openai_compat;
pub mod think_tags;

use std::pin::Pin;

use async_trait::async_trait;
use futures_util::Stream;
use thiserror::Error;

use crate::protocol::{ChatRequest, ProviderEvent};

pub type EventStream = Pin<Box<dyn Stream<Item = ProviderEvent> + Send>>;

#[derive(Debug, Error)]
pub enum ProviderError {
    #[error("transport error: {0}")]
    Http(#[from] reqwest::Error),
    #[error("provider returned {status}: {body}")]
    Api { status: u16, body: String },
    /// A 401 or 403 from a chat request: worded by whether a key went with
    /// it, because a provider's own text can mislead — one answers a present
    /// but wrong key with "Missing Authentication header" (2026-09-24).
    #[error("{}", refused(*status, *key_sent, body))]
    Refused {
        status: u16,
        key_sent: bool,
        body: String,
    },
    /// The request could not be made at all, said in a sentence.
    #[error("{0}")]
    Setup(String),
}

fn refused(status: u16, key_sent: bool, body: &str) -> String {
    match (status, key_sent) {
        (401, true) => format!(
            "The provider refused this model's API key ({status}). Check the key in Settings › Models. The provider said: {body}"
        ),
        (_, false) => format!(
            "The provider wants an API key for this model ({status}). Add one in Settings › Models. The provider said: {body}"
        ),
        _ => format!(
            "The provider refused the request ({status}); the key may not have access to this model. The provider said: {body}"
        ),
    }
}

/// Stands in for a model whose request cannot be made, such as one whose
/// key could not be read: the run meets the reason at its first model
/// call, while everything that needs no model — answering a card — still
/// works.
pub struct Unavailable(pub String);

#[async_trait]
impl Provider for Unavailable {
    async fn chat_stream(&self, _req: &ChatRequest) -> Result<EventStream, ProviderError> {
        Err(ProviderError::Setup(self.0.clone()))
    }
}

#[async_trait]
pub trait Provider: Send + Sync {
    /// Open one streaming completion. The stream always terminates with
    /// either `ProviderEvent::Done` or `ProviderEvent::Error`.
    async fn chat_stream(&self, req: &ChatRequest) -> Result<EventStream, ProviderError>;
}

#[cfg(test)]
mod refused_tests {
    use super::ProviderError;

    #[test]
    fn a_refusal_is_worded_by_whether_a_key_went_with_it() {
        let said = r#"{"error":{"message":"Missing Authentication header","code":401}}"#;
        let refused = |status, key_sent| {
            ProviderError::Refused {
                status,
                key_sent,
                body: said.into(),
            }
            .to_string()
        };
        assert_eq!(
            refused(401, true),
            format!(
                "The provider refused this model's API key (401). Check the key in Settings › Models. The provider said: {said}"
            )
        );
        assert!(
            refused(401, false).starts_with("The provider wants an API key for this model (401)")
        );
        assert!(refused(403, true).starts_with("The provider refused the request (403)"));
        // The model-list probe sends no key and keeps the plain wording.
        assert_eq!(
            ProviderError::Api {
                status: 401,
                body: "no".into()
            }
            .to_string(),
            "provider returned 401: no"
        );
    }
}
