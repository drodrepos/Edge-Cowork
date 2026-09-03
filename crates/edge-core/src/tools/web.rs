use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use regex::Regex;
use serde_json::{Value, json};

use super::{ExecOpts, Tool, ToolCtx, ToolError, ToolRegistry, opt_str, opt_u64, req_str};
use crate::agent::prompt::WebAccess;
use crate::permission::RiskTier;
use crate::protocol::ToolDef;
use crate::search::{SearchError, SearchProvider, SearchQuery};
use crate::tools::fs::schema;

pub const WEB_SEARCH: &str = "web_search";
pub const WEB_FETCH: &str = "web_fetch";
pub const MAX_RESULTS: u64 = 10;
const DEFAULT_RESULTS: u64 = 5;
const FETCH_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const FETCH_TOTAL_TIMEOUT: Duration = Duration::from_secs(30);
const FETCH_BODY_CAP: usize = 2 * 1024 * 1024;
pub const FETCH_TEXT_CHARS: usize = 16_000;
const FETCH_USER_AGENT: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/17.0 Safari/605.1.15";

pub fn access(registry: &ToolRegistry, model_searches_web: bool) -> WebAccess {
    if registry.get(WEB_SEARCH).is_some() {
        WebAccess::Tools
    } else if model_searches_web {
        WebAccess::Model
    } else {
        WebAccess::None
    }
}

