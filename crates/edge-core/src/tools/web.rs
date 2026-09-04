use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, ToSocketAddrs};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use html5ever::tendril::StrTendril;
use html5ever::tokenizer::states::RawKind;
use html5ever::tokenizer::{
    BufferQueue, CharacterTokens, EndTag, StartTag, Tag, TagToken, Token, TokenSink,
    TokenSinkResult, Tokenizer, TokenizerOpts,
};
use reqwest::Url;
use serde_json::{Value, json};

use super::{ExecOpts, Tool, ToolCtx, ToolError, ToolRegistry, opt_str, opt_u64, req_str};
use crate::agent::prompt::WebAccess;
use crate::permission::RiskTier;
use crate::protocol::ToolDef;
use crate::search::adapters::{TITLE_CHARS, clip};
use crate::search::{SearchError, SearchProvider, SearchQuery};
use crate::tools::fs::schema;

pub const WEB_SEARCH: &str = "web_search";
pub const WEB_FETCH: &str = "web_fetch";
pub const MAX_RESULTS: u64 = 10;
const DEFAULT_RESULTS: u64 = 5;
const FETCH_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const FETCH_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
pub const FETCH_DEADLINE: Duration = Duration::from_secs(60);
const FETCH_BODY_CAP: usize = 2 * 1024 * 1024;
pub const FETCH_TEXT_CHARS: usize = 16_000;
pub const MAX_REDIRECTS: usize = 10;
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
    deadline: Duration,
    #[cfg(test)]
    loopback_port: Option<u16>,
    #[cfg(test)]
    fake_dns: Option<(String, SocketAddr)>,
}

impl Default for WebFetch {
    fn default() -> Self {
        Self::new()
    }
}

impl WebFetch {
    pub fn new() -> Self {
        Self {
            client: crate::http::client_without_redirects(
                FETCH_CONNECT_TIMEOUT,
                FETCH_REQUEST_TIMEOUT,
            ),
            deadline: FETCH_DEADLINE,
            #[cfg(test)]
            loopback_port: None,
            #[cfg(test)]
            fake_dns: None,
        }
    }

    #[cfg(test)]
    fn allowing_loopback(port: u16) -> Self {
        Self {
            loopback_port: Some(port),
            ..Self::new()
        }
    }

    #[cfg(test)]
    fn resolving(name: &str, addr: SocketAddr) -> Self {
        Self {
            fake_dns: Some((name.to_string(), addr)),
            ..Self::new()
        }
    }

    #[cfg(test)]
    fn with_deadline(self, deadline: Duration) -> Self {
        Self { deadline, ..self }
    }

    fn exempt(&self, url: &Url) -> bool {
        #[cfg(test)]
        if let Some(port) = self.loopback_port {
            return url.host_str() == Some("127.0.0.1") && url.port() == Some(port);
        }
        let _ = url;
        false
    }

    async fn addresses(&self, url: &Url) -> Result<Vec<SocketAddr>, ToolError> {
        if self.exempt(url) {
            return Ok(Vec::new());
        }
        #[cfg(test)]
        if let Some((name, addr)) = &self.fake_dns
            && url.host_str() == Some(name.as_str())
        {
            return Ok(vec![*addr]);
        }
        public_addresses(url).await
    }

    async fn get(
        &self,
        url: &Url,
        pinned: &[SocketAddr],
        clients: &mut HashMap<String, reqwest::Client>,
    ) -> Result<reqwest::Response, ToolError> {
        let client = if pinned.is_empty() {
            self.client.clone()
        } else {
            let host = url.host_str().unwrap_or_default().to_string();
            clients
                .entry(host.clone())
                .or_insert_with(|| {
                    crate::http::client_pinned(
                        FETCH_CONNECT_TIMEOUT,
                        FETCH_REQUEST_TIMEOUT,
                        &host,
                        pinned,
                    )
                })
                .clone()
        };
        client
            .get(url.clone())
            .header(reqwest::header::USER_AGENT, FETCH_USER_AGENT)
            .header(reqwest::header::ACCEPT_LANGUAGE, "en-US,en;q=0.9")
            .header(
                "Accept",
                "text/html, text/plain;q=0.9, application/json;q=0.8, */*;q=0.1",
            )
            .send()
            .await
            .map_err(|e| ToolError::Failed(format!("{url} could not be reached: {e}")))
    }

