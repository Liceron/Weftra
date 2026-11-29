use super::*;

#[tokio::test]
async fn tavily_search_and_extract() {
    let m = MockTransport::new();
    m.push(json_ok(json!({"answer": "42", "results": [{"title": "T", "url": "https://u", "content": "C", "score": 0.9, "raw_content": "R"}], "images": ["i.png"]})));
    let out = run(&m, "TavilySearchComponent", "dataframe", inp(vec![("api_key", secret("tvly-key")), ("query", t("life")), ("topic", t("news")), ("days", t("3")), ("include_domains", t("a.com, b.com")), ("time_range", t("week")), ("chunks_per_source", t("3"))])).await.unwrap();
    let rows = table(out).rows;
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0]["text"], "42");
    assert_eq!(rows[1]["url"], "https://u");
    assert_eq!(rows[2]["images"], json!(["i.png"]));
    let r = get(&m, 0);
    assert_eq!(r.url, "https://api.tavily.com/search");
    assert_eq!(r.header_value("authorization"), Some("Bearer tvly-key"));
    let b = body(&r);
    assert_eq!(b["days"], 3);
    assert_eq!(b["include_domains"], json!(["a.com", "b.com"]));
    assert_eq!(b["time_range"], "week");
    assert_eq!(b["chunks_per_source"], 3);
    assert!(b.get("api_key").is_none(), "the key must travel in the header only");
    // errors become rows and never contain the key
    let m = MockTransport::new();
    m.push(MockResponse::text(401, "bad tvly-key"));
    let out = run(&m, "TavilySearchComponent", "dataframe", inp(vec![("api_key", secret("tvly-key")), ("query", t("x"))])).await.unwrap();
    let e = table(out).rows[0]["error"].as_str().unwrap().to_owned();
    assert!(e.contains("401") && !e.contains("tvly-key"), "{e}");

    let m = MockTransport::new();
    m.push(json_ok(json!({"results": [{"url": "https://x", "raw_content": "body", "images": []}], "failed_results": [{"url": "https://bad"}]})));
    let d = list_data(run(&m, "TavilyExtractComponent", "dataframe", inp(vec![("api_key", secret("k")), ("urls", t("https://x, https://bad")), ("extract_depth", t("advanced"))])).await.unwrap());
    assert_eq!(d[0].data["raw_content"], "body");
    assert_eq!(d[1].get_text(), "Failed extractions");
    assert_eq!(body(&get(&m, 0)), json!({"urls": ["https://x", "https://bad"], "extract_depth": "advanced", "include_images": false}));
    let d = list_data(run(&m, "TavilyExtractComponent", "dataframe", inp(vec![("api_key", secret("k")), ("urls", t(" , "))])).await.unwrap());
    assert_eq!(d[0].get_text(), "No valid URLs provided");
}

#[tokio::test]
async fn exa_tools_search_and_contents() {
    let m = MockTransport::new();
    m.push(json_ok(json!({"results": [{"title": "a", "url": "u"}]})));
    m.push(json_ok(json!({"results": [{"id": "x", "text": "t"}]})));
    let FlowValue::Tools(tools) = run(&m, "ExaSearch", "tools", inp(vec![("exa_api_key", secret("exa-key")), ("search_num_results", t("3")), ("highlights_max_characters", t("200")), ("category", t("news")), ("include_domains", t("a.com")), ("max_age_hours", t("-1"))])).await.unwrap() else { panic!() };
    assert_eq!(tools.iter().map(|t| t.name().to_owned()).collect::<Vec<_>>(), ["search", "get_contents"]);
    let o = tools[0].call(json!({"query": "rust"}), &Default::default()).await.unwrap();
    assert!(o.content.contains("\"title\":\"a\""));
    let r = get(&m, 0);
    assert_eq!(r.url, "https://api.exa.ai/search");
    assert_eq!(r.header_value("x-api-key"), Some("exa-key"));
    assert_eq!(r.header_value("x-exa-integration"), Some("langflow-integration"));
    assert_eq!(body(&r), json!({"query": "rust", "type": "auto", "numResults": 3, "contents": {"highlights": {"maxCharacters": 200}, "maxAgeHours": -1}, "category": "news", "includeDomains": ["a.com"]}));
    tools[1].call(json!({"ids": ["x"]}), &Default::default()).await.unwrap();
    let r = get(&m, 1);
    assert_eq!(r.url, "https://api.exa.ai/contents");
    assert_eq!(body(&r)["ids"], json!(["x"]));
    let e = run(&m, "ExaSearch", "tools", inp(vec![])).await.unwrap_err().to_string();
    assert!(e.contains("Exa API key is required"));
}

