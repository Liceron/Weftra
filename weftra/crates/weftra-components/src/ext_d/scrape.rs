//! Web data APIs: Tavily, Exa, Firecrawl, AgentQL, Apify, Spider, Glean, Confluence, Figranium.
//!
//! Sources: request shapes, field names and response mapping follow the Langflow component (MIT) named by each row of spec 10
//! 1.6.4; where the vendor documentation was opened to confirm an endpoint, its URL is cited below. Anything not listed
//! as confirmed was NOT checked against the vendor's own documentation.
//!
//! Confirmed against vendor documentation: Tavily `POST /search` with `Authorization: Bearer`
//! <https://docs.tavily.com/documentation/api-reference/endpoint/search>; Exa `POST /search`, `x-api-key`
//! <https://docs.exa.ai/reference/search>; Firecrawl v2 `/scrape`, `/crawl`, `/crawl/{id}`, `/map`, `/search`
//! <https://docs.firecrawl.dev/api-reference/endpoint/scrape>; Apify `POST /v2/acts/{id}/run-sync-get-dataset-items`
//! <https://docs.apify.com/api/v2/act-run-sync-get-dataset-items-post> (Bearer token is the documented Apify convention, not
//! shown on that page); Spider request side <https://spider.cloud/docs/api>. Not confirmed: Tavily `/extract` and the `days` field,
//! Exa `/contents`, Spider's response shape, AgentQL, Glean, Confluence Cloud `rest/api/content`, Figranium (from the Langflow code).

use std::time::Duration;

use nexura_core::http::{HttpRequest, Method};
use weftra_core::value::Data;
use weftra_core::{ComponentContext, ComponentError, ComponentRegistry, ComponentTemplate, FlowValue, InputSpec, OutputDef};
use serde_json::{json, Map, Value};

use super::kit::*;
use super::search::{dat, rows_of};
use super::xml::clean_html;
use crate::options::BuiltinOptions;
use crate::util::*;

fn error_row(msg: &str) -> Vec<Data> {
    vec![dat(msg, json!({"error": msg}))]
}

// ---------------------------------------------------------------------------------------------
// Tavily
// ---------------------------------------------------------------------------------------------

fn tavily_search_template() -> ComponentTemplate {
    tpl("TavilySearchComponent", "Tavily Search API", "tavily", "TavilyIcon", "**Tavily Search** is a search engine optimized for LLMs and RAG, aimed at efficient, quick, and persistent search results.")
        .input(InputSpec::secret("api_key", "Tavily API Key").required().info("Your Tavily API Key."))
        .input(InputSpec::message_text("query", "Search Query").tool_mode().info("The search query you want to execute with Tavily."))
        .input(dropdown("search_depth", "Search Depth", &["basic", "advanced"], "advanced").advanced().info("The depth of the search."))
        .input(InputSpec::int("chunks_per_source", "Chunks Per Source").value(json!(3)).advanced().info("The number of content chunks to retrieve from each source (1-3). Only works with advanced search."))
        .input(dropdown("topic", "Search Topic", &["general", "news"], "general").advanced().info("The category of the search."))
        .input(InputSpec::int("days", "Days").value(json!(7)).advanced().info("Number of days back from current date to include. Only available with news topic."))
        .input(InputSpec::int("max_results", "Max Results").value(json!(5)).advanced().info("The maximum number of search results to return."))
        .input(InputSpec::bool("include_answer", "Include Answer").value(json!(true)).advanced().info("Include a short answer to original query."))
        .input(InputSpec::dropdown("time_range", "Time Range", &["day", "week", "month", "year"]).advanced().info("The time range back from the current date to filter results."))
        .input(InputSpec::bool("include_images", "Include Images").value(json!(true)).advanced().info("Include a list of query-related images in the response."))
        .input(InputSpec::message_text("include_domains", "Include Domains").advanced().info("Comma-separated list of domains to include in the search results."))
        .input(InputSpec::message_text("exclude_domains", "Exclude Domains").advanced().info("Comma-separated list of domains to exclude from the search results."))
        .input(InputSpec::bool("include_raw_content", "Include Raw Content").value(json!(false)).advanced().info("Include the cleaned and parsed HTML content of each search result."))
        .output(OutputDef::new("dataframe", "Table", FRAME).method("fetch_content_dataframe"))
}

handler!(tavily_search_run, |o, c, _out| {
    let key = need_secret(c, "api_key", "Tavily API Key")?;
    let depth = text_or(c, "search_depth", "advanced")?;
    let topic = text_or(c, "topic", "general")?;
    let (answer, images, raw) = (bool_or(c, "include_answer", true)?, bool_or(c, "include_images", true)?, bool_or(c, "include_raw_content", false)?);
    let mut body = Map::new();
    body.insert("query".into(), json!(text_or(c, "query", "")?));
    body.insert("search_depth".into(), json!(depth));
    body.insert("topic".into(), json!(topic));
    body.insert("max_results".into(), json!(int_or(c, "max_results", 5)?));
    body.insert("include_images".into(), json!(images));
    body.insert("include_answer".into(), json!(answer));
    body.insert("include_raw_content".into(), json!(raw));
    let (inc, exc) = (csv(c, "include_domains")?, csv(c, "exclude_domains")?);
    if !inc.is_empty() {
        body.insert("include_domains".into(), json!(inc));
    }
    if !exc.is_empty() {
        body.insert("exclude_domains".into(), json!(exc));
    }
    if depth == "advanced" {
        if let Some(n) = int_opt(c, "chunks_per_source")?.filter(|n| *n != 0) {
            body.insert("chunks_per_source".into(), json!(n));
        }
    }
    if topic == "news" {
        if let Some(d) = int_opt(c, "days")?.filter(|n| *n != 0) {
            body.insert("days".into(), json!(d));
        }
    }
    if let Some(t) = opt(c, "time_range")? {
        body.insert("time_range".into(), json!(t));
    }
    let req = json_req(Method::Post, "https://api.tavily.com/search", &Value::Object(body)).bearer(&key).header("Accept", "application/json").timeout(Some(Duration::from_secs(90)));
    let v = match json_call(o, c, req, "Tavily", &[&key]).await {
        Ok(v) => v,
        Err(ComponentError::Cancelled) => return Err(ComponentError::Cancelled),
        Err(e) => return Ok(rows_of(error_row(&format!("HTTP error occurred: {e}")))),
    };
    let mut rows = Vec::new();
    if answer {
        if let Some(a) = v.get("answer").and_then(Value::as_str).filter(|a| !a.is_empty()) {
            rows.push(Data::from_text(a));
        }
    }
    for r in v.get("results").and_then(Value::as_array).cloned().unwrap_or_default() {
        let content = field(&r, "content");
        let mut m = json!({"title": r.get("title").cloned().unwrap_or(Value::Null), "url": r.get("url").cloned().unwrap_or(Value::Null), "content": content, "score": r.get("score").cloned().unwrap_or(Value::Null)});
        if raw {
            m["raw_content"] = r.get("raw_content").cloned().unwrap_or(Value::Null);
        }
        rows.push(dat(&content, m));
    }
    if images {
        if let Some(imgs) = v.get("images").filter(|i| i.as_array().is_some_and(|a| !a.is_empty())) {
            rows.push(dat("Images found", json!({"images": imgs})));
        }
    }
    Ok(rows_of(rows))
});

