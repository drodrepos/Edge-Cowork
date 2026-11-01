use std::net::IpAddr;
use std::sync::Arc;

use async_trait::async_trait;
use reqwest::Url;
use serde_json::{Value, json};

use super::{ExecOpts, Tool, ToolCtx, ToolError, ToolRegistry, opt_str, opt_u64, req_str};
use crate::agent::prompt::WebAccess;
use crate::permission::RiskTier;
use crate::protocol::ToolDef;
use crate::search::adapters::PAGE_CHARS;
use crate::search::{Page, SearchError, SearchHit, SearchKind, SearchProvider, SearchQuery};
use crate::tools::fs::schema;

pub const WEB_SEARCH: &str = "web_search";
pub const WEB_FETCH: &str = "web_fetch";
pub const MAX_RESULTS: u64 = 10;
const DEFAULT_RESULTS: u64 = 5;

pub fn access(registry: &ToolRegistry, model_searches_web: bool) -> WebAccess {
    if registry.get(WEB_SEARCH).is_some() {
        WebAccess::Tools {
            reads_pages: registry.get(WEB_FETCH).is_some(),
        }
    } else if model_searches_web {
        WebAccess::Model
    } else {
        WebAccess::None
    }
}

impl ToolRegistry {
    pub fn with_web(mut self, provider: Arc<dyn SearchProvider>) -> Self {
        self.register(Arc::new(WebSearch::new(provider.clone())));
        if provider.reads_pages() {
            self.register(Arc::new(WebFetch::new(provider)));
        }
        self
    }
}

/// A call counted against the run's web check-in, and answered by it.
pub fn is_web_action(tool: &str) -> bool {
    tool == WEB_SEARCH || tool == WEB_FETCH
}

/// Stands in for a search provider where only the web tools' wording is
/// wanted.
pub(crate) struct NoSearch;

#[async_trait]
impl SearchProvider for NoSearch {
    fn kind(&self) -> SearchKind {
        SearchKind::Tavily
    }
    fn reads_pages(&self) -> bool {
        true
    }
    async fn search(&self, _query: &SearchQuery) -> Result<Vec<SearchHit>, SearchError> {
        Err(no_search())
    }
    async fn read(&self, _url: &str) -> Result<Page, SearchError> {
        Err(no_search())
    }
}

fn no_search() -> SearchError {
    SearchError::Transport {
        provider: "none",
        detail: "no search provider".into(),
    }
}

fn tool_error(e: SearchError) -> ToolError {
    match e {
        SearchError::Unauthorized { .. } => ToolError::KeyRejected(e.to_string()),
        other => ToolError::Failed(other.to_string()),
    }
}

pub struct WebSearch {
    provider: Arc<dyn SearchProvider>,
}

impl WebSearch {
    pub fn new(provider: Arc<dyn SearchProvider>) -> Self {
        Self { provider }
    }
}

#[async_trait]
impl Tool for WebSearch {
    fn name(&self) -> &'static str {
        WEB_SEARCH
    }
    fn tier(&self) -> RiskTier {
        RiskTier::Network
    }
    fn def(&self) -> ToolDef {
        let reading = if self.provider.reads_pages() {
            " Use web_fetch to read a promising result in full."
        } else {
            " Each result carries the passages of the page that matter to the query."
        };
        ToolDef {
            name: WEB_SEARCH.into(),
            description: format!(
                "Search the web. Returns up to 10 results with title, URL, snippet, and publication date when known.{reading}"
            ),
            parameters: schema(
                json!({
                    "query": {"type": "string", "description": "What to search for, phrased as a search query"},
                    "max_results": {"type": "integer", "minimum": 1, "maximum": MAX_RESULTS, "description": "How many results to return (default 5)"}
                }),
                &["query"],
            ),
        }
    }
    fn summarize(&self, args: &Value) -> String {
        match opt_str(args, "query")
            .map(str::trim)
            .filter(|q| !q.is_empty())
        {
            Some(query) => format!("Search the web for “{query}”"),
            None => "Search the web".into(),
        }
    }
    async fn execute(
        &self,
        args: Value,
        _ctx: &ToolCtx,
        _opts: &ExecOpts,
    ) -> Result<Value, ToolError> {
        let query = req_str(&args, "query")?.trim().to_string();
        if query.is_empty() {
            return Err(ToolError::InvalidArgs("'query' must not be blank".into()));
        }
        let max_results = opt_u64(&args, "max_results")
            .unwrap_or(DEFAULT_RESULTS)
            .clamp(1, MAX_RESULTS) as usize;
        let hits = self
            .provider
            .search(&SearchQuery {
                query: query.clone(),
                max_results,
            })
            .await
            .map_err(tool_error)?;
        Ok(json!({
            "query": query,
            "provider": self.provider.kind().display_name(),
            "results": hits,
        }))
    }
}

