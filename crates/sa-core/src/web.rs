//! web fetch and search.
//!
//! nothing here is a bare http client. the daemon speaks chrome's tls hello, http/2
//! settings, header order and header values, so a site that fingerprints the connection
//! sees a browser rather than a rust program. what it cannot do is run javascript, so a
//! page behind an interactive challenge is fetched as the challenge page itself.

use std::fmt::Write as _;
use std::time::Duration;

use wreq_util::Emulation;

use crate::tools::ToolError;

/// a page that never answers must not hold a turn.
const TIMEOUT: Duration = Duration::from_secs(30);

/// a page is a document, not a disk: past this the rest is dropped.
const MAX_BYTES: usize = 4 * 1024 * 1024;

/// results a search returns when the caller does not say.
pub const DEFAULT_RESULTS: usize = 5;

/// the cap on results, so one call cannot flood the model's context.
pub const MAX_RESULTS: usize = 20;

/// one search hit, as the search endpoint reported it.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct SearchResult {
    /// the page's title.
    pub title: String,
    /// the page's url.
    pub url: String,
    /// the excerpt the search endpoint returned.
    pub snippet: String,
}

/// the shared client: one connection pool and one cookie jar, so a session looks like one
/// browser rather than a new one per call.
fn client() -> Result<&'static wreq::Client, ToolError> {
    static CLIENT: std::sync::OnceLock<wreq::Client> = std::sync::OnceLock::new();
    if let Some(client) = CLIENT.get() {
        return Ok(client);
    }
    let built = wreq::Client::builder()
        .emulation(Emulation::Chrome149)
        .cookie_store(true)
        // wreq follows no redirect by default; a browser follows ten.
        .redirect(wreq::redirect::Policy::limited(10))
        .timeout(TIMEOUT)
        .build()
        .map_err(|e| ToolError::Args(format!("web client: {e}")))?;
    Ok(CLIENT.get_or_init(|| built))
}

/// only http and https are fetched, and only from the public internet.
///
/// `file:` would make the workspace rule a lie, and a private address would make this tool a
/// way into networks the model cannot otherwise reach: the daemon's own loopback, a cloud
/// metadata endpoint, a router's admin page. what the tool speaks for is a browser on the
/// public web, so that is what it may reach.
///
/// whether this process may reach a host on its own machine or network.
///
/// off unless the operator says otherwise: a model that can reach loopback can reach
/// everything the operator never exposed. `SA_ALLOW_LOCAL_FETCH` is for a machine whose
/// private network is the point, and for the tests that serve a page on loopback.
///
/// read per call rather than remembered: a cached permission is one that cannot be withdrawn,
/// and it made the first refused fetch in a process decide the answer for every later one.
#[must_use]
pub fn local_fetch_allowed() -> bool {
    std::env::var("SA_ALLOW_LOCAL_FETCH").is_ok_and(|value| !value.trim().is_empty())
}

/// whether a fetch may reach this machine's own network.
#[derive(Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum LocalNetwork {
    /// loopback and private addresses are refused.
    Denied,
    /// loopback and private addresses are allowed.
    Allowed,
}

impl LocalNetwork {
    const fn allows_local(self) -> bool {
        matches!(self, Self::Allowed)
    }
}

impl From<bool> for LocalNetwork {
    fn from(allow_local: bool) -> Self {
        if allow_local {
            Self::Allowed
        } else {
            Self::Denied
        }
    }
}

/// the rule itself, with the decision passed in so it can be tested without the environment.
fn check(url: &str, local: LocalNetwork) -> Result<&str, ToolError> {
    let url = url.trim();
    if !url.starts_with("https://") && !url.starts_with("http://") {
        return Err(ToolError::Args(format!(
            "{url}: only http and https are fetched"
        )));
    }
    let host = url::Url::parse(url)
        .map_err(|err| ToolError::Args(format!("{url}: {err}")))?
        .host_str()
        .unwrap_or_default()
        .to_ascii_lowercase();
    // the brackets an ipv6 literal is written in are addressing, not part of the address.
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    if !local.allows_local() && is_local_name(bare) {
        return Err(ToolError::Args(format!(
            "{url}: {bare} is this machine or a network only it can reach, and web_fetch \
             reaches the public internet"
        )));
    }
    Ok(url)
}

