//! Search family: `UnifiedWebSearch`, `NewsSearch`, `RSSReaderSimple`, `DuckDuckGoSearchComponent`, `ArXivComponent`,
//! Serper / Google CSE / SearchApi / SerpApi / Serping / Serply, SearXNG, Wikipedia, Wikidata, Wolfram|Alpha.
//!
//! Sources: request shapes, field names and response mapping follow the Langflow component (MIT) named by each row of spec 10
//! 1.6.4; where the vendor documentation was opened to confirm an endpoint, its URL is cited below. Anything not listed
//! as confirmed was NOT checked against the vendor's own documentation.
//!
//! Confirmed against vendor documentation: SearchApi <https://www.searchapi.io/docs/google> (`GET /api/v1/search`, key as
//! `api_key` or `Authorization: Bearer`), Wolfram|Alpha LLM API <https://products.wolframalpha.com/llm-api/documentation>
//! (`GET /api/v1/llm-api?input=`, `Authorization: Bearer <AppID>`). Not confirmed (taken from the Langflow component / the
//! LangChain wrapper it uses): Serper (`google.serper.dev`, `X-API-KEY`), Google Programmable Search `customsearch/v1`,
//! SerpApi `search.json`, Serping, Serply, SearXNG, MediaWiki `w/api.php`, Wikidata `wbsearchentities`, arXiv `api/query`,
//! DuckDuckGo `html.duckduckgo.com/html/`, Google News RSS.

use std::sync::OnceLock;
use std::time::Duration;

use async_trait::async_trait;
use nexura_core::http::{HttpRequest, Method};
use weftra_core::value::{Data, Table};
use weftra_core::{ComponentContext, ComponentError, ComponentRegistry, FlowValue, InputSpec, OutputDef};
use nexura_tools::{SearchProvider, SearchResult};
use regex::Regex;
use serde_json::{json, Map, Value};

use super::kit::*;
use super::xml;
use crate::options::BuiltinOptions;
use crate::util::*;

const UA: &str = "Mozilla/5.0 (compatible; weftra/1.0)";
const TRUNCATION_SUFFIX: &str = "... [truncated]";
const SHORT_TRUNCATION_SUFFIX: &str = "…";

/// `Data(text=text, data=extra)`: the text key is added to the data.
pub(crate) fn dat(text: &str, extra: Value) -> Data {
    let mut m = obj(extra);
    m.insert("text".into(), json!(text));
    Data::from_map(m)
}

/// A table whose rows are the data of `items`.
pub(crate) fn rows_of(items: Vec<Data>) -> FlowValue {
    FlowValue::Table(Table::from_rows(items.into_iter().map(|d| d.data).collect()))
}

fn error_data(msg: &str) -> Data {
    dat(msg, json!({"error": msg}))
}

// ---------------------------------------------------------------------------------------------
// DuckDuckGo HTML
// ---------------------------------------------------------------------------------------------

struct DdgHit {
    title: String,
    link: String,
    snippet: String,
}