pub struct WebFetch {
    provider: Arc<dyn SearchProvider>,
}

impl WebFetch {
    pub fn new(provider: Arc<dyn SearchProvider>) -> Self {
        Self { provider }
    }
}

#[async_trait]
impl Tool for WebFetch {
    fn name(&self) -> &'static str {
        WEB_FETCH
    }
    fn tier(&self) -> RiskTier {
        RiskTier::Network
    }
    fn def(&self) -> ToolDef {
        ToolDef {
            name: WEB_FETCH.into(),
            description: "Read a public web page in full through the search provider. Returns the page's title and text; long pages are truncated.".into(),
            parameters: schema(
                json!({
                    "url": {"type": "string", "description": "The http or https address to read"}
                }),
                &["url"],
            ),
        }
    }
    fn summarize(&self, args: &Value) -> String {
        match opt_str(args, "url")
            .map(str::trim)
            .filter(|u| !u.is_empty())
        {
            Some(url) => format!("Read {url}"),
            None => "Read a web page".into(),
        }
    }
    async fn execute(
        &self,
        args: Value,
        _ctx: &ToolCtx,
        _opts: &ExecOpts,
    ) -> Result<Value, ToolError> {
        let url = fetchable_url(req_str(&args, "url")?)?;
        let page = self.provider.read(url.as_str()).await.map_err(tool_error)?;
        let (content, truncated) = clip_chars(&page.text, PAGE_CHARS);
        Ok(json!({
            "url": page.url,
            "title": page.title,
            "published": page.published,
            "provider": self.provider.kind().display_name(),
            "content": content,
            "truncated": truncated,
        }))
    }
}

pub fn fetchable_url(raw: &str) -> Result<Url, ToolError> {
    let url = Url::parse(raw.trim())
        .map_err(|e| ToolError::InvalidArgs(format!("'url' is not a valid address: {e}")))?;
    match url.scheme() {
        "http" | "https" => {}
        other => {
            return Err(ToolError::InvalidArgs(format!(
                "'url' must start with http:// or https://, not {other}://"
            )));
        }
    }
    let host = url
        .host_str()
        .ok_or_else(|| ToolError::InvalidArgs(format!("'url' names no host: {url}")))?;
    if !url.username().is_empty() || url.password().is_some() {
        return Err(ToolError::InvalidArgs(
            "'url' must not carry a username or password; web_fetch reads public web pages only"
                .into(),
        ));
    }
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    let private = match bare.parse::<IpAddr>() {
        Ok(ip) => !is_public_ip(ip),
        Err(_) => is_local_name(bare),
    };
    if private {
        return Err(ToolError::InvalidArgs(format!(
            "'url' points at {bare}, a private or local address; web_fetch reads public web pages only"
        )));
    }
    Ok(url)
}

fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            !(v4.is_unspecified()
                || v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_broadcast()
                || v4.is_multicast()
                || o[0] == 0
                || (o[0] == 100 && (o[1] & 0xC0) == 64))
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_public_ip(IpAddr::V4(v4));
            }
            !(v6.is_unspecified()
                || v6.is_loopback()
                || v6.is_multicast()
                || v6.is_unique_local()
                || v6.is_unicast_link_local())
        }
    }
}

