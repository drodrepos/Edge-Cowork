use reqwest::{Client, RequestBuilder};
use serde_json::{Value, json};

use super::{Page, SearchHit, SearchKind, SearchQuery};

pub const SNIPPET_CHARS: usize = 500;
pub const PASSAGE_CHARS: usize = 2_000;
pub const TITLE_CHARS: usize = 300;
pub const PAGE_CHARS: usize = 16_000;

pub fn request(kind: SearchKind, client: &Client, key: &str, q: &SearchQuery) -> RequestBuilder {
    let n = q.max_results;
    match kind {
        SearchKind::Brave => client
            .get("https://api.search.brave.com/res/v1/llm/context")
            .query(&[
                ("q", q.query.as_str()),
                ("maximum_number_of_urls", &n.to_string()),
            ])
            .header("Accept", "application/json")
            .header("X-Subscription-Token", key),
        SearchKind::Exa => client
            .post("https://api.exa.ai/search")
            .bearer_auth(key)
            .json(&json!({
                "query": q.query,
                "numResults": n,
                "contents": {"highlights": {"maxCharacters": SNIPPET_CHARS}}
            })),
        SearchKind::Firecrawl => client
            .post("https://api.firecrawl.dev/v2/search")
            .bearer_auth(key)
            .json(&json!({"query": q.query, "limit": n})),
        SearchKind::Parallel => client
            .post("https://api.parallel.ai/v1/search")
            .header("x-api-key", key)
            .json(&json!({
                "objective": q.query,
                "search_queries": [q.query],
                "max_results": n,
                "max_chars_per_result": SNIPPET_CHARS
            })),
        SearchKind::Perplexity => client
            .post("https://api.perplexity.ai/search")
            .bearer_auth(key)
            .json(&json!({"query": q.query, "max_results": n, "max_tokens_per_page": 512})),
        SearchKind::Tavily => client
            .post("https://api.tavily.com/search")
            .bearer_auth(key)
            .json(&json!({"query": q.query, "max_results": n, "search_depth": "basic"})),
    }
}

pub fn read_request(
    kind: SearchKind,
    client: &Client,
    key: &str,
    url: &str,
) -> Option<RequestBuilder> {
    let request = match kind {
        SearchKind::Exa => client
            .post("https://api.exa.ai/contents")
            .bearer_auth(key)
            .json(&json!({"urls": [url], "text": {"maxCharacters": PAGE_CHARS + 1}})),
        SearchKind::Firecrawl => client
            .post("https://api.firecrawl.dev/v2/scrape")
            .bearer_auth(key)
            .json(&json!({"url": url, "formats": ["markdown"], "onlyMainContent": true})),
        SearchKind::Parallel => client
            .post("https://api.parallel.ai/v1/extract")
            .header("x-api-key", key)
            .json(&json!({
                "urls": [url],
                "advanced_settings": {"full_content": {"max_chars_per_result": PAGE_CHARS + 1}}
            })),
        SearchKind::Tavily => client
            .post("https://api.tavily.com/extract")
            .bearer_auth(key)
            .json(&json!({"urls": [url], "format": "markdown"})),
        SearchKind::Brave | SearchKind::Perplexity => return None,
    };
    Some(request)
}

pub fn parse(kind: SearchKind, body: &Value) -> Result<Vec<SearchHit>, String> {
    if !body.is_object() {
        return Err(format!("expected an object, got {}", type_name(body)));
    }
    let results = match kind {
        SearchKind::Brave => body.pointer("/grounding/generic"),
        SearchKind::Firecrawl => match body.get("data") {
            Some(Value::Object(data)) => data.get("web"),
            other => other,
        },
        _ => body.get("results"),
    };
    let items = match results {
        None | Some(Value::Null) => return Ok(Vec::new()),
        Some(Value::Array(items)) => items,
        Some(other) => return Err(format!("results is {}", type_name(other))),
    };
    Ok(items
        .iter()
        .filter_map(|item| hit(kind, body, item))
        .collect())
}