fn re(cell: &'static OnceLock<Regex>, pat: &str) -> &'static Regex {
    cell.get_or_init(|| Regex::new(pat).expect("static regex"))
}

fn tag_attrs(tag: &str) -> Vec<(String, String)> {
    static R: OnceLock<Regex> = OnceLock::new();
    re(&R, r#"([A-Za-z_:][-A-Za-z0-9_:.]*)\s*=\s*"([^"]*)""#).captures_iter(tag).map(|c| (c[1].to_ascii_lowercase(), c[2].to_owned())).collect()
}

/// The first `<a>` of `block` whose class list has `class`: `(href, inner html)`.
fn anchor_with_class(block: &str, class: &str) -> Option<(String, String)> {
    static A: OnceLock<Regex> = OnceLock::new();
    for m in re(&A, r"(?s)<a\s[^>]*>").find_iter(block) {
        let attrs = tag_attrs(m.as_str());
        let has = attrs.iter().any(|(k, v)| k == "class" && v.split_whitespace().any(|t| t == class));
        if has {
            let rest = &block[m.end()..];
            let inner = rest.find("</a>").map(|e| &rest[..e]).unwrap_or(rest);
            let href = attrs.iter().find(|(k, _)| k == "href").map(|(_, v)| xml::unescape_html(v)).unwrap_or_default();
            return Some((href, inner.to_owned()));
        }
    }
    None
}

/// Resolve DuckDuckGo's redirect link (`uddg` parameter) to the target URL.
fn ddg_target(href: &str) -> String {
    let full = if let Some(r) = href.strip_prefix("//") {
        format!("https://{r}")
    } else if href.starts_with('/') {
        format!("https://duckduckgo.com{href}")
    } else {
        href.to_owned()
    };
    if let Ok(u) = url::Url::parse(&full) {
        if let Some((_, v)) = u.query_pairs().find(|(k, v)| k == "uddg" && !v.is_empty()) {
            return v.into_owned();
        }
    }
    href.to_owned()
}

fn parse_ddg(html: &str) -> Vec<DdgHit> {
    static D: OnceLock<Regex> = OnceLock::new();
    let starts: Vec<usize> = re(&D, r#"(?s)<div\s[^>]*class\s*=\s*"([^"]*)"[^>]*>"#).captures_iter(html).filter(|c| c[1].split_whitespace().any(|t| t == "result")).filter_map(|c| c.get(0).map(|m| m.start())).collect();
    let mut hits = Vec::new();
    for (i, s) in starts.iter().enumerate() {
        let end = starts.get(i + 1).copied().unwrap_or(html.len());
        let block = &html[*s..end];
        let Some((href, title)) = anchor_with_class(block, "result__a") else { continue };
        let snippet = anchor_with_class(block, "result__snippet").map(|(_, s)| xml::clean_html(&s)).unwrap_or_default();
        hits.push(DdgHit { title: xml::clean_html(&title), link: ddg_target(&href), snippet });
    }
    hits
}

enum Ddg {
    Hits(Vec<DdgHit>),
    NoResults,
}

async fn fetch_ddg(o: &BuiltinOptions, query: &str, timeout: u64) -> Result<Ddg, String> {
    let url = with_query("https://html.duckduckgo.com/html/", &[("q", Some(query.to_owned())), ("kl", Some("us-en".into()))]);
    let req = HttpRequest::get(url).header("User-Agent", UA).timeout(Some(Duration::from_secs(timeout.max(1))));
    let resp = net(o).send(req).await.map_err(|e| e.to_string())?;
    if !resp.is_success() {
        return Err(format!("HTTP {} from html.duckduckgo.com", resp.status));
    }
    let html_ct = resp.header("content-type").unwrap_or("").to_ascii_lowercase().contains("text/html");
    let body = resp.text().await.map_err(|e| e.to_string())?;
    if body.is_empty() || !html_ct {
        return Ok(Ddg::NoResults);
    }
    Ok(Ddg::Hits(parse_ddg(&body)))
}

/// DuckDuckGo (HTML endpoint) as a [`SearchProvider`].
pub(crate) struct DuckDuckGoProvider {
    opts: BuiltinOptions,
}

#[async_trait]
impl SearchProvider for DuckDuckGoProvider {
    fn name(&self) -> &str {
        "duckduckgo"
    }
    async fn search(&self, query: &str, max_results: usize) -> nexura_core::Result<Vec<SearchResult>> {
        match fetch_ddg(&self.opts, query, 10).await.map_err(nexura_core::NexuraError::Http)? {
            Ddg::NoResults => Ok(vec![]),
            Ddg::Hits(h) => Ok(h.into_iter().take(max_results).map(|h| SearchResult { title: h.title, url: h.link, snippet: h.snippet }).collect()),
        }
    }
}

/// A size limit input: `None` only when the user explicitly set zero; blank or negative gives the default.
fn limit(ctx: &ComponentContext, name: &str, default: i64) -> Result<Option<usize>, ComponentError> {
    let v = match int_opt(ctx, name) {
        Ok(Some(v)) if v >= 0 => v,
        _ => default,
    };
    Ok(if v == 0 { None } else { Some(v as usize) })
}

fn truncate_content(content: &str, limit: Option<usize>) -> String {
    let Some(limit) = limit else { return content.to_owned() };
    let n = content.chars().count();
    let (long, short) = (TRUNCATION_SUFFIX.chars().count(), SHORT_TRUNCATION_SUFFIX.chars().count());
    if n <= limit {
        content.to_owned()
    } else if limit < long {
        format!("{}{SHORT_TRUNCATION_SUFFIX}", clip(content, limit.saturating_sub(short)))
    } else if limit == long {
        TRUNCATION_SUFFIX.to_owned()
    } else {
        format!("{}{TRUNCATION_SUFFIX}", clip(content, limit - long))
    }
}

fn ensure_url(u: &str) -> String {
    if u.starts_with("http://") || u.starts_with("https://") {
        u.to_owned()
    } else {
        format!("https://{u}")
    }
}

/// Fetch a user-supplied page: the outbound policy applies, redirects are not followed.
async fn safe_get(o: &BuiltinOptions, ctx: &ComponentContext, raw: &str, timeout: u64) -> Result<(String, Vec<(String, String)>), String> {
    let u = check_user_url(o, &ensure_url(raw), "https").map_err(|e| format!("SSRF Protection: {e}"))?;
    let req = HttpRequest::get(u.to_string()).header("User-Agent", UA).timeout(Some(Duration::from_secs(timeout.max(1))));
    let resp = send(o, ctx, req, &[]).await.map_err(|e| e.to_string())?;
    if !resp.is_success() {
        return Err(format!("HTTP {}", resp.status));
    }
    let headers = resp.headers.clone();
    Ok((resp.text().await.map_err(|e| e.to_string())?, headers))
}

fn page_text(html: &str) -> String {
    nexura_tools::html_to_text(html).split_whitespace().collect::<Vec<_>>().join(" ")
}

fn err_row(title: &str, summary: &str) -> Value {
    json!({"title": title, "link": "", "published": "", "summary": summary})
}

// ---------------------------------------------------------------------------------------------
// Feeds
// ---------------------------------------------------------------------------------------------

fn feed_items(xml_text: &str) -> Result<Vec<xml::Node>, String> {
    let root = xml::parse(xml_text)?;
    let mut items = Vec::new();
    root.descendants("item", &mut items);
    Ok(items.into_iter().cloned().collect())
}

fn item_text(n: &xml::Node, k: &str) -> String {
    n.child(k).map(|c| c.text.clone()).unwrap_or_default()
}

fn news_url(query: &str, hl: &str, gl: &str, ceid: &str, topic: &str, location: &str) -> Option<String> {
    if !topic.is_empty() {
        Some(format!("https://news.google.com/rss/headlines/section/topic/{}?hl={hl}&gl={gl}&ceid={ceid}", enc(&topic.to_uppercase())))
    } else if !location.is_empty() {
        Some(format!("https://news.google.com/rss/headlines/section/geo/{}?hl={hl}&gl={gl}&ceid={ceid}", enc(location)))
    } else if !query.is_empty() {
        Some(format!("https://news.google.com/rss/search?q={}&hl={hl}&gl={gl}&ceid={ceid}", enc(query)))
    } else {
        None
    }
}

/// Google News RSS rows (`title, link, published, summary`).
async fn news_rows(o: &BuiltinOptions, ctx: &ComponentContext, url: &str, timeout: u64, max: Option<usize>, max_len: Option<usize>, trunc: bool) -> Vec<Value> {
    let req = HttpRequest::get(url).header("User-Agent", UA).timeout(Some(Duration::from_secs(timeout.max(1))));
    let body = match text_call(o, ctx, req, "Google News", &[]).await {
        Ok(b) => b,
        Err(e) => return vec![err_row("Error", &e.to_string())],
    };
    let items = match feed_items(&body) {
        Ok(i) => i,
        Err(e) => return vec![err_row("Error", &e)],
    };
    if items.is_empty() {
        return vec![err_row("No articles found", "")];
    }
    let t = |s: String| if trunc { truncate_content(&s, max_len) } else { s };
    items
        .iter()
        .take(max.unwrap_or(usize::MAX))
        .map(|i| json!({"title": t(xml::clean_html(&item_text(i, "title"))), "link": t(item_text(i, "link")), "published": t(item_text(i, "pubDate")), "summary": t(xml::clean_html(&item_text(i, "description")))}))
        .collect()
}

async fn rss_rows(o: &BuiltinOptions, ctx: &ComponentContext, url: &str, timeout: u64, max: Option<usize>, max_len: Option<usize>, trunc: bool) -> Vec<Value> {
    let body = match safe_get(o, ctx, url, timeout).await {
        Ok((b, _)) => b,
        Err(e) => return vec![err_row("Error", &e)],
    };
    if body.trim().is_empty() {
        return vec![err_row("Error", "Empty response received")];
    }
    let items = match feed_items(&body) {
        Ok(i) => i,
        Err(e) => return vec![err_row("Error", &format!("Invalid XML response: {e}"))],
    };
    let t = |s: String| if trunc { truncate_content(&s, max_len) } else { s };
    items.iter().take(max.unwrap_or(usize::MAX)).map(|i| json!({"title": t(item_text(i, "title")), "link": t(item_text(i, "link")), "published": t(item_text(i, "pubDate")), "summary": t(item_text(i, "description"))})).collect()
}

// ---------------------------------------------------------------------------------------------
// UnifiedWebSearch / NewsSearch / RSSReaderSimple / DuckDuckGo
// ---------------------------------------------------------------------------------------------

fn unified_template(_o: &BuiltinOptions) -> weftra_core::ComponentTemplate {
    tpl("UnifiedWebSearch", "Web Search", "data_source", "search", "Search the web, news, or RSS feeds.")
        .input(tab("search_mode", "Search Mode", &["Web", "News", "RSS"], "Web").real_time_refresh().tool_mode().info("Choose search mode: Web (DuckDuckGo), News (Google News), or RSS (Feed URL)"))
        .input(InputSpec::message_text("query", "Search Query").tool_mode().required().info("Keywords to search for"))
        .input(InputSpec::message_text("hl", "Language (hl)").with_input_types(&[]).advanced().info("Language code, e.g. en-US, fr, de. Default: en-US."))
        .input(InputSpec::message_text("gl", "Country (gl)").with_input_types(&[]).advanced().info("Country code, e.g. US, FR, DE. Default: US."))
        .input(InputSpec::message_text("ceid", "Country:Language (ceid)").with_input_types(&[]).value(json!("US:en")).advanced().info("e.g. US:en, FR:fr. Default: US:en."))
        .input(InputSpec::message_text("topic", "Topic").with_input_types(&[]).advanced().info("One of: WORLD, NATION, BUSINESS, TECHNOLOGY, ENTERTAINMENT, SCIENCE, SPORTS, HEALTH."))
        .input(InputSpec::message_text("location", "Location (Geo)").with_input_types(&[]).advanced().info("City, state, or country for location-based news. Leave blank for keyword search."))
        .input(InputSpec::int("timeout", "Timeout").value(json!(5)).advanced().info("Timeout for the request in seconds."))
        .input(InputSpec::int("max_results", "Max Results").value(json!(5)).advanced().info("Maximum number of results to return. Set to 0 to return every result."))
        .input(InputSpec::int("max_content_length", "Max Content Length").value(json!(2000)).advanced().info("Maximum number of characters kept from each scraped page or feed field. Set to 0 to disable truncation."))
        .output(OutputDef::new("results", "Results", FRAME).method("perform_search"))
}

handler!(unified_run, |o, c, _out| {
    let mode = opt(c, "search_mode")?.unwrap_or_else(|| "Web".into());
    let timeout = int_or(c, "timeout", 5)?.max(1) as u64;
    let max = limit(c, "max_results", 5)?;
    let max_len = limit(c, "max_content_length", 2000)?;
    let query = text_or(c, "query", "")?;
    let rows: Vec<Value> = match mode.as_str() {
        "News" => {
            let hl = opt(c, "hl")?.unwrap_or_else(|| "en-US".into());
            let gl = opt(c, "gl")?.unwrap_or_else(|| "US".into());
            let ceid = format!("{gl}:{}", hl.split('-').next().unwrap_or("en"));
            match news_url(&query, &hl, &gl, &ceid, &text_or(c, "topic", "")?, &text_or(c, "location", "")?) {
                Some(u) => news_rows(o, c, &u, timeout, max, max_len, true).await,
                None => vec![err_row("Error", "No search parameters provided")],
            }
        }
        "RSS" => {
            if query.trim().is_empty() {
                vec![err_row("Error", "No RSS URL provided")]
            } else {
                rss_rows(o, c, query.trim(), timeout, max, max_len, true).await
            }
        }
        _ => {
            let q: String = query.trim().chars().filter(|ch| !matches!(ch, '<' | '>' | '"' | '\'')).collect();
            if q.is_empty() {
                return Err(ComponentError::build("Empty search query"));
            }
            match fetch_ddg(o, &q, timeout).await {
                Err(e) => vec![json!({"title": "Error", "link": "", "snippet": e, "content": ""})],
                Ok(Ddg::NoResults) => vec![json!({"title": "Error", "link": "", "snippet": "No results found", "content": ""})],
                Ok(Ddg::Hits(hits)) => {
                    let mut rows = Vec::new();
                    for h in hits {
                        if max.is_some_and(|m| rows.len() >= m) {
                            break;
                        }
                        let (link, content) = match safe_get(o, c, &h.link, timeout).await {
                            Ok((body, _)) => (ensure_url(&h.link), page_text(&body)),
                            Err(e) if e.contains("SSRF Protection") => (h.link.clone(), format!("(Blocked by SSRF protection: {e})")),
                            Err(e) => (h.link.clone(), format!("(Failed to fetch: {e})")),
                        };
                        rows.push(json!({"title": h.title, "link": link, "snippet": h.snippet, "content": truncate_content(&content, max_len)}));
                    }
                    rows
                }
            }
        }
    };
    c.set_status(json!(format!("{} results", rows.len())));
    Ok(table_val(rows))
});

fn news_template() -> weftra_core::ComponentTemplate {
    tpl("NewsSearch", "News Search", "data_source", "newspaper", "Searches Google News via RSS. Returns clean article data.")
        .legacy()
        .input(InputSpec::message_text("query", "Search Query").tool_mode().required().info("Search keywords for news articles."))
        .input(InputSpec::message_text("hl", "Language (hl)").with_input_types(&[]).advanced().info("Language code, e.g. en-US, fr, de. Default: en-US."))
        .input(InputSpec::message_text("gl", "Country (gl)").with_input_types(&[]).advanced().info("Country code, e.g. US, FR, DE. Default: US."))
        .input(InputSpec::message_text("ceid", "Country:Language (ceid)").with_input_types(&[]).value(json!("US:en")).advanced().info("e.g. US:en, FR:fr. Default: US:en."))
        .input(InputSpec::message_text("topic", "Topic").with_input_types(&[]).advanced().info("One of: WORLD, NATION, BUSINESS, TECHNOLOGY, ENTERTAINMENT, SCIENCE, SPORTS, HEALTH."))
        .input(InputSpec::message_text("location", "Location (Geo)").with_input_types(&[]).advanced().info("City, state, or country for location-based news. Leave blank for keyword search."))
        .input(InputSpec::int("timeout", "Timeout").value(json!(5)).advanced().info("Timeout for the request in seconds."))
        .output(OutputDef::new("articles", "News Articles", FRAME).method("search_news"))
}

handler!(news_run, |o, c, _out| {
    let hl = opt(c, "hl")?.unwrap_or_else(|| "en-US".into());
    let gl = opt(c, "gl")?.unwrap_or_else(|| "US".into());
    let ceid = opt(c, "ceid")?.unwrap_or_else(|| format!("{gl}:{}", hl.split('-').next().unwrap_or("en")));
    let timeout = int_or(c, "timeout", 5)?.max(1) as u64;
    let rows = match news_url(&text_or(c, "query", "")?, &hl, &gl, &ceid, &text_or(c, "topic", "")?, &text_or(c, "location", "")?) {
        Some(u) => news_rows(o, c, &u, timeout, None, None, false).await,
        None => vec![err_row("Error", "No search query, topic, or location provided.")],
    };
    Ok(table_val(rows))
});

fn rss_template() -> weftra_core::ComponentTemplate {
    tpl("RSSReaderSimple", "RSS Reader", "data_source", "rss", "Fetches and parses an RSS feed.")
        .legacy()
        .input(InputSpec::message_text("rss_url", "RSS Feed URL").tool_mode().required().info("URL of the RSS feed to parse."))
        .input(InputSpec::int("timeout", "Timeout").value(json!(5)).advanced().info("Timeout for the RSS feed request."))
        .output(OutputDef::new("articles", "Articles", FRAME).method("read_rss"))
}

handler!(rss_run, |o, c, _out| {
    let url = need(c, "rss_url", "RSS Feed URL")?;
    let timeout = int_or(c, "timeout", 5)?.max(1) as u64;
    Ok(table_val(rss_rows(o, c, &url, timeout, None, None, false).await))
});

fn ddg_template() -> weftra_core::ComponentTemplate {
    tpl("DuckDuckGoSearchComponent", "DuckDuckGo Search", "duckduckgo", "DuckDuckGo", "Search the web using DuckDuckGo with customizable result limits")
        .input(InputSpec::message_text("input_value", "Search Query").required().tool_mode().info("The search query to execute with DuckDuckGo"))
        .input(InputSpec::int("max_results", "Max Results").value(json!(5)).advanced().info("Maximum number of search results to return"))
        .input(InputSpec::int("max_snippet_length", "Max Snippet Length").value(json!(100)).advanced().info("Maximum length of each result snippet"))
        .output(OutputDef::new("dataframe", "Table", FRAME).method("fetch_content_dataframe"))
}

handler!(ddg_run, |o, c, _out| {
    let q = need(c, "input_value", "Search Query")?;
    let max = int_or(c, "max_results", 5)?.max(0) as usize;
    let snip = int_or(c, "max_snippet_length", 100)?.max(0) as usize;
    let provider = DuckDuckGoProvider { opts: o.clone() };
    let items = match provider.search(&q, max).await {
        Ok(hits) => hits
            .into_iter()
            .map(|h| {
                let line = if h.snippet.is_empty() { h.title.clone() } else { format!("{}: {}", h.title, h.snippet) };
                let snippet = clip(&line, snip);
                dat(&snippet, json!({"content": line, "snippet": snippet}))
            })
            .collect(),
        Err(e) => vec![error_data(&e.to_string())],
    };
    Ok(rows_of(items))
});

// ---------------------------------------------------------------------------------------------
// arXiv
// ---------------------------------------------------------------------------------------------

fn arxiv_template() -> weftra_core::ComponentTemplate {
    tpl("ArXivComponent", "arXiv", "arxiv", "arXiv", "Search and retrieve papers from arXiv.org.")
        .input(InputSpec::message_text("search_query", "Search Query").tool_mode().info("The search query for arXiv papers (e.g., 'quantum computing')"))
        .input(dropdown("search_type", "Search Field", &["all", "title", "abstract", "author", "cat"], "all").info("The field to search in"))
        .input(InputSpec::int("max_results", "Max Results").value(json!(10)).info("Maximum number of results to return"))
        .output(OutputDef::new("dataframe", "Table", FRAME).method("search_papers_dataframe"))
}

fn arxiv_papers(xml_text: &str) -> Result<Vec<Value>, String> {
    let root = xml::parse(xml_text)?;
    if root.name != "feed" {
        return Err("the response is not an Atom feed".into());
    }
    let link = |e: &xml::Node, rel: &str| e.all("link").find(|l| l.attr("rel") == Some(rel)).and_then(|l| l.attr("href")).map(str::to_owned);
    Ok(root
        .all("entry")
        .map(|e| {
            json!({
                "id": e.child_text("id"),
                "title": e.child_text("title"),
                "summary": e.child_text("summary"),
                "published": e.child_text("published"),
                "updated": e.child_text("updated"),
                "authors": e.all("author").filter_map(|a| a.child_text("name")).collect::<Vec<_>>(),
                "arxiv_url": link(e, "alternate"),
                "pdf_url": link(e, "related"),
                "comment": e.child_text("comment"),
                "journal_ref": e.child_text("journal_ref"),
                "primary_category": e.child("primary_category").and_then(|c| c.attr("term")),
                "categories": e.all("category").filter_map(|c| c.attr("term")).collect::<Vec<_>>(),
            })
        })
        .collect())
}

handler!(arxiv_run, |o, c, _out| {
    let query = text_or(c, "search_query", "")?;
    let kind = text_or(c, "search_type", "all")?;
    let max = int_or(c, "max_results", 10)?;
    let search_query = match kind.as_str() {
        "all" => query,
        other => format!("{}:{query}", match other { "title" => "ti", "abstract" => "abs", "author" => "au", "cat" => "cat", _ => "" }),
    };
    let url = format!("http://export.arxiv.org/api/query?search_query={}&max_results={}", quote(&search_query, "/"), quote(&max.to_string(), "/"));
    let rows = match text_call(o, c, HttpRequest::get(url).timeout(Some(Duration::from_secs(30))), "arXiv", &[]).await.map_err(|e| e.to_string()).and_then(|t| arxiv_papers(&t)) {
        Ok(p) => p,
        Err(e) => vec![json!({"error": format!("Request error: {e}")})],
    };
    Ok(table_val(rows))
});

// ---------------------------------------------------------------------------------------------
// Serper / Google CSE
// ---------------------------------------------------------------------------------------------

async fn serper(o: &BuiltinOptions, c: &ComponentContext, key: &str, kind: &str, query: &str, k: i64, extra: &[(String, Value)]) -> Result<Value, ComponentError> {
    let mut body = Map::new();
    body.insert("q".into(), json!(query));
    body.insert("gl".into(), json!("us"));
    body.insert("hl".into(), json!("en"));
    body.insert("num".into(), json!(k));
    for (n, v) in extra {
        body.insert(n.clone(), v.clone());
    }
    let req = json_req(Method::Post, format!("https://google.serper.dev/{kind}"), &Value::Object(body)).header("X-API-KEY", key);
    json_call(o, c, req, "Serper", &[key]).await
}

fn serper_template() -> weftra_core::ComponentTemplate {
    tpl("GoogleSerperAPICore", "Google Serper API", "google", "Serper", "Call the Serper.dev Google Search API.")
        .input(InputSpec::secret("serper_api_key", "Serper API Key").required())
        .input(InputSpec::multiline("input_value", "Input").tool_mode())
        .input(InputSpec::int("k", "Number of results").value(json!(4)).required())
        .output(OutputDef::new("results", "Results", FRAME).method("search_serper"))
}

handler!(serper_run, |o, c, _out| {
    let key = need_secret(c, "serper_api_key", "Serper API Key")?;
    let q = text_or(c, "input_value", "")?;
    let rows = match serper(o, c, &key, "search", &q, int_or(c, "k", 4)?, &[]).await {
        Ok(v) => v.get("organic").and_then(Value::as_array).map(|a| a.iter().map(|r| json!({"title": field(r, "title"), "link": field(r, "link"), "snippet": field(r, "snippet")})).collect()).unwrap_or_default(),
        Err(ComponentError::Cancelled) => return Err(ComponentError::Cancelled),
        Err(e) => vec![json!({"error": format!("Error occurred while searching: {e}")})],
    };
    Ok(table_val(rows))
});

fn serper_legacy_template() -> weftra_core::ComponentTemplate {
    legacy_tool_outputs(
        tpl("GoogleSerperAPI", "Google Serper API [DEPRECATED]", "tools", "Google", "Call the Serper.dev Google Search API.")
            .legacy()
            .input(InputSpec::secret("serper_api_key", "Serper API Key").required())
            .input(InputSpec::multiline("query", "Query"))
            .input(InputSpec::int("k", "Number of results").value(json!(4)).required())
            .input(dropdown("query_type", "Query Type", &["news", "search"], "search"))
            .input(InputSpec::dict("query_params", "Query Params").list().value(json!({"gl": "us", "hl": "en"}))),
    )
}

handler!(serper_legacy_run, |o, c, out| {
    if out == "api_build_tool" {
        return Ok(FlowValue::Tools(vec![legacy_tool(o, c, serper_legacy_run, "api_run_model", "google_search", "Search Google for recent results.", str_schema(&[("query", "The search query")]), &[("query", "query")])]));
    }
    let key = need_secret(c, "serper_api_key", "Serper API Key")?;
    let kind = text_or(c, "query_type", "search")?;
    let extra = pairs_input(c, "query_params");
    let v = serper(o, c, &key, &kind, &text_or(c, "query", "")?, int_or(c, "k", 4)?, &extra).await?;
    let list = v.get(if kind == "news" { "news" } else { "organic" }).and_then(Value::as_array).cloned().unwrap_or_default();
    Ok(data_list(
        list.into_iter()
            .map(|r| {
                let mut m = obj(r);
                let snippet = m.remove("snippet").unwrap_or(json!(""));
                m.insert("text".into(), snippet);
                Data::from_map(m)
            })
            .collect(),
    ))
});

async fn google_cse(o: &BuiltinOptions, c: &ComponentContext, key: &str, cx: &str, q: &str, k: i64) -> Result<Vec<Value>, ComponentError> {
    let url = with_query("https://www.googleapis.com/customsearch/v1", &[("key", Some(key.to_owned())), ("cx", Some(cx.to_owned())), ("q", Some(q.to_owned())), ("num", Some(k.clamp(1, 10).to_string()))]);
    let v = json_call(o, c, HttpRequest::get(url), "Google Custom Search", &[key, cx]).await?;
    let items = v.get("items").and_then(Value::as_array).cloned().unwrap_or_default();
    if items.is_empty() {
        return Ok(vec![json!({"Result": "No good Google Search Result was found"})]);
    }
    Ok(items
        .iter()
        .map(|r| {
            let mut m = Map::new();
            m.insert("title".into(), json!(field(r, "title")));
            m.insert("link".into(), json!(field(r, "link")));
            if let Some(s) = r.get("snippet") {
                m.insert("snippet".into(), s.clone());
            }
            Value::Object(m)
        })
        .collect())
}

fn google_core_template() -> weftra_core::ComponentTemplate {
    tpl("GoogleSearchAPICore", "Google Search API", "google", "Google", "Deprecated. Call Google's Custom Search JSON API and return results as a DataFrame. Google closed this API to new customers. Use Serper, SearchApi, or SerpApi instead.")
        .legacy()
        .input(InputSpec::secret("google_api_key", "Google API Key").required())
        .input(InputSpec::secret("google_cse_id", "Google CSE ID").required().info("The ID of your Programmable Search Engine."))
        .input(InputSpec::multiline("input_value", "Input").tool_mode())
        .input(InputSpec::int("k", "Number of results").value(json!(4)).required())
        .output(OutputDef::new("results", "Results", FRAME).method("search_google"))
}

handler!(google_core_run, |o, c, _out| {
    let Some(key) = secret_opt(c, "google_api_key") else { return Ok(table_val(vec![json!({"error": "Invalid Google API Key"})])) };
    let Some(cx) = secret_opt(c, "google_cse_id") else { return Ok(table_val(vec![json!({"error": "Invalid Google CSE ID"})])) };
    match google_cse(o, c, &key, &cx, &text_or(c, "input_value", "")?, int_or(c, "k", 4)?).await {
        Ok(rows) => Ok(table_val(rows)),
        Err(ComponentError::Cancelled) => Err(ComponentError::Cancelled),
        Err(e) => Ok(table_val(vec![json!({"error": format!("Error occurred while searching: {e}")})])),
    }
});

fn google_legacy_template() -> weftra_core::ComponentTemplate {
    legacy_tool_outputs(
        tpl("GoogleSearchAPI", "Google Search API [DEPRECATED]", "tools", "Google", "Call Google Search API.")
            .legacy()
            .input(InputSpec::secret("google_api_key", "Google API Key").required())
            .input(InputSpec::secret("google_cse_id", "Google CSE ID").required())
            .input(InputSpec::multiline("input_value", "Input"))
            .input(InputSpec::int("k", "Number of results").value(json!(4)).required()),
    )
}

handler!(google_legacy_run, |o, c, out| {
    if out == "api_build_tool" {
        return Ok(FlowValue::Tools(vec![legacy_tool(o, c, google_legacy_run, "api_run_model", "google_search", "Search Google for recent results.", str_schema(&[("query", "The search query")]), &[("query", "input_value")])]));
    }
    let key = need_secret(c, "google_api_key", "Google API Key")?;
    let cx = need_secret(c, "google_cse_id", "Google CSE ID")?;
    let rows = google_cse(o, c, &key, &cx, &text_or(c, "input_value", "")?, int_or(c, "k", 4)?).await?;
    Ok(data_list(rows.into_iter().map(|r| dat(&field(&r, "snippet"), r)).collect()))
});

// ---------------------------------------------------------------------------------------------
// SearchApi / SerpApi (component + legacy tool variants)
// ---------------------------------------------------------------------------------------------

async fn searchapi(o: &BuiltinOptions, c: &ComponentContext, engine: &str, key: &str, q: &str, extra: &[(String, Value)]) -> Result<Value, ComponentError> {
    let mut params: Vec<(&str, Option<String>)> = vec![("engine", Some(engine.to_owned())), ("q", Some(q.to_owned()))];
    for (k, v) in extra {
        params.push((k.as_str(), Some(jstr(v))));
    }
    let req = HttpRequest::get(with_query("https://www.searchapi.io/api/v1/search", &params)).bearer(key);
    json_call(o, c, req, "SearchApi", &[key]).await
}

async fn serpapi(o: &BuiltinOptions, c: &ComponentContext, key: &str, q: &str, extra: &[(String, Value)]) -> Result<Value, ComponentError> {
    let defaults: Vec<(String, Value)> = vec![("engine".into(), json!("google")), ("google_domain".into(), json!("google.com")), ("gl".into(), json!("us")), ("hl".into(), json!("en"))];
    let mut params: Vec<(&str, Option<String>)> = vec![("q", Some(q.to_owned()))];
    for (k, v) in if extra.is_empty() { &defaults } else { extra } {
        params.push((k.as_str(), Some(jstr(v))));
    }
    params.push(("api_key", Some(key.to_owned())));
    json_call(o, c, HttpRequest::get(with_query("https://serpapi.com/search.json", &params)), "SerpApi", &[key]).await
}

fn organic_data(v: &Value, max: usize, len: usize) -> Vec<Data> {
    v.get("organic_results")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .take(max)
                .map(|r| dat(&field(r, "snippet"), json!({"title": clip(&field(r, "title"), len), "link": field(r, "link"), "snippet": clip(&field(r, "snippet"), len)})))
                .collect()
        })
        .unwrap_or_default()
}

fn searchapi_template() -> weftra_core::ComponentTemplate {
    tpl("SearchComponent", "SearchApi", "searchapi", "SearchAPI", "Calls the SearchApi API with result limiting. Supports Google, Bing and DuckDuckGo.")
        .input(dropdown("engine", "Engine", &["google", "bing", "duckduckgo"], "google"))
        .input(InputSpec::secret("api_key", "SearchAPI API Key").required())
        .input(InputSpec::multiline("input_value", "Input").tool_mode())
        .input(InputSpec::dict("search_params", "Search parameters").advanced().list())
        .input(InputSpec::int("max_results", "Max Results").value(json!(5)).advanced())
        .input(InputSpec::int("max_snippet_length", "Max Snippet Length").value(json!(100)).advanced())
        .output(OutputDef::new("dataframe", "Table", FRAME).method("fetch_content_dataframe"))
}

handler!(searchapi_run, |o, c, _out| {
    let key = need_secret(c, "api_key", "SearchAPI API Key")?;
    let v = searchapi(o, c, &text_or(c, "engine", "google")?, &key, &text_or(c, "input_value", "")?, &pairs_input(c, "search_params")).await?;
    Ok(rows_of(organic_data(&v, int_or(c, "max_results", 5)?.max(0) as usize, int_or(c, "max_snippet_length", 100)?.max(0) as usize)))
});

fn searchapi_legacy_template() -> weftra_core::ComponentTemplate {
    legacy_tool_outputs(
        tpl("SearchAPI", "Search API", "tools", "SearchAPI", "Call the searchapi.io API with result limiting")
            .legacy()
            .input(InputSpec::message_text("engine", "Engine").value(json!("google")))
            .input(InputSpec::secret("api_key", "SearchAPI API Key").required())
            .input(InputSpec::multiline("input_value", "Input"))
            .input(InputSpec::dict("search_params", "Search parameters").advanced().list())
            .input(InputSpec::int("max_results", "Max Results").value(json!(5)).advanced())
            .input(InputSpec::int("max_snippet_length", "Max Snippet Length").value(json!(100)).advanced()),
    )
}

handler!(searchapi_legacy_run, |o, c, out| {
    if out == "api_build_tool" {
        return Ok(FlowValue::Tools(vec![legacy_tool(o, c, searchapi_legacy_run, "api_run_model", "search_api", "Search for recent results using searchapi.io with result limiting", str_schema(&[("query", "The search query")]), &[("query", "input_value")])]));
    }
    let key = need_secret(c, "api_key", "SearchAPI API Key")?;
    let v = searchapi(o, c, &text_or(c, "engine", "google")?, &key, &text_or(c, "input_value", "")?, &pairs_input(c, "search_params")).await?;
    Ok(data_list(organic_data(&v, int_or(c, "max_results", 5)?.max(0) as usize, int_or(c, "max_snippet_length", 100)?.max(0) as usize)))
});

fn serp_template() -> weftra_core::ComponentTemplate {
    tpl("Serp", "Serp Search API", "serpapi", "SerpSearch", "Call Serp Search API with result limiting")
        .input(InputSpec::secret("serpapi_api_key", "SerpAPI API Key").required())
        .input(InputSpec::multiline("input_value", "Input").tool_mode())
        .input(InputSpec::dict("search_params", "Parameters").advanced().list())
        .input(InputSpec::int("max_results", "Max Results").value(json!(5)).advanced())
        .input(InputSpec::int("max_snippet_length", "Max Snippet Length").value(json!(100)).advanced())
        .output(OutputDef::new("data", "JSON", DATA).method("fetch_content"))
        .output(OutputDef::new("text", "Text", MSG).method("fetch_content_text"))
}

handler!(serp_run, |o, c, out| {
    let key = need_secret(c, "serpapi_api_key", "SerpAPI API Key")?;
    let v = serpapi(o, c, &key, &text_or(c, "input_value", "")?, &pairs_input(c, "search_params"))
        .await
        .map_err(|e| ComponentError::build(format!("Error in SerpAPI search: {e}")))?;
    let items = organic_data(&v, int_or(c, "max_results", 5)?.max(0) as usize, int_or(c, "max_snippet_length", 100)?.max(0) as usize);
    if out == "text" {
        return Ok(message_value(items.iter().map(|d| format!("{}\n", d.get_text())).collect::<String>()));
    }
    Ok(data_list(items))
});

fn serp_legacy_template() -> weftra_core::ComponentTemplate {
    legacy_tool_outputs(
        tpl("SerpAPI", "Serp Search API", "tools", "SerpSearch", "Call Serp Search API with result limiting")
            .legacy()
            .input(InputSpec::secret("serpapi_api_key", "SerpAPI API Key").required())
            .input(InputSpec::multiline("input_value", "Input"))
            .input(InputSpec::dict("search_params", "Parameters").advanced().list())
            .input(InputSpec::int("max_results", "Max Results").value(json!(5)).advanced())
            .input(InputSpec::int("max_snippet_length", "Max Snippet Length").value(json!(100)).advanced()),
    )
}

handler!(serp_legacy_run, |o, c, out| {
    if out == "api_build_tool" {
        return Ok(FlowValue::Tools(vec![legacy_tool(o, c, serp_legacy_run, "api_run_model", "serp_search_api", "Search for recent results using SerpAPI with result limiting", str_schema(&[("query", "The search query")]), &[("query", "input_value")])]));
    }
    let key = need_secret(c, "serpapi_api_key", "SerpAPI API Key")?;
    match serpapi(o, c, &key, &text_or(c, "input_value", "")?, &pairs_input(c, "search_params")).await {
        Ok(v) => Ok(data_list(organic_data(&v, int_or(c, "max_results", 5)?.max(0) as usize, int_or(c, "max_snippet_length", 100)?.max(0) as usize))),
        Err(ComponentError::Cancelled) => Err(ComponentError::Cancelled),
        Err(e) => Ok(data_list(vec![dat(&e.to_string(), json!({"error": e.to_string()}))])),
    }
});

// ---------------------------------------------------------------------------------------------
// Serping / Serply
// ---------------------------------------------------------------------------------------------

fn serping_template() -> weftra_core::ComponentTemplate {
    tpl("SerpingApiSearchComponent", "Serping API Search", "serpingapi", "search", "Search Google organic results with the Serping API.")
        .input(InputSpec::message_text("input_value", "Search Query").required().tool_mode().info("The search query to execute with the Serping API."))
        .input(InputSpec::secret("serpingapi_api_key", "Serping API Key").required().info("Your Serping API key. Get one at https://serpingapi.com."))
        .input(InputSpec::message_text("gl", "Country").advanced().info("Country code for the results, for example 'us', 'de' or 'jp'."))
        .input(InputSpec::message_text("hl", "Language").advanced().info("Interface language, for example 'en' or 'es'."))
        .input(InputSpec::message_text("location", "Location").advanced().info("Locality for the search, for example 'Seattle, Washington, United States'."))
        .input(InputSpec::int("max_results", "Max Results").value(json!(10)).advanced().info("Maximum number of organic results to return (1-100)."))
        .input(InputSpec::int("page", "Page").value(json!(1)).advanced().info("Result page to fetch, starting at 1."))
        .output(OutputDef::new("dataframe", "Table", FRAME).method("serpingapi_search"))
}

handler!(serping_run, |o, c, _out| {
    let key = need_secret(c, "serpingapi_api_key", "Serping API key")?;
    let mut body = Map::new();
    body.insert("q".into(), json!(text_or(c, "input_value", "")?));
    body.insert("num".into(), json!(int_or(c, "max_results", 10)?.clamp(1, 100)));
    for f in ["gl", "hl", "location"] {
        if let Some(v) = opt(c, f)? {
            body.insert(f.into(), json!(v));
        }
    }
    let page = int_or(c, "page", 1)?;
    if page > 1 {
        body.insert("page".into(), json!(page));
    }
    let req = json_req(Method::Post, "https://api.serpingapi.com/v1/search", &Value::Object(body)).header("X-API-Key", key.clone()).header("Accept", "application/json").header("User-Agent", "weftra-serpingapi");
    let items = match json_call(o, c, req, "Serping API", &[&key]).await {
        Ok(v) => v
            .get("organic")
            .and_then(Value::as_array)
            .map(|a| a.iter().map(|r| dat(&field(r, "snippet"), json!({"title": field(r, "title"), "link": field(r, "link"), "snippet": field(r, "snippet"), "position": r.get("position").cloned().unwrap_or(Value::Null)}))).collect())
            .unwrap_or_default(),
        Err(ComponentError::Cancelled) => return Err(ComponentError::Cancelled),
        Err(e) => vec![error_data(&e.to_string())],
    };
    Ok(rows_of(items))
});

fn serply_template() -> weftra_core::ComponentTemplate {
    tpl("SerplySearchComponent", "Serply Search", "serply", "search", "Search Google organic results with the Serply API.")
        .input(InputSpec::message_text("input_value", "Search Query").required().tool_mode().info("The search query to execute with Serply."))
        .input(InputSpec::secret("serply_api_key", "Serply API Key").required().info("Your Serply API key. Get one at https://serply.io."))
        .input(InputSpec::int("max_results", "Max Results").value(json!(10)).advanced().info("Maximum number of organic results to return (1-100)."))
        .output(OutputDef::new("dataframe", "Table", FRAME).method("serply_search"))
}

handler!(serply_run, |o, c, _out| {
    let key = need_secret(c, "serply_api_key", "Serply API key")?;
    let num = int_or(c, "max_results", 10)?.clamp(1, 100);
    let url = format!("https://api.serply.io/v1/search/?q={}&num={num}", enc(&text_or(c, "input_value", "")?));
    let req = HttpRequest::get(url).header("X-Api-Key", key.clone()).header("Accept", "application/json").header("User-Agent", "weftra-serply");
    let items = match json_call(o, c, req, "Serply API", &[&key]).await {
        Ok(v) => v
            .get("results")
            .and_then(Value::as_array)
            .map(|a| a.iter().map(|r| dat(&field(r, "description"), json!({"title": field(r, "title"), "link": field(r, "link"), "description": field(r, "description"), "position": r.get("position").cloned().unwrap_or(Value::Null)}))).collect())
            .unwrap_or_default(),
        Err(ComponentError::Cancelled) => return Err(ComponentError::Cancelled),
        Err(e) => vec![error_data(&e.to_string())],
    };
    Ok(rows_of(items))
});

// ---------------------------------------------------------------------------------------------
// SearXNG
// ---------------------------------------------------------------------------------------------

fn searxng_template() -> weftra_core::ComponentTemplate {
    tpl("SearXNGTool", "SearXNG Search", "tools", "SearXNG", "A component that searches for tools using SearXNG.")
        .input(InputSpec::message_text("url", "URL").value(json!("http://localhost")).required().real_time_refresh())
        .input(InputSpec::int("max_results", "Max Results").value(json!(10)).required())
        .input(multiselect("categories", "Categories", &[]).value(json!([])))
        .input(InputSpec::dropdown("language", "Language", &[]))
        .output(OutputDef::new("result_tool", "Tool", TOOL).method("build_tool"))
}

handler!(searxng_run, |o, c, _out| {
    let base = need(c, "url", "URL")?;
    // fail early on a blocked destination, before the agent calls the tool
    check_user_url(o, &base, "http")?;
    let max = int_or(c, "max_results", 10)?.max(0) as usize;
    let language = text_or(c, "language", "")?;
    let cats: Vec<String> = match c.input("categories") {
        Some(FlowValue::List(l)) => l.iter().filter_map(|v| v.to_text().ok()).collect(),
        Some(FlowValue::Json(Value::Array(a))) => a.iter().map(jstr).collect(),
        Some(FlowValue::Text(s)) if !s.is_empty() => vec![s.clone()],
        _ => vec![],
    };
    let desc = format!("A tool that searches for tools using SearXNG.\nThe available categories are: {}", cats.join(", "));
    let opts = o.clone();
    let spec = nexura_core::ToolSpec::new(
        "searxng_search_tool",
        desc,
        json!({"type": "object", "properties": {"query": {"type": "string", "description": "The query to search for."}, "categories": {"type": "array", "items": {"type": "string"}, "description": "The categories to search in.", "default": []}}, "required": ["query"]}),
    );
    let tool = nexura_core::FnTool::new(spec, move |args, _tc| {
        let (opts, base, language, cats) = (opts.clone(), base.clone(), language.clone(), cats.clone());
        async move {
            let q = args.get("query").and_then(Value::as_str).unwrap_or("").to_owned();
            let mut all = cats.clone();
            for x in args.get("categories").and_then(Value::as_array).map(|a| a.iter().map(jstr).collect::<Vec<_>>()).unwrap_or_default() {
                if !all.contains(&x) {
                    all.push(x);
                }
            }
            if all.is_empty() {
                return Ok(nexura_core::ToolOutput::error("No categories provided."));
            }
            let res = async {
                let u = check_user_url(&opts, &base, "http")?;
                let url = with_query(&format!("{}/", u.as_str().trim_end_matches('/')), &[("q", Some(q)), ("categories", Some(all.join(","))), ("language", Some(language)), ("format", Some("json".into()))]);
                let tc = ComponentContext::standalone("searxng", Default::default());
                let r = json_call(&opts, &tc, HttpRequest::get(url).timeout(Some(Duration::from_secs(10))), "SearXNG", &[]).await?;
                Ok::<_, ComponentError>(r.get("results").and_then(Value::as_array).map(|a| a.iter().take(max).cloned().collect::<Vec<_>>()).unwrap_or_default())
            }
            .await;
            Ok(match res {
                Ok(list) => nexura_core::ToolOutput::json(Value::Array(list)),
                Err(e) => nexura_core::ToolOutput::text(format!("Failed to search: {e}")),
            })
        }
    });
    Ok(FlowValue::Tools(vec![std::sync::Arc::new(tool)]))
});

// ---------------------------------------------------------------------------------------------
// Wikipedia / Wikidata / Wolfram|Alpha
// ---------------------------------------------------------------------------------------------

fn wiki_lang(lang: &str) -> Result<String, ComponentError> {
    let l = lang.trim();
    if l.is_empty() || l.len() > 12 || !l.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
        return Err(ComponentError::build(format!("Invalid Wikipedia language '{l}'")));
    }
    Ok(l.to_ascii_lowercase())
}

