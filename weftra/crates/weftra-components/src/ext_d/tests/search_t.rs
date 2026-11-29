use super::*;

const DDG: &str = r#"<html><body><div class="results">
<div class="result results_links results_links_deep web-result "><div class="links_main links_deep result__body">
<h2 class="result__title"><a rel="nofollow" class="result__a" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Fexample.com%2Fa&amp;rut=abc">Example <b>A</b></a></h2>
<a class="result__snippet" href="//duckduckgo.com/l/?uddg=x">Snippet &amp; <b>A</b></a></div></div>
<div class="result results_links web-result "><div class="links_main">
<h2 class="result__title"><a class="result__a" href="//duckduckgo.com/l/?uddg=http%3A%2F%2F127.0.0.1%2Fsecret&amp;rut=z">Local</a></h2>
<a class="result__snippet">Internal page</a></div></div></div></body></html>"#;

const RSS: &str = r#"<?xml version="1.0"?><rss version="2.0"><channel><title>Feed</title>
<item><title>First &lt;b&gt;story&lt;/b&gt;</title><link>https://news.example/1</link><pubDate>Mon, 01 Jan 2024 10:00:00 GMT</pubDate><description><![CDATA[<p>Body <i>one</i></p>]]></description></item>
<item><title>Second</title><link>https://news.example/2</link><pubDate>Tue, 02 Jan 2024 10:00:00 GMT</pubDate><description>Plain two</description></item></channel></rss>"#;

#[tokio::test]
async fn unified_web_search_scrapes_ddg_and_blocks_private_result_pages() {
    let m = MockTransport::new();
    m.route(M::Get, "html.duckduckgo.com", html_ok(DDG));
    m.route(M::Get, "https://example.com/a", html_ok("<html><head><style>x{}</style></head><body><h1>Hello</h1><p>World   page</p></body></html>"));
    let out = run(&m, "UnifiedWebSearch", "results", inp(vec![("search_mode", t("Web")), ("query", t("rust <lang>")), ("max_results", t("5"))])).await.unwrap();
    let rows = table(out).rows;
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["title"], "Example A");
    assert_eq!(rows[0]["link"], "https://example.com/a");
    assert_eq!(rows[0]["snippet"], "Snippet & A");
    assert!(rows[0]["content"].as_str().unwrap().contains("Hello"));
    assert!(rows[0]["content"].as_str().unwrap().contains("World page"));
    assert!(rows[1]["content"].as_str().unwrap().starts_with("(Blocked by SSRF protection"));
    let r = get(&m, 0);
    assert_eq!(r.method, M::Get);
    assert_eq!(r.url, "https://html.duckduckgo.com/html/?q=rust+lang&kl=us-en");
    assert!(r.header_value("user-agent").unwrap().contains("weftra"));
    assert_eq!(m.requests().len(), 2, "the loopback result page must not be requested");
}

#[tokio::test]
async fn unified_web_search_truncates_content() {
    let m = MockTransport::new();
    m.route(M::Get, "html.duckduckgo.com", html_ok(DDG));
    m.route(M::Get, "https://example.com/a", html_ok(&format!("<p>{}</p>", "word ".repeat(100))));
    let out = run(&m, "UnifiedWebSearch", "results", inp(vec![("query", t("q")), ("max_results", t("1")), ("max_content_length", t("40"))])).await.unwrap();
    let rows = table(out).rows;
    assert_eq!(rows.len(), 1);
    let c = rows[0]["content"].as_str().unwrap();
    assert!(c.ends_with("... [truncated]") && c.chars().count() == 40, "{c}");
}

#[tokio::test]
async fn unified_news_and_rss_modes() {
    let m = MockTransport::new();
    m.route(M::Get, "news.google.com/rss/search", MockResponse::text(200, RSS));
    let out = run(&m, "UnifiedWebSearch", "results", inp(vec![("search_mode", t("News")), ("query", t("open source")), ("hl", t("fr-FR")), ("gl", t("FR"))])).await.unwrap();
    let rows = table(out).rows;
    assert_eq!(rows[0]["title"], "First story");
    assert_eq!(rows[0]["summary"], "Body one");
    assert_eq!(rows[1]["link"], "https://news.example/2");
    assert_eq!(get(&m, 0).url, "https://news.google.com/rss/search?q=open+source&hl=fr-FR&gl=FR&ceid=FR:fr");

    let m = MockTransport::new();
    m.route(M::Get, "feeds.example.com", MockResponse::text(200, RSS));
    let out = run(&m, "UnifiedWebSearch", "results", inp(vec![("search_mode", t("RSS")), ("query", t("https://feeds.example.com/rss"))])).await.unwrap();
    assert_eq!(table(out).rows[1]["summary"], "Plain two");
    // private feed hosts are refused without a request
    let m = MockTransport::new();
    let out = run(&m, "UnifiedWebSearch", "results", inp(vec![("search_mode", t("RSS")), ("query", t("http://169.254.169.254/latest"))])).await.unwrap();
    assert!(table(out).rows[0]["summary"].as_str().unwrap().contains("blocked"));
    assert!(m.requests().is_empty());
}