/// whether a host names this machine or a network connected to it.
fn is_local_name(host: &str) -> bool {
    if host.is_empty() || host == "localhost" || host.ends_with(".localhost") {
        return true;
    }
    host.parse::<std::net::IpAddr>().is_ok_and(is_local_address)
}

/// whether an address is one only this machine or its local network can reach.
fn is_local_address(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => {
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                // carrier-grade nat is not routable from outside either.
                || (v4.octets()[0] == 100 && (64..128).contains(&v4.octets()[1]))
        }
        std::net::IpAddr::V6(v6) => {
            let head = v6.segments()[0];
            v6.is_loopback()
                || v6.is_unspecified()
                // unique local (fc00::/7) and link local (fe80::/10).
                || (head & 0xfe00) == 0xfc00
                || (head & 0xffc0) == 0xfe80
        }
    }
}

/// fetches a page and reduces it to readable markdown.
pub async fn fetch(url: &str) -> Result<String, ToolError> {
    fetch_with(url, local_fetch_allowed().into()).await
}

/// fetches a page, with the permission to reach this machine's own network passed in rather
/// than read from the environment.
///
/// the rule is the caller's to state, so a test can serve its page on loopback without
/// changing what the whole process may reach.
pub async fn fetch_with(url: &str, local: LocalNetwork) -> Result<String, ToolError> {
    let url = check(url, local)?;
    let response = client()?
        .get(url)
        .send()
        .await
        .map_err(|e| ToolError::Args(format!("{url}: {e}")))?;
    let status = response.status();
    let content_type = response
        .headers()
        .get(wreq::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    let body = body_capped(response)
        .await
        .map_err(|e| ToolError::Args(format!("{url}: {e}")))?;
    // anything that is not markup is handed over as it came: a json api or a plain text
    // file has no article to extract.
    let markdown = if content_type.contains("html") || looks_like_html(&body) {
        readable(&body, url)
    } else {
        body
    };
    Ok(format!("url: {url}\nstatus: {status}\n\n{markdown}"))
}

/// the endpoint a search is sent to. it is overridable so a scenario about an empty result
/// needs no network, the same way the model endpoint is.
#[must_use]
pub fn search_endpoint() -> String {
    std::env::var("SA_SEARCH_ENDPOINT")
        .unwrap_or_else(|_| "https://html.duckduckgo.com/html/".to_owned())
}

/// searches the web and returns the hits as a numbered list.
pub async fn search(query: &str, limit: usize) -> Result<String, ToolError> {
    search_with(&search_endpoint(), query, limit).await
}

/// searches an endpoint the caller names rather than the one the environment points at.
///
/// a scenario about an empty result needs no network.
pub async fn search_with(endpoint: &str, query: &str, limit: usize) -> Result<String, ToolError> {
    let query = query.trim();
    if query.is_empty() {
        return Err(ToolError::Args("web_search: empty query".to_owned()));
    }
    let limit = limit.clamp(1, MAX_RESULTS);
    let response = client()?
        .get(endpoint)
        .query(&[("q", query)])
        .send()
        .await
        .map_err(|e| ToolError::Args(format!("web_search: {e}")))?;
    let html = response
        .text()
        .await
        .map_err(|e| ToolError::Args(format!("web_search: {e}")))?;
    let results = parse_results(&html, limit);
    if results.is_empty() {
        // the html endpoint answers with a challenge page when it does not like the
        // caller, and a challenge page has no results.
        return Ok(format!("no results for {query}"));
    }
    let mut out = format!("results for {query}:\n");
    for (index, result) in results.iter().enumerate() {
        let number = index.saturating_add(1);
        let SearchResult {
            title,
            url,
            snippet,
        } = result;
        writeln!(out, "\n{number}. {title}\n   {url}\n   {snippet}").unwrap_or(());
    }
    Ok(out)
}

/// the hits in a duckduckgo html page, in the order it listed them.
fn parse_results(html: &str, limit: usize) -> Vec<SearchResult> {
    let doc = dom_query::Document::from(html);
    // one anchor and one snippet per result, emitted in the same order, so they pair by
    // index. a result without a snippet keeps an empty one rather than shifting the rest.
    let anchors = doc.select("a.result__a").nodes().to_vec();
    let snippets = doc.select("a.result__snippet").nodes().to_vec();
    let mut results = Vec::new();
    for (index, anchor) in anchors.iter().enumerate() {
        let Some(url) = anchor.attr("href").and_then(|href| target(&href)) else {
            continue;
        };
        let title = anchor.text().trim().to_owned();
        if title.is_empty() {
            continue;
        }
        let snippet = snippets
            .get(index)
            .map(|node| node.text().trim().to_owned())
            .unwrap_or_default();
        results.push(SearchResult {
            title,
            url,
            snippet,
        });
        if results.len() >= limit {
            break;
        }
    }
    results
}

/// the destination behind a duckduckgo result link.
///
/// the endpoint wraps every hit in a redirect of its own, so the real url is the `uddg`
/// parameter; a link that is already direct is used as it stands.
fn target(href: &str) -> Option<String> {
    let href = href.trim();
    if let Some(rest) = href.split("uddg=").nth(1) {
        let encoded = rest.split('&').next().unwrap_or_default();
        let decoded = percent_encoding::percent_decode_str(encoded)
            .decode_utf8()
            .ok()?;
        return Some(decoded.into_owned());
    }
    if href.starts_with("http://") || href.starts_with("https://") {
        return Some(href.to_owned());
    }
    // protocol-relative, as duckduckgo writes its own links.
    href.starts_with("//").then(|| format!("https:{href}"))
}

/// the readable part of a page, as markdown.
fn readable(html: &str, url: &str) -> String {
    let article = dom_smoothie::Readability::new(html, Some(url), None)
        .and_then(|mut readability| readability.parse())
        .ok();
    let (title, content) = match article {
        Some(article) => (article.title, article.content.to_string()),
        // nothing looked like an article: the whole page is better than nothing.
        None => (String::new(), html.to_owned()),
    };
    let markdown = htmd::convert(&content).unwrap_or(content);
    let markdown = markdown.trim();
    if title.trim().is_empty() {
        markdown.to_owned()
    } else {
        format!("# {}\n\n{markdown}", title.trim())
    }
}

/// keeps a body inside the cap without splitting a character.
fn cap(body: String) -> String {
    if body.len() <= MAX_BYTES {
        return body;
    }
    let mut end = MAX_BYTES;
    while !body.is_char_boundary(end) {
        end = end.saturating_sub(1);
    }
    let kept = body.get(..end).unwrap_or_default();
    format!("{kept}\n[truncated]")
}

/// reads a body up to the cap and stops.
///
/// the length of a response is the server's to choose, so buffering it whole and truncating
/// afterwards meant a page advertising a gigabyte was a gigabyte of memory before the cap was
/// ever consulted. reading is stopped past the cap and the mark is added to what was read.
async fn body_capped(response: wreq::Response) -> Result<String, ToolError> {
    use futures_util::StreamExt as _;

    let mut stream = response.bytes_stream();
    let mut raw: Vec<u8> = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| ToolError::Args(e.to_string()))?;
        raw.extend_from_slice(&chunk);
        // one chunk past the cap is what tells `cap` that the body was longer than the cap.
        if raw.len() > MAX_BYTES {
            break;
        }
    }
    Ok(cap(String::from_utf8_lossy(&raw).into_owned()))
}