/// Search Wikipedia and load the top pages as documents (`Data`: page content as `text`, metadata beside it).
async fn wikipedia_docs(o: &BuiltinOptions, c: &ComponentContext, lang: &str, query: &str, k: i64, max_chars: usize, all_meta: bool) -> Result<Vec<Data>, ComponentError> {
    let host = format!("https://{}.wikipedia.org/w/api.php", wiki_lang(lang)?);
    let search_url = with_query(&host, &[("action", Some("query".into())), ("list", Some("search".into())), ("srsearch", Some(query.to_owned())), ("srlimit", Some(k.max(1).to_string())), ("format", Some("json".into()))]);
    let found = json_call(o, c, HttpRequest::get(search_url).header("User-Agent", UA), "Wikipedia", &[]).await?;
    let titles: Vec<String> = found.pointer("/query/search").and_then(Value::as_array).map(|a| a.iter().map(|r| field(r, "title")).collect()).unwrap_or_default();
    let mut docs = Vec::new();
    for title in titles {
        let mut params = vec![("action", Some("query".to_owned())), ("prop", Some("extracts|info|categories|links|extlinks|revisions".into())), ("explaintext", Some("1".into())), ("inprop", Some("url".into())), ("redirects", Some("1".into())), ("titles", Some(title.clone())), ("format", Some("json".into()))];
        if !all_meta {
            params[1].1 = Some("extracts|info".into());
        }
        let page = json_call(o, c, HttpRequest::get(with_query(&host, &params)).header("User-Agent", UA), "Wikipedia", &[]).await?;
        let Some(p) = page.pointer("/query/pages").and_then(Value::as_object).and_then(|m| m.values().next()).cloned() else { continue };
        let content = field(&p, "extract");
        let summary = content.split("\n\n").next().unwrap_or("").to_owned();
        let mut meta = Map::new();
        meta.insert("title".into(), json!(field(&p, "title")));
        meta.insert("summary".into(), json!(summary));
        meta.insert("source".into(), json!(field(&p, "fullurl")));
        if all_meta {
            meta.insert("page_url".into(), json!(field(&p, "fullurl")));
            meta.insert("categories".into(), json!(p.get("categories").and_then(Value::as_array).map(|a| a.iter().map(|x| field(x, "title")).collect::<Vec<_>>()).unwrap_or_default()));
            meta.insert("related_titles".into(), json!(p.get("links").and_then(Value::as_array).map(|a| a.iter().map(|x| field(x, "title")).collect::<Vec<_>>()).unwrap_or_default()));
            meta.insert("references".into(), json!(p.get("extlinks").and_then(Value::as_array).map(|a| a.iter().map(|x| field(x, "*")).collect::<Vec<_>>()).unwrap_or_default()));
            meta.insert("parent_id".into(), p.pointer("/revisions/0/parentid").cloned().unwrap_or(Value::Null));
            meta.insert("revision_id".into(), p.pointer("/revisions/0/revid").cloned().unwrap_or(Value::Null));
        }
        meta.insert("text".into(), json!(clip(&content, max_chars)));
        docs.push(Data::from_map(meta));
    }
    Ok(docs)
}