fn tavily_extract_template() -> ComponentTemplate {
    tpl("TavilyExtractComponent", "Tavily Extract API", "tavily", "TavilyIcon", "**Tavily Extract** extract raw content from URLs.")
        .input(InputSpec::secret("api_key", "Tavily API Key").required().info("Your Tavily API Key."))
        .input(InputSpec::message_text("urls", "URLs").required().info("Comma-separated list of URLs to extract content from."))
        .input(dropdown("extract_depth", "Extract Depth", &["basic", "advanced"], "basic").advanced().info("The depth of the extraction process."))
        .input(InputSpec::bool("include_images", "Include Images").value(json!(false)).advanced().info("Include a list of images extracted from the URLs."))
        .output(OutputDef::new("dataframe", "Table", DATA).method("fetch_content"))
}

handler!(tavily_extract_run, |o, c, _out| {
    let key = need_secret(c, "api_key", "Tavily API Key")?;
    let urls = csv(c, "urls")?;
    if urls.is_empty() {
        return Ok(data_list(error_row("No valid URLs provided")));
    }
    let body = json!({"urls": urls, "extract_depth": text_or(c, "extract_depth", "basic")?, "include_images": bool_or(c, "include_images", false)?});
    let req = json_req(Method::Post, "https://api.tavily.com/extract", &body).bearer(&key).header("Accept", "application/json");
    let v = match json_call(o, c, req, "Tavily", &[&key]).await {
        Ok(v) => v,
        Err(ComponentError::Cancelled) => return Err(ComponentError::Cancelled),
        Err(e) => return Ok(data_list(error_row(&format!("HTTP error occurred: {e}")))),
    };
    let mut out = Vec::new();
    for r in v.get("results").and_then(Value::as_array).cloned().unwrap_or_default() {
        let raw = field(&r, "raw_content");
        out.push(dat(&raw, json!({"url": r.get("url").cloned().unwrap_or(Value::Null), "raw_content": raw, "images": r.get("images").cloned().unwrap_or(json!([]))})));
    }
    if let Some(f) = v.get("failed_results").filter(|f| f.as_array().is_some_and(|a| !a.is_empty())) {
        out.push(dat("Failed extractions", json!({"failed_results": f})));
    }
    Ok(data_list(out))
});

// ---------------------------------------------------------------------------------------------
// Exa
// ---------------------------------------------------------------------------------------------

fn exa_template() -> ComponentTemplate {
    tpl("ExaSearch", "Exa Search", "exa", "ExaSearch", "Exa search and contents tools for agents and MCP clients.")
        .input(InputSpec::secret("exa_api_key", "Exa API Key").info("Get one at https://dashboard.exa.ai/api-keys"))
        .input(InputSpec::secret("metaphor_api_key", "Metaphor API Key (legacy)").advanced().hidden().info("Deprecated. Use Exa API Key instead."))
        .input(dropdown("search_type", "Search type", &["auto", "fast", "instant", "deep"], "auto").info("Latency vs. depth tradeoff. `auto` is recommended for most use cases."))
        .input(InputSpec::int("search_num_results", "Number of results").value(json!(10)))
        .input(InputSpec::bool("include_highlights", "Include highlights").value(json!(true)).advanced().info("Token-efficient extracts of the most relevant text per result. Recommended default."))
        .input(InputSpec::int("highlights_max_characters", "Highlights max characters").value(json!(0)).advanced().info("Optional cap on the length of each highlight, in characters. 0 leaves it at Exa's default."))
        .input(InputSpec::bool("include_text", "Include full text").value(json!(false)).advanced().info("Return full page text. Off by default; prefer highlights for token efficiency."))
        .input(dropdown("category", "Category", &["", "company", "people", "research paper", "news", "personal site", "financial report"], "").advanced().info("Restrict to a specific Exa data category. Leave empty for general web search."))
        .input(InputSpec::int("max_age_hours", "Max age (hours)").value(json!(0)).advanced().info("Max age of cached content (in hours) before refetching. 0 = always refetch. -1 = never refetch (use cache only)."))
        .input(InputSpec::message_text("include_domains", "Include domains").value(json!("")).advanced().info("Comma-separated allowlist of domains."))
        .input(InputSpec::message_text("exclude_domains", "Exclude domains").value(json!("")).advanced().info("Comma-separated denylist of domains."))
        .input(InputSpec::message_text("start_published_date", "Start published date").value(json!("")).advanced().info("ISO date (YYYY-MM-DD). Only return results published on or after this date."))
        .input(InputSpec::message_text("end_published_date", "End published date").value(json!("")).advanced().info("ISO date (YYYY-MM-DD). Only return results published on or before this date."))
        .output(OutputDef::new("tools", "Tools", TOOL).method("build_toolkit"))
}

