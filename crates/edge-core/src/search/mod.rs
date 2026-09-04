//! Web search and page reading through the user's own provider key. Each
//! supported provider has a hand-written adapter: search APIs never
//! converged on one shape.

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

    pub fn reads_pages(self) -> bool {
        matches!(
            self,
            SearchKind::Exa | SearchKind::Firecrawl | SearchKind::Parallel | SearchKind::Tavily
        )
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

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Page {
    pub url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub text: String,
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
    #[error("{provider} cannot read pages; work from the passages in its search results")]
    Unsupported { provider: &'static str },
    #[error("{provider} could not read the page: {detail}")]
    Page {
        provider: &'static str,
        detail: String,
    },
}

#[async_trait]
pub trait SearchProvider: Send + Sync {
    fn kind(&self) -> SearchKind;
    fn reads_pages(&self) -> bool {
        self.kind().reads_pages()
    }
    async fn search(&self, query: &SearchQuery) -> Result<Vec<SearchHit>, SearchError>;
    async fn read(&self, url: &str) -> Result<Page, SearchError>;
}

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const TOTAL_TIMEOUT: Duration = Duration::from_secs(60);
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

    async fn call(
        &self,
        request: reqwest::RequestBuilder,
    ) -> Result<serde_json::Value, SearchError> {
        let provider = self.kind.display_name();
        let response = request.send().await.map_err(|e| SearchError::Transport {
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
        if let Some(error) = status_error(provider, status, &text) {
            return Err(error);
        }
        serde_json::from_str(&text).map_err(|e| SearchError::Shape {
            provider,
            detail: e.to_string(),
        })
    }
}

#[async_trait]
impl SearchProvider for HttpSearch {
    fn kind(&self) -> SearchKind {
        self.kind
    }

    async fn search(&self, query: &SearchQuery) -> Result<Vec<SearchHit>, SearchError> {
        let provider = self.kind.display_name();
        let json = self
            .call(adapters::request(self.kind, &self.client, &self.key, query))
            .await?;
        let mut hits = adapters::parse(self.kind, &json)
            .map_err(|detail| SearchError::Shape { provider, detail })?;
        hits.truncate(query.max_results);
        Ok(hits)
    }

    async fn read(&self, url: &str) -> Result<Page, SearchError> {
        let provider = self.kind.display_name();
        let request = adapters::read_request(self.kind, &self.client, &self.key, url)
            .ok_or(SearchError::Unsupported { provider })?;
        let json = self.call(request).await?;
        adapters::parse_page(self.kind, &json, url).map_err(|e| match e {
            adapters::PageError::Unreadable(detail) => SearchError::Page { provider, detail },
            adapters::PageError::Shape(detail) => SearchError::Shape { provider, detail },
        })
    }
}

fn status_error(
    provider: &'static str,
    status: reqwest::StatusCode,
    body: &str,
) -> Option<SearchError> {
    if status == reqwest::StatusCode::UNAUTHORIZED {
        Some(SearchError::Unauthorized { provider })
    } else if !status.is_success() {
        Some(SearchError::Api {
            provider,
            status: status.as_u16(),
            body: excerpt(body),
        })
    } else {
        None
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
    fn four_of_six_providers_read_pages() {
        let readers: Vec<SearchKind> = SearchKind::ALL
            .into_iter()
            .filter(|k| k.reads_pages())
            .collect();
        assert_eq!(
            readers,
            [
                SearchKind::Exa,
                SearchKind::Firecrawl,
                SearchKind::Parallel,
                SearchKind::Tavily
            ]
        );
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
    fn only_401_means_the_key_was_rejected() {
        use reqwest::StatusCode;
        assert!(matches!(
            status_error("Brave", StatusCode::UNAUTHORIZED, "{}"),
            Some(SearchError::Unauthorized { provider: "Brave" })
        ));
        match status_error(
            "Brave",
            StatusCode::FORBIDDEN,
            "{\"error\":\"plan does not include this endpoint\"}",
        ) {
            Some(SearchError::Api { status, body, .. }) => {
                assert_eq!(status, 403);
                assert!(body.contains("plan does not include"));
            }
            other => panic!("403 must report the provider's own words: {other:?}"),
        }
        assert!(matches!(
            status_error("Brave", StatusCode::TOO_MANY_REQUESTS, ""),
            Some(SearchError::Api { status: 429, .. })
        ));
        assert!(status_error("Brave", StatusCode::OK, "").is_none());
    }

    #[test]
    fn a_rejected_key_reads_as_a_settings_problem_not_a_status_code() {
        let e = SearchError::Unauthorized { provider: "Exa" };
        assert_eq!(
            e.to_string(),
            "Exa rejected the saved API key, so web search is unavailable until the user replaces it in Settings › Web Search. Do not retry the search; tell the user."
        );
        assert_eq!(
            SearchError::Unsupported { provider: "Brave" }.to_string(),
            "Brave cannot read pages; work from the passages in its search results"
        );
        assert_eq!(
            SearchError::Page {
                provider: "Exa",
                detail: "CRAWL_NOT_FOUND (HTTP 404)".into()
            }
            .to_string(),
            "Exa could not read the page: CRAWL_NOT_FOUND (HTTP 404)"
        );
    }
}