fn wikipedia_inputs(t: weftra_core::ComponentTemplate, tool_mode: bool) -> weftra_core::ComponentTemplate {
    let mut input = InputSpec::multiline("input_value", "Input");
    if tool_mode {
        input = input.tool_mode();
    }
    t.input(input)
        .input(InputSpec::message_text("lang", "Language").value(json!("en")))
        .input(InputSpec::int("k", "Number of results").value(json!(4)).required())
        .input(InputSpec::bool("load_all_available_meta", "Load all available meta").value(json!(false)).advanced())
        .input(InputSpec::int("doc_content_chars_max", "Document content characters max").value(json!(4000)).advanced())
}

fn wikipedia_template() -> weftra_core::ComponentTemplate {
    wikipedia_inputs(tpl("WikipediaComponent", "Wikipedia", "wikipedia", "Wikipedia", "Call Wikipedia API."), true).output(OutputDef::new("dataframe", "Table", FRAME).method("fetch_content_dataframe"))
}

async fn wikipedia_from_inputs(o: &BuiltinOptions, c: &ComponentContext) -> Result<Vec<Data>, ComponentError> {
    wikipedia_docs(o, c, &text_or(c, "lang", "en")?, &text_or(c, "input_value", "")?, int_or(c, "k", 4)?, int_or(c, "doc_content_chars_max", 4000)?.max(0) as usize, bool_or(c, "load_all_available_meta", false)?).await
}

