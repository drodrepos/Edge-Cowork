//! Model providers. One protocol — OpenAI-compatible chat completions with
//! tool calling — covers local runtimes and cloud vendors alike; the
//! [`Provider`] trait is the seam for any future native adapters.

pub mod accumulator;
pub mod discovery;
pub mod openai_compat;
pub mod think_tags;
pub mod tool_check;

use std::pin::Pin;

use async_trait::async_trait;
use futures_util::Stream;
use thiserror::Error;

use crate::protocol::{ChatRequest, ProviderEvent, StreamFailure};

pub type EventStream = Pin<Box<dyn Stream<Item = ProviderEvent> + Send>>;

/// Said when a reply's stream ends early.
pub const CONNECTION_DROPPED: &str = "The connection dropped before the reply finished. Anything that arrived is kept above; send a message to continue.";

impl StreamFailure {
    /// As a task's transcript says it: a sentence, then the detail.
    pub fn transcript(&self) -> String {
        match self {
            StreamFailure::Dropped { detail: None } => CONNECTION_DROPPED.into(),
            StreamFailure::Dropped {
                detail: Some(detail),
            } => format!("{CONNECTION_DROPPED}\n{detail}"),
            StreamFailure::Stopped { said: Some(said) } => {
                format!("The provider stopped the reply: {said}")
            }
            StreamFailure::Stopped { said: None } => {
                "The provider stopped the reply and gave no reason.".into()
            }
            StreamFailure::UnreadableCall { detail } => format!(
                "The model sent an action the app couldn't read. Try asking again.\n{detail}"
            ),
        }
    }
}

/// How much of a provider's own text a message carries.
const SAID_CHARS: usize = 400;

/// Every message is a sentence for the user, then, from the first line
/// break on, the raw detail for debugging, which the view shows beneath it.
#[derive(Debug, Error)]
pub enum ProviderError {
    #[error("Couldn't read the model server's answer.\n{0}")]
    Http(#[from] reqwest::Error),
    #[error("{}", unreachable(address, *local, detail))]
    Unreachable {
        address: String,
        local: bool,
        detail: String,
    },
    #[error("{address} took too long to respond. Try again.\n{detail}")]
    TimedOut { address: String, detail: String },
    #[error("{}", answered(*status, body))]
    Api { status: u16, body: String },
    /// A 404 from a chat request.
    #[error("{}", not_found(body))]
    NoSuchModel { body: String },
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

impl ProviderError {
    /// A request that got no answer, worded for where it was going.
    pub fn sending(error: reqwest::Error, base_url: &str) -> Self {
        let address = address_of(base_url);
        let detail = error_chain(&error);
        if error.is_timeout() {
            Self::TimedOut { address, detail }
        } else {
            Self::Unreachable {
                local: is_local(&address),
                address,
                detail,
            }
        }
    }
}

fn address_of(base_url: &str) -> String {
    reqwest::Url::parse(base_url)
        .ok()
        .and_then(|url| {
            let host = url.host_str()?.to_string();
            Some(match url.port() {
                Some(port) => format!("{host}:{port}"),
                None => host,
            })
        })
        .unwrap_or_else(|| base_url.to_string())
}

/// A server on this Mac or this network, which the user runs themselves.
fn is_local(address: &str) -> bool {
    let host = match address.strip_prefix('[') {
        Some(rest) => rest.split(']').next().unwrap_or(rest),
        None => address.rsplit_once(':').map_or(address, |(host, _)| host),
    };
    match host.parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V4(ip)) => ip.is_loopback() || ip.is_private() || ip.is_link_local(),
        Ok(std::net::IpAddr::V6(ip)) => ip.is_loopback(),
        Err(_) => host.eq_ignore_ascii_case("localhost") || host.ends_with(".local"),
    }
}

fn error_chain(error: &dyn std::error::Error) -> String {
    let mut text = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        text.push_str(": ");
        text.push_str(&cause.to_string());
        source = cause.source();
    }
    text
}

fn unreachable(address: &str, local: bool, detail: &str) -> String {
    if local {
        format!(
            "Couldn't reach the model server at {address}. Check that it's running, then try again.\n{detail}"
        )
    } else {
        format!(
            "Couldn't reach {address}. Check your internet connection, then try again.\n{detail}"
        )
    }
}

/// A provider's own reason can be something other than a missing model, so
/// the app only claims that when the provider gave none.
fn not_found(body: &str) -> String {
    let sentence = match said_in_body(body) {
        Some(said) => format!(
            "The provider couldn't use this model (404): {}. Check the model in Settings › Models, or choose another.",
            said.trim_end_matches('.')
        ),
        None => {
            "Couldn't find this model. Check its name and address in Settings › Models.".to_string()
        }
    };
    with_detail(sentence, body)
}