handler!(exa_run, |o, c, _out| {
    let key = secret_opt(c, "exa_api_key").or_else(|| secret_opt(c, "metaphor_api_key")).ok_or_else(|| ComponentError::build("Exa API key is required. Set the Exa API Key input."))?;
    let highlights = if !bool_or(c, "include_highlights", true)? {
        None
    } else if int_or(c, "highlights_max_characters", 0)? > 0 {
        Some(json!({"maxCharacters": int_or(c, "highlights_max_characters", 0)?}))
    } else {
        Some(json!(true))
    };
    let text = bool_or(c, "include_text", false)?;
    let max_age = int_or(c, "max_age_hours", 0)?;
    let mut contents = Map::new();
    if let Some(h) = &highlights {
        contents.insert("highlights".into(), h.clone());
    }
    if text {
        contents.insert("text".into(), json!(true));
    }
    if max_age != 0 {
        contents.insert("maxAgeHours".into(), json!(max_age));
    }
    let mut base = Map::new();
    base.insert("type".into(), json!(text_or(c, "search_type", "auto")?));
    base.insert("numResults".into(), json!(int_or(c, "search_num_results", 10)?));
    if !contents.is_empty() {
        base.insert("contents".into(), Value::Object(contents.clone()));
    }
    if let Some(cat) = opt(c, "category")? {
        base.insert("category".into(), json!(cat));
    }
    for (inp, k) in [("include_domains", "includeDomains"), ("exclude_domains", "excludeDomains")] {
        let l = csv(c, inp)?;
        if !l.is_empty() {
            base.insert(k.into(), json!(l));
        }
    }
    for (inp, k) in [("start_published_date", "startPublishedDate"), ("end_published_date", "endPublishedDate")] {
        if let Some(d) = opt(c, inp)? {
            base.insert(k.into(), json!(d));
        }
    }
    let content_opts = contents;
    let (o1, o2, k1, k2) = (o.clone(), o.clone(), key.clone(), key.clone());
    let search = nexura_core::FnTool::new(
        nexura_core::ToolSpec::new("search", "Search the web with Exa.", json!({"type": "object", "properties": {"query": {"type": "string"}}, "required": ["query"]})),
        move |args, _tc| {
            let (o, key, base) = (o1.clone(), k1.clone(), base.clone());
            async move {
                let mut body = base;
                body.insert("query".into(), args.get("query").cloned().unwrap_or(json!("")));
                let req = json_req(Method::Post, "https://api.exa.ai/search", &Value::Object(body)).header("x-api-key", key.clone()).header("x-exa-integration", "langflow-integration");
                let tc = ComponentContext::standalone("exa", Default::default());
                Ok(match json_call(&o, &tc, req, "Exa", &[&key]).await {
                    Ok(v) => nexura_core::ToolOutput::json(v),
                    Err(e) => nexura_core::ToolOutput::error(e.to_string()),
                })
            }
        },
    );
    let contents_tool = nexura_core::FnTool::new(
        nexura_core::ToolSpec::new("get_contents", "Fetch the contents of Exa result ids.", json!({"type": "object", "properties": {"ids": {"type": "array", "items": {"type": "string"}}}, "required": ["ids"]})),
        move |args, _tc| {
            let (o, key, opts) = (o2.clone(), k2.clone(), content_opts.clone());
            async move {
                let mut body = opts;
                body.insert("ids".into(), args.get("ids").cloned().unwrap_or(json!([])));
                let req = json_req(Method::Post, "https://api.exa.ai/contents", &Value::Object(body)).header("x-api-key", key.clone()).header("x-exa-integration", "langflow-integration");
                let tc = ComponentContext::standalone("exa", Default::default());
                Ok(match json_call(&o, &tc, req, "Exa", &[&key]).await {
                    Ok(v) => nexura_core::ToolOutput::json(v),
                    Err(e) => nexura_core::ToolOutput::error(e.to_string()),
                })
            }
        },
    );
    Ok(FlowValue::Tools(vec![std::sync::Arc::new(search), std::sync::Arc::new(contents_tool)]))
});

// ---------------------------------------------------------------------------------------------
// Firecrawl (v2)
// ---------------------------------------------------------------------------------------------

const FC: &str = "https://api.firecrawl.dev/v2";

async fn fc_call(o: &BuiltinOptions, c: &ComponentContext, key: &str, method: Method, path: &str, body: Option<Value>) -> Result<Value, ComponentError> {
    let mut req = HttpRequest::new(method, format!("{FC}{path}")).bearer(key).timeout(Some(Duration::from_secs(120)));
    if let Some(b) = body {
        req = req.json(&b);
    }
    json_call(o, c, req, "Firecrawl", &[key]).await
}

fn fc_key(c: &ComponentContext) -> Result<String, ComponentError> {
    need_secret(c, "api_key", "Firecrawl API Key")
}

fn fc_template(name: &str, display: &str, desc: &str, method: &str, third: Vec<InputSpec>) -> ComponentTemplate {
    let mut t = tpl(name, display, "firecrawl", "FirecrawlCrawlApi", desc).input(InputSpec::secret("api_key", "Firecrawl API Key").required().info("The API key to use Firecrawl API."));
    for i in third {
        t = t.input(i);
    }
    t.output(OutputDef::new("data", "JSON", DATA).method(method))
}

fn data_input(name: &str, display: &str, info: &str) -> InputSpec {
    InputSpec::data(name, display).info(info)
}

fn scrape_template() -> ComponentTemplate {
    fc_template(
        "FirecrawlScrapeApi",
        "Firecrawl Scrape API",
        "Scrapes a URL and returns the results.",
        "scrape",
        vec![
            InputSpec::multiline("url", "URL").required().tool_mode().info("The URL to scrape."),
            InputSpec::int("timeout", "Timeout").info("Timeout in milliseconds for the request."),
            data_input("scrapeOptions", "Scrape Options", "The page options to send with the request."),
            data_input("extractorOptions", "Extractor Options", "The extractor options to send with the request."),
        ],
    )
}

handler!(scrape_run, |o, c, _out| {
    let key = fc_key(c)?;
    let mut body = obj(json_input(c, "scrapeOptions")?.unwrap_or(json!({})));
    body.entry("formats").or_insert(json!(["markdown"]));
    body.entry("onlyMainContent").or_insert(json!(true));
    if let Some(t) = int_opt(c, "timeout")?.filter(|t| *t != 0) {
        body.entry("timeout").or_insert(json!(t));
    }
    if let Some(Value::Object(ex)) = json_input(c, "extractorOptions")?.filter(|v| v.as_object().is_some_and(|m| !m.is_empty())) {
        let mut j = Map::new();
        j.insert("type".into(), json!("json"));
        j.extend(ex);
        if let Some(Value::Array(f)) = body.get_mut("formats") {
            f.push(Value::Object(j));
        }
    }
    body.insert("url".into(), json!(need(c, "url", "URL")?));
    let v = fc_call(o, c, &key, Method::Post, "/scrape", Some(Value::Object(body))).await?;
    Ok(data_val(v.get("data").cloned().unwrap_or(v)))
});