fn hit(kind: SearchKind, body: &Value, item: &Value) -> Option<SearchHit> {
    let url = text(item, "url")?;
    let title = text(item, "title").unwrap_or_else(|| url.clone());
    let (snippet, published) = match kind {
        SearchKind::Brave => (
            joined(item, "snippets"),
            body.pointer(&format!(
                "/sources/{}/age/1",
                url.replace('~', "~0").replace('/', "~1")
            ))
            .and_then(Value::as_str)
            .map(str::to_string),
        ),
        SearchKind::Exa => (
            joined(item, "highlights").or_else(|| text(item, "text")),
            text(item, "publishedDate"),
        ),
        SearchKind::Firecrawl => (text(item, "description"), None),
        SearchKind::Parallel => (joined(item, "excerpts"), text(item, "publish_date")),
        SearchKind::Perplexity => (
            text(item, "snippet"),
            text(item, "date").or_else(|| text(item, "last_updated")),
        ),
        SearchKind::Tavily => (text(item, "content"), text(item, "published_date")),
    };
    let cap = match kind {
        SearchKind::Brave | SearchKind::Perplexity => PASSAGE_CHARS,
        _ => SNIPPET_CHARS,
    };
    Some(SearchHit {
        title: clip(&title, TITLE_CHARS),
        url,
        snippet: clip(&snippet.unwrap_or_default(), cap),
        published,
    })
}

#[derive(Debug, PartialEq)]
pub enum PageError {
    Unreadable(String),
    Shape(String),
}

impl From<String> for PageError {
    fn from(detail: String) -> Self {
        PageError::Shape(detail)
    }
}

impl From<&str> for PageError {
    fn from(detail: &str) -> Self {
        PageError::Shape(detail.to_string())
    }
}

pub fn parse_page(kind: SearchKind, body: &Value, url: &str) -> Result<Page, PageError> {
    if !body.is_object() {
        return Err(format!("expected an object, got {}", type_name(body)).into());
    }
    let (page_url, title, content, published) = match kind {
        SearchKind::Exa => {
            let Some(item) = first_result(body)? else {
                let detail = body
                    .pointer("/statuses/0/error")
                    .map(|e| {
                        let tag = text(e, "tag").unwrap_or_else(|| "unknown error".into());
                        match e.get("httpStatusCode").and_then(Value::as_u64) {
                            Some(code) => format!("{tag} (HTTP {code})"),
                            None => tag,
                        }
                    })
                    .unwrap_or_else(|| "no content was returned".into());
                return Err(PageError::Unreadable(detail));
            };
            (
                text(item, "url"),
                text(item, "title"),
                text_block(item.get("text")),
                text(item, "publishedDate"),
            )
        }
        SearchKind::Firecrawl => {
            if body.get("success") == Some(&Value::Bool(false)) {
                return Err(PageError::Unreadable(
                    text(body, "error").unwrap_or_else(|| "the provider reported a failure".into()),
                ));
            }
            let data = body.get("data").ok_or("no data")?;
            if let Some(code) = data
                .pointer("/metadata/statusCode")
                .and_then(Value::as_u64)
                .filter(|c| *c >= 400)
            {
                let detail = match data.pointer("/metadata/error").and_then(Value::as_str) {
                    Some(e) if !e.trim().is_empty() => {
                        format!("the page returned HTTP {code}: {e}")
                    }
                    _ => format!("the page returned HTTP {code}"),
                };
                return Err(PageError::Unreadable(detail));
            }
            (
                data.pointer("/metadata/url")
                    .or_else(|| data.pointer("/metadata/sourceURL"))
                    .and_then(Value::as_str)
                    .map(str::to_string),
                string_or_first(data.pointer("/metadata/title")),
                text_block(data.get("markdown")),
                None,
            )
        }
        SearchKind::Parallel => {
            let Some(item) = first_result(body)? else {
                let detail = body
                    .pointer("/errors/0")
                    .map(|e| {
                        let kind = text(e, "error_type").unwrap_or_else(|| "unknown error".into());
                        let kind = match e.get("http_status_code").and_then(Value::as_u64) {
                            Some(code) => format!("{kind} (HTTP {code})"),
                            None => kind,
                        };
                        match text(e, "content") {
                            Some(content) => format!("{kind}: {content}"),
                            None => kind,
                        }
                    })
                    .unwrap_or_else(|| "no content was returned".into());
                return Err(PageError::Unreadable(detail));
            };
            (
                text(item, "url"),
                text(item, "title"),
                text_block(item.get("full_content"))
                    .or_else(|| joined_with(item, "excerpts", "\n\n")),
                text(item, "publish_date"),
            )
        }
        SearchKind::Tavily => {
            if let Some(failed) = body
                .get("failed_results")
                .and_then(Value::as_array)
                .and_then(|f| f.first())
            {
                return Err(PageError::Unreadable(
                    text(failed, "error")
                        .unwrap_or_else(|| "the provider could not fetch it".into()),
                ));
            }
            let item = first_result(body)?
                .ok_or_else(|| PageError::Unreadable("no content was returned".into()))?;
            (
                text(item, "url"),
                None,
                text_block(item.get("raw_content")),
                None,
            )
        }
        SearchKind::Brave | SearchKind::Perplexity => {
            return Err(format!("{} cannot read pages", kind.display_name()).into());
        }
    };
    let content =
        content.ok_or_else(|| PageError::Unreadable("no page text was returned".into()))?;
    Ok(Page {
        url: page_url.unwrap_or_else(|| url.to_string()),
        title: title.map(|t| clip(&t, TITLE_CHARS)),
        text: content,
        published,
    })
}