    async fn follow(&self, first: Url) -> Result<reqwest::Response, ToolError> {
        let mut url = first.clone();
        let mut hops = 0;
        let mut clients = HashMap::new();
        loop {
            let pinned = self.addresses(&url).await?;
            let response = self.get(&url, &pinned, &mut clients).await?;
            if !response.status().is_redirection() {
                return Ok(response);
            }
            let location = response
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| std::str::from_utf8(v.as_bytes()).ok())
                .map(str::to_owned)
                .ok_or_else(|| {
                    ToolError::Failed(format!("{url} redirected without saying where"))
                })?;
            hops += 1;
            if hops > MAX_REDIRECTS {
                return Err(ToolError::Failed(format!(
                    "{first} redirected too many times"
                )));
            }
            url = next_hop(&url, &location)?;
        }
    }

    async fn read(&self, url: &Url) -> Result<Value, ToolError> {
        let response = self.follow(url.clone()).await?;
        let status = response.status();
        let final_url = response.url().to_string();
        if !status.is_success() {
            return Err(ToolError::Failed(format!("{final_url} returned {status}")));
        }
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();
        let kind = PageKind::from_content_type(&content_type).ok_or_else(|| {
            ToolError::Failed(format!(
                "{final_url} is not a text page (content type {})",
                if content_type.is_empty() {
                    "unknown"
                } else {
                    &content_type
                }
            ))
        })?;
        let body = crate::http::read_capped(response, FETCH_BODY_CAP)
            .await
            .map_err(|e| ToolError::Failed(format!("{final_url} could not be read: {e}")))?;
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
            description: "Read a public web page as plain text. Returns the page's title and text; long pages are truncated.".into(),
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
        match tokio::time::timeout(self.deadline, self.read(&url)).await {
            Ok(result) => result,
            Err(_) => Err(ToolError::Failed(format!(
                "{url} took longer than {:.1} seconds to read",
                self.deadline.as_secs_f64()
            ))),
        }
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

pub fn fetchable_url(raw: &str) -> Result<Url, ToolError> {
    let url = Url::parse(raw.trim())
        .map_err(|e| ToolError::InvalidArgs(format!("'url' is not a valid address: {e}")))?;
    match url.scheme() {
        "http" | "https" => Ok(url),
        other => Err(ToolError::InvalidArgs(format!(
            "'url' must start with http:// or https://, not {other}://"
        ))),
    }
}

pub fn next_hop(from: &Url, location: &str) -> Result<Url, ToolError> {
    let target = from.join(location.trim()).map_err(|e| {
        ToolError::Failed(format!(
            "{from} redirected to an address this app cannot read: {e}"
        ))
    })?;
    match target.scheme() {
        "http" | "https" => Ok(target),
        scheme => Err(ToolError::Failed(format!(
            "{from} redirected to a {scheme}:// address, which web_fetch cannot read"
        ))),
    }
}

pub async fn public_addresses(url: &Url) -> Result<Vec<SocketAddr>, ToolError> {
    let host = url
        .host_str()
        .ok_or_else(|| ToolError::InvalidArgs(format!("'url' names no host: {url}")))?;
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    let refused = |what: String| {
        ToolError::Failed(format!(
            "{url} was not read: {what} is not a public address, and web_fetch reads public web pages only"
        ))
    };
    if let Ok(ip) = bare.parse::<IpAddr>() {
        return if is_public(ip) {
            Ok(Vec::new())
        } else {
            Err(refused(ip.to_string()))
        };
    }
    if is_local_name(bare) {
        return Err(refused(bare.to_string()));
    }
    let port = url.port_or_known_default().unwrap_or(80);
    let name = bare.to_string();
    let addrs: Vec<SocketAddr> = tokio::task::spawn_blocking(move || {
        (name.as_str(), port)
            .to_socket_addrs()
            .map(|it| it.collect::<Vec<_>>())
    })
    .await
    .map_err(|e| ToolError::Failed(e.to_string()))?
    .map_err(|e| ToolError::Failed(format!("{url} could not be resolved: {e}")))?;
    if addrs.is_empty() {
        return Err(ToolError::Failed(format!("{url} resolved to no address")));
    }
    choose_public(&addrs).map_err(|ip| refused(format!("{bare} ({ip})")))
}

pub fn choose_public(addrs: &[SocketAddr]) -> Result<Vec<SocketAddr>, IpAddr> {
    let public: Vec<SocketAddr> = addrs
        .iter()
        .copied()
        .filter(|a| is_public(a.ip()))
        .collect();
    match (public.is_empty(), addrs.first()) {
        (true, Some(first)) => Err(first.ip()),
        (true, None) => Ok(Vec::new()),
        (false, _) => Ok(public),
    }
}

pub fn is_public(ip: IpAddr) -> bool {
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
                || (o[0] == 100 && (o[1] & 0xC0) == 64)
                || (o[0] == 192 && o[1] == 0 && (o[2] == 0 || o[2] == 2))
                || (o[0] == 198 && (o[1] == 18 || o[1] == 19))
                || (o[0] == 198 && o[1] == 51 && o[2] == 100)
                || (o[0] == 203 && o[1] == 0 && o[2] == 113)
                || o[0] >= 240)
        }
        IpAddr::V6(v6) => {
            let s = v6.segments();
            let tail = Ipv4Addr::from(((s[6] as u32) << 16) | s[7] as u32);
            let embedded = if s[0] == 0x2002 {
                Some(Ipv4Addr::from(((s[1] as u32) << 16) | s[2] as u32))
            } else if (s[0] == 0x64 && s[1] == 0xff9b && s[2..6] == [0, 0, 0, 0])
                || (s[0..4] == [0, 0, 0, 0] && s[4] == 0xffff && s[5] == 0)
            {
                Some(tail)
            } else {
                None
            };
            if let Some(v4) = v6.to_ipv4_mapped().or_else(|| v6.to_ipv4()).or(embedded) {
                return is_public(IpAddr::V4(v4));
            }
            !(v6.is_unspecified()
                || v6.is_loopback()
                || v6.is_multicast()
                || v6.is_unique_local()
                || v6.is_unicast_link_local()
                || (s[0] == 0x2001 && (s[1] == 0x0db8 || s[1] == 0))
                || (s[0] == 0x64 && s[1] == 0xff9b && s[2] == 1))
        }
    }
}