fn answered(status: u16, body: &str) -> String {
    let sentence = match status {
        429 => match said_in_body(body) {
            Some(said) => {
                format!("The provider is limiting requests, or the account is out of credit: {said}")
            }
            None => "The provider is limiting requests, or the account is out of credit. Wait a moment, then try again.".to_string(),
        },
        500..=599 => match said_in_body(body) {
            Some(said) => format!(
                "The provider had a problem on its side ({status}): {}. Try again in a moment.",
                said.trim_end_matches('.')
            ),
            None => {
                format!("The provider had a problem on its side ({status}). Try again in a moment.")
            }
        },
        _ => match said_in_body(body) {
            Some(said) => format!("The provider refused the request ({status}): {said}"),
            None => format!("The provider refused the request ({status})."),
        },
    };
    with_detail(sentence, body)
}

/// A provider's own account of a failure, as one line for the user: its
/// message, its code, and the upstream detail some providers attach, cut to
/// a readable length. Anything that is not readable text is left to the raw
/// detail, and a code alone says nothing.
pub(crate) fn provider_said(error: &serde_json::Value) -> Option<String> {
    let line = |v: Option<&serde_json::Value>| -> Option<String> {
        let text = v?
            .as_str()?
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        (!text.is_empty()).then_some(text)
    };
    let said = match error {
        serde_json::Value::Object(e) => {
            let raw = line(e.get("metadata").and_then(|m| m.get("raw")));
            let mut said = line(e.get("message")).or_else(|| line(e.get("detail")));
            if let Some(message) = &mut said {
                match e.get("code") {
                    Some(serde_json::Value::String(code)) if !code.trim().is_empty() => {
                        message.push_str(&format!(" (code {})", code.trim()));
                    }
                    Some(code @ serde_json::Value::Number(_)) => {
                        message.push_str(&format!(" (code {code})"));
                    }
                    _ => {}
                }
            }
            match (said, raw) {
                (Some(said), Some(raw)) => Some(format!("{said}: {raw}")),
                (said, raw) => said.or(raw),
            }
        }
        other => line(Some(other)),
    };
    said.map(|said| capped(&said))
}

/// What an error body says, when it says anything in a form the app can read.
fn said_in_body(body: &str) -> Option<String> {
    let parsed: serde_json::Value = serde_json::from_str(body).ok()?;
    parsed
        .get("error")
        .and_then(provider_said)
        .or_else(|| provider_said(&parsed))
}

pub(crate) fn capped(text: &str) -> String {
    let mut short: String = text.chars().take(SAID_CHARS).collect();
    if text.chars().count() > SAID_CHARS {
        short.push('…');
    }
    short
}

fn with_detail(sentence: String, body: &str) -> String {
    let body = body.trim();
    if body.is_empty() {
        sentence
    } else {
        format!("{sentence}\n{}", capped(body))
    }
}