#[tokio::test]
async fn firecrawl_scrape_map_search() {
    let m = MockTransport::new();
    m.push(json_ok(json!({"success": true, "data": {"markdown": "# hi", "metadata": {"title": "T"}}})));
    let d = data(run(&m, "FirecrawlScrapeApi", "data", inp(vec![("api_key", secret("fc-key")), ("url", t("https://a.com")), ("timeout", t("5000")), ("scrapeOptions", FlowValue::Data(weftra_core::value::Data::from_map(json!({"waitFor": 10}).as_object().unwrap().clone()))), ("extractorOptions", FlowValue::Json(json!({"prompt": "x"})))])).await.unwrap());
    assert_eq!(d.data["markdown"], "# hi");
    let r = get(&m, 0);
    assert_eq!(r.url, "https://api.firecrawl.dev/v2/scrape");
    assert_eq!(r.header_value("authorization"), Some("Bearer fc-key"));
    assert_eq!(body(&r), json!({"waitFor": 10, "formats": ["markdown", {"type": "json", "prompt": "x"}], "onlyMainContent": true, "timeout": 5000, "url": "https://a.com"}));

    let m = MockTransport::new();
    m.push(json_ok(json!({"success": true, "links": [{"url": "https://a.com/1"}]})));
    m.push(json_ok(json!({"success": true, "links": [{"url": "https://b.com/1"}]})));
    let d = data(run(&m, "FirecrawlMapApi", "data", inp(vec![("api_key", secret("k")), ("urls", t("https://a.com\nhttps://b.com")), ("sitemap_only", t("true")), ("include_subdomains", t("true"))])).await.unwrap());
    assert_eq!(d.data["links"].as_array().unwrap().len(), 2);
    assert_eq!(get(&m, 0).url, "https://api.firecrawl.dev/v2/map");
    assert_eq!(body(&get(&m, 1)), json!({"url": "https://b.com", "includeSubdomains": true, "sitemap": "only"}));

    let m = MockTransport::new();
    m.push(json_ok(json!({"success": true, "data": {"web": [{"title": "w"}]}})));
    let d = data(run(&m, "FirecrawlSearchApi", "data", inp(vec![("api_key", secret("k")), ("query", t("rust")), ("limit", t("3")), ("location", t("Germany"))])).await.unwrap());
    assert_eq!(d.data["web"][0]["title"], "w");
    assert_eq!(body(&get(&m, 0)), json!({"query": "rust", "limit": 3, "location": "Germany"}));
}

#[tokio::test]
async fn firecrawl_crawl_starts_polls_and_collects_pages() {
    let m = MockTransport::new();
    m.push(json_ok(json!({"success": true, "id": "job-1", "url": "https://api.firecrawl.dev/v2/crawl/job-1"})));
    m.push(json_ok(json!({"status": "scraping", "total": 2, "completed": 0, "data": []})));
    m.push(json_ok(json!({"status": "completed", "total": 2, "completed": 2, "data": [{"markdown": "p1"}], "next": "https://api.firecrawl.dev/v2/crawl/job-1?skip=1"})));
    m.push(json_ok(json!({"status": "completed", "data": [{"markdown": "p2"}]})));
    let d = data(
        run(&m, "FirecrawlCrawlApi", "data", inp(vec![("api_key", secret("fc")), ("url", t("https://a.com")), ("crawlerOptions", FlowValue::Json(json!({"maxDepth": 1, "ignoreSitemap": true, "allowBackwardLinks": true})))])).await.unwrap(),
    );
    let results = &d.data["results"];
    assert_eq!(results["data"], json!([{"markdown": "p1"}, {"markdown": "p2"}]));
    assert_eq!(results["status"], "completed");
    let first = body(&get(&m, 0));
    assert_eq!(first["maxDiscoveryDepth"], 1);
    assert_eq!(first["sitemap"], "skip");
    assert_eq!(first["crawlEntireDomain"], true);
    assert_eq!(first["limit"], 10000);
    assert_eq!(first["scrapeOptions"], json!({"onlyMainContent": true}));
    assert_eq!(get(&m, 1).url, "https://api.firecrawl.dev/v2/crawl/job-1");
    assert_eq!(m.requests().len(), 4);
    // a next link must stay on the Firecrawl host
    let m = MockTransport::new();
    m.push(json_ok(json!({"id": "j"})));
    m.push(json_ok(json!({"status": "completed", "data": [], "next": "https://attacker.example/x"})));
    let e = run(&m, "FirecrawlCrawlApi", "data", inp(vec![("api_key", secret("fc")), ("url", t("https://a.com"))])).await.unwrap_err().to_string();
    assert!(e.contains("another host"), "{e}");
}