fn map_template() -> ComponentTemplate {
    fc_template(
        "FirecrawlMapApi",
        "Firecrawl Map API",
        "Maps a URL and returns the results.",
        "map",
        vec![
            InputSpec::multiline("urls", "URLs").required().tool_mode().info("List of URLs to create maps from (separated by commas or new lines)."),
            InputSpec::bool("ignore_sitemap", "Ignore Sitemap").info("When true, the sitemap.xml file will be ignored during crawling."),
            InputSpec::bool("sitemap_only", "Sitemap Only").info("When true, only links found in the sitemap will be returned."),
            InputSpec::bool("include_subdomains", "Include Subdomains").info("When true, subdomains of the provided URL will also be scanned."),
        ],
    )
}

handler!(map_run, |o, c, _out| {
    let key = fc_key(c)?;
    let raw = need(c, "urls", "URLs").map_err(|_| ComponentError::build("URLs are required"))?;
    let urls: Vec<String> = raw.replace('\n', ",").split(',').map(|s| s.trim().to_owned()).filter(|s| !s.is_empty()).collect();
    if urls.is_empty() {
        return Err(ComponentError::build("No valid URLs provided"));
    }
    let mut links = Vec::new();
    for u in urls {
        let mut body = json!({"url": u, "includeSubdomains": bool_or(c, "include_subdomains", false)?});
        if bool_or(c, "sitemap_only", false)? {
            body["sitemap"] = json!("only");
        } else if bool_or(c, "ignore_sitemap", false)? {
            body["sitemap"] = json!("skip");
        }
        let v = fc_call(o, c, &key, Method::Post, "/map", Some(body)).await?;
        links.extend(v.get("links").and_then(Value::as_array).cloned().unwrap_or_default());
    }
    Ok(data_val(json!({"success": true, "links": links})))
});

fn fc_search_template() -> ComponentTemplate {
    fc_template(
        "FirecrawlSearchApi",
        "Firecrawl Search API",
        "Searches the web and returns the results.",
        "search",
        vec![
            InputSpec::multiline("query", "Query").required().tool_mode().info("The search query to run."),
            InputSpec::int("limit", "Limit").value(json!(5)).info("Maximum number of results to return."),
            InputSpec::str("location", "Location").advanced().info("Location to bias the search results (e.g. a country or region)."),
        ],
    )
}

handler!(fc_search_run, |o, c, _out| {
    let key = fc_key(c)?;
    let q = need(c, "query", "Query")?;
    let mut body = json!({"query": q});
    if let Some(l) = int_opt(c, "limit")?.filter(|l| *l != 0) {
        body["limit"] = json!(l);
    }
    if let Some(l) = opt(c, "location")? {
        body["location"] = json!(l);
    }
    let v = fc_call(o, c, &key, Method::Post, "/search", Some(body)).await?;
    Ok(data_val(v.get("data").cloned().unwrap_or(v)))
});

fn crawl_template() -> ComponentTemplate {
    fc_template(
        "FirecrawlCrawlApi",
        "Firecrawl Crawl API",
        "Crawls a URL and returns the results.",
        "crawl",
        vec![
            InputSpec::multiline("url", "URL").required().tool_mode().info("The URL to scrape."),
            InputSpec::int("timeout", "Timeout").info("Timeout in milliseconds for the request."),
            InputSpec::str("idempotency_key", "Idempotency Key").info("Optional idempotency key to ensure unique requests."),
            data_input("crawlerOptions", "Crawler Options", "The crawler options to send with the request."),
            data_input("scrapeOptions", "Scrape Options", "The page options to send with the request."),
        ],
    )
}

handler!(crawl_run, |o, c, _out| {
    let key = fc_key(c)?;
    let mut params = obj(json_input(c, "crawlerOptions")?.unwrap_or(json!({})));
    let mut scrape = obj(json_input(c, "scrapeOptions")?.unwrap_or(json!({})));
    params.entry("maxDepth").or_insert(json!(2));
    params.entry("limit").or_insert(json!(10000));
    params.entry("allowExternalLinks").or_insert(json!(false));
    params.entry("allowBackwardLinks").or_insert(json!(false));
    params.entry("ignoreQueryParameters").or_insert(json!(false));
    scrape.entry("onlyMainContent").or_insert(json!(true));
    if let Some(v) = params.remove("maxDepth") {
        params.insert("maxDiscoveryDepth".into(), v);
    }
    if let Some(v) = params.remove("allowBackwardLinks") {
        params.insert("crawlEntireDomain".into(), v);
    }
    if params.remove("ignoreSitemap").is_some_and(|v| v == json!(true)) {
        params.insert("sitemap".into(), json!("skip"));
    }
    params.insert("scrapeOptions".into(), Value::Object(scrape));
    params.insert("url".into(), json!(need(c, "url", "URL")?));
    let started = fc_call(o, c, &key, Method::Post, "/crawl", Some(Value::Object(params))).await?;
    let id = started.get("id").and_then(Value::as_str).ok_or_else(|| ComponentError::build("Firecrawl did not return a crawl id"))?.to_owned();
    let deadline_polls = int_opt(c, "timeout")?.filter(|t| *t > 0).map(|ms| (ms / 2000).max(1) as usize);
    let (mut pages, mut polls) = (Vec::<Value>::new(), 0usize);
    let mut last = json!({});
    loop {
        let mut v = fc_call(o, c, &key, Method::Get, &format!("/crawl/{}", enc(&id)), None).await?;
        let status = field(&v, "status");
        if status == "completed" || status == "failed" || status == "cancelled" {
            // gather every page of the finished job (`next` links carry the remaining 10 MB chunks)
            pages.extend(v.get("data").and_then(Value::as_array).cloned().unwrap_or_default());
            let mut next = v.get("next").and_then(Value::as_str).map(str::to_owned);
            while let Some(n) = next.take() {
                let u = url::Url::parse(&n).map_err(|_| ComponentError::build("Firecrawl returned an invalid next link"))?;
                if u.host_str() != Some("api.firecrawl.dev") {
                    return Err(ComponentError::build("Firecrawl returned a next link on another host"));
                }
                let more = json_call(o, c, HttpRequest::get(n).bearer(&key), "Firecrawl", &[&key]).await?;
                pages.extend(more.get("data").and_then(Value::as_array).cloned().unwrap_or_default());
                next = more.get("next").and_then(Value::as_str).map(str::to_owned);
            }
            v["data"] = Value::Array(std::mem::take(&mut pages));
            v.as_object_mut().map(|m| m.remove("next"));
            last = v;
            break;
        }
        polls += 1;
        if deadline_polls.is_some_and(|d| polls >= d) {
            return Err(ComponentError::build("Firecrawl crawl did not finish within the timeout"));
        }
        pause(c, Duration::from_secs(2)).await?;
    }
    if field(&last, "status") == "failed" {
        return Err(ComponentError::build("Firecrawl crawl failed"));
    }
    Ok(data_val(json!({"results": last})))
});