impl ToolRegistry {
    pub fn with_web(mut self, provider: Arc<dyn SearchProvider>) -> Self {
        self.register(Arc::new(WebSearch { provider }));
        self.register(Arc::new(WebFetch::new()));
        self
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
        ToolDef {
            name: WEB_SEARCH.into(),
            description: "Search the web. Returns up to 10 results with title, URL, snippet, and publication date when known. Use web_fetch to read a promising result in full.".into(),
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
            .map_err(|e| match e {
                SearchError::Unauthorized { .. } => ToolError::KeyRejected(e.to_string()),
                other => ToolError::Failed(other.to_string()),
            })?;
        Ok(json!({
            "query": query,
            "provider": self.provider.kind().display_name(),
            "results": hits,
        }))
    }
}

pub struct WebFetch {
    client: reqwest::Client,
}

impl Default for WebFetch {
    fn default() -> Self {
        Self::new()
    }
}

impl WebFetch {
    pub fn new() -> Self {
        Self {
            client: crate::http::client(FETCH_CONNECT_TIMEOUT, FETCH_TOTAL_TIMEOUT),
        }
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
            description: "Read a web page as plain text. Returns the page's title and text; long pages are truncated.".into(),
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
        let response = self
            .client
            .get(url.clone())
            .header(reqwest::header::USER_AGENT, FETCH_USER_AGENT)
            .header(reqwest::header::ACCEPT_LANGUAGE, "en-US,en;q=0.9")
            .header(
                "Accept",
                "text/html, text/plain;q=0.9, application/json;q=0.8, */*;q=0.1",
            )
            .send()
            .await
            .map_err(|e| ToolError::Failed(format!("{url} could not be reached: {e}")))?;
        let status = response.status();
        if !status.is_success() {
            return Err(ToolError::Failed(format!("{url} returned {status}")));
        }
        let final_url = response.url().to_string();
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();
        let kind = PageKind::from_content_type(&content_type).ok_or_else(|| {
            ToolError::Failed(format!(
                "{url} is not a text page (content type {})",
                if content_type.is_empty() {
                    "unknown"
                } else {
                    &content_type
                }
            ))
        })?;
        let body = crate::http::read_capped(response, FETCH_BODY_CAP)
            .await
            .map_err(|e| ToolError::Failed(format!("{url} could not be read: {e}")))?;
        let raw = String::from_utf8_lossy(&body.bytes);
        let (title, text) = match kind {
            PageKind::Html => html_to_text(&raw),
            PageKind::Text => (None, tidy_text(&raw)),
        };
        let (content, clipped) = clip_chars(&text, FETCH_TEXT_CHARS);
        Ok(json!({
            "url": final_url,
            "title": title,
            "content": content,
            "truncated": body.truncated || clipped,
        }))
    }
}

enum PageKind {
    Html,
    Text,
}

impl PageKind {
    fn from_content_type(content_type: &str) -> Option<Self> {
        let mime = content_type.split(';').next().unwrap_or("").trim();
        if mime.is_empty() || mime == "text/html" || mime == "application/xhtml+xml" {
            return Some(PageKind::Html);
        }
        if mime.starts_with("text/")
            || mime == "application/json"
            || mime == "application/xml"
            || mime.ends_with("+json")
            || mime.ends_with("+xml")
        {
            return Some(PageKind::Text);
        }
        None
    }
}

pub fn fetchable_url(raw: &str) -> Result<reqwest::Url, ToolError> {
    let url = reqwest::Url::parse(raw.trim())
        .map_err(|e| ToolError::InvalidArgs(format!("'url' is not a valid address: {e}")))?;
    match url.scheme() {
        "http" | "https" => Ok(url),
        other => Err(ToolError::InvalidArgs(format!(
            "'url' must start with http:// or https://, not {other}://"
        ))),
    }
}

pub fn html_to_text(html: &str) -> (Option<String>, String) {
    let title = Regex::new(r"(?is)<title[^>]*>(.*?)</title\s*>")
        .unwrap()
        .captures(html)
        .map(|c| tidy_inline(&decode_entities(&strip_tags(&c[1]))))
        .filter(|t| !t.is_empty());
    let mut text = html.to_string();
    for tag in ["script", "style", "noscript", "template", "svg", "head"] {
        let pattern = Regex::new(&format!(r"(?is)<{tag}\b[^>]*>.*?</{tag}\s*>")).unwrap();
        text = pattern.replace_all(&text, " ").into_owned();
    }
    text = Regex::new(r"(?s)<!--.*?-->")
        .unwrap()
        .replace_all(&text, " ")
        .into_owned();
    text = Regex::new(
        r"(?i)</?(p|div|li|ul|ol|h[1-6]|tr|td|th|section|article|header|footer|main|nav|aside|blockquote|pre|table|dd|dt|figure|figcaption|form|fieldset)\b[^>]*>|<br\s*/?>|<hr\s*/?>",
    )
    .unwrap()
    .replace_all(&text, "\n")
    .into_owned();
    let text = decode_entities(&strip_tags(&text));
    (title, tidy_text(&text))
}

fn strip_tags(s: &str) -> String {
    Regex::new(r"(?s)<[^>]*>")
        .unwrap()
        .replace_all(s, "")
        .into_owned()
}

fn decode_entities(s: &str) -> String {
    Regex::new(r"&(#x[0-9a-fA-F]+|#[0-9]+|[a-zA-Z]+);")
        .unwrap()
        .replace_all(s, |caps: &regex::Captures| {
            let entity = &caps[1];
            let decoded = if let Some(hex) = entity
                .strip_prefix("#x")
                .or_else(|| entity.strip_prefix("#X"))
            {
                u32::from_str_radix(hex, 16).ok().and_then(char::from_u32)
            } else if let Some(dec) = entity.strip_prefix('#') {
                dec.parse::<u32>().ok().and_then(char::from_u32)
            } else {
                match entity {
                    "amp" => Some('&'),
                    "lt" => Some('<'),
                    "gt" => Some('>'),
                    "quot" => Some('"'),
                    "apos" => Some('\''),
                    "nbsp" => Some(' '),
                    "ndash" => Some('–'),
                    "mdash" => Some('—'),
                    "hellip" => Some('…'),
                    "copy" => Some('©'),
                    "rsquo" => Some('’'),
                    "lsquo" => Some('‘'),
                    "rdquo" => Some('”'),
                    "ldquo" => Some('“'),
                    _ => None,
                }
            };
            match decoded {
                Some(c) => c.to_string(),
                None => caps[0].to_string(),
            }
        })
        .into_owned()
}

fn tidy_inline(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn tidy_text(s: &str) -> String {
    s.lines()
        .map(tidy_inline)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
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
    use crate::search::{SearchHit, SearchKind};
    use std::sync::Mutex;

    struct RejectingProvider;

    #[async_trait]
    impl SearchProvider for RejectingProvider {
        fn kind(&self) -> SearchKind {
            SearchKind::Exa
        }
        async fn search(&self, _query: &SearchQuery) -> Result<Vec<SearchHit>, SearchError> {
            Err(SearchError::Unauthorized { provider: "Exa" })
        }
    }

    struct FakeProvider {
        seen: Mutex<Vec<SearchQuery>>,
        reply: Result<Vec<SearchHit>, &'static str>,
    }

    #[async_trait]
    impl SearchProvider for FakeProvider {
        fn kind(&self) -> SearchKind {
            SearchKind::Exa
        }
        async fn search(&self, query: &SearchQuery) -> Result<Vec<SearchHit>, SearchError> {
            self.seen.lock().unwrap().push(query.clone());
            match &self.reply {
                Ok(hits) => Ok(hits.clone()),
                Err(detail) => Err(SearchError::Transport {
                    provider: "Exa",
                    detail: detail.to_string(),
                }),
            }
        }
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
        };
        (tmp, ctx)
    }

    fn fake(reply: Result<Vec<SearchHit>, &'static str>) -> Arc<FakeProvider> {
        Arc::new(FakeProvider {
            seen: Mutex::new(Vec::new()),
            reply,
        })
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
        let provider = fake(Ok(vec![hit(1), hit(2)]));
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
        let seen = provider.seen.lock().unwrap();
        assert_eq!(seen[0].query, "cocoa prices");
        assert_eq!(seen[0].max_results, MAX_RESULTS as usize);
        assert_eq!(out["provider"], "Exa");
        assert_eq!(out["query"], "cocoa prices");
        assert_eq!(out["results"].as_array().unwrap().len(), 2);
        assert_eq!(out["results"][0]["url"], "https://example.com/1");
        assert!(out["results"][0].get("published").is_none());
    }

    #[tokio::test]
    async fn web_search_defaults_the_count_and_refuses_a_blank_query() {
        let provider = fake(Ok(vec![]));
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
        let counts: Vec<usize> = provider
            .seen
            .lock()
            .unwrap()
            .iter()
            .map(|q| q.max_results)
            .collect();
        assert_eq!(counts, [1, DEFAULT_RESULTS as usize]);

        let err = tool
            .execute(json!({"query": "   "}), &ctx, &ExecOpts::default())
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::InvalidArgs(_)));
        let err = tool
            .execute(json!({}), &ctx, &ExecOpts::default())
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::InvalidArgs(_)));
        assert_eq!(provider.seen.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn a_provider_failure_is_a_tool_error_the_model_can_read() {
        let tool = WebSearch::new(fake(Err("connection refused")));
        let (_tmp, ctx) = ctx();
        let err = tool
            .execute(json!({"query": "q"}), &ctx, &ExecOpts::default())
            .await
            .unwrap_err();
        assert_eq!(
            err.to_result_value()["error"]["message"],
            "Exa could not be reached: connection refused"
        );
        assert_eq!(err.to_result_value()["error"]["type"], "failed");
    }

    #[tokio::test]
    async fn a_rejected_key_is_its_own_error_kind() {
        let tool = WebSearch::new(Arc::new(RejectingProvider));
        let (_tmp, ctx) = ctx();
        let err = tool
            .execute(json!({"query": "q"}), &ctx, &ExecOpts::default())
            .await
            .unwrap_err();
        let value = err.to_result_value();
        assert_eq!(value["error"]["type"], "key_rejected");
        let message = value["error"]["message"].as_str().unwrap();
        assert!(
            message.starts_with("Exa rejected the saved API key"),
            "{message}"
        );
        assert!(
            message.contains("Do not retry the search; tell the user."),
            "{message}"
        );
    }

    #[test]
    fn summaries_name_the_query_and_the_url() {
        let tool = WebSearch::new(fake(Ok(vec![])));
        assert_eq!(
            tool.summarize(&json!({"query": "cocoa"})),
            "Search the web for “cocoa”"
        );
        assert_eq!(tool.summarize(&json!({})), "Search the web");
        let fetch = WebFetch::new();
        assert_eq!(
            fetch.summarize(&json!({"url": "https://example.com/a?b=c"})),
            "Read https://example.com/a?b=c"
        );
        assert_eq!(fetch.summarize(&json!({})), "Read a web page");
    }

    #[test]
    fn both_tools_are_network_tier_and_register_together() {
        let registry = ToolRegistry::standard().with_web(fake(Ok(vec![])));
        let names = registry.names();
        assert!(names.contains(&WEB_SEARCH));
        assert!(names.contains(&WEB_FETCH));
        assert_eq!(registry.get(WEB_SEARCH).unwrap().tier(), RiskTier::Network);
        assert_eq!(registry.get(WEB_FETCH).unwrap().tier(), RiskTier::Network);
        assert!(ToolRegistry::standard().get(WEB_SEARCH).is_none());
    }

    #[test]
    fn web_access_follows_the_registry_then_the_model_flag() {
        let with = ToolRegistry::standard().with_web(fake(Ok(vec![])));
        let without = ToolRegistry::standard();
        assert_eq!(access(&with, false), WebAccess::Tools);
        assert_eq!(access(&with, true), WebAccess::Tools);
        assert_eq!(access(&without, true), WebAccess::Model);
        assert_eq!(access(&without, false), WebAccess::None);
    }

    #[test]
    fn only_http_and_https_addresses_are_fetchable() {
        assert!(fetchable_url("https://example.com/x").is_ok());
        assert!(fetchable_url("  http://example.com ").is_ok());
        for bad in [
            "file:///etc/passwd",
            "ftp://x/",
            "javascript:alert(1)",
            "example.com",
            "",
        ] {
            let err = fetchable_url(bad).unwrap_err();
            assert!(matches!(err, ToolError::InvalidArgs(_)), "{bad}");
        }
    }

    #[test]
    fn html_becomes_readable_text_with_a_title() {
        let html = r#"<!DOCTYPE html><html><head><title> Cocoa &amp; Prices </title>
<style>p{color:red}</style><script>var x = "<p>not text</p>";</script></head>
<body><!-- hidden --><nav><a href="/">Home</a></nav>
<h1>Prices   rise</h1><p>Cocoa rose <b>10%</b> this&nbsp;week.<br>Second line.</p>
<ul><li>One</li><li>Two &lt;3&gt;</li></ul><noscript>enable js</noscript>
<p>&#169; 2026 &#x2014; done</p></body></html>"#;
        let (title, text) = html_to_text(html);
        assert_eq!(title.as_deref(), Some("Cocoa & Prices"));
        assert!(!text.contains("not text"), "{text}");
        assert!(!text.contains("color:red"), "{text}");
        assert!(!text.contains("hidden"), "{text}");
        assert!(!text.contains("enable js"), "{text}");
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines[0], "Home");
        assert_eq!(lines[1], "Prices rise");
        assert_eq!(lines[2], "Cocoa rose 10% this week.");
        assert_eq!(lines[3], "Second line.");
        assert_eq!(lines[4], "One");
        assert_eq!(lines[5], "Two <3>");
        assert_eq!(lines[6], "© 2026 — done");
    }

    #[test]
    fn every_block_is_one_line_and_text_is_clipped_on_a_char_boundary() {
        let (_, text) = html_to_text("<p>a</p>\n\n\n\n<p>b</p>   <div></div><div></div><p>c</p>");
        assert_eq!(text, "a\nb\nc");
        let (t, clipped) = clip_chars(&"é".repeat(10), 4);
        assert_eq!(t, "éééé");
        assert!(clipped);
        let (t, clipped) = clip_chars("abc", 4);
        assert_eq!((t.as_str(), clipped), ("abc", false));
    }

    #[test]
    fn page_kinds_come_from_the_content_type() {
        assert!(matches!(
            PageKind::from_content_type("text/html; charset=utf-8"),
            Some(PageKind::Html)
        ));
        assert!(matches!(
            PageKind::from_content_type(""),
            Some(PageKind::Html)
        ));
        assert!(matches!(
            PageKind::from_content_type("text/plain"),
            Some(PageKind::Text)
        ));
        assert!(matches!(
            PageKind::from_content_type("application/json"),
            Some(PageKind::Text)
        ));
        assert!(matches!(
            PageKind::from_content_type("application/ld+json"),
            Some(PageKind::Text)
        ));
        assert!(PageKind::from_content_type("application/pdf").is_none());
        assert!(PageKind::from_content_type("image/png").is_none());
    }

    #[tokio::test]
    async fn web_fetch_reads_a_page_from_a_local_listener() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (tx, rx) = std::sync::mpsc::channel::<String>();
        std::thread::spawn(move || {
            let pages: Vec<(&str, &str)> = vec![
                (
                    "text/html",
                    "<html><head><title>Hi</title></head><body><p>Hello</p></body></html>",
                ),
                ("application/pdf", "%PDF-1.4"),
            ];
            for (content_type, body) in pages {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).unwrap_or(0);
                let _ = tx.send(String::from_utf8_lossy(&buf[..n]).into_owned());
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(response.as_bytes()).unwrap();
            }
        });
        let tool = WebFetch::new();
        let (_tmp, ctx) = ctx();
        let url = format!("http://127.0.0.1:{port}/page");
        let out = tool
            .execute(json!({"url": url}), &ctx, &ExecOpts::default())
            .await
            .unwrap();
        assert_eq!(out["title"], "Hi");
        assert_eq!(out["content"], "Hello");
        assert_eq!(out["truncated"], false);
        assert_eq!(out["url"], url);
        let request = rx.recv().unwrap().to_ascii_lowercase();
        assert!(request.contains("user-agent: mozilla/5.0"), "{request}");
        assert!(request.contains("accept-language: en-us"), "{request}");

        let err = tool
            .execute(json!({"url": url}), &ctx, &ExecOpts::default())
            .await
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("not a text page (content type application/pdf)"),
            "{err}"
        );
    }
}