handler!(wikipedia_run, |o, c, _out| { Ok(rows_of(wikipedia_from_inputs(o, c).await?)) });

fn wikipedia_legacy_template() -> weftra_core::ComponentTemplate {
    legacy_tool_outputs(wikipedia_inputs(tpl("WikipediaAPI", "Wikipedia API", "tools", "Wikipedia", "Call Wikipedia API.").legacy(), false))
}

handler!(wikipedia_legacy_run, |o, c, out| {
    if out == "api_build_tool" {
        return Ok(FlowValue::Tools(vec![legacy_tool(o, c, wikipedia_legacy_run, "api_run_model", "wikipedia", "A wrapper around Wikipedia. Useful for when you need to answer general questions about people, places, companies, facts, historical events, or other subjects. Input should be a search query.", str_schema(&[("query", "query to look up on wikipedia")]), &[("query", "input_value")])]));
    }
    Ok(data_list(wikipedia_from_inputs(o, c).await?))
});

async fn wikidata_search(o: &BuiltinOptions, c: &ComponentContext, q: &str) -> Result<Vec<Value>, ComponentError> {
    let url = with_query("https://www.wikidata.org/w/api.php", &[("action", Some("wbsearchentities".into())), ("format", Some("json".into())), ("search", Some(q.to_owned())), ("language", Some("en".into()))]);
    let v = json_call(o, c, HttpRequest::get(url).header("User-Agent", UA), "Wikidata", &[]).await?;
    Ok(v.get("search").and_then(Value::as_array).cloned().unwrap_or_default())
}