#[tokio::test]
async fn news_topic_and_location_urls() {
    let m = MockTransport::new();
    m.route_always(M::Get, "news.google.com", MockResponse::text(200, RSS));
    run(&m, "NewsSearch", "articles", inp(vec![("query", t("x")), ("topic", t("technology"))])).await.unwrap();
    assert_eq!(get(&m, 0).url, "https://news.google.com/rss/headlines/section/topic/TECHNOLOGY?hl=en-US&gl=US&ceid=US:en");
    run(&m, "NewsSearch", "articles", inp(vec![("query", t("x")), ("location", t("New York"))])).await.unwrap();
    assert_eq!(get(&m, 1).url, "https://news.google.com/rss/headlines/section/geo/New+York?hl=en-US&gl=US&ceid=US:en");
    let none = run(&m, "NewsSearch", "articles", inp(vec![])).await.unwrap();
    assert_eq!(table(none).rows[0]["summary"], "No search query, topic, or location provided.");
}

#[tokio::test]
async fn rss_reader_parses_items_and_reports_errors() {
    let m = MockTransport::new();
    m.push(MockResponse::text(200, RSS));
    let out = run(&m, "RSSReaderSimple", "articles", inp(vec![("rss_url", t("feeds.example.com/rss"))])).await.unwrap();
    let tb = table(out);
    assert_eq!(tb.columns, ["title", "link", "published", "summary"]);
    assert_eq!(tb.rows[0]["title"], "First <b>story</b>");
    assert_eq!(get(&m, 0).url, "https://feeds.example.com/rss");
    let m = MockTransport::new();
    m.push(MockResponse::text(200, "   "));
    let out = run(&m, "RSSReaderSimple", "articles", inp(vec![("rss_url", t("https://feeds.example.com/x"))])).await.unwrap();
    assert_eq!(table(out).rows[0]["summary"], "Empty response received");
}

#[tokio::test]
async fn duckduckgo_component_lines() {
    let m = MockTransport::new();
    m.push(html_ok(DDG));
    let out = run(&m, "DuckDuckGoSearchComponent", "dataframe", inp(vec![("input_value", t("rust")), ("max_results", t("1")), ("max_snippet_length", t("12"))])).await.unwrap();
    let rows = table(out).rows;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["snippet"], "Example A: S");
    assert_eq!(rows[0]["content"], "Example A: Snippet & A");
    assert_eq!(rows[0]["text"], "Example A: S");
}

#[tokio::test]
async fn arxiv_builds_query_and_maps_entries() {
    let atom = r#"<?xml version="1.0"?><feed xmlns="http://www.w3.org/2005/Atom" xmlns:arxiv="http://arxiv.org/schemas/atom">
<entry><id>http://arxiv.org/abs/1234.5678v1</id><updated>2024-01-02T00:00:00Z</updated><published>2024-01-01T00:00:00Z</published>
<title>  Quantum   things </title><summary> A summary. </summary><author><name>Ada</name></author><author><name>Bob</name></author>
<arxiv:comment>12 pages</arxiv:comment><link href="http://arxiv.org/abs/1234.5678v1" rel="alternate" type="text/html"/><link title="pdf" href="http://arxiv.org/pdf/1234.5678v1" rel="related" type="application/pdf"/>
<arxiv:primary_category term="quant-ph"/><category term="quant-ph"/><category term="cs.LG"/></entry></feed>"#;
    let m = MockTransport::new();
    m.push(MockResponse::text(200, atom));
    let out = run(&m, "ArXivComponent", "dataframe", inp(vec![("search_query", t("quantum computing")), ("search_type", t("title")), ("max_results", t("3"))])).await.unwrap();
    assert_eq!(get(&m, 0).url, "http://export.arxiv.org/api/query?search_query=ti%3Aquantum%20computing&max_results=3");
    let row = &table(out).rows[0];
    assert_eq!(row["id"], "http://arxiv.org/abs/1234.5678v1");
    assert_eq!(row["authors"], json!(["Ada", "Bob"]));
    assert_eq!(row["pdf_url"], "http://arxiv.org/pdf/1234.5678v1");
    assert_eq!(row["primary_category"], "quant-ph");
    assert_eq!(row["categories"], json!(["quant-ph", "cs.LG"]));
    assert_eq!(row["comment"], "12 pages");
    assert_eq!(row["journal_ref"], Value::Null);

    let m = MockTransport::new();
    m.push(MockResponse::text(503, "down"));
    let out = run(&m, "ArXivComponent", "dataframe", inp(vec![("search_query", t("x"))])).await.unwrap();
    assert!(table(out).rows[0]["error"].as_str().unwrap().starts_with("Request error:"));
}