// ---------------------------------------------------------------------------------------------
// AgentQL
// ---------------------------------------------------------------------------------------------

fn agentql_template() -> ComponentTemplate {
    tpl("AgentQL", "Extract Web Data", "agentql", "AgentQL", "Extracts structured data from a web page using an AgentQL query or a Natural Language description.")
        .input(InputSpec::secret("api_key", "AgentQL API Key").required().info("Your AgentQL API key from dev.agentql.com"))
        .input(InputSpec::message_text("url", "URL").required().tool_mode().info("The URL of the public web page you want to extract data from."))
        .input(InputSpec::multiline("query", "AgentQL Query").tool_mode().info("The AgentQL query to execute. Learn more at https://docs.agentql.com/agentql-query or use a prompt."))
        .input(InputSpec::multiline("prompt", "Prompt").tool_mode().info("A Natural Language description of the data to extract from the page. Alternative to AgentQL query."))
        .input(InputSpec::bool("is_stealth_mode_enabled", "Enable Stealth Mode (Beta)").value(json!(false)).advanced().info("Enable experimental anti-bot evasion strategies. May not work for all websites at all times."))
        .input(InputSpec::int("timeout", "Timeout").value(json!(900)).advanced().info("Seconds to wait for a request."))
        .input(dropdown("mode", "Request Mode", &["fast", "standard"], "fast").advanced().info("'standard' uses deep data analysis, while 'fast' trades some depth of analysis for speed."))
        .input(InputSpec::int("wait_for", "Wait For").value(json!(0)).advanced().info("Seconds to wait for the page to load before extracting data."))
        .input(InputSpec::bool("is_scroll_to_bottom_enabled", "Enable scroll to bottom").value(json!(false)).advanced().info("Scroll to bottom of the page before extracting data."))
        .input(InputSpec::bool("is_screenshot_enabled", "Enable screenshot").value(json!(false)).advanced().info("Take a screenshot before extracting data. Returned in 'metadata' as a Base64 string."))
        .output(OutputDef::new("data", "JSON", DATA).method("build_output"))
}

handler!(agentql_run, |o, c, _out| {
    let key = need_secret(c, "api_key", "AgentQL API Key")?;
    let (query, prompt) = (opt(c, "query")?, opt(c, "prompt")?);
    match (&query, &prompt) {
        (None, None) => return Err(ComponentError::build("Either Query or Prompt must be provided.")),
        (Some(_), Some(_)) => return Err(ComponentError::build("Both Query and Prompt can't be provided at the same time.")),
        _ => {}
    }
    let body = json!({
        "url": need(c, "url", "URL")?, "query": query, "prompt": prompt,
        "params": {"mode": text_or(c, "mode", "fast")?, "wait_for": int_or(c, "wait_for", 0)?, "is_scroll_to_bottom_enabled": bool_or(c, "is_scroll_to_bottom_enabled", false)?, "is_screenshot_enabled": bool_or(c, "is_screenshot_enabled", false)?},
        "metadata": {"experimental_stealth_mode_enabled": bool_or(c, "is_stealth_mode_enabled", false)?}
    });
    let secs = int_or(c, "timeout", 900)?.max(1) as u64;
    let req = json_req(Method::Post, "https://api.agentql.com/v1/query-data", &body).header("X-API-Key", key.clone()).header("X-TF-Request-Origin", "langflow").timeout(Some(Duration::from_secs(secs)));
    let resp = send(o, c, req, &[&key]).await?;
    let status = resp.status;
    let ok = resp.is_success();
    let text = resp.text().await.map_err(|e| ComponentError::build(scrub(&e.to_string(), &[&key])))?;
    if !ok {
        if status == 401 {
            return Err(ComponentError::build("Please, provide a valid API Key. You can create one at https://dev.agentql.com."));
        }
        let j: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        let msg = j.get("error_info").or_else(|| j.get("detail")).map(jstr).unwrap_or_else(|| format!("HTTP {status}."));
        return Err(ComponentError::build(scrub(&msg, &[&key])));
    }
    let j: Value = serde_json::from_str(&text).map_err(|_| ComponentError::build("AgentQL returned a response that is not JSON"))?;
    Ok(data_val(json!({"result": j.get("data").cloned().unwrap_or(Value::Null), "metadata": j.get("metadata").cloned().unwrap_or(Value::Null)})))
});

// ---------------------------------------------------------------------------------------------
// Apify
// ---------------------------------------------------------------------------------------------

fn apify_template() -> ComponentTemplate {
    tpl("ApifyActors", "Apify Actors", "apify", "Apify", "Use Apify Actors to extract data from hundreds of places fast. This component can be used in a flow to retrieve data or as a tool with an agent.")
        .input(InputSpec::secret("apify_token", "Apify Token").required().info("The API token for the Apify account."))
        .input(InputSpec::str("actor_id", "Actor").value(json!("apify/website-content-crawler")).required().info("Actor name from Apify store to run. For example 'apify/website-content-crawler' to use the Website Content Crawler Actor."))
        .input(InputSpec::multiline("run_input", "Run input").value(json!("{\"startUrls\":[{\"url\":\"https://docs.apify.com/academy/web-scraping-for-beginners\"}],\"maxCrawlDepth\":0}")).required().info("The JSON input for the Actor run."))
        .input(InputSpec::multiline("dataset_fields", "Output fields").info("Fields to extract from the dataset, split by commas. Other fields will be ignored. Dots in nested fields are replaced by underscores."))
        .input(InputSpec::bool("flatten_dataset", "Flatten output").info("The output dataset will be converted from a nested format to a flat structure."))
        .output(OutputDef::new("output", "Output", DATA).method("run_model"))
        .output(OutputDef::new("tool", "Tool", TOOL).method("build_tool"))
}

fn flatten(prefix: &str, v: &Value, out: &mut Map<String, Value>) {
    match v {
        Value::Object(m) => {
            for (k, x) in m {
                let key = if prefix.is_empty() { k.clone() } else { format!("{prefix}_{k}") };
                flatten(&key, x, out);
            }
        }
        other => {
            out.insert(prefix.to_owned(), other.clone());
        }
    }
}