#[tokio::test]
async fn agentql_query_prompt_and_errors() {
    let m = MockTransport::new();
    m.push(json_ok(json!({"data": {"title": "x"}, "metadata": {"request_id": "r"}})));
    let d = data(run(&m, "AgentQL", "data", inp(vec![("api_key", secret("aq-key")), ("url", t("https://a.com")), ("query", t("{ title }")), ("mode", t("standard")), ("wait_for", t("2"))])).await.unwrap());
    assert_eq!(d.data["result"], json!({"title": "x"}));
    let r = get(&m, 0);
    assert_eq!(r.url, "https://api.agentql.com/v1/query-data");
    assert_eq!(r.header_value("x-api-key"), Some("aq-key"));
    assert_eq!(r.header_value("x-tf-request-origin"), Some("langflow"));
    assert_eq!(body(&r)["params"], json!({"mode": "standard", "wait_for": 2, "is_scroll_to_bottom_enabled": false, "is_screenshot_enabled": false}));
    assert_eq!(body(&r)["prompt"], Value::Null);
    let both = run(&m, "AgentQL", "data", inp(vec![("api_key", secret("k")), ("url", t("u")), ("query", t("q")), ("prompt", t("p"))])).await.unwrap_err().to_string();
    assert!(both.contains("can't be provided at the same time"));
    let none = run(&m, "AgentQL", "data", inp(vec![("api_key", secret("k")), ("url", t("u"))])).await.unwrap_err().to_string();
    assert!(none.contains("Either Query or Prompt"));
    let m = MockTransport::new();
    m.push(MockResponse::text(401, "nope"));
    assert!(run(&m, "AgentQL", "data", inp(vec![("api_key", secret("k")), ("url", t("u")), ("prompt", t("p"))])).await.unwrap_err().to_string().contains("valid API Key"));
}

#[tokio::test]
async fn apify_runs_the_actor_synchronously() {
    let m = MockTransport::new();
    m.push(MockResponse::json(201, json!([{"url": "https://a", "meta": {"lang": "en"}, "extra": 1}])));
    let d = list_data(run(&m, "ApifyActors", "output", inp(vec![("apify_token", secret("apify-tok")), ("actor_id", t("apify/website-content-crawler")), ("run_input", t("{\"startUrls\": []}")), ("dataset_fields", t("url,meta.lang")), ("flatten_dataset", t("true"))])).await.unwrap());
    assert_eq!(d[0].data, json!({"url": "https://a", "meta_lang": "en"}).as_object().unwrap().clone());
    let r = get(&m, 0);
    assert_eq!(r.url, "https://api.apify.com/v2/acts/apify~website-content-crawler/run-sync-get-dataset-items?clean=true");
    assert_eq!(r.header_value("authorization"), Some("Bearer apify-tok"));
    assert_eq!(body(&r), json!({"startUrls": []}));
    let m = MockTransport::new();
    m.push(MockResponse::text(408, "timeout"));
    assert!(run(&m, "ApifyActors", "output", inp(vec![("apify_token", secret("t")), ("actor_id", t("a/b")), ("run_input", t("{}"))])).await.unwrap_err().to_string().contains("408"));
    let e = run(&m, "ApifyActors", "output", inp(vec![("apify_token", secret("t")), ("actor_id", t("a/b?x=1")), ("run_input", t("{}"))])).await.unwrap_err().to_string();
    assert!(e.contains("unsupported"));
    // the tool output wraps the same call
    let m = MockTransport::new();
    m.push(MockResponse::json(201, json!([{"k": 1}])));
    let FlowValue::Tools(tools) = run(&m, "ApifyActors", "tool", inp(vec![("apify_token", secret("t")), ("actor_id", t("a/b"))])).await.unwrap() else { panic!() };
    assert_eq!(tools[0].name(), "apify_actor_a_b");
    let o = tools[0].call(json!({"run_input": "{\"x\": 1}"}), &Default::default()).await.unwrap();
    assert_eq!(o.content, "{\"k\":1}");
    assert_eq!(body(&get(&m, 0)), json!({"x": 1}));
}