#[tokio::test]
async fn serper_core_and_legacy_tool() {
    let m = MockTransport::new();
    m.route_always(M::Post, "google.serper.dev/search", json_ok(json!({"organic": [{"title": "T", "link": "https://l", "snippet": "S", "position": 1}]})));
    let out = run(&m, "GoogleSerperAPICore", "results", inp(vec![("serper_api_key", secret("sk-serper")), ("input_value", t("rust")), ("k", t("3"))])).await.unwrap();
    assert_eq!(table(out).rows, vec![json!({"title": "T", "link": "https://l", "snippet": "S"}).as_object().unwrap().clone()]);
    let r = get(&m, 0);
    assert_eq!(r.header_value("x-api-key"), Some("sk-serper"));
    assert_eq!(body(&r), json!({"q": "rust", "gl": "us", "hl": "en", "num": 3}));

    // failures become an error row without the key
    let m2 = MockTransport::new();
    m2.push(MockResponse::text(403, "forbidden for sk-serper"));
    let out = run(&m2, "GoogleSerperAPICore", "results", inp(vec![("serper_api_key", secret("sk-serper")), ("input_value", t("rust"))])).await.unwrap();
    let e = table(out).rows[0]["error"].as_str().unwrap().to_owned();
    assert!(e.contains("403") && !e.contains("sk-serper"), "{e}");

    // legacy: news type and params, text from snippet, and the tool
    let m3 = MockTransport::new();
    m3.route_always(M::Post, "google.serper.dev/news", json_ok(json!({"news": [{"title": "N", "snippet": "S1", "link": "l"}]})));
    let inputs = || inp(vec![("serper_api_key", secret("k")), ("query", t("x")), ("query_type", t("news")), ("query_params", FlowValue::Json(json!({"gl": "de", "hl": "de"})))]);
    let d = list_data(run(&m3, "GoogleSerperAPI", "api_run_model", inputs()).await.unwrap());
    assert_eq!(d[0].get_text(), "S1");
    assert_eq!(body(&get(&m3, 0))["gl"], "de");
    let FlowValue::Tools(tools) = run(&m3, "GoogleSerperAPI", "api_build_tool", inputs()).await.unwrap() else { panic!() };
    assert_eq!(tools[0].name(), "google_search");
    let o = tools[0].call(json!({"query": "y"}), &Default::default()).await.unwrap();
    assert!(o.content.contains("S1"));
    assert_eq!(body(&get(&m3, 1))["q"], "y");
}

#[tokio::test]
async fn google_cse_core_and_legacy() {
    let m = MockTransport::new();
    m.route_always(M::Get, "googleapis.com/customsearch/v1", json_ok(json!({"items": [{"title": "T", "link": "L", "snippet": "S", "kind": "x"}, {"title": "T2", "link": "L2"}]})));
    let out = run(&m, "GoogleSearchAPICore", "results", inp(vec![("google_api_key", secret("AIza-key")), ("google_cse_id", secret("cse-1")), ("input_value", t("a b")), ("k", t("25"))])).await.unwrap();
    let rows = table(out).rows;
    assert_eq!(rows[0]["snippet"], "S");
    assert!(rows[1].get("snippet").is_none());
    assert_eq!(get(&m, 0).url, "https://www.googleapis.com/customsearch/v1?key=AIza-key&cx=cse-1&q=a+b&num=10");
    let d = list_data(run(&m, "GoogleSearchAPI", "api_run_model", inp(vec![("google_api_key", secret("K")), ("google_cse_id", secret("C")), ("input_value", t("q"))])).await.unwrap());
    assert_eq!(d[0].get_text(), "S");
    // an upstream error never leaks the key in the message
    let m2 = MockTransport::new();
    m2.push(MockResponse::text(400, "bad key AIza-key"));
    let out = run(&m2, "GoogleSearchAPICore", "results", inp(vec![("google_api_key", secret("AIza-key")), ("google_cse_id", secret("cse-1")), ("input_value", t("q"))])).await.unwrap();
    assert!(!table(out).rows[0]["error"].as_str().unwrap().contains("AIza-key"));
    let blank = run(&MockTransport::new(), "GoogleSearchAPICore", "results", inp(vec![("google_cse_id", secret("c"))])).await.unwrap();
    assert_eq!(table(blank).rows[0]["error"], "Invalid Google API Key");
}