fn wikidata_template() -> weftra_core::ComponentTemplate {
    tpl("WikidataComponent", "Wikidata", "wikipedia", "Wikipedia", "Performs a search using the Wikidata API.")
        .input(InputSpec::multiline("query", "Query").required().tool_mode().info("The text query for similarity search on Wikidata."))
        .output(OutputDef::new("dataframe", "Table", FRAME).method("fetch_content_dataframe"))
}

handler!(wikidata_run, |o, c, _out| {
    let results = wikidata_search(o, c, &need(c, "query", "Query")?).await.map_err(|e| ComponentError::build(format!("HTTP Error in Wikidata Search API: {e}")))?;
    if results.is_empty() {
        return Ok(rows_of(vec![Data::from_map(obj(json!({"error": "No search results found for the given query."})))]));
    }
    Ok(rows_of(
        results
            .iter()
            .map(|r| dat(&format!("{}: {}", field(r, "label"), field(r, "description")), json!({"label": field(r, "label"), "id": r.get("id").cloned().unwrap_or(Value::Null), "url": r.get("url").cloned().unwrap_or(Value::Null), "description": field(r, "description"), "concepturi": r.get("concepturi").cloned().unwrap_or(Value::Null)})))
            .collect(),
    ))
});

fn wikidata_legacy_template() -> weftra_core::ComponentTemplate {
    legacy_tool_outputs(tpl("WikidataAPI", "Wikidata API", "tools", "Wikipedia", "Performs a search using the Wikidata API.").legacy().input(InputSpec::multiline("query", "Query").required().info("The text query for similarity search on Wikidata.")))
}