fn nested(v: &Value, path: &str) -> Value {
    path.split('.').try_fold(v, |acc, k| acc.get(k)).cloned().unwrap_or(Value::Null)
}

async fn apify_run(o: &BuiltinOptions, c: &ComponentContext, token: &str, actor: &str, input: Value, fields: &[String]) -> Result<Vec<Value>, ComponentError> {
    let url = with_query(&format!("https://api.apify.com/v2/acts/{}/run-sync-get-dataset-items", actor.replace('/', "~")), &[("clean", Some("true".into()))]);
    let req = json_req(Method::Post, url, &input).bearer(token).timeout(Some(Duration::from_secs(330)));
    let resp = send(o, c, req, &[token]).await?;
    if resp.status == 408 {
        return Err(ComponentError::build("The Apify Actor run exceeded 300 seconds (HTTP 408)"));
    }
    let v = read_json(resp, "Apify", &[token]).await?;
    let items = v.as_array().cloned().unwrap_or_default();
    Ok(items.into_iter().map(|i| if fields.is_empty() { i } else { Value::Object(fields.iter().map(|f| (f.replace('.', "_"), nested(&i, f))).collect()) }).collect())
}

handler!(apify_run_handler, |o, c, out| {
    let token = need_secret(c, "apify_token", "API token")?;
    let actor = need(c, "actor_id", "Actor")?;
    if !actor.chars().all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '/' | '~' | '_' | '-' | '.')) {
        return Err(ComponentError::build("Actor id contains unsupported characters"));
    }
    if out == "tool" {
        let (opts, a, t) = (o.clone(), actor.clone(), token.clone());
        let name: String = format!("apify_actor_{}", actor.chars().map(|ch| if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' { ch } else { '_' }).collect::<String>());
        let spec = nexura_core::ToolSpec::new(name, "Run an Apify Actor with the given input. `run_input` is the Actor's JSON input encoded as a string.", str_schema(&[("run_input", "JSON encoded Actor input")]));
        let tool = nexura_core::FnTool::new(spec, move |args, _tc| {
            let (opts, a, t) = (opts.clone(), a.clone(), t.clone());
            async move {
                let raw = args.get("run_input").cloned().unwrap_or(json!({}));
                let input: Value = match &raw {
                    Value::String(s) => serde_json::from_str(s).unwrap_or(json!({})),
                    other => other.clone(),
                };
                let input = input.get("run_input").cloned().unwrap_or(input);
                let tc = ComponentContext::standalone("apify", Default::default());
                Ok(match apify_run(&opts, &tc, &t, &a, input, &[]).await {
                    Ok(items) => nexura_core::ToolOutput::text(items.iter().map(Value::to_string).collect::<Vec<_>>().join("\n\n")),
                    Err(e) => nexura_core::ToolOutput::error(e.to_string()),
                })
            }
        });
        return Ok(FlowValue::Tools(vec![std::sync::Arc::new(tool)]));
    }
    let input: Value = serde_json::from_str(&need(c, "run_input", "Run input")?).map_err(|e| ComponentError::build(format!("Run input is not valid JSON: {e}")))?;
    let fields = csv(c, "dataset_fields")?;
    let mut items = apify_run(o, c, &token, &actor, input, &fields).await?;
    if bool_or(c, "flatten_dataset", false)? {
        items = items
            .iter()
            .map(|i| {
                let mut m = Map::new();
                flatten("", i, &mut m);
                Value::Object(m)
            })
            .collect();
    }
    Ok(data_list(items.into_iter().map(|i| Data::from_map(obj(i))).collect()))
});

// ---------------------------------------------------------------------------------------------
// Spider
// ---------------------------------------------------------------------------------------------

fn spider_template() -> ComponentTemplate {
    tpl("SpiderTool", "Spider Web Crawler & Scraper", "spider", "Spider", "Spider API for web crawling and scraping.")
        .input(InputSpec::secret("spider_api_key", "Spider API Key").required().info("The Spider API Key, get it from https://spider.cloud"))
        .input(InputSpec::str("url", "URL").required().info("The URL to scrape or crawl"))
        .input(dropdown("mode", "Mode", &["scrape", "crawl"], "scrape").required().info("The mode of operation: scrape or crawl"))
        .input(InputSpec::int("limit", "Limit").advanced().info("The maximum amount of pages allowed to crawl per website. Set to 0 to crawl all pages."))
        .input(InputSpec::int("depth", "Depth").advanced().info("The crawl limit for maximum depth. If 0, no limit will be applied."))
        .input(InputSpec::str("blacklist", "Blacklist").advanced().info("Blacklist paths that you do not want to crawl. Use Regex patterns."))
        .input(InputSpec::str("whitelist", "Whitelist").advanced().info("Whitelist paths that you want to crawl, ignoring all other routes. Use Regex patterns."))
        .input(InputSpec::bool("readability", "Use Readability").advanced().info("Use readability to pre-process the content for reading."))
        .input(InputSpec::int("request_timeout", "Request Timeout").advanced().info("Timeout for the request in seconds."))
        .input(InputSpec::bool("metadata", "Metadata").advanced().info("Include metadata in the response."))
        .input(InputSpec::dict("params", "Additional Parameters").info("Additional parameters to pass to the API. If provided, other inputs will be ignored."))
        .output(OutputDef::new("content", "Markdown", DATA).method("crawl"))
}