pub fn is_local_name(name: &str) -> bool {
    let n = name.trim_end_matches('.').to_ascii_lowercase();
    n == "localhost"
        || !n.contains('.')
        || n.ends_with(".localhost")
        || n.ends_with(".local")
        || n.ends_with(".internal")
        || n.ends_with(".home.arpa")
        || n.ends_with(".in-addr.arpa")
        || n.ends_with(".ip6.arpa")
}

const BLOCKS: &[&str] = &[
    "p",
    "div",
    "li",
    "ul",
    "ol",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "tr",
    "td",
    "th",
    "section",
    "article",
    "header",
    "footer",
    "main",
    "nav",
    "aside",
    "blockquote",
    "pre",
    "table",
    "dd",
    "dt",
    "figure",
    "figcaption",
    "form",
    "fieldset",
    "details",
    "summary",
    "br",
    "hr",
];

const SKIPPED: &[&str] = &["script", "style", "noscript", "template", "svg"];

#[derive(Default)]
struct TextSink {
    text: Rc<RefCell<String>>,
    title: Rc<RefCell<String>>,
    skipping: Cell<usize>,
    in_title: Cell<bool>,
}

impl TextSink {
    fn tag(&self, tag: Tag) -> TokenSinkResult<()> {
        let name: &str = &tag.name;
        match tag.kind {
            StartTag => {
                if name == "title" {
                    self.in_title.set(true);
                    return TokenSinkResult::RawData(RawKind::Rcdata);
                }
                if SKIPPED.contains(&name) {
                    if tag.self_closing {
                        return TokenSinkResult::Continue;
                    }
                    self.skipping.set(self.skipping.get() + 1);
                    return match name {
                        "script" => TokenSinkResult::RawData(RawKind::ScriptData),
                        "style" | "noscript" => TokenSinkResult::RawData(RawKind::Rawtext),
                        _ => TokenSinkResult::Continue,
                    };
                }
                if self.skipping.get() == 0 && BLOCKS.contains(&name) {
                    self.text.borrow_mut().push('\n');
                }
            }
            EndTag => {
                if name == "title" {
                    self.in_title.set(false);
                } else if SKIPPED.contains(&name) {
                    self.skipping.set(self.skipping.get().saturating_sub(1));
                } else if self.skipping.get() == 0 && BLOCKS.contains(&name) {
                    self.text.borrow_mut().push('\n');
                }
            }
        }
        TokenSinkResult::Continue
    }
}