fn is_local_name(name: &str) -> bool {
    let n = name.trim_end_matches('.').to_ascii_lowercase();
    n == "localhost"
        || !n.contains('.')
        || n.ends_with(".localhost")
        || n.ends_with(".local")
        || n.ends_with(".internal")
        || n.ends_with(".home.arpa")
}

fn clip_chars(s: &str, max: usize) -> (String, bool) {
    match s.char_indices().nth(max) {
        Some((cut, _)) => (s[..cut].to_string(), true),
        None => (s.to_string(), false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::search::{Page, SearchHit, SearchKind};
    use std::sync::Mutex;

    struct FakeProvider {
        kind: SearchKind,
        seen: Mutex<Vec<String>>,
        search_reply: Result<Vec<SearchHit>, &'static str>,
        read_reply: Result<Page, SearchError>,
    }

    #[async_trait]
    impl SearchProvider for FakeProvider {
        fn kind(&self) -> SearchKind {
            self.kind
        }
        async fn search(&self, query: &SearchQuery) -> Result<Vec<SearchHit>, SearchError> {
            self.seen
                .lock()
                .unwrap()
                .push(format!("search {} x{}", query.query, query.max_results));
            match &self.search_reply {
                Ok(hits) => Ok(hits.clone()),
                Err(detail) => Err(SearchError::Transport {
                    provider: "Exa",
                    detail: detail.to_string(),
                }),
            }
        }
        async fn read(&self, url: &str) -> Result<Page, SearchError> {
            self.seen.lock().unwrap().push(format!("read {url}"));
            match &self.read_reply {
                Ok(page) => Ok(page.clone()),
                Err(SearchError::Unauthorized { provider }) => {
                    Err(SearchError::Unauthorized { provider })
                }
                Err(SearchError::Unsupported { provider }) => {
                    Err(SearchError::Unsupported { provider })
                }
                Err(other) => Err(SearchError::Transport {
                    provider: "Exa",
                    detail: other.to_string(),
                }),
            }
        }
    }

    fn page() -> Page {
        Page {
            url: "https://example.com/cocoa".into(),
            title: Some("Cocoa report".into()),
            text: "Full text.".into(),
            published: Some("2026-09-01".into()),
        }
    }

    fn fake(kind: SearchKind) -> Arc<FakeProvider> {
        Arc::new(FakeProvider {
            kind,
            seen: Mutex::new(Vec::new()),
            search_reply: Ok(vec![hit(1), hit(2)]),
            read_reply: Ok(page()),
        })
    }

    fn fake_with(
        search_reply: Result<Vec<SearchHit>, &'static str>,
        read_reply: Result<Page, SearchError>,
    ) -> Arc<FakeProvider> {
        Arc::new(FakeProvider {
            kind: SearchKind::Exa,
            seen: Mutex::new(Vec::new()),
            search_reply,
            read_reply,
        })
    }

    fn ctx() -> (tempfile::TempDir, ToolCtx) {
        let tmp = tempfile::TempDir::new().unwrap();
        let ctx = ToolCtx {
            guard: crate::sandbox::PathGuard::new([tmp.path().to_path_buf()]).unwrap(),
            trasher: Arc::new(crate::sandbox::testutil::MockTrasher::new(
                tmp.path().join("graveyard"),
            )),
            backup: Arc::new(crate::sandbox::backup::BackupStore::new(
                tmp.path().join("session"),
                vec![tmp.path().to_path_buf()],
            )),
            tmp_dir: tmp.path().join("tmp"),
            pdf: Arc::new(crate::office::pdf::NoPdf),
        };
        (tmp, ctx)
    }

    fn hit(n: usize) -> SearchHit {
        SearchHit {
            title: format!("Hit {n}"),
            url: format!("https://example.com/{n}"),
            snippet: "s".into(),
            published: None,
        }
    }

    #[tokio::test]
    async fn web_search_passes_the_query_and_a_clamped_count_and_returns_hits() {
        let provider = fake(SearchKind::Exa);
        let tool = WebSearch::new(provider.clone());
        let (_tmp, ctx) = ctx();

        let out = tool
            .execute(
                json!({"query": "  cocoa prices  ", "max_results": 50}),
                &ctx,
                &ExecOpts::default(),
            )
            .await
            .unwrap();
        assert_eq!(provider.seen.lock().unwrap()[0], "search cocoa prices x10");
        assert_eq!(out["provider"], "Exa");
        assert_eq!(out["query"], "cocoa prices");
        assert_eq!(out["results"].as_array().unwrap().len(), 2);
        assert_eq!(out["results"][0]["url"], "https://example.com/1");
        assert!(out["results"][0].get("published").is_none());
    }

    #[tokio::test]
    async fn web_search_defaults_the_count_and_refuses_a_blank_query() {
        let provider = fake(SearchKind::Exa);
        let tool = WebSearch::new(provider.clone());
        let (_tmp, ctx) = ctx();
        tool.execute(
            json!({"query": "x", "max_results": 0}),
            &ctx,
            &ExecOpts::default(),
        )
        .await
        .unwrap();
        tool.execute(json!({"query": "y"}), &ctx, &ExecOpts::default())
            .await
            .unwrap();
        assert_eq!(
            *provider.seen.lock().unwrap(),
            ["search x x1", "search y x5"]
        );

        for args in [json!({"query": "   "}), json!({})] {
            let err = tool
                .execute(args, &ctx, &ExecOpts::default())
                .await
                .unwrap_err();
            assert!(matches!(err, ToolError::InvalidArgs(_)));
        }
        assert_eq!(provider.seen.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn provider_failures_become_tool_errors_the_model_can_read() {
        let (_tmp, ctx) = ctx();
        let tool = WebSearch::new(fake_with(Err("connection refused"), Ok(page())));
        let err = tool
            .execute(json!({"query": "q"}), &ctx, &ExecOpts::default())
            .await
            .unwrap_err();
        assert_eq!(
            err.to_result_value()["error"]["message"],
            "Exa could not be reached: connection refused"
        );
        assert_eq!(err.to_result_value()["error"]["type"], "failed");

        let tool = WebFetch::new(fake_with(
            Ok(vec![]),
            Err(SearchError::Unauthorized { provider: "Exa" }),
        ));
        let err = tool
            .execute(
                json!({"url": "https://example.com/a"}),
                &ctx,
                &ExecOpts::default(),
            )
            .await
            .unwrap_err();
        let value = err.to_result_value();
        assert_eq!(value["error"]["type"], "key_rejected");
        assert!(
            value["error"]["message"]
                .as_str()
                .unwrap()
                .contains("Do not retry the search; tell the user."),
        );

        let tool = WebFetch::new(fake_with(
            Ok(vec![]),
            Err(SearchError::Unsupported { provider: "Brave" }),
        ));
        let err = tool
            .execute(
                json!({"url": "https://example.com/a"}),
                &ctx,
                &ExecOpts::default(),
            )
            .await
            .unwrap_err();
        assert_eq!(
            err.to_result_value()["error"]["message"],
            "Brave cannot read pages; work from the passages in its search results"
        );
    }

    #[tokio::test]
    async fn web_fetch_reads_through_the_provider_and_caps_the_text() {
        let provider = fake(SearchKind::Exa);
        let tool = WebFetch::new(provider.clone());
        let (_tmp, ctx) = ctx();
        let out = tool
            .execute(
                json!({"url": " https://example.com/cocoa "}),
                &ctx,
                &ExecOpts::default(),
            )
            .await
            .unwrap();
        assert_eq!(
            provider.seen.lock().unwrap()[0],
            "read https://example.com/cocoa"
        );
        assert_eq!(out["url"], "https://example.com/cocoa");
        assert_eq!(out["title"], "Cocoa report");
        assert_eq!(out["published"], "2026-09-01");
        assert_eq!(out["provider"], "Exa");
        assert_eq!(out["content"], "Full text.");
        assert_eq!(out["truncated"], false);

        let long = Page {
            text: "é".repeat(PAGE_CHARS + 10),
            ..page()
        };
        let tool = WebFetch::new(fake_with(Ok(vec![]), Ok(long)));
        let out = tool
            .execute(
                json!({"url": "https://example.com/long"}),
                &ctx,
                &ExecOpts::default(),
            )
            .await
            .unwrap();
        assert_eq!(out["content"].as_str().unwrap().chars().count(), PAGE_CHARS);
        assert_eq!(out["truncated"], true);
    }

    #[test]
    fn only_http_and_https_addresses_with_a_host_are_fetchable() {
        assert!(fetchable_url("https://example.com/x").is_ok());
        assert!(fetchable_url("  http://example.com ").is_ok());
        for bad in [
            "file:///etc/passwd",
            "ftp://x/",
            "javascript:alert(1)",
            "example.com",
            "http://",
            "",
        ] {
            let err = fetchable_url(bad).unwrap_err();
            assert!(matches!(err, ToolError::InvalidArgs(_)), "{bad}");
        }
        assert!(fetchable_url("http://8.8.8.8/x").is_ok());
    }

    #[test]
    fn private_local_and_credentialed_addresses_never_reach_the_provider() {
        for bad in [
            "http://localhost:3000/api/health",
            "http://127.0.0.1:8080/",
            "http://[::1]/",
            "http://10.0.0.5/",
            "http://192.168.1.1/admin",
            "http://169.254.169.254/latest/meta-data/",
            "http://100.64.0.1/",
            "https://wiki.internal/hr",
            "https://printer.local/",
            "https://nas.home.arpa/",
            "http://router/",
            "https://user:secret@example.com/",
            "https://token@example.com/",
        ] {
            let err = fetchable_url(bad).unwrap_err();
            assert!(matches!(err, ToolError::InvalidArgs(_)), "{bad}");
            assert!(
                err.to_string().contains("public web pages only"),
                "{bad}: {err}"
            );
        }
    }

    #[test]
    fn summaries_name_the_query_and_the_url() {
        let tool = WebSearch::new(fake(SearchKind::Exa));
        assert_eq!(
            tool.summarize(&json!({"query": "cocoa"})),
            "Search the web for “cocoa”"
        );
        assert_eq!(tool.summarize(&json!({})), "Search the web");
        let fetch = WebFetch::new(fake(SearchKind::Exa));
        assert_eq!(
            fetch.summarize(&json!({"url": "https://example.com/a?b=c"})),
            "Read https://example.com/a?b=c"
        );
        assert_eq!(fetch.summarize(&json!({})), "Read a web page");
    }

    #[test]
    fn the_read_tool_is_registered_only_for_providers_that_read_pages() {
        let with = ToolRegistry::standard().with_web(fake(SearchKind::Exa));
        assert!(with.get(WEB_SEARCH).is_some());
        assert!(with.get(WEB_FETCH).is_some());
        assert_eq!(with.get(WEB_FETCH).unwrap().tier(), RiskTier::Network);
        assert!(
            with.get(WEB_SEARCH)
                .unwrap()
                .def()
                .description
                .contains("Use web_fetch")
        );

        let without = ToolRegistry::standard().with_web(fake(SearchKind::Brave));
        assert!(without.get(WEB_SEARCH).is_some());
        assert!(without.get(WEB_FETCH).is_none());
        assert!(
            without
                .get(WEB_SEARCH)
                .unwrap()
                .def()
                .description
                .contains("Each result carries the passages")
        );
        assert!(ToolRegistry::standard().get(WEB_SEARCH).is_none());
    }

    #[test]
    fn web_access_follows_the_registry_then_the_model_flag() {
        let reading = ToolRegistry::standard().with_web(fake(SearchKind::Exa));
        let searching = ToolRegistry::standard().with_web(fake(SearchKind::Perplexity));
        let none = ToolRegistry::standard();
        assert_eq!(
            access(&reading, false),
            WebAccess::Tools { reads_pages: true }
        );
        assert_eq!(
            access(&reading, true),
            WebAccess::Tools { reads_pages: true }
        );
        assert_eq!(
            access(&searching, false),
            WebAccess::Tools { reads_pages: false }
        );
        assert_eq!(access(&none, true), WebAccess::Model);
        assert_eq!(access(&none, false), WebAccess::None);
    }
}
