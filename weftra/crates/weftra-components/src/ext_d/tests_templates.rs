//! Template shape tests of the slice (d) components: every row of spec 10 section 1.6.4 owned by this slice must be
//! registered with the spec's input and output names (the table below is generated from the spec text, not from
//! the implementation).

use weftra_core::ComponentRegistry;

use crate::{builtin_registry, BuiltinOptions};

type SpecRow = (&'static str, &'static [&'static str], &'static [&'static str], &'static [&'static str]);
const SPEC_ROWS: &[SpecRow] = &[
    ("AgentQL", &["api_key", "url", "query", "prompt", "is_stealth_mode_enabled", "timeout", "mode", "wait_for", "is_scroll_to_bottom_enabled", "is_screenshot_enabled"], &["data"], &["url", "query", "prompt"]),
    ("s3bucketuploader", &["aws_access_key_id", "aws_secret_access_key", "bucket_name", "strategy", "data_inputs", "s3_prefix", "strip_path"], &["data"], &[]),
    ("ApifyActors", &["apify_token", "actor_id", "run_input", "dataset_fields", "flatten_dataset"], &["output", "tool"], &[]),
    ("ArXivComponent", &["search_query", "search_type", "max_results"], &["dataframe"], &["search_query"]),
    ("Confluence", &["url", "username", "api_key", "space_key", "cloud", "content_format", "max_pages"], &["data"], &[]),
    ("ConfluentContextEngine", &["region", "organization_id", "environment_id", "kafka_cluster_id", "api_key", "api_secret", "endpoint_override", "cloud"], &["response"], &[]),
    ("NewsSearch", &["query", "hl", "gl", "ceid", "topic", "location", "timeout"], &["articles"], &["query"]),
    ("RSSReaderSimple", &["rss_url", "timeout"], &["articles"], &["rss_url"]),
    ("UnifiedWebSearch", &["search_mode", "query", "hl", "gl", "ceid", "topic", "location", "timeout", "max_results", "max_content_length"], &["results"], &["search_mode", "query"]),
    ("AstraDBDataAPI", &["token", "environment", "database_name", "api_endpoint", "keyspace", "collection_name", "autodetect_collection", "operation", "filter_query", "projection", "sort", "limit", "skip", "include_similarity", "document", "documents", "ordered", "update", "upsert", "upper_bound"], &["data", "dataframe", "raw"], &["operation", "filter_query", "limit", "document", "documents", "update"]),
    ("AstraDBTool", &["token", "environment", "database_name", "api_endpoint", "keyspace", "collection_name", "autodetect_collection", "tool_name", "tool_description", "projection_attributes", "tools_params_v2", "tool_params", "static_filters", "number_of_results", "use_search_query", "use_vectorize", "semantic_search_instruction"], &["api_run_model", "api_build_tool"], &[]),
    ("DuckDuckGoSearchComponent", &["input_value", "max_results", "max_snippet_length"], &["dataframe"], &["input_value"]),
    ("ExaSearch", &["exa_api_key", "metaphor_api_key", "search_type", "search_num_results", "include_highlights", "highlights_max_characters", "include_text", "category", "max_age_hours", "include_domains", "exclude_domains", "start_published_date", "end_published_date"], &["tools"], &[]),
    ("FigraniumExecuteTask", &["base_url", "api_key", "task_id", "task_variables", "timeout"], &["result"], &[]),
    ("FigraniumListExecutions", &["base_url", "api_key"], &["executions"], &[]),
    ("FigraniumListTasks", &["base_url", "api_key"], &["tasks"], &[]),
    ("FirecrawlCrawlApi", &["api_key", "url", "timeout", "idempotency_key", "crawlerOptions", "scrapeOptions"], &["data"], &["url"]),
    ("FirecrawlMapApi", &["api_key", "urls", "ignore_sitemap", "sitemap_only", "include_subdomains"], &["data"], &["urls"]),
    ("FirecrawlScrapeApi", &["api_key", "url", "timeout", "scrapeOptions", "extractorOptions"], &["data"], &["url"]),
    ("FirecrawlSearchApi", &["api_key", "query", "limit", "location"], &["data"], &["query"]),
    ("GleanSearchAPIComponent", &["glean_api_url", "glean_access_token", "query", "page_size", "request_options"], &["dataframe"], &["query"]),
    ("BigQueryExecutor", &["service_account_json_file", "query", "clean_query"], &["query_results"], &["query"]),
    ("GmailSendComponent", &["connection", "to", "cc", "bcc", "subject", "body", "body_is_html", "attachments", "thread_id", "in_reply_to", "references"], &["message"], &[]),
    ("GoogleCalendarCreateComponent", &["connection", "calendar_id", "summary", "start_time", "end_time", "event_description", "time_zone", "location", "attendees", "send_updates", "recurrence", "conference_data_version"], &["event"], &[]),
    ("GoogleCalendarListComponent", &["connection", "calendar_id", "time_min", "time_max", "query", "max_results", "single_events", "order_by", "page_token"], &["events", "listing"], &[]),
    ("GoogleDriveFetchComponent", &["connection", "file_id", "export_mime_type", "acknowledge_abuse", "supports_all_drives"], &["file"], &[]),
    ("GoogleDriveListComponent", &["connection", "query", "page_size", "page_token", "order_by", "include_shared_drives", "fields"], &["files", "listing"], &[]),
    ("GoogleSearchAPICore", &["google_api_key", "google_cse_id", "input_value", "k"], &["results"], &["input_value"]),
    ("GoogleSerperAPICore", &["serper_api_key", "input_value", "k"], &["results"], &["input_value"]),
    ("HomeAssistantControl", &["ha_token", "base_url", "default_action", "default_entity_id"], &["api_run_model", "api_build_tool"], &[]),
    ("ListHomeAssistantStates", &["ha_token", "base_url", "filter_domain"], &["api_run_model", "api_build_tool"], &[]),
    ("WatsonxDataMCP", &["instance_url", "auth_mode", "bearer_token", "api_key", "iam_url", "endpoint_override"], &["response"], &[]),
    ("WatsonxDataPresto", &["host", "port", "catalog", "schema_name", "auth_mode", "username", "api_key", "password", "query", "max_rows", "verify_ssl", "ssl_ca_file", "request_timeout"], &["result_table"], &["query"]),
    ("Combinatorial Reasoner", &["prompt", "openai_api_key", "username", "password", "model_name"], &["optimized_prompt", "reasons"], &[]),
    ("SQLDatabase", &["uri"], &["SQLDatabase"], &[]),
    ("LangWatchEvaluator", &["evaluator_name", "api_key", "input", "output", "expected_output", "contexts", "timeout"], &["evaluation_result"], &[]),
    ("OutlookCalendarCreateEvent", &["connection", "subject", "start_time", "end_time", "time_zone", "body", "location", "attendees", "is_online_meeting", "recurrence", "calendar_id", "transaction_id"], &["event"], &[]),
    ("OutlookCalendarListEvents", &["connection", "start_time", "end_time", "calendar_id", "top", "select", "time_zone"], &["events", "next_link"], &[]),
    ("OutlookSearchMail", &["connection", "search", "filter", "folder_id", "top", "select", "include_body"], &["messages", "next_link"], &[]),
    ("OutlookSendMail", &["connection", "to", "cc", "bcc", "subject", "body", "body_is_html", "attachments", "save_to_sent_items"], &["result"], &[]),
    ("SharePointFetchItem", &["connection", "item_id", "path", "drive_id", "site_id", "range", "max_bytes"], &["file"], &[]),
    ("SharePointListItems", &["connection", "drive_id", "site_id", "item_id", "path", "top", "select", "order_by"], &["items", "next_link"], &[]),
    ("TeamsPostChannelMessage", &["connection", "team_id", "channel_id", "content", "content_type", "mentions", "attachments"], &["message"], &[]),
    ("TeamsPostChatMessage", &["connection", "chat_id", "content", "content_type", "mentions", "attachments"], &["message"], &[]),
    ("A2AAgent", &["mode", "agent_name_selected", "agent_url", "agent_card", "input_value", "api_key", "timeout"], &["response"], &["input_value"]),
    ("AddContentToPage", &["markdown_text", "block_id", "notion_secret"], &["api_run_model", "api_build_tool"], &[]),
    ("NotionDatabaseProperties", &["database_id", "notion_secret"], &["api_run_model", "api_build_tool"], &[]),
    ("NotionListPages", &["notion_secret", "database_id", "query_json"], &["api_run_model", "api_build_tool"], &[]),
    ("NotionPageContent", &["page_id", "notion_secret"], &["api_run_model", "api_build_tool"], &[]),
    ("NotionPageCreator", &["database_id", "notion_secret", "properties_json"], &["api_run_model", "api_build_tool"], &[]),
    ("NotionPageUpdate", &["page_id", "properties", "notion_secret"], &["api_run_model", "api_build_tool"], &[]),
    ("NotionSearch", &["notion_secret", "query", "filter_value", "sort_direction"], &["api_run_model", "api_build_tool"], &[]),
    ("NotionUserList", &["notion_secret"], &["api_run_model", "api_build_tool"], &[]),
    ("OlivyaComponent", &["api_key", "from_number", "to_number", "first_message", "system_prompt", "conversation_history"], &["output"], &["first_message", "conversation_history"]),
    ("PlivoLookupNumberComponent", &["auth_id", "auth_token", "number", "type"], &["output"], &["number"]),
    ("PlivoMakeCallComponent", &["auth_id", "auth_token", "from_number", "to_number", "answer_url", "answer_method"], &["output"], &["to_number"]),
    ("PlivoSendSMSComponent", &["auth_id", "auth_token", "src", "dst", "text"], &["output"], &["dst", "text"]),
    ("SearchComponent", &["engine", "api_key", "input_value", "search_params", "max_results", "max_snippet_length"], &["dataframe"], &["input_value"]),
    ("Serp", &["serpapi_api_key", "input_value", "search_params", "max_results", "max_snippet_length"], &["data", "text"], &["input_value"]),
    ("SerpingApiSearchComponent", &["input_value", "serpingapi_api_key", "gl", "hl", "location", "max_results", "page"], &["dataframe"], &["input_value"]),
    ("SerplySearchComponent", &["input_value", "serply_api_key", "max_results"], &["dataframe"], &["input_value"]),
    ("SlackAddReaction", &["connection", "channel", "timestamp", "emoji_name"], &["result"], &[]),
    ("SlackCanvas", &["connection", "title", "markdown", "channel_id"], &["canvas"], &[]),
    ("SlackListChannelMembers", &["connection", "channel", "channel_is_private", "resolve_names", "limit", "cursor"], &["members", "pagination"], &[]),
    ("SlackPostAsApp", &["connection", "channel", "text", "thread_ts", "reply_broadcast", "blocks", "attachments", "unfurl_links"], &["message"], &[]),
    ("SlackReadThread", &["connection", "channel", "ts", "limit", "cursor", "oldest", "latest"], &["messages", "pagination"], &[]),
    ("SlackSearch", &["connection", "query", "count", "sort", "sort_dir", "cursor"], &["matches", "pagination"], &[]),
    ("SlackSendAsUser", &["connection", "channel", "text", "thread_ts", "blocks", "unfurl_links"], &["message"], &[]),
    ("SpiderTool", &["spider_api_key", "url", "mode", "limit", "depth", "blacklist", "whitelist", "readability", "request_timeout", "metadata", "params"], &["content"], &[]),
    ("TavilyExtractComponent", &["api_key", "urls", "extract_depth", "include_images"], &["dataframe"], &[]),
    ("TavilySearchComponent", &["api_key", "query", "search_depth", "chunks_per_source", "topic", "days", "max_results", "include_answer", "time_range", "include_images", "include_domains", "exclude_domains", "include_raw_content"], &["dataframe"], &["query"]),
    ("GoogleSearchAPI", &["google_api_key", "google_cse_id", "input_value", "k"], &["api_run_model", "api_build_tool"], &[]),
    ("GoogleSerperAPI", &["serper_api_key", "query", "k", "query_type", "query_params"], &["api_run_model", "api_build_tool"], &[]),
    ("SearchAPI", &["engine", "api_key", "input_value", "search_params", "max_results", "max_snippet_length"], &["api_run_model", "api_build_tool"], &[]),
    ("SearXNGTool", &["url", "max_results", "categories", "language"], &["result_tool"], &[]),
    ("SerpAPI", &["serpapi_api_key", "input_value", "search_params", "max_results", "max_snippet_length"], &["api_run_model", "api_build_tool"], &[]),
    ("WikidataAPI", &["query"], &["api_run_model", "api_build_tool"], &[]),
    ("WikipediaAPI", &["input_value", "lang", "k", "load_all_available_meta", "doc_content_chars_max"], &["api_run_model", "api_build_tool"], &[]),
    ("WikidataComponent", &["query"], &["dataframe"], &["query"]),
    ("WikipediaComponent", &["input_value", "lang", "k", "load_all_available_meta", "doc_content_chars_max"], &["dataframe"], &["input_value"]),
    ("WolframAlphaAPI", &["input_value", "app_id"], &["dataframe"], &[]),
    ("YouTubeChannelComponent", &["channel_url", "api_key", "include_statistics", "include_branding", "include_playlists"], &["channel_df"], &["channel_url"]),
    ("YouTubeCommentsComponent", &["video_url", "api_key", "max_results", "sort_by", "include_replies", "include_metrics"], &["comments"], &["video_url"]),
    ("YouTubeSearchComponent", &["query", "api_key", "max_results", "order", "include_metadata"], &["results"], &["query"]),
    ("YouTubeTrendingComponent", &["api_key", "region", "category", "max_results", "include_statistics", "include_content_details", "include_thumbnails"], &["trending_videos"], &[]),
    ("YouTubeVideoDetailsComponent", &["video_url", "api_key", "include_statistics", "include_content_details", "include_tags", "include_thumbnails"], &["video_data"], &["video_url"]),
];


/// Spec keys that are intentionally not implemented (see the final report / README of the slice).
const LEFT_OUT: &[&str] = &["MrscraperAccount", "MrscraperFetchHtml", "MrscraperWebSearch", "needle", "ScrapeGraphMarkdownifyApi", "ScrapeGraphSearchApi", "ScrapeGraphSmartScraperApi", "VectaraRAG", "YouTubePlaylistComponent", "AstraDBCQLToolComponent"];

fn reg() -> ComponentRegistry {
    builtin_registry(BuiltinOptions::default())
}

#[test]
fn every_spec_row_is_registered_with_its_input_and_output_names() {
    let r = reg();
    let mut problems = Vec::new();
    for (key, inputs, outputs, _) in SPEC_ROWS {
        let Some(n) = r.frontend_node(key) else {
            problems.push(format!("{key}: not registered"));
            continue;
        };
        for i in *inputs {
            if n.field(i).is_none() {
                problems.push(format!("{key}: missing input {i}"));
            }
        }
        let outs: Vec<String> = n.outputs().iter().map(|o| o.name_str().to_owned()).collect();
        for o in *outputs {
            if !outs.iter().any(|x| x == o) {
                problems.push(format!("{key}: missing output {o} (has {outs:?})"));
            }
        }
        for o in n.outputs() {
            assert!(!o.method_str().is_empty(), "{key}.{} has no method", o.name_str());
        }
    }
    assert!(problems.is_empty(), "template deviations from the spec:\n{}", problems.join("\n"));
}

#[test]
fn inputs_marked_tool_mode_in_the_spec_are_tool_parameters() {
    let r = reg();
    let mut problems = Vec::new();
    for (key, _, _, tool_inputs) in SPEC_ROWS {
        let Some(n) = r.frontend_node(key) else { continue };
        for i in *tool_inputs {
            match n.field(i) {
                Some(f) if f.tool_mode.is_true() => {}
                _ => problems.push(format!("{key}.{i} is not tool_mode")),
            }
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

#[test]
fn left_out_rows_are_not_registered_and_the_row_count_adds_up() {
    let r = reg();
    for k in LEFT_OUT {
        assert!(r.frontend_node(k).is_none(), "{k} is listed as left out but is registered");
    }
    // 96 slice (d) components owned by this slice, 10 left out
    assert_eq!(SPEC_ROWS.len() + LEFT_OUT.len(), 96);
}

#[test]
fn legacy_tool_variants_expose_run_model_and_build_tool() {
    let r = reg();
    for key in ["GoogleSerperAPI", "GoogleSearchAPI", "SearchAPI", "SerpAPI", "WikipediaAPI", "WikidataAPI", "AstraDBTool", "HomeAssistantControl", "ListHomeAssistantStates", "NotionSearch", "NotionListPages", "NotionPageCreator", "NotionPageUpdate", "NotionUserList", "NotionDatabaseProperties", "NotionPageContent", "AddContentToPage"] {
        let n = r.frontend_node(key).unwrap_or_else(|| panic!("{key} missing"));
        let outs: Vec<(String, Vec<String>)> = n.outputs().iter().map(|o| (o.name_str().to_owned(), o.types_slice().to_vec())).collect();
        assert_eq!(outs[0].0, "api_run_model", "{key}");
        assert_eq!(outs[1], ("api_build_tool".to_owned(), vec!["Tool".to_owned()]), "{key}");
    }
}

#[test]
fn legacy_flags_match_langflow() {
    let r = reg();
    for key in ["NewsSearch", "RSSReaderSimple", "GoogleSearchAPICore", "GoogleSerperAPI", "GoogleSearchAPI", "SearchAPI", "SerpAPI", "WikipediaAPI", "WikidataAPI", "AstraDBTool"] {
        assert!(r.template(key).unwrap().legacy, "{key} must be legacy");
    }
    for key in ["UnifiedWebSearch", "Serp", "TavilySearchComponent", "SlackPostAsApp"] {
        assert!(!r.template(key).unwrap().legacy, "{key} must not be legacy");
    }
}

#[test]
fn connection_backed_actions_take_a_secret_connection_field() {
    let r = reg();
    for key in ["GmailSendComponent", "GoogleCalendarCreateComponent", "GoogleCalendarListComponent", "GoogleDriveFetchComponent", "GoogleDriveListComponent", "OutlookCalendarCreateEvent", "OutlookCalendarListEvents", "OutlookSearchMail", "OutlookSendMail", "SharePointFetchItem", "SharePointListItems", "TeamsPostChannelMessage", "TeamsPostChatMessage", "SlackAddReaction", "SlackCanvas", "SlackListChannelMembers", "SlackPostAsApp", "SlackReadThread", "SlackSearch", "SlackSendAsUser"] {
        let n = r.frontend_node(key).unwrap_or_else(|| panic!("{key} missing"));
        assert!(n.field("connection").is_some_and(|f| f.is_secret()), "{key}: connection must be a credential field");
    }
}

#[test]
fn credentials_are_secret_fields_everywhere() {
    let r = reg();
    for (key, inputs, _, _) in SPEC_ROWS {
        let n = r.frontend_node(key).unwrap();
        for i in *inputs {
            let looks_secret = i.ends_with("api_key") || i.ends_with("_token") || i.ends_with("_secret") || *i == "api_secret" || i.contains("password") || *i == "aws_secret_access_key" || *i == "auth_token";
            if looks_secret && *i != "page_token" && *key != "OlivyaComponent" && *key != "ExaSearch" {
                assert!(n.field(i).is_some_and(|f| f.is_secret()), "{key}.{i} must be a secret field");
            }
        }
    }
}

#[test]
fn old_mcp_keys_are_aliases_of_mcptools() {
    let r = reg();
    assert_eq!(r.canonical_name("MCPSse"), Some("MCPTools"));
    assert_eq!(r.canonical_name("MCPStdio"), Some("MCPTools"));
}