handler!(spider_run, |o, c, _out| {
    let key = need_secret(c, "spider_api_key", "Spider API Key")?;
    let mode = text_or(c, "mode", "scrape")?;
    if mode != "scrape" && mode != "crawl" {
        return Err(ComponentError::build(format!("Invalid mode: {mode}. Must be 'scrape' or 'crawl'.")));
    }
    let metadata = bool_or(c, "metadata", false)?;
    let mut p: Map<String, Value> = match json_input(c, "params")? {
        Some(Value::Object(m)) if !m.is_empty() => m.get("data").and_then(Value::as_object).cloned().unwrap_or(m),
        _ => {
            let mut m = Map::new();
            for (k, v) in [("limit", int_opt(c, "limit")?.filter(|n| *n != 0).map(Value::from)), ("depth", int_opt(c, "depth")?.filter(|n| *n != 0).map(Value::from)), ("request_timeout", int_opt(c, "request_timeout")?.filter(|n| *n != 0).map(Value::from)), ("blacklist", opt(c, "blacklist")?.map(Value::from)), ("whitelist", opt(c, "whitelist")?.map(Value::from))] {
                if let Some(v) = v {
                    m.insert(k.into(), v);
                }
            }
            m.insert("readability".into(), json!(bool_or(c, "readability", false)?));
            m.insert("metadata".into(), json!(metadata));
            m.insert("return_format".into(), json!("markdown"));
            m
        }
    };
    if mode == "scrape" {
        p.insert("limit".into(), json!(1));
    }
    p.insert("url".into(), json!(need(c, "url", "URL")?));
    let req = json_req(Method::Post, format!("https://api.spider.cloud/{mode}"), &Value::Object(p)).bearer(&key).header("Content-Type", "application/json").timeout(Some(Duration::from_secs(300)));
    let v = json_call(o, c, req, "Spider", &[&key]).await?;
    let items = match v {
        Value::Array(a) => a,
        other => vec![other],
    };
    Ok(data_list(
        items
            .into_iter()
            .map(|r| {
                let mut m = json!({"content": r.get("content").cloned().unwrap_or(Value::Null), "url": r.get("url").cloned().unwrap_or(Value::Null)});
                if metadata {
                    m["metadata"] = r.get("metadata").cloned().unwrap_or(Value::Null);
                }
                Data::from_map(obj(m))
            })
            .collect(),
    ))
});

// ---------------------------------------------------------------------------------------------
// Glean
// ---------------------------------------------------------------------------------------------

fn glean_template() -> ComponentTemplate {
    tpl("GleanSearchAPIComponent", "Glean Search API", "glean", "Glean", "Search using Glean's API.")
        .input(InputSpec::str("glean_api_url", "Glean API URL").required())
        .input(InputSpec::secret("glean_access_token", "Glean Access Token").required())
        .input(InputSpec::multiline("query", "Query").required().tool_mode())
        .input(InputSpec::int("page_size", "Page Size").value(json!(10)))
        .input(super::kit::nested_dict("request_options", "Request Options"))
        .output(OutputDef::new("dataframe", "Table", FRAME).method("fetch_content_dataframe"))
}

handler!(glean_run, |o, c, _out| {
    let token = need_secret(c, "glean_access_token", "Glean Access Token")?;
    let mut base = need(c, "glean_api_url", "Glean API URL")?;
    if !base.ends_with('/') {
        base.push('/');
    }
    let u = check_user_url(o, &base, "https")?;
    let url = u.join("search").map_err(|_| ComponentError::build("Invalid Glean API URL"))?;
    let body = json!({"query": text_or(c, "query", "")?, "pageSize": int_or(c, "page_size", 10)?, "requestOptions": json_input(c, "request_options")?.unwrap_or(Value::Null)});
    let req = json_req(Method::Post, url.to_string(), &body).bearer(&token).header("X-Scio-ActAs", "langflow-component@datastax.com");
    let v = json_call(o, c, req, "Glean", &[&token]).await.map_err(|e| ComponentError::build(format!("Error in Glean Search API: {e}")))?;
    let results = v.get("results").and_then(Value::as_array).cloned().unwrap_or_default();
    if results.is_empty() {
        return Err(ComponentError::build("Error in Glean Search API: No good Glean Search Result was found"));
    }
    Ok(rows_of(
        results
            .into_iter()
            .map(|mut r| {
                let title = field(&r, "title");
                if r.get("title").is_some() && r.get("snippets").is_none() {
                    r["snippets"] = json!([{"snippet": {"text": title}}]);
                }
                if let Some(first) = r.get_mut("snippets").and_then(|s| s.get_mut(0)).and_then(Value::as_object_mut) {
                    if !first.contains_key("text") {
                        first.insert("text".into(), json!(title));
                    }
                }
                let text = r.pointer("/snippets/0/text").map(jstr).unwrap_or_default();
                dat(&text, r)
            })
            .collect(),
    ))
});

// ---------------------------------------------------------------------------------------------
// Confluence
// ---------------------------------------------------------------------------------------------

const CONFLUENCE_FORMATS: &[&str] = &["body.editor", "body.export_view", "body.anonymous_export_view", "body.storage", "body.view"];

fn confluence_template() -> ComponentTemplate {
    tpl("Confluence", "Confluence", "confluence", "Confluence", "Confluence wiki collaboration platform")
        .input(InputSpec::str("url", "Site URL").required().info("The base URL of the Confluence Space. Example: https://<company>.atlassian.net/wiki."))
        .input(InputSpec::str("username", "Username").required().info("Atlassian User E-mail. Example: email@example.com"))
        .input(InputSpec::secret("api_key", "Confluence API Key").required().info("Atlassian Key. Create at: https://id.atlassian.com/manage-profile/security/api-tokens"))
        .input(InputSpec::str("space_key", "Space Key").required())
        .input(InputSpec::bool("cloud", "Use Cloud?").required().value(json!(true)).advanced())
        .input(dropdown("content_format", "Content Format", CONFLUENCE_FORMATS, "body.storage").info("Specify content format, defaults to body.storage"))
        .input(InputSpec::int("max_pages", "Max Pages").value(json!(1000)).advanced().info("Maximum number of pages to retrieve in total, defaults 1000"))
        .output(OutputDef::new("data", "JSON", DATA).method("load_documents"))
}

handler!(confluence_run, |o, c, _out| {
    let key = need_secret(c, "api_key", "Confluence API Key")?;
    let user = need(c, "username", "Username")?;
    let mut base = need(c, "url", "Site URL")?.trim_end_matches('/').to_owned();
    let u = check_user_url(o, &base, "https")?;
    base = u.as_str().trim_end_matches('/').to_owned();
    if bool_or(c, "cloud", true)? && !base.ends_with("/wiki") {
        base.push_str("/wiki");
    }
    let space = need(c, "space_key", "Space Key")?;
    let format = text_or(c, "content_format", "body.storage")?;
    if !CONFLUENCE_FORMATS.contains(&format.as_str()) {
        return Err(ComponentError::build("Unsupported content format"));
    }
    let max = int_or(c, "max_pages", 1000)?.max(1) as usize;
    use base64::Engine as _;
    let basic = format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(format!("{user}:{key}")));
    let (mut docs, mut start) = (Vec::new(), 0usize);
    while docs.len() < max {
        let limit = (max - docs.len()).min(100);
        let url = with_query(&format!("{base}/rest/api/content"), &[("spaceKey", Some(space.clone())), ("type", Some("page".into())), ("status", Some("current".into())), ("expand", Some(format!("{format},version"))), ("limit", Some(limit.to_string())), ("start", Some(start.to_string()))]);
        let v = json_call(o, c, HttpRequest::get(url).header("Authorization", basic.clone()).header("Accept", "application/json"), "Confluence", &[&key, &basic]).await?;
        let results = v.get("results").and_then(Value::as_array).cloned().unwrap_or_default();
        let n = results.len();
        let body_key = &format[5..];
        for p in results {
            let html = p.pointer(&format!("/body/{body_key}/value")).map(jstr).unwrap_or_default();
            let webui = field(p.get("_links").unwrap_or(&Value::Null), "webui");
            let root = field(&v["_links"], "base");
            docs.push(dat(&clean_html(&html), json!({"title": field(&p, "title"), "id": field(&p, "id"), "source": format!("{root}{webui}")})));
        }
        if n < limit {
            break;
        }
        start += n;
    }
    Ok(data_list(docs))
});