handler!(wikidata_legacy_run, |o, c, out| {
    if out == "api_build_tool" {
        return Ok(FlowValue::Tools(vec![legacy_tool(o, c, wikidata_legacy_run, "api_run_model", "wikidata_search_api", "Perform similarity search on Wikidata API", str_schema(&[("query", "The search query for Wikidata")]), &[])]));
    }
    let results = wikidata_search(o, c, &need(c, "query", "Query")?).await?;
    if results.is_empty() {
        return Err(ComponentError::build("Error in Wikidata Search API: No search results found for the given query."));
    }
    Ok(data_list(results.into_iter().map(|r| dat(&field(&r, "label"), json!({"metadata": r}))).collect()))
});

fn wolfram_template() -> weftra_core::ComponentTemplate {
    tpl("WolframAlphaAPI", "WolframAlpha API", "wolframalpha", "WolframAlphaAPI", "Enables queries to WolframAlpha for computational data, facts, and calculations across various topics, delivering structured responses.")
        .input(InputSpec::multiline("input_value", "Input Query").info("Example query: 'What is the population of France?'"))
        .input(InputSpec::secret("app_id", "WolframAlpha App ID").required())
        .output(OutputDef::new("dataframe", "Table", FRAME).method("fetch_content_dataframe"))
}