fn refused(status: u16, key_sent: bool, body: &str) -> String {
    let sentence = match (status, key_sent) {
        (401, true) => format!(
            "The provider refused this model's API key ({status}). Check the key in Settings › Models."
        ),
        (_, false) => format!(
            "The provider wants an API key for this model ({status}). Add one in Settings › Models."
        ),
        _ => format!(
            "The provider refused the request ({status}); the key may not have access to this model."
        ),
    };
    with_detail(sentence, body)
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
                "The provider refused this model's API key (401). Check the key in Settings › Models.\n{said}"
            )
        );
        assert!(
            refused(401, false).starts_with("The provider wants an API key for this model (401)")
        );
        assert!(refused(403, true).starts_with("The provider refused the request (403)"));
        // The model-list probe sends no key, so a key is not what it names.
        assert_eq!(
            ProviderError::Api {
                status: 401,
                body: "no".into()
            }
            .to_string(),
            "The provider refused the request (401).\nno"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn first_line(error: ProviderError) -> String {
        error.to_string().lines().next().unwrap().to_string()
    }

    #[tokio::test]
    async fn a_dead_local_server_is_said_plainly_with_the_raw_detail_beneath() {
        let base = "http://127.0.0.1:1/v1";
        let error = reqwest::get(format!("{base}/chat/completions"))
            .await
            .unwrap_err();
        let message = ProviderError::sending(error, base).to_string();
        let (sentence, detail) = message.split_once('\n').unwrap();
        assert_eq!(
            sentence,
            "Couldn't reach the model server at 127.0.0.1:1. Check that it's running, then try again."
        );
        assert!(detail.contains("error sending request"), "{detail}");
    }

    #[test]
    fn a_server_on_this_mac_or_network_is_local_and_a_cloud_host_is_not() {
        for address in [
            "127.0.0.1:11434",
            "localhost:1234",
            "192.168.1.20:8080",
            "10.0.0.5",
            "[::1]:11434",
            "studio.local:1234",
        ] {
            assert!(is_local(address), "{address}");
        }
        for address in ["api.example.com", "api.example.com:8443", "8.8.8.8"] {
            assert!(!is_local(address), "{address}");
        }
        assert_eq!(
            unreachable("api.example.com", false, "raw"),
            "Couldn't reach api.example.com. Check your internet connection, then try again.\nraw"
        );
    }

    #[test]
    fn an_address_never_carries_a_login_or_a_path() {
        assert_eq!(
            address_of("https://me:secret@api.example.com/v1?key=abc"),
            "api.example.com"
        );
        assert_eq!(address_of("http://127.0.0.1:11434/v1"), "127.0.0.1:11434");
    }

    #[test]
    fn each_answer_from_a_provider_has_its_own_sentence() {
        let api = |status, body: &str| ProviderError::Api {
            status,
            body: body.into(),
        };
        assert_eq!(
            first_line(api(429, "slow down")),
            "The provider is limiting requests, or the account is out of credit. Wait a moment, then try again."
        );
        assert_eq!(
            first_line(api(503, "<html>busy</html>")),
            "The provider had a problem on its side (503). Try again in a moment."
        );
        // The server's own words, and the advice that helps most of these.
        assert_eq!(
            first_line(api(
                500,
                r#"{"error":"model requires more system memory than is available."}"#
            )),
            "The provider had a problem on its side (500): model requires more system memory than is available. Try again in a moment."
        );
        assert_eq!(
            first_line(api(
                502,
                r#"{"error":{"message":"Provider returned error","code":502}}"#
            )),
            "The provider had a problem on its side (502): Provider returned error (code 502). Try again in a moment."
        );
        // A code alone says nothing.
        assert_eq!(
            first_line(api(503, r#"{"error":{"code":503}}"#)),
            "The provider had a problem on its side (503). Try again in a moment."
        );
        // What is not readable text stays under Details.
        let validation = r#"{"detail":[{"loc":["body","messages"],"msg":"field required"}]}"#;
        assert_eq!(
            first_line(api(422, validation)),
            "The provider refused the request (422)."
        );
        assert!(api(422, validation).to_string().contains("field required"));
        assert_eq!(
            first_line(api(400, r#"[{"error":{"message":"x"}}]"#)),
            "The provider refused the request (400)."
        );
        assert_eq!(
            first_line(api(500, r#"{"error":true,"message":"overloaded"}"#)),
            "The provider had a problem on its side (500): overloaded. Try again in a moment."
        );
        // A provider's own line break does not split the sentence.
        assert_eq!(
            first_line(api(
                400,
                r#"{"detail":"Model failed to load:\nout of memory"}"#
            )),
            "The provider refused the request (400): Model failed to load: out of memory"
        );
        // The same error reads the same at the request and inside a stream.
        assert_eq!(
            first_line(api(
                400,
                r#"{"error":{"message":"Provider returned error","code":400,"metadata":{"raw":"messages: an assistant message must not be empty"}}}"#
            )),
            "The provider refused the request (400): Provider returned error (code 400): messages: an assistant message must not be empty"
        );
        assert_eq!(
            first_line(api(422, r#"{"detail":"unknown field"}"#)),
            "The provider refused the request (422): unknown field"
        );
        assert_eq!(
            first_line(api(400, r#"{"error":{"message":"too many tokens"}}"#)),
            "The provider refused the request (400): too many tokens"
        );
        assert_eq!(
            first_line(api(400, "<html>no</html>")),
            "The provider refused the request (400)."
        );
        let missing = |body: &str| first_line(ProviderError::NoSuchModel { body: body.into() });
        assert_eq!(
            missing("not found"),
            "Couldn't find this model. Check its name and address in Settings › Models."
        );
        // The review's reproductions: the model's name and address are both
        // right, or the provider says plainly what is wrong.
        assert_eq!(
            missing(r#"{"error":{"message":"No endpoints found that support tool use."}}"#),
            "The provider couldn't use this model (404): No endpoints found that support tool use. Check the model in Settings › Models, or choose another."
        );
        assert_eq!(
            missing(r#"{"error":"model \"llama9\" not found"}"#),
            "The provider couldn't use this model (404): model \"llama9\" not found. Check the model in Settings › Models, or choose another."
        );
        // Waiting does not help a key with no credit, and the provider says so.
        assert_eq!(
            first_line(api(
                429,
                r#"{"error":{"message":"You exceeded your current quota, please check your plan and billing details."}}"#
            )),
            "The provider is limiting requests, or the account is out of credit: You exceeded your current quota, please check your plan and billing details."
        );
    }

    #[test]
    fn the_raw_body_goes_beneath_and_is_kept_to_a_length() {
        let long = "x".repeat(SAID_CHARS + 50);
        let message = ProviderError::Api {
            status: 500,
            body: long,
        }
        .to_string();
        let detail = message.split_once('\n').unwrap().1;
        assert_eq!(detail.chars().count(), SAID_CHARS + 1);
        assert!(detail.ends_with('…'));
        assert!(
            !ProviderError::Api {
                status: 500,
                body: "  ".into()
            }
            .to_string()
            .contains('\n')
        );
    }

    #[test]
    fn a_refused_key_keeps_its_wording_with_the_provider_s_text_beneath() {
        let message = ProviderError::Refused {
            status: 401,
            key_sent: true,
            body: "Missing Authentication header".into(),
        }
        .to_string();
        assert_eq!(
            message,
            "The provider refused this model's API key (401). Check the key in Settings › Models.\nMissing Authentication header"
        );
    }
}