#[tokio::test]
async fn spider_glean_confluence_figranium() {
    let m = MockTransport::new();
    m.push(json_ok(json!([{"content": "# page", "url": "https://a", "metadata": {"t": 1}}])));
    let d = list_data(run(&m, "SpiderTool", "content", inp(vec![("spider_api_key", secret("sp-key")), ("url", t("https://a")), ("mode", t("crawl")), ("limit", t("5")), ("metadata", t("true"))])).await.unwrap());
    assert_eq!(d[0].data["metadata"], json!({"t": 1}));
    let r = get(&m, 0);
    assert_eq!(r.url, "https://api.spider.cloud/crawl");
    assert_eq!(r.header_value("authorization"), Some("Bearer sp-key"));
    let b = body(&r);
    assert_eq!((b["limit"].clone(), b["return_format"].clone(), b["url"].clone()), (json!(5), json!("markdown"), json!("https://a")));

    let m = MockTransport::new();
    m.push(json_ok(json!({"results": [{"title": "Doc", "url": "https://g/1"}, {"title": "T2", "snippets": [{"snippet": {"text": "s"}}]}]})));
    let out = run(&m, "GleanSearchAPIComponent", "dataframe", inp(vec![("glean_api_url", t("https://acme-be.glean.com/rest/api/v1")), ("glean_access_token", secret("glean-tok")), ("query", t("q")), ("page_size", t("3"))])).await.unwrap();
    let rows = table(out).rows;
    assert_eq!(rows[0]["text"], "Doc");
    let r = get(&m, 0);
    assert_eq!(r.url, "https://acme-be.glean.com/rest/api/v1/search");
    assert_eq!(r.header_value("authorization"), Some("Bearer glean-tok"));
    assert_eq!(body(&r), json!({"query": "q", "pageSize": 3, "requestOptions": null}));
    let e = run(&MockTransport::new(), "GleanSearchAPIComponent", "dataframe", inp(vec![("glean_api_url", t("http://localhost/api")), ("glean_access_token", secret("k")), ("query", t("q"))])).await.unwrap_err().to_string();
    assert!(e.contains("blocked"));

    let m = MockTransport::new();
    m.push(json_ok(json!({"results": [{"id": "1", "title": "Home", "body": {"storage": {"value": "<p>Hello <b>wiki</b></p>"}}, "_links": {"webui": "/spaces/X/pages/1"}}], "_links": {"base": "https://acme.atlassian.net/wiki"}})));
    let d = list_data(run(&m, "Confluence", "data", inp(vec![("url", t("https://acme.atlassian.net")), ("username", t("me@acme.com")), ("api_key", secret("atl-key")), ("space_key", t("X"))])).await.unwrap());
    assert_eq!(d[0].get_text(), "Hello wiki");
    assert_eq!(d[0].data["source"], "https://acme.atlassian.net/wiki/spaces/X/pages/1");
    let r = get(&m, 0);
    assert!(r.url.starts_with("https://acme.atlassian.net/wiki/rest/api/content?spaceKey=X&type=page&status=current&expand=body.storage%2Cversion&limit=100&start=0"), "{}", r.url);
    assert_eq!(r.header_value("authorization"), Some("Basic bWVAYWNtZS5jb206YXRsLWtleQ=="));

    let m = MockTransport::new();
    m.push(json_ok(json!({"tasks": [{"id": "t1", "name": "N"}]})));
    m.push(json_ok(json!([{"id": "e1"}])));
    m.push(json_ok(json!({"ok": true})));
    let base = |extra: Vec<(&str, FlowValue)>| {
        let mut v = vec![("base_url", t("https://fig.example.com/")), ("api_key", secret("fig-key"))];
        v.extend(extra);
        inp(v)
    };
    let d = list_data(run(&m, "FigraniumListTasks", "tasks", base(vec![])).await.unwrap());
    assert_eq!(d[0].data["id"], "t1");
    assert_eq!(get(&m, 0).url, "https://fig.example.com/api/tasks/list");
    assert_eq!(get(&m, 0).header_value("x-api-key"), Some("fig-key"));
    assert_eq!(list_data(run(&m, "FigraniumListExecutions", "executions", base(vec![])).await.unwrap())[0].data["id"], "e1");
    let d = data(run(&m, "FigraniumExecuteTask", "result", base(vec![("task_id", t("a b")), ("task_variables", t("{\"q\": 1}"))])).await.unwrap());
    assert_eq!(d.data["ok"], true);
    let r = get(&m, 2);
    assert_eq!((r.method, r.url.as_str()), (M::Post, "https://fig.example.com/api/tasks/a%20b/api"));
    assert_eq!(body(&r), json!({"variables": {"q": 1}}));
    let e = run(&m, "FigraniumExecuteTask", "result", base(vec![("task_id", t("x")), ("task_variables", t("[1]"))])).await.unwrap_err().to_string();
    assert!(e.contains("JSON object"));
    let e = run(&m, "FigraniumListTasks", "tasks", inp(vec![("base_url", t("http://10.1.2.3:11345")), ("api_key", secret("k"))])).await.unwrap_err().to_string();
    assert!(e.contains("blocked"));
}