#[tokio::test]
async fn searchapi_serpapi_serping_serply() {
    let m = MockTransport::new();
    m.route_always(M::Get, "searchapi.io", json_ok(json!({"organic_results": [{"title": "A very long title", "link": "L", "snippet": "Snippet text"}, {"title": "B", "link": "L2", "snippet": "b"}]})));
    let out = run(&m, "SearchComponent", "dataframe", inp(vec![("engine", t("bing")), ("api_key", secret("sa-key")), ("input_value", t("x y")), ("search_params", FlowValue::Json(json!({"num": 3}))), ("max_results", t("1")), ("max_snippet_length", t("6"))])).await.unwrap();
    let rows = table(out).rows;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["title"], "A very");
    let r = get(&m, 0);
    assert_eq!(r.url, "https://www.searchapi.io/api/v1/search?engine=bing&q=x+y&num=3");
    assert_eq!(r.header_value("authorization"), Some("Bearer sa-key"));

    let m = MockTransport::new();
    m.route_always(M::Get, "serpapi.com/search.json", json_ok(json!({"organic_results": [{"title": "T", "link": "L", "snippet": "S"}]})));
    let ins = || inp(vec![("serpapi_api_key", secret("sp-key")), ("input_value", t("coffee"))]);
    let d = list_data(run(&m, "Serp", "data", ins()).await.unwrap());
    assert_eq!(d[0].data["link"], "L");
    assert_eq!(get(&m, 0).url, "https://serpapi.com/search.json?q=coffee&engine=google&google_domain=google.com&gl=us&hl=en&api_key=sp-key");
    let FlowValue::Message(msg) = run(&m, "Serp", "text", ins()).await.unwrap() else { panic!() };
    assert_eq!(msg.text, "S\n");
    let d = list_data(run(&m, "SerpAPI", "api_run_model", ins()).await.unwrap());
    assert_eq!(d[0].get_text(), "S");
    // failures never contain the key even though it travels in the query
    let m2 = MockTransport::new();
    m2.push(MockResponse::text(401, "Invalid API key. Your API key: sp-key"));
    let e = run(&m2, "Serp", "data", ins()).await.unwrap_err().to_string();
    assert!(e.contains("401") && !e.contains("sp-key"), "{e}");

    let m = MockTransport::new();
    m.push(json_ok(json!({"organic": [{"title": "T", "link": "L", "snippet": "S", "position": 2}]})));
    let out = run(&m, "SerpingApiSearchComponent", "dataframe", inp(vec![("input_value", t("q")), ("serpingapi_api_key", secret("sg")), ("gl", t("us")), ("max_results", t("500")), ("page", t("3"))])).await.unwrap();
    assert_eq!(table(out).rows[0]["position"], 2);
    let r = get(&m, 0);
    assert_eq!(r.url, "https://api.serpingapi.com/v1/search");
    assert_eq!(r.header_value("x-api-key"), Some("sg"));
    assert_eq!(body(&r), json!({"q": "q", "num": 100, "gl": "us", "page": 3}));

    let m = MockTransport::new();
    m.push(json_ok(json!({"results": [{"title": "T", "link": "L", "description": "D", "position": 1}]})));
    let out = run(&m, "SerplySearchComponent", "dataframe", inp(vec![("input_value", t("q r")), ("serply_api_key", secret("sy"))])).await.unwrap();
    assert_eq!(table(out).rows[0]["description"], "D");
    let r = get(&m, 0);
    assert_eq!(r.url, "https://api.serply.io/v1/search/?q=q+r&num=10");
    assert_eq!(r.header_value("x-api-key"), Some("sy"));
    let m = MockTransport::new();
    m.push(MockResponse::text(401, "no sy"));
    let out = run(&m, "SerplySearchComponent", "dataframe", inp(vec![("input_value", t("q")), ("serply_api_key", secret("sy"))])).await.unwrap();
    let e = table(out).rows[0]["error"].as_str().unwrap().to_owned();
    assert!(e.contains("401") && !e.contains("sy"), "{e}");
}