impl TokenSink for TextSink {
    type Handle = ();

    fn process_token(&self, token: Token, _line: u64) -> TokenSinkResult<()> {
        match token {
            TagToken(tag) => self.tag(tag),
            CharacterTokens(chars) => {
                if self.in_title.get() {
                    self.title.borrow_mut().push_str(&chars);
                } else if self.skipping.get() == 0 {
                    self.text.borrow_mut().push_str(&chars);
                }
                TokenSinkResult::Continue
            }
            _ => TokenSinkResult::Continue,
        }
    }
}

pub fn html_to_text(html: &str) -> (Option<String>, String) {
    let sink = TextSink::default();
    let text = Rc::clone(&sink.text);
    let title = Rc::clone(&sink.title);
    let tokenizer = Tokenizer::new(sink, TokenizerOpts::default());
    let input = BufferQueue::default();
    input.push_back(StrTendril::from(html));
    let _ = tokenizer.feed(&input);
    tokenizer.end();
    let title = tidy_inline(&title.borrow());
    let title = (!title.is_empty()).then(|| clip(&title, TITLE_CHARS));
    let text = tidy_text(&text.borrow());
    (title, text)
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
    use std::io::{Read, Write};
    use std::sync::Mutex;
    use std::sync::mpsc::RecvTimeoutError;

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
    fn private_loopback_link_local_and_mapped_addresses_are_not_public() {
        for ip in [
            "127.0.0.1",
            "127.8.8.8",
            "10.0.0.1",
            "172.16.0.1",
            "172.31.255.255",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "0.0.0.0",
            "0.1.2.3",
            "224.0.0.1",
            "255.255.255.255",
            "192.0.2.1",
            "198.18.0.1",
            "203.0.113.5",
            "240.0.0.1",
            "::1",
            "::",
            "fe80::1",
            "fc00::1",
            "fd12::1",
            "ff02::1",
            "::ffff:127.0.0.1",
            "::ffff:192.168.0.1",
            "2001:db8::1",
        ] {
            assert!(!is_public(ip.parse().unwrap()), "{ip} should be refused");
        }
        for ip in [
            "8.8.8.8",
            "93.184.216.34",
            "172.32.0.1",
            "2001:4860:4860::8888",
            "2606:4700::1111",
        ] {
            assert!(is_public(ip.parse().unwrap()), "{ip} should be public");
        }
    }

    #[test]
    fn embedded_ipv4_forms_are_judged_by_what_they_carry() {
        for ip in [
            "64:ff9b::a9fe:a9fe",
            "64:ff9b::7f00:1",
            "64:ff9b::a00:5",
            "2002:7f00:1::",
            "2002:c0a8:101::",
            "64:ff9b:1::a",
            "2001:0:1:2::3",
            "::ffff:0:a9fe:a9fe",
            "::ffff:0:7f00:1",
        ] {
            assert!(!is_public(ip.parse().unwrap()), "{ip} should be refused");
        }
        for ip in ["64:ff9b::808:808", "2002:808:808::", "::ffff:0:808:808"] {
            assert!(is_public(ip.parse().unwrap()), "{ip} should be public");
        }
    }

    #[test]
    fn a_mixed_address_set_keeps_the_public_ones_and_an_all_private_set_is_refused() {
        let public: SocketAddr = "93.184.216.34:443".parse().unwrap();
        let private: SocketAddr = "10.0.0.5:443".parse().unwrap();
        let v6: SocketAddr = "[2606:4700::1111]:443".parse().unwrap();
        assert_eq!(
            choose_public(&[private, public, v6]).unwrap(),
            vec![public, v6]
        );
        assert_eq!(
            choose_public(&[private, "127.0.0.1:443".parse().unwrap()]).unwrap_err(),
            private.ip()
        );
        assert!(choose_public(&[]).unwrap().is_empty());
    }

    #[test]
    fn local_names_are_refused_by_name() {
        for name in [
            "localhost",
            "LOCALHOST.",
            "api.localhost",
            "printer.local",
            "vault.internal",
            "nas.home.arpa",
            "router",
            "1.0.168.192.in-addr.arpa",
        ] {
            assert!(is_local_name(name), "{name}");
        }
        for name in [
            "example.com",
            "docs.rs",
            "internal.example.org",
            "local.example.com",
        ] {
            assert!(!is_local_name(name), "{name}");
        }
    }

    #[tokio::test]
    async fn literal_hosts_are_judged_without_a_lookup() {
        for url in [
            "http://127.0.0.1:8080/",
            "http://[::1]/",
            "http://10.1.2.3/x",
            "http://localhost:3000/",
            "http://printer.local/",
            "http://169.254.169.254/latest/meta-data/",
            "http://[64:ff9b::a9fe:a9fe]/",
            "http://[::ffff:0:a9fe:a9fe]/",
        ] {
            let err = public_addresses(&Url::parse(url).unwrap())
                .await
                .unwrap_err();
            assert!(
                err.to_string().contains("not a public address"),
                "{url}: {err}"
            );
        }
        assert!(
            public_addresses(&Url::parse("http://8.8.8.8/").unwrap())
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            public_addresses(&Url::parse("http://[2001:4860:4860::8888]/").unwrap())
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn the_default_fetch_refuses_a_loopback_address_before_connecting() {
        let tool = WebFetch::new();
        let (_tmp, ctx) = ctx();
        let err = tool
            .execute(
                json!({"url": "http://127.0.0.1:1/x"}),
                &ctx,
                &ExecOpts::default(),
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("not a public address"), "{err}");
        assert!(!err.to_string().contains("could not be reached"), "{err}");
    }

    #[test]
    fn redirect_targets_resolve_relative_to_the_page_and_keep_the_scheme_rule() {
        let from = Url::parse("https://example.com/a/b?x=1").unwrap();
        assert_eq!(
            next_hop(&from, "/next").unwrap().as_str(),
            "https://example.com/next"
        );
        assert_eq!(
            next_hop(&from, "c").unwrap().as_str(),
            "https://example.com/a/c"
        );
        assert_eq!(
            next_hop(&from, "http://other.example/z").unwrap().as_str(),
            "http://other.example/z"
        );
        for location in [
            "file:///etc/passwd",
            "javascript:alert(1)",
            "intent://x#Intent;end",
        ] {
            let err = next_hop(&from, location).unwrap_err();
            assert!(matches!(err, ToolError::Failed(_)), "{location}: {err}");
            assert!(
                err.to_string().contains("redirected to a")
                    && err.to_string().contains("cannot read"),
                "{location}: {err}"
            );
        }
    }

    #[test]
    fn html_becomes_readable_text_with_a_title() {
        let html = r#"<!DOCTYPE html><html><head><title> Cocoa &amp; Prices </title>
<style>p{color:red}</style><script>var x = "<p>not text</p>";</script></head>
<body><!-- hidden --><nav><a href="/">Home</a></nav>
<h1>Prices   rise</h1><p>Cocoa rose <b>10%</b> this&nbsp;week.<br>Second line.</p>
<ul><li>One</li><li>Two &lt;3&gt;</li></ul><noscript>enable js</noscript>
<p>&#169; 2026 &#x2014; done &#X201C;quoted&#X201D;</p></body></html>"#;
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
        assert_eq!(lines[6], "© 2026 — done “quoted”");
    }

    #[test]
    fn a_bare_less_than_in_prose_is_text_not_a_tag() {
        let (_, text) = html_to_text(
            r#"<html><body><p>Use the loop when i < 10 and the counter still fits.</p><p>See <a href="/docs">the docs</a> for details.</p></body></html>"#,
        );
        assert_eq!(
            text,
            "Use the loop when i < 10 and the counter still fits.\nSee the docs for details."
        );
        let (_, text) = html_to_text(
            "<h1>Guide</h1><p>if (a < b) { run(); }</p><ul><li>First <b>bold</b></li><li>Second</li></ul>",
        );
        assert_eq!(text, "Guide\nif (a < b) { run(); }\nFirst bold\nSecond");
    }

    #[test]
    fn quotes_inside_attributes_never_reach_the_text_balanced_or_not() {
        let (_, text) = html_to_text(r#"<p>Next <a href="/n" title="Next >">link</a></p>"#);
        assert_eq!(text, "Next link");
        let (_, text) = html_to_text(r#"<img alt="5 > 3" src="x.png"><p>After.</p>"#);
        assert_eq!(text, "After.");
        let (_, text) = html_to_text(r#"<div class='a>b' onclick="if (x>0) go()">Body</div>"#);
        assert_eq!(text, "Body");
        let (_, text) = html_to_text(
            r#"<p>Laptops.</p><img src="a.jpg" alt="The 15" laptop"><p>Model A costs $999.</p><img src="b.jpg" alt="The 17" laptop"><p>Model B costs $1299.</p>"#,
        );
        assert_eq!(text, "Laptops.\nModel A costs $999.\nModel B costs $1299.");
        let (_, text) = html_to_text(
            r#"<p>Specs.</p><img src="p.jpg" alt="The 15" laptop"><p>Weight 3.1 lbs.</p>"#,
        );
        assert_eq!(text, "Specs.\nWeight 3.1 lbs.");
        let (title, _) = html_to_text(
            r#"<html><head><title data-x="a>b">Real Title</title></head><body><p>x</p></body></html>"#,
        );
        assert_eq!(title.as_deref(), Some("Real Title"));
    }

    #[test]
    fn a_self_closed_svg_or_script_does_not_swallow_what_follows() {
        let (_, text) = html_to_text(
            r#"<html><body><svg class="icon"/><p>One.</p><svg viewBox="0 0 1 1"><path d="M0 0"/><text>hidden</text></svg><p>Two.</p></body></html>"#,
        );
        assert_eq!(text, "One.\nTwo.");
        let (title, text) = html_to_text(
            r#"<html><head><title>T</title><script src="a.js"/></head><body><p>First</p><p>Second</p><p>Third paragraph.</p><script>var x=1;</script></body></html>"#,
        );
        assert_eq!(title.as_deref(), Some("T"));
        assert_eq!(text, "First\nSecond\nThird paragraph.");
    }

    #[test]
    fn script_bodies_that_mention_tags_and_comments_stay_out_of_the_text() {
        let (_, text) = html_to_text(
            r#"<p>Before</p><script>document.write("<p>no</p>"); // </p> <!-- x --></script><p>After</p><!-- <p>also no</p> --><p>End</p>"#,
        );
        assert_eq!(text, "Before\nAfter\nEnd");
    }

    #[test]
    fn a_page_title_is_capped_like_everything_else() {
        let html = format!(
            "<html><head><title>{}</title></head><body><p>x</p></body></html>",
            "t".repeat(200_000)
        );
        let (title, text) = html_to_text(&html);
        let title = title.unwrap();
        assert_eq!(title.chars().count(), TITLE_CHARS + 1);
        assert!(title.ends_with('…'));
        assert_eq!(text, "x");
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

    fn serve(responses: Vec<Vec<u8>>) -> (u16, std::sync::mpsc::Receiver<String>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (tx, rx) = std::sync::mpsc::channel::<String>();
        std::thread::spawn(move || {
            for response in responses {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).unwrap_or(0);
                let _ = tx.send(String::from_utf8_lossy(&buf[..n]).into_owned());
                if response.is_empty() {
                    std::thread::sleep(Duration::from_secs(3));
                    continue;
                }
                stream.write_all(&response).unwrap();
            }
            std::thread::sleep(Duration::from_secs(5));
            drop(tx);
        });
        (port, rx)
    }

    fn page(content_type: &str, body: &str) -> Vec<u8> {
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .into_bytes()
    }

    fn redirect(location: &[u8]) -> Vec<u8> {
        let mut out = b"HTTP/1.1 302 Found\r\nLocation: ".to_vec();
        out.extend_from_slice(location);
        out.extend_from_slice(b"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        out
    }

    #[tokio::test]
    async fn web_fetch_follows_redirects_and_reads_the_page_from_a_local_listener() {
        let (port, rx) = serve(vec![
            redirect(b"/next"),
            redirect("/caf\u{e9}".as_bytes()),
            page(
                "text/html",
                "<html><head><title>Hi</title></head><body><p>Hello</p></body></html>",
            ),
            page("application/pdf", "%PDF-1.4"),
        ]);
        let tool = WebFetch::allowing_loopback(port);
        let (_tmp, ctx) = ctx();
        let url = format!("http://127.0.0.1:{port}/page");
        let out = tool
            .execute(json!({"url": url}), &ctx, &ExecOpts::default())
            .await
            .unwrap();
        assert_eq!(out["title"], "Hi");
        assert_eq!(out["content"], "Hello");
        assert_eq!(out["truncated"], false);
        assert_eq!(out["url"], format!("http://127.0.0.1:{port}/caf%C3%A9"));
        let first = rx.recv().unwrap().to_ascii_lowercase();
        assert!(first.contains("user-agent: mozilla/5.0"), "{first}");
        assert!(first.contains("accept-language: en-us"), "{first}");
        let second = rx.recv().unwrap();
        assert!(second.starts_with("GET /next "), "{second}");
        let third = rx.recv().unwrap();
        assert!(third.starts_with("GET /caf%C3%A9 "), "{third}");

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

    #[tokio::test]
    async fn a_named_host_is_dialed_at_the_address_the_check_approved() {
        let (port, rx) = serve(vec![page(
            "text/html",
            "<html><body><p>Pinned</p></body></html>",
        )]);
        let addr: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
        let tool = WebFetch::resolving("pinned.example", addr);
        let (_tmp, ctx) = ctx();
        let out = tool
            .execute(
                json!({"url": format!("http://pinned.example:{port}/x")}),
                &ctx,
                &ExecOpts::default(),
            )
            .await
            .unwrap();
        assert_eq!(out["content"], "Pinned");
        let request = rx.recv().unwrap().to_ascii_lowercase();
        assert!(request.starts_with("get /x "), "{request}");
        assert!(
            request.contains(&format!("host: pinned.example:{port}")),
            "{request}"
        );
    }

    #[tokio::test]
    async fn a_redirect_off_the_public_internet_is_refused_at_that_hop() {
        let (port, rx) = serve(vec![redirect(b"http://10.0.0.1/secret")]);
        let tool = WebFetch::allowing_loopback(port);
        let (_tmp, ctx) = ctx();
        let err = tool
            .execute(
                json!({"url": format!("http://127.0.0.1:{port}/start")}),
                &ctx,
                &ExecOpts::default(),
            )
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("10.0.0.1 is not a public address"),
            "{err}"
        );
        assert!(rx.recv().unwrap().starts_with("GET /start "));
        assert!(
            matches!(
                rx.recv_timeout(Duration::from_millis(300)),
                Err(RecvTimeoutError::Timeout)
            ),
            "the listener is still up and saw no second request"
        );
    }

    #[tokio::test]
    async fn a_read_that_stalls_ends_at_one_deadline() {
        let (port, _rx) = serve(vec![Vec::new()]);
        let tool = WebFetch::allowing_loopback(port).with_deadline(Duration::from_millis(300));
        let (_tmp, ctx) = ctx();
        let started = std::time::Instant::now();
        let err = tool
            .execute(
                json!({"url": format!("http://127.0.0.1:{port}/slow")}),
                &ctx,
                &ExecOpts::default(),
            )
            .await
            .unwrap_err();
        let message = err.to_string();
        assert!(
            message.contains("took longer than 0.3 seconds to read"),
            "{message}"
        );
        assert!(started.elapsed() < Duration::from_secs(2));
    }
}
