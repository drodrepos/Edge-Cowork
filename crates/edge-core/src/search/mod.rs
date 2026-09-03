//! Web search through the user's own provider key. Each supported provider
//! has a hand-written adapter: search APIs never converged on one shape.

pub mod adapters;

use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, ts_rs::TS)]
#[serde(rename_all = "snake_case")]
#[ts(export, export_to = "../../../src/ipc/generated/")]
pub enum SearchKind {
    Brave,
    Exa,
    Firecrawl,
    Parallel,
    Perplexity,
    Tavily,
}

impl SearchKind {
    pub const ALL: [SearchKind; 6] = [
        SearchKind::Brave,
        SearchKind::Exa,
        SearchKind::Firecrawl,
        SearchKind::Parallel,
        SearchKind::Perplexity,
        SearchKind::Tavily,
    ];

    pub fn display_name(self) -> &'static str {
        match self {
            SearchKind::Brave => "Brave",
            SearchKind::Exa => "Exa",
            SearchKind::Firecrawl => "Firecrawl",
            SearchKind::Parallel => "Parallel",
            SearchKind::Perplexity => "Perplexity",
            SearchKind::Tavily => "Tavily",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct SearchQuery {
    pub query: String,
    pub max_results: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SearchHit {
    pub title: String,
    pub url: String,
    pub snippet: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub published: Option<String>,
}

#[derive(Debug, Error)]
pub enum SearchError {
    #[error("{provider} could not be reached: {detail}")]
    Transport {
        provider: &'static str,
        detail: String,
    },
    #[error(
        "{provider} rejected the saved API key, so web search is unavailable until the user replaces it in Settings › Web Search. Do not retry the search; tell the user."
    )]
    Unauthorized { provider: &'static str },
    #[error("{provider} returned {status}: {body}")]
    Api {
        provider: &'static str,
        status: u16,
        body: String,
    },
    #[error("{provider} sent a response this app cannot read: {detail}")]
    Shape {
        provider: &'static str,
        detail: String,
    },
}

#[async_trait]
pub trait SearchProvider: Send + Sync {
    fn kind(&self) -> SearchKind;
    async fn search(&self, query: &SearchQuery) -> Result<Vec<SearchHit>, SearchError>;
}

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const TOTAL_TIMEOUT: Duration = Duration::from_secs(30);
const RESPONSE_CAP: usize = 4 * 1024 * 1024;
const ERROR_BODY_CHARS: usize = 200;

pub struct HttpSearch {
    kind: SearchKind,
    key: String,
    client: reqwest::Client,
}

impl HttpSearch {
    pub fn new(kind: SearchKind, key: String) -> Self {
        Self {
            kind,
            key,
            client: crate::http::client(CONNECT_TIMEOUT, TOTAL_TIMEOUT),
        }
    }
}

#[async_trait]
impl SearchProvider for HttpSearch {
    fn kind(&self) -> SearchKind {
        self.kind
    }

    async fn search(&self, query: &SearchQuery) -> Result<Vec<SearchHit>, SearchError> {
        let provider = self.kind.display_name();
        let response = adapters::request(self.kind, &self.client, &self.key, query)
            .send()
            .await
            .map_err(|e| SearchError::Transport {
                provider,
                detail: e.to_string(),
            })?;
        let status = response.status();
        let body = crate::http::read_capped(response, RESPONSE_CAP)
            .await
            .map_err(|e| SearchError::Transport {
                provider,
                detail: e.to_string(),
            })?;
        let text = String::from_utf8_lossy(&body.bytes);
        if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
            return Err(SearchError::Unauthorized { provider });
        }
        if !status.is_success() {
            return Err(SearchError::Api {
                provider,
                status: status.as_u16(),
                body: excerpt(&text),
            });
        }
        let json: serde_json::Value =
            serde_json::from_str(&text).map_err(|e| SearchError::Shape {
                provider,
                detail: e.to_string(),
            })?;
        let mut hits = adapters::parse(self.kind, &json)
            .map_err(|detail| SearchError::Shape { provider, detail })?;
        hits.truncate(query.max_results);
        Ok(hits)
    }
}

fn excerpt(text: &str) -> String {
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    match collapsed.char_indices().nth(ERROR_BODY_CHARS) {
        Some((cut, _)) => format!("{}…", &collapsed[..cut]),
        None => collapsed,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_kind_has_a_display_name_and_a_stable_wire_id() {
        for kind in SearchKind::ALL {
            assert!(!kind.display_name().is_empty());
            let wire = serde_json::to_string(&kind).unwrap();
            assert_eq!(wire, format!("\"{}\"", kind.display_name().to_lowercase()));
            let back: SearchKind = serde_json::from_str(&wire).unwrap();
            assert_eq!(back, kind);
        }
    }

    #[test]
    fn error_body_excerpts_are_short_and_single_line() {
        let long = format!("line one\n\n   line   two {}", "x".repeat(400));
        let e = excerpt(&long);
        assert!(e.starts_with("line one line two"));
        assert!(e.ends_with('…'));
        assert!(e.chars().count() <= ERROR_BODY_CHARS + 1);
        assert_eq!(excerpt("short"), "short");
    }

    #[test]
    fn a_rejected_key_reads_as_a_settings_problem_not_a_status_code() {
        let e = SearchError::Unauthorized { provider: "Exa" };
        assert_eq!(
            e.to_string(),
            "Exa rejected the saved API key, so web search is unavailable until the user replaces it in Settings › Web Search. Do not retry the search; tell the user."
        );
    }
}