handler!(wolfram_run, |o, c, _out| {
    let app_id = need_secret(c, "app_id", "WolframAlpha App ID")?;
    let url = with_query("https://www.wolframalpha.com/api/v1/llm-api", &[("input", Some(text_or(c, "input_value", "")?))]);
    let text = text_call(o, c, HttpRequest::get(url).bearer(&app_id), "Wolfram|Alpha", &[&app_id]).await?;
    Ok(rows_of(vec![Data::from_text(text)]))
});

/// Register the search family.
pub(crate) fn register(r: &mut ComponentRegistry, o: &BuiltinOptions) {
    r.register(Def::new(o, unified_template(o), unified_run))
        .register(Def::new(o, news_template(), news_run))
        .register(Def::new(o, rss_template(), rss_run))
        .register(Def::new(o, ddg_template(), ddg_run))
        .register(Def::new(o, arxiv_template(), arxiv_run))
        .register(Def::new(o, serper_template(), serper_run))
        .register(Def::new(o, serper_legacy_template(), serper_legacy_run))
        .register(Def::new(o, google_core_template(), google_core_run))
        .register(Def::new(o, google_legacy_template(), google_legacy_run))
        .register(Def::new(o, searchapi_template(), searchapi_run))
        .register(Def::new(o, searchapi_legacy_template(), searchapi_legacy_run))
        .register(Def::new(o, serp_template(), serp_run))
        .register(Def::new(o, serp_legacy_template(), serp_legacy_run))
        .register(Def::new(o, serping_template(), serping_run))
        .register(Def::new(o, serply_template(), serply_run))
        .register(Def::new(o, searxng_template(), searxng_run))
        .register(Def::new(o, wikipedia_template(), wikipedia_run))
        .register(Def::new(o, wikipedia_legacy_template(), wikipedia_legacy_run))
        .register(Def::new(o, wikidata_template(), wikidata_run))
        .register(Def::new(o, wikidata_legacy_template(), wikidata_legacy_run))
        .register(Def::new(o, wolfram_template(), wolfram_run));
}
