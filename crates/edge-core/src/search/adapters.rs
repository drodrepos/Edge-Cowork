use reqwest::{Client, RequestBuilder};
use serde_json::{Value, json};

use super::{SearchHit, SearchKind, SearchQuery};

pub const SNIPPET_CHARS: usize = 500;
pub const TITLE_CHARS: usize = 300;

pub fn request(kind: SearchKind, client: &Client, key: &str, q: &SearchQuery) -> RequestBuilder {
    let n = q.max_results;
    match kind {
        SearchKind::Brave => client
            .get("https://api.search.brave.com/res/v1/web/search")
            .query(&[("q", q.query.as_str()), ("count", &n.to_string())])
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
            .json(&json!({"query": q.query, "max_results": n})),
        SearchKind::Tavily => client
            .post("https://api.tavily.com/search")
            .bearer_auth(key)
            .json(&json!({"query": q.query, "max_results": n, "search_depth": "basic"})),
    }
}

pub fn parse(kind: SearchKind, body: &Value) -> Result<Vec<SearchHit>, String> {
    if !body.is_object() {
        return Err(format!("expected an object, got {}", type_name(body)));
    }
    let results = match kind {
        SearchKind::Brave => body.pointer("/web/results"),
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
    Ok(items.iter().filter_map(|item| hit(kind, item)).collect())
}

fn hit(kind: SearchKind, item: &Value) -> Option<SearchHit> {
    let url = text(item, "url")?;
    let title = text(item, "title").unwrap_or_else(|| url.clone());
    let (snippet, published) = match kind {
        SearchKind::Brave => (
            text(item, "description"),
            text(item, "page_age").or_else(|| text(item, "age")),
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
    Some(SearchHit {
        title: clip(&title, TITLE_CHARS),
        url,
        snippet: clip(&snippet.unwrap_or_default(), SNIPPET_CHARS),
        published,
    })
}

fn text(item: &Value, key: &str) -> Option<String> {
    let s = item.get(key)?.as_str()?;
    let tidy = s.split_whitespace().collect::<Vec<_>>().join(" ");
    (!tidy.is_empty()).then_some(tidy)
}

fn joined(item: &Value, key: &str) -> Option<String> {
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
    let joined = parts.join(" … ");
    Some(joined.split_whitespace().collect::<Vec<_>>().join(" "))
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

    fn built(kind: SearchKind) -> reqwest::Request {
        request(kind, &Client::new(), KEY, &q()).build().unwrap()
    }

    fn body_text(req: &reqwest::Request) -> String {
        String::from_utf8(req.body().unwrap().as_bytes().unwrap().to_vec()).unwrap()
    }

    #[test]
    fn the_key_travels_in_a_header_never_in_the_url() {
        for kind in SearchKind::ALL {
            let req = built(kind);
            assert!(
                !req.url().as_str().contains(KEY),
                "{kind:?} put the key in the URL"
            );
            let carried = req
                .headers()
                .iter()
                .any(|(_, v)| v.to_str().is_ok_and(|v| v.contains(KEY)));
            assert!(carried, "{kind:?} sent no header carrying the key");
            assert!(req.url().scheme() == "https");
        }
    }

    #[test]
    fn each_provider_gets_its_documented_auth_header() {
        let header = |kind: SearchKind| -> (String, String) {
            let req = built(kind);
            let (name, value) = req
                .headers()
                .iter()
                .find(|(_, v)| v.to_str().is_ok_and(|v| v.contains(KEY)))
                .unwrap();
            (
                name.as_str().to_string(),
                value.to_str().unwrap().to_string(),
            )
        };
        assert_eq!(
            header(SearchKind::Brave),
            ("x-subscription-token".into(), KEY.into())
        );
        assert_eq!(
            header(SearchKind::Parallel),
            ("x-api-key".into(), KEY.into())
        );
        for kind in [
            SearchKind::Exa,
            SearchKind::Firecrawl,
            SearchKind::Perplexity,
            SearchKind::Tavily,
        ] {
            assert_eq!(
                header(kind),
                ("authorization".into(), format!("Bearer {KEY}")),
                "{kind:?}"
            );
        }
    }

    #[test]
    fn the_query_and_the_count_reach_every_provider() {
        let brave = built(SearchKind::Brave);
        assert_eq!(brave.method(), reqwest::Method::GET);
        let url = brave.url();
        assert_eq!(url.host_str(), Some("api.search.brave.com"));
        assert_eq!(url.path(), "/res/v1/web/search");
        let pairs: Vec<(String, String)> = url
            .query_pairs()
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        assert!(pairs.contains(&("q".into(), "quarterly cocoa prices".into())));
        assert!(pairs.contains(&("count".into(), "5".into())));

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
    }

    #[test]
    fn brave_results_map_title_url_description_and_page_age() {
        let body = json!({
            "query": {"original": "cocoa", "more_results_available": true},
            "web": {"results": [
                {"title": "Cocoa prices", "url": "https://example.com/a", "description": "Cocoa  rose <strong>again</strong>", "age": "2 days ago", "page_age": "2026-08-30T10:00:00"},
                {"title": "No url here"},
                {"url": "https://example.com/c", "description": "untitled"}
            ]}
        });
        let hits = parse(SearchKind::Brave, &body).unwrap();
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].title, "Cocoa prices");
        assert_eq!(hits[0].url, "https://example.com/a");
        assert_eq!(hits[0].snippet, "Cocoa rose <strong>again</strong>");
        assert_eq!(hits[0].published.as_deref(), Some("2026-08-30T10:00:00"));
        assert_eq!(hits[1].title, "https://example.com/c");
        assert_eq!(hits[1].snippet, "untitled");
        assert_eq!(hits[1].published, None);
    }

    #[test]
    fn brave_falls_back_to_age_when_page_age_is_absent() {
        let body = json!({"web": {"results": [
            {"title": "t", "url": "https://x/", "description": "d", "age": "3 hours ago"}
        ]}});
        let hits = parse(SearchKind::Brave, &body).unwrap();
        assert_eq!(hits[0].published.as_deref(), Some("3 hours ago"));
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
    fn titles_are_clipped_like_snippets() {
        let long = "t".repeat(TITLE_CHARS + 50);
        let body = json!({"results": [{"title": long, "url": "https://x/", "snippet": "s"}]});
        let hits = parse(SearchKind::Perplexity, &body).unwrap();
        assert_eq!(hits[0].title.chars().count(), TITLE_CHARS + 1);
        assert!(hits[0].title.ends_with('…'));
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
        assert!(parse(SearchKind::Brave, &json!({"web": {"results": 3}})).is_err());
    }

    #[test]
    fn snippets_are_clipped_on_a_character_boundary() {
        let long = "é".repeat(SNIPPET_CHARS + 50);
        let body = json!({"results": [{"title": "t", "url": "https://x/", "snippet": long}]});
        let hits = parse(SearchKind::Perplexity, &body).unwrap();
        assert_eq!(hits[0].snippet.chars().count(), SNIPPET_CHARS + 1);
        assert!(hits[0].snippet.ends_with('…'));
    }
}