fn looks_like_html(body: &str) -> bool {
    let head: String = body.chars().take(512).collect();
    let head = head.to_ascii_lowercase();
    head.contains("<html") || head.contains("<!doctype html")
}

/// how many results a search asks for, five when it does not say.
#[must_use]
pub fn limit_from(limit: Option<u64>) -> usize {
    limit.map_or(DEFAULT_RESULTS, |limit| {
        usize::try_from(limit).unwrap_or(DEFAULT_RESULTS)
    })
}

#[cfg(test)]
#[expect(clippy::expect_used, reason = "tests assert by panicking")]
mod tests {
    use super::*;

    const PAGE: &str = r#"
        <div class="result results_links web-result">
          <h2 class="result__title">
            <a class="result__a" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Frust-lang.org%2F&amp;rut=abc">Rust Programming Language</a>
          </h2>
          <a class="result__snippet" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Frust-lang.org%2F">A fast and reliable language.</a>
        </div>
        <div class="result results_links web-result">
          <h2 class="result__title">
            <a class="result__a" href="https://example.com/plain">Direct Link</a>
          </h2>
        </div>
    "#;

    #[test]
    fn results_pair_titles_with_their_real_targets() {
        let results = parse_results(PAGE, 10);
        assert_eq!(results.len(), 2, "{results:?}");
        let first = results.first().expect("a first result");
        assert_eq!(first.url, "https://rust-lang.org/");
        assert_eq!(first.title, "Rust Programming Language");
        assert_eq!(first.snippet, "A fast and reliable language.");
        // a link that is already direct is not decoded again.
        let second = results.get(1).expect("a second result");
        assert_eq!(second.url, "https://example.com/plain");
        assert_eq!(
            second.snippet, "",
            "a missing snippet does not shift the rest"
        );
    }