// ---------------------------------------------------------------------------------------------
// Figranium
// ---------------------------------------------------------------------------------------------

fn figranium_base(o: &BuiltinOptions, c: &ComponentContext) -> Result<String, ComponentError> {
    let u = check_user_url(o, &need(c, "base_url", "Figranium URL")?, "https")?;
    Ok(u.as_str().trim_end_matches('/').to_owned())
}

async fn figranium_call(o: &BuiltinOptions, c: &ComponentContext, method: Method, path: &str, body: Option<Value>, secs: u64) -> Result<Value, ComponentError> {
    let key = need_secret(c, "api_key", "Figranium API key")?;
    let mut req = HttpRequest::new(method, format!("{}{path}", figranium_base(o, c)?)).header("x-api-key", key.clone()).header("accept", "application/json").timeout(Some(Duration::from_secs(secs)));
    if let Some(b) = body {
        req = req.json(&b);
    }
    json_call(o, c, req, "Figranium", &[&key]).await
}

fn figranium_base_inputs(t: ComponentTemplate) -> ComponentTemplate {
    t.input(InputSpec::str("base_url", "Figranium URL").required().info("Base URL of your Figranium instance, for example https://figranium.example.com or http://localhost:11345 for a local install."))
        .input(InputSpec::secret("api_key", "API Key").required().info("Figranium API key, sent as the x-api-key header."))
}

fn fig_exec_template() -> ComponentTemplate {
    figranium_base_inputs(tpl("FigraniumExecuteTask", "Execute Figranium Task", "figranium", "Figranium", "Run a saved Figranium browser automation task and return its result."))
        .input(InputSpec::str("task_id", "Task ID").required().info("ID of the saved Figranium task to execute."))
        .input(InputSpec::multiline("task_variables", "Variables").value(json!("{}")).info("Optional task variables as a JSON object, for example {\"query\": \"Langflow\"}."))
        .input(InputSpec::int("timeout", "Timeout (seconds)").value(json!(120)).advanced().info("How long to wait for the task to finish. Figranium runs the task synchronously."))
        .output(OutputDef::new("result", "Result", DATA).method("execute_task"))
}

handler!(fig_exec_run, |o, c, _out| {
    let id = need(c, "task_id", "Figranium task ID")?;
    let vars = match opt(c, "task_variables")? {
        None => json!({}),
        Some(s) => match serde_json::from_str::<Value>(&s) {
            Ok(v) if v.is_object() => v,
            Ok(_) => return Err(ComponentError::build("Variables must be a JSON object.")),
            Err(e) => return Err(ComponentError::build(format!("Variables must be valid JSON: {e}"))),
        },
    };
    let secs = int_or(c, "timeout", 120)?.max(1) as u64;
    let v = figranium_call(o, c, Method::Post, &format!("/api/tasks/{}/api", quote(&id, "")), Some(json!({"variables": vars})), secs).await?;
    Ok(match v {
        Value::Object(m) => FlowValue::Data(Data::from_map(m)),
        other => data_val(json!({"result": other})),
    })
});

fn fig_list_template(name: &str, display: &str, desc: &str, out: &str, out_display: &str, method: &str) -> ComponentTemplate {
    figranium_base_inputs(tpl(name, display, "figranium", "Figranium", desc)).output(OutputDef::new(out, out_display, DATA).method(method))
}

fn fig_items(v: &Value, key: &str) -> Vec<Data> {
    let items = v.get(key).unwrap_or(v);
    items.as_array().map(|a| a.iter().filter_map(|i| i.as_object().cloned().map(Data::from_map)).collect()).unwrap_or_default()
}

handler!(fig_tasks_run, |o, c, _out| { Ok(data_list(fig_items(&figranium_call(o, c, Method::Get, "/api/tasks/list", None, 120).await?, "tasks"))) });
handler!(fig_execs_run, |o, c, _out| { Ok(data_list(fig_items(&figranium_call(o, c, Method::Get, "/api/executions/list", None, 120).await?, "executions"))) });

/// Register the web data components.
pub(crate) fn register(r: &mut ComponentRegistry, o: &BuiltinOptions) {
    r.register(Def::new(o, tavily_search_template(), tavily_search_run))
        .register(Def::new(o, tavily_extract_template(), tavily_extract_run))
        .register(Def::new(o, exa_template(), exa_run))
        .register(Def::new(o, scrape_template(), scrape_run))
        .register(Def::new(o, map_template(), map_run))
        .register(Def::new(o, fc_search_template(), fc_search_run))
        .register(Def::new(o, crawl_template(), crawl_run))
        .register(Def::new(o, agentql_template(), agentql_run))
        .register(Def::new(o, apify_template(), apify_run_handler))
        .register(Def::new(o, spider_template(), spider_run))
        .register(Def::new(o, glean_template(), glean_run))
        .register(Def::new(o, confluence_template(), confluence_run))
        .register(Def::new(o, fig_exec_template(), fig_exec_run))
        .register(Def::new(o, fig_list_template("FigraniumListTasks", "List Figranium Tasks", "List the saved browser automation tasks on a Figranium instance.", "tasks", "Tasks", "list_tasks"), fig_tasks_run))
        .register(Def::new(o, fig_list_template("FigraniumListExecutions", "List Figranium Executions", "List the execution history of a Figranium instance.", "executions", "Executions", "list_executions"), fig_execs_run));
}
