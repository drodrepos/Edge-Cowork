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
}

#[async_trait]
pub trait Provider: Send + Sync {
    /// Open one streaming completion. The stream always terminates with
    /// either `ProviderEvent::Done` or `ProviderEvent::Error`.
    async fn chat_stream(&self, req: &ChatRequest) -> Result<EventStream, ProviderError>;
}