    #[test]
    fn the_limit_is_respected() {
        assert_eq!(parse_results(PAGE, 1).len(), 1);
    }

    #[test]
    fn a_challenge_page_has_no_results() {
        let challenge = "<html><body><form id=\"challenge-form\"></form></body></html>";
        assert_eq!(parse_results(challenge, 10), Vec::new());
    }

    #[test]
    fn only_http_urls_are_fetched() {
        assert!(check("https://example.com", LocalNetwork::Denied).is_ok());
        assert!(check("http://example.com", LocalNetwork::Denied).is_ok());
        assert!(check("ftp://example.com", LocalNetwork::Denied).is_err());
        assert!(check("file:///etc/passwd", LocalNetwork::Denied).is_err());
    }

    /// the tool speaks for a browser on the public web. a model that can reach 169.254.169.254
    /// or the daemon's own loopback can reach things the operator never exposed.
    #[test]
    fn a_private_or_local_host_is_refused() {
        for url in [
            "http://127.0.0.1:8080/rpc",
            "http://localhost/rpc",
            "http://[::1]:8080/",
            "http://169.254.169.254/latest/meta-data/",
            "http://10.0.0.5/",
            "http://192.168.1.1/admin",
            "http://172.16.0.1/",
            "http://100.64.0.1/",
            "http://0.0.0.0/",
            "http://[fd00::1]/",
            "http://thing.localhost/",
        ] {
            assert!(
                check(url, LocalNetwork::Denied).is_err(),
                "{url} must be refused"
            );
        }
        // and a public address is not.
        assert!(check("https://93.184.216.34/", LocalNetwork::Denied).is_ok());
        // a machine whose private network is the point may say so.
        assert!(check("http://127.0.0.1:8080/", LocalNetwork::Allowed).is_ok());
    }

    #[test]
    fn an_article_becomes_markdown_without_its_scripts() {
        let page = r"
            <html><head><title>Notes</title></head><body>
            <script>var ignored = 1;</script>
            <article><h1>Notes</h1><p>The prose that matters.</p></article>
            </body></html>
        ";
        let markdown = readable(page, "https://example.com/notes");
        assert!(markdown.contains("The prose that matters."), "{markdown}");
        assert!(!markdown.contains("ignored"), "{markdown}");
    }

    #[test]
    fn an_oversized_body_is_capped_on_a_character_boundary() {
        let body = "é".repeat(MAX_BYTES);
        let capped = cap(body);
        assert!(capped.ends_with("[truncated]"), "the cut is marked");
        assert!(capped.len() <= MAX_BYTES + 16);
    }

    #[tokio::test]
    #[ignore = "network"]
    async fn a_live_page_is_fetched_as_markdown() {
        let page = fetch("https://example.com").await.expect("fetch");
        assert!(page.contains("Example Domain"), "{page}");
    }

    #[tokio::test]
    #[ignore = "network"]
    async fn a_live_search_returns_hits() {
        let results = search("rust programming language", 3)
            .await
            .expect("search");
        assert!(results.contains("rust-lang.org"), "{results}");
    }
}