fn text_block(value: Option<&Value>) -> Option<String> {
    let s = value?.as_str()?;
    (!s.trim().is_empty()).then(|| s.to_string())
}

fn string_or_first(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::String(s) => Some(s.clone()),
        Value::Array(items) => items.iter().find_map(Value::as_str).map(str::to_string),
        _ => None,
    }
    .map(|s| s.split_whitespace().collect::<Vec<_>>().join(" "))
    .filter(|s| !s.is_empty())
}

fn first_result(body: &Value) -> Result<Option<&Value>, PageError> {
    match body.get("results") {
        Some(Value::Array(items)) => Ok(items.first()),
        Some(other) => Err(format!("results is {}", type_name(other)).into()),
        None => Ok(None),
    }
}

fn text(item: &Value, key: &str) -> Option<String> {
    let s = item.get(key)?.as_str()?;
    let tidy = s.split_whitespace().collect::<Vec<_>>().join(" ");
    (!tidy.is_empty()).then_some(tidy)
}

fn joined(item: &Value, key: &str) -> Option<String> {
    joined_with(item, key, " … ").map(|s| s.split_whitespace().collect::<Vec<_>>().join(" "))
}

fn joined_with(item: &Value, key: &str, separator: &str) -> Option<String> {
    let parts: Vec<&str> = item
        .get(key)?
        .as_array()?
        .iter()
        .filter_map(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .collect();
    if parts.is_empty() {
        return None;
    }
    Some(parts.join(separator))
}

pub fn clip(s: &str, max: usize) -> String {
    match s.char_indices().nth(max) {
        Some((cut, _)) => format!("{}…", s[..cut].trim_end()),
        None => s.to_string(),
    }
}

fn type_name(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "a boolean",
        Value::Number(_) => "a number",
        Value::String(_) => "a string",
        Value::Array(_) => "an array",
        Value::Object(_) => "an object",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn q() -> SearchQuery {
        SearchQuery {
            query: "quarterly cocoa prices".into(),
            max_results: 5,
        }
    }

    const KEY: &str = "sk-test-key-ABC123";
    const URL: &str = "https://example.com/cocoa";

    fn built(kind: SearchKind) -> reqwest::Request {
        request(kind, &Client::new(), KEY, &q()).build().unwrap()
    }

    fn built_read(kind: SearchKind) -> Option<reqwest::Request> {
        read_request(kind, &Client::new(), KEY, URL).map(|r| r.build().unwrap())
    }

    fn body_text(req: &reqwest::Request) -> String {
        String::from_utf8(req.body().unwrap().as_bytes().unwrap().to_vec()).unwrap()
    }

    fn key_header(req: &reqwest::Request) -> (String, String) {
        let (name, value) = req
            .headers()
            .iter()
            .find(|(_, v)| v.to_str().is_ok_and(|v| v.contains(KEY)))
            .unwrap();
        (
            name.as_str().to_string(),
            value.to_str().unwrap().to_string(),
        )
    }

    #[test]
    fn the_key_travels_in_a_header_never_in_the_url_for_every_call() {
        for kind in SearchKind::ALL {
            let mut requests = vec![built(kind)];
            requests.extend(built_read(kind));
            for req in requests {
                assert!(
                    !req.url().as_str().contains(KEY),
                    "{kind:?} put the key in the URL"
                );
                assert!(req.url().scheme() == "https");
                let (name, value) = key_header(&req);
                match kind {
                    SearchKind::Brave => assert_eq!(
                        (name.as_str(), value.as_str()),
                        ("x-subscription-token", KEY)
                    ),
                    SearchKind::Parallel => {
                        assert_eq!((name.as_str(), value.as_str()), ("x-api-key", KEY))
                    }
                    _ => assert_eq!(
                        (name.as_str(), value.as_str()),
                        ("authorization", format!("Bearer {KEY}").as_str())
                    ),
                }
            }
        }
    }

    #[test]
    fn the_query_and_the_count_reach_every_provider() {
        let brave = built(SearchKind::Brave);
        assert_eq!(brave.method(), reqwest::Method::GET);
        let url = brave.url();
        assert_eq!(url.host_str(), Some("api.search.brave.com"));
        assert_eq!(url.path(), "/res/v1/llm/context");
        let pairs: Vec<(String, String)> = url
            .query_pairs()
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        assert!(pairs.contains(&("q".into(), "quarterly cocoa prices".into())));
        assert!(pairs.contains(&("maximum_number_of_urls".into(), "5".into())));
        assert!(
            !pairs.iter().any(|(k, _)| k == "count"),
            "count narrows Brave's candidate pool; only the returned-url cap is sent"
        );

        let expect = |kind: SearchKind, host: &str, path: &str, count_key: &str| {
            let req = built(kind);
            assert_eq!(req.method(), reqwest::Method::POST, "{kind:?}");
            assert_eq!(req.url().host_str(), Some(host), "{kind:?}");
            assert_eq!(req.url().path(), path, "{kind:?}");
            let body: Value = serde_json::from_str(&body_text(&req)).unwrap();
            assert_eq!(body[count_key], 5, "{kind:?}");
            assert!(
                body.to_string().contains("quarterly cocoa prices"),
                "{kind:?} body lacks the query"
            );
        };
        expect(SearchKind::Exa, "api.exa.ai", "/search", "numResults");
        expect(
            SearchKind::Firecrawl,
            "api.firecrawl.dev",
            "/v2/search",
            "limit",
        );
        expect(
            SearchKind::Parallel,
            "api.parallel.ai",
            "/v1/search",
            "max_results",
        );
        expect(
            SearchKind::Perplexity,
            "api.perplexity.ai",
            "/search",
            "max_results",
        );
        expect(
            SearchKind::Tavily,
            "api.tavily.com",
            "/search",
            "max_results",
        );
        let perplexity: Value =
            serde_json::from_str(&body_text(&built(SearchKind::Perplexity))).unwrap();
        assert_eq!(perplexity["max_tokens_per_page"], 512);
    }

    #[test]
    fn page_reads_go_to_the_four_providers_that_offer_them() {
        for kind in SearchKind::ALL {
            assert_eq!(
                built_read(kind).is_some(),
                kind.reads_pages(),
                "{kind:?}: the reads_pages flag and the read request must agree"
            );
        }
        let expect = |kind: SearchKind, host: &str, path: &str| {
            let req = built_read(kind).unwrap();
            assert_eq!(req.method(), reqwest::Method::POST, "{kind:?}");
            assert_eq!(req.url().host_str(), Some(host), "{kind:?}");
            assert_eq!(req.url().path(), path, "{kind:?}");
            assert!(body_text(&req).contains(URL), "{kind:?} body lacks the url");
        };
        expect(SearchKind::Exa, "api.exa.ai", "/contents");
        expect(SearchKind::Firecrawl, "api.firecrawl.dev", "/v2/scrape");
        expect(SearchKind::Parallel, "api.parallel.ai", "/v1/extract");
        expect(SearchKind::Tavily, "api.tavily.com", "/extract");

        let exa: Value =
            serde_json::from_str(&body_text(&built_read(SearchKind::Exa).unwrap())).unwrap();
        assert_eq!(exa["text"]["maxCharacters"], PAGE_CHARS + 1);
        let parallel: Value =
            serde_json::from_str(&body_text(&built_read(SearchKind::Parallel).unwrap())).unwrap();
        assert_eq!(parallel["urls"][0], URL);
        assert_eq!(
            parallel["advanced_settings"]["full_content"]["max_chars_per_result"],
            PAGE_CHARS + 1
        );
        assert_eq!(
            parallel.as_object().unwrap().keys().collect::<Vec<_>>(),
            ["advanced_settings", "urls"],
            "Parallel rejects fields outside its schema"
        );
    }
    #[test]
    fn brave_context_results_carry_joined_passages_and_a_dated_source() {
        let body = json!({
            "grounding": {"generic": [
                {"url": "https://example.com/a", "title": "Cocoa prices", "snippets": ["Cocoa  rose", "again this week"]},
                {"title": "No url here"},
                {"url": "https://example.com/c", "snippets": []}
            ]},
            "sources": {
                "https://example.com/a": {"title": "Cocoa prices", "hostname": "example.com", "age": ["August 30, 2026", "2026-08-30", "2 days ago", "2026-08-30T10:00:00"]}
            }
        });
        let hits = parse(SearchKind::Brave, &body).unwrap();
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].title, "Cocoa prices");
        assert_eq!(hits[0].snippet, "Cocoa rose … again this week");
        assert_eq!(hits[0].published.as_deref(), Some("2026-08-30"));
        assert_eq!(hits[1].title, "https://example.com/c");
        assert_eq!(hits[1].snippet, "");
        assert_eq!(hits[1].published, None);
    }

    #[test]
    fn exa_joins_highlights_and_falls_back_to_text() {
        let body = json!({"results": [
            {"title": "A", "url": "https://a/", "publishedDate": "2026-01-02T00:00:00.000Z", "highlights": ["first  bit", "second bit"]},
            {"title": "B", "url": "https://b/", "highlights": [], "text": "full page text"},
            {"title": "C", "url": "https://c/"}
        ]});
        let hits = parse(SearchKind::Exa, &body).unwrap();
        assert_eq!(hits[0].snippet, "first bit … second bit");
        assert_eq!(
            hits[0].published.as_deref(),
            Some("2026-01-02T00:00:00.000Z")
        );
        assert_eq!(hits[1].snippet, "full page text");
        assert_eq!(hits[2].snippet, "");
    }

    #[test]
    fn firecrawl_reads_web_results_under_data_in_both_shapes() {
        let grouped = json!({"success": true, "data": {"web": [
            {"title": "T", "url": "https://t/", "description": "D", "position": 1}
        ], "news": [], "images": []}});
        let hits = parse(SearchKind::Firecrawl, &grouped).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(
            (hits[0].title.as_str(), hits[0].snippet.as_str()),
            ("T", "D")
        );
        assert_eq!(hits[0].published, None);

        let flat = json!({"success": true, "data": [
            {"title": "T2", "url": "https://t2/", "description": "D2"}
        ]});
        assert_eq!(parse(SearchKind::Firecrawl, &flat).unwrap()[0].title, "T2");
    }

    #[test]
    fn firecrawl_data_without_web_results_is_empty_not_unreadable() {
        for body in [
            json!({"success": true, "data": {}}),
            json!({"success": true, "data": {"news": [{"title": "n", "url": "https://n/"}], "images": []}}),
            json!({"success": true, "data": {"web": null}}),
        ] {
            assert_eq!(
                parse(SearchKind::Firecrawl, &body).unwrap(),
                vec![],
                "{body}"
            );
        }
        assert!(parse(SearchKind::Firecrawl, &json!({"data": "nope"})).is_err());
        assert!(parse(SearchKind::Firecrawl, &json!({"data": {"web": 3}})).is_err());
    }

    #[test]
    fn parallel_joins_excerpts_and_reads_publish_date() {
        let body = json!({"search_id": "s", "results": [
            {"url": "https://p/", "title": "P", "excerpts": ["one", "two"], "publish_date": "2026-05-01"}
        ]});
        let hits = parse(SearchKind::Parallel, &body).unwrap();
        assert_eq!(hits[0].snippet, "one … two");
        assert_eq!(hits[0].published.as_deref(), Some("2026-05-01"));
    }

    #[test]
    fn perplexity_reads_snippet_and_prefers_date_over_last_updated() {
        let body = json!({"id": "x", "results": [
            {"title": "Q", "url": "https://q/", "snippet": "s", "date": "2026-02-02", "last_updated": "2026-03-03"},
            {"title": "R", "url": "https://r/", "snippet": "s2", "last_updated": "2026-03-03"}
        ]});
        let hits = parse(SearchKind::Perplexity, &body).unwrap();
        assert_eq!(hits[0].published.as_deref(), Some("2026-02-02"));
        assert_eq!(hits[1].published.as_deref(), Some("2026-03-03"));
    }

    #[test]
    fn tavily_reads_content_and_an_optional_published_date() {
        let body = json!({"query": "q", "results": [
            {"title": "V", "url": "https://v/", "content": "c", "score": 0.9},
            {"title": "W", "url": "https://w/", "content": "c2", "score": 0.5, "published_date": "Mon, 01 Sep 2026 00:00:00 GMT"}
        ]});
        let hits = parse(SearchKind::Tavily, &body).unwrap();
        assert_eq!(hits[0].published, None);
        assert_eq!(
            hits[1].published.as_deref(),
            Some("Mon, 01 Sep 2026 00:00:00 GMT")
        );
    }

    #[test]
    fn no_results_is_empty_and_a_wrong_shape_is_an_error() {
        for kind in SearchKind::ALL {
            assert_eq!(parse(kind, &json!({})).unwrap(), vec![], "{kind:?}");
            assert!(
                parse(kind, &json!([])).is_err(),
                "{kind:?} accepted an array body"
            );
        }
        assert!(parse(SearchKind::Exa, &json!({"results": "nope"})).is_err());
        assert!(parse(SearchKind::Brave, &json!({"grounding": {"generic": 3}})).is_err());
    }

    #[test]
    fn snippets_are_clipped_per_provider_and_titles_always() {
        let long = "é".repeat(PASSAGE_CHARS + 50);
        let body = json!({"results": [{"title": "t", "url": "https://x/", "snippet": long}]});
        let hits = parse(SearchKind::Perplexity, &body).unwrap();
        assert_eq!(hits[0].snippet.chars().count(), PASSAGE_CHARS + 1);
        assert!(hits[0].snippet.ends_with('…'));

        let long = "é".repeat(SNIPPET_CHARS + 50);
        let body = json!({"results": [{"title": "t", "url": "https://x/", "content": long}]});
        let hits = parse(SearchKind::Tavily, &body).unwrap();
        assert_eq!(hits[0].snippet.chars().count(), SNIPPET_CHARS + 1);

        let long = "t".repeat(TITLE_CHARS + 50);
        let body = json!({"results": [{"title": long, "url": "https://x/", "snippet": "s"}]});
        let hits = parse(SearchKind::Perplexity, &body).unwrap();
        assert_eq!(hits[0].title.chars().count(), TITLE_CHARS + 1);
    }

    #[test]
    fn exa_contents_become_a_page_or_name_the_crawl_failure() {
        let body = json!({"requestId": "r", "results": [
            {"url": "https://example.com/cocoa", "title": "Cocoa report", "publishedDate": "2026-09-01", "text": "Full text of the report."}
        ]});
        let page = parse_page(SearchKind::Exa, &body, URL).unwrap();
        assert_eq!(page.url, "https://example.com/cocoa");
        assert_eq!(page.title.as_deref(), Some("Cocoa report"));
        assert_eq!(page.text, "Full text of the report.");
        assert_eq!(page.published.as_deref(), Some("2026-09-01"));

        let not_found = json!({"results": [], "statuses": [
            {"id": URL, "status": "error", "error": {"tag": "CRAWL_NOT_FOUND", "httpStatusCode": 404}}
        ]});
        assert_eq!(
            parse_page(SearchKind::Exa, &not_found, URL).unwrap_err(),
            PageError::Unreadable("CRAWL_NOT_FOUND (HTTP 404)".into())
        );
        assert_eq!(
            parse_page(SearchKind::Exa, &json!({"results": []}), URL).unwrap_err(),
            PageError::Unreadable("no content was returned".into())
        );
        assert_eq!(
            parse_page(
                SearchKind::Exa,
                &json!({"results": [{"url": URL, "text": "  "}]}),
                URL
            )
            .unwrap_err(),
            PageError::Unreadable("no page text was returned".into())
        );
        assert!(matches!(
            parse_page(SearchKind::Exa, &json!({"results": "nope"}), URL).unwrap_err(),
            PageError::Shape(_)
        ));
    }
    #[test]
    fn firecrawl_scrape_becomes_a_page_or_names_the_failure() {
        let body = json!({"success": true, "data": {
            "markdown": "# Cocoa\n\nBody text.",
            "metadata": {"title": "Cocoa", "sourceURL": "https://example.com/cocoa", "url": "https://example.com/cocoa/", "statusCode": 200}
        }});
        let page = parse_page(SearchKind::Firecrawl, &body, URL).unwrap();
        assert_eq!(page.url, "https://example.com/cocoa/");
        assert_eq!(page.title.as_deref(), Some("Cocoa"));
        assert_eq!(page.text, "# Cocoa\n\nBody text.");

        assert_eq!(
            parse_page(
                SearchKind::Firecrawl,
                &json!({"success": true, "data": {}}),
                URL
            )
            .unwrap_err(),
            PageError::Unreadable("no page text was returned".into())
        );
        let gone = json!({"success": true, "data": {"markdown": "Not found", "metadata": {"statusCode": 404, "error": "Not Found"}}});
        assert_eq!(
            parse_page(SearchKind::Firecrawl, &gone, URL).unwrap_err(),
            PageError::Unreadable("the page returned HTTP 404: Not Found".into())
        );
        let failed = json!({"success": false, "error": "Request timed out"});
        assert_eq!(
            parse_page(SearchKind::Firecrawl, &failed, URL).unwrap_err(),
            PageError::Unreadable("Request timed out".into())
        );
        let titles = json!({"success": true, "data": {"markdown": "Body", "metadata": {"title": ["First title", "Second"], "url": URL}}});
        assert_eq!(
            parse_page(SearchKind::Firecrawl, &titles, URL)
                .unwrap()
                .title
                .as_deref(),
            Some("First title")
        );
    }
    #[test]
    fn parallel_extract_becomes_a_page_or_names_the_failure() {
        let full = json!({"results": [
            {"url": URL, "title": "P", "publish_date": "2026-05-01", "full_content": "All of it.", "excerpts": ["one"]}
        ], "errors": []});
        let page = parse_page(SearchKind::Parallel, &full, URL).unwrap();
        assert_eq!(page.text, "All of it.");
        assert_eq!(page.published.as_deref(), Some("2026-05-01"));
        let excerpts = json!({"results": [{"url": URL, "excerpts": ["one", "two"]}]});
        let page = parse_page(SearchKind::Parallel, &excerpts, URL).unwrap();
        assert_eq!(page.text, "one\n\ntwo");
        assert_eq!(page.title, None);
        let failed = json!({"results": [], "errors": [
            {"url": URL, "error_type": "fetch_failed", "http_status_code": 403, "content": "blocked by robots"}
        ]});
        assert_eq!(
            parse_page(SearchKind::Parallel, &failed, URL).unwrap_err(),
            PageError::Unreadable("fetch_failed (HTTP 403): blocked by robots".into())
        );
    }
    #[test]
    fn tavily_extract_becomes_a_page_or_names_the_failure() {
        let body =
            json!({"results": [{"url": URL, "raw_content": "Raw page."}], "failed_results": []});
        let page = parse_page(SearchKind::Tavily, &body, URL).unwrap();
        assert_eq!(page.text, "Raw page.");
        assert_eq!(page.url, URL);
        let failed =
            json!({"results": [], "failed_results": [{"url": URL, "error": "403 Forbidden"}]});
        assert_eq!(
            parse_page(SearchKind::Tavily, &failed, URL).unwrap_err(),
            PageError::Unreadable("403 Forbidden".into())
        );
        assert_eq!(
            parse_page(
                SearchKind::Tavily,
                &json!({"results": [{"url": URL, "raw_content": ""}]}),
                URL
            )
            .unwrap_err(),
            PageError::Unreadable("no page text was returned".into())
        );
    }
    #[test]
    fn providers_without_a_reader_say_so() {
        for kind in [SearchKind::Brave, SearchKind::Perplexity] {
            match parse_page(kind, &json!({}), URL).unwrap_err() {
                PageError::Shape(detail) => {
                    assert!(detail.contains("cannot read pages"), "{kind:?}")
                }
                other => panic!("{kind:?}: {other:?}"),
            }
        }
    }
}