#[tokio::test]
async fn searxng_tool_queries_json_api_and_enforces_destination_policy() {
    let m = MockTransport::new();
    m.route_always(M::Get, "searx.example.org", json_ok(json!({"results": [{"title": "a"}, {"title": "b"}, {"title": "c"}]})));
    let ins = || inp(vec![("url", t("https://searx.example.org")), ("max_results", t("2")), ("categories", FlowValue::Json(json!(["general"]))), ("language", t("en"))]);
    let FlowValue::Tools(tools) = run(&m, "SearXNGTool", "result_tool", ins()).await.unwrap() else { panic!() };
    assert_eq!(tools[0].name(), "searxng_search_tool");
    let o = tools[0].call(json!({"query": "rust", "categories": ["it"]}), &Default::default()).await.unwrap();
    assert_eq!(serde_json::from_str::<Value>(&o.content).unwrap().as_array().unwrap().len(), 2);
    assert_eq!(get(&m, 0).url, "https://searx.example.org/?q=rust&categories=general%2Cit&language=en&format=json");
    let err = run(&MockTransport::new(), "SearXNGTool", "result_tool", inp(vec![("url", t("http://localhost:8080")), ("categories", FlowValue::Json(json!(["general"])))])).await.unwrap_err().to_string();
    assert!(err.contains("blocked"), "{err}");
    // the operator may allow private hosts
    let ok = run_with(opts(&MockTransport::new()).allow_private_hosts(true), "SearXNGTool", "result_tool", inp(vec![("url", t("http://localhost:8080"))])).await;
    assert!(ok.is_ok());
}

#[tokio::test]
async fn wikipedia_wikidata_wolfram() {
    let m = MockTransport::new();
    m.route(M::Get, "list=search", json_ok(json!({"query": {"search": [{"title": "Rust (programming language)"}]}})));
    m.route(M::Get, "prop=extracts", json_ok(json!({"query": {"pages": {"1": {"title": "Rust (programming language)", "fullurl": "https://en.wikipedia.org/wiki/Rust", "extract": "Rust is a language.\n\nMore text that is long."}}}})));
    let out = run(&m, "WikipediaComponent", "dataframe", inp(vec![("input_value", t("rust lang")), ("k", t("1")), ("doc_content_chars_max", t("30"))])).await.unwrap();
    let row = &table(out).rows[0];
    assert_eq!(row["title"], "Rust (programming language)");
    assert_eq!(row["summary"], "Rust is a language.");
    assert_eq!(row["source"], "https://en.wikipedia.org/wiki/Rust");
    assert_eq!(row["text"].as_str().unwrap().chars().count(), 30);
    assert!(get(&m, 0).url.starts_with("https://en.wikipedia.org/w/api.php?action=query&list=search&srsearch=rust+lang&srlimit=1"));
    let err = run(&MockTransport::new(), "WikipediaComponent", "dataframe", inp(vec![("input_value", t("x")), ("lang", t("evil.com/x"))])).await.unwrap_err().to_string();
    assert!(err.contains("Invalid Wikipedia language"));

    let m = MockTransport::new();
    m.route_always(M::Get, "wikidata.org", json_ok(json!({"search": [{"id": "Q1", "label": "Universe", "description": "everything", "url": "//www.wikidata.org/wiki/Q1", "concepturi": "http://www.wikidata.org/entity/Q1"}]})));
    let out = run(&m, "WikidataComponent", "dataframe", inp(vec![("query", t("universe"))])).await.unwrap();
    let row = &table(out).rows[0];
    assert_eq!(row["text"], "Universe: everything");
    assert_eq!(row["id"], "Q1");
    assert_eq!(get(&m, 0).url, "https://www.wikidata.org/w/api.php?action=wbsearchentities&format=json&search=universe&language=en");
    let d = list_data(run(&m, "WikidataAPI", "api_run_model", inp(vec![("query", t("universe"))])).await.unwrap());
    assert_eq!(d[0].get_text(), "Universe");

    let m = MockTransport::new();
    m.push(MockResponse::text(200, "Query:\n\"2+2\"\n\nResult:\n4"));
    let out = run(&m, "WolframAlphaAPI", "dataframe", inp(vec![("input_value", t("2+2")), ("app_id", secret("WOLF-ID"))])).await.unwrap();
    assert!(table(out).rows[0]["text"].as_str().unwrap().contains("Result:\n4"));
    let r = get(&m, 0);
    assert_eq!(r.url, "https://www.wolframalpha.com/api/v1/llm-api?input=2%2B2");
    assert_eq!(r.header_value("authorization"), Some("Bearer WOLF-ID"));
}
