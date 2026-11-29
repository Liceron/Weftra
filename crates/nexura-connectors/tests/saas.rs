//! Jira, Notion, Airtable, Google Drive and Google Sheets against a mock transport.
mod common;
use base64::Engine;
use common::*;
use nexura_connectors::{AirtableConnector, GoogleDriveConnector, GoogleSheetsConnector, JiraConnector, NotionConnector};
use nexura_core::http::{Method, MockResponse};
use serde_json::{json, Value};

// ---- Jira -------------------------------------------------------------------------------------

fn jira() -> (H, nexura_connectors::ConnectorConfig) {
    (harness_with("jira_basic", "me@corp.example:api-token-123", &["corp.atlassian.net"]), cfg().base_url("https://corp.atlassian.net"))
}

#[tokio::test]
async fn jira_search_uses_basic_auth_and_start_at_cursor() {
    let (h, c) = jira();
    h.mock.push(MockResponse::json(200, json!({"issues": [{"key": "AB-1"}, {"key": "A-2"}], "total": 5})));
    let out = ok(run(&h, &JiraConnector::new(), &c, "search", json!({"jql": "project = A", "max_results": 2}), false).await);
    assert_eq!(out["data"].as_array().unwrap().len(), 2);
    assert_eq!(out["truncated"], true);
    assert_eq!(out["next_cursor"], "2");
    let r = only_request(&h);
    assert_eq!(r.url, "https://corp.atlassian.net/rest/api/3/search?jql=project%20%3D%20A&maxResults=2&startAt=0");
    let expect = format!("Basic {}", base64::engine::general_purpose::STANDARD.encode("me@corp.example:api-token-123"));
    assert_eq!(r.header_value("authorization"), Some(expect.as_str()));

    let (h, c) = jira();
    h.mock.push(MockResponse::json(200, json!({"issues": [{"key": "A-5"}], "total": 5})));
    let out = ok(run(&h, &JiraConnector::new(), &c, "search", json!({"jql": "x", "cursor": "4", "max_results": 1}), false).await);
    assert_eq!(out["truncated"], false);
    assert!(out.get("next_cursor").is_none());
    assert!(only_request(&h).url.ends_with("startAt=4"));
}

#[tokio::test]
async fn jira_cursor_and_start_at_must_agree_and_validate() {
    let (h, c) = jira();
    let j = JiraConnector::new();
    assert_eq!(fail_code(run(&h, &j, &c, "search", json!({"jql": "x", "start_at": 3, "cursor": "4"}), false).await).0, "INVALID_PARAMS");
    assert_eq!(fail_code(run(&h, &j, &c, "search", json!({"jql": "x", "cursor": "abc"}), false).await).0, "INVALID_PARAMS");
    assert_eq!(fail_code(run(&h, &j, &c, "search", json!({"jql": "x", "max_results": 101}), false).await).0, "INVALID_PARAMS");
    assert_eq!(fail_code(run(&h, &j, &c, "get_issue", json!({"key": "bad key"}), false).await).0, "INVALID_PARAMS");
    assert_eq!(fail_code(run(&h, &j, &c, "get_issue", json!({"key": "abc-1"}), false).await).0, "INVALID_PARAMS");
    assert!(h.mock.requests().is_empty());
}

#[tokio::test]
async fn jira_base_url_is_required_and_ssrf_checked() {
    let h = harness("jira_basic", "a:b-token");
    let j = JiraConnector::new();
    assert_eq!(fail_code(run(&h, &j, &cfg(), "get_issue", json!({"key": "AB-1"}), false).await).0, "INVALID_CONFIG");
    // not allow-listed -> refused; flow config cannot allow-list itself
    let c = cfg().base_url("https://corp.atlassian.net").extra("allowed_hosts", json!(["corp.atlassian.net"]));
    assert_eq!(fail_code(run(&h, &j, &c, "get_issue", json!({"key": "AB-1"}), false).await).0, "SSRF_BLOCKED");
    let c = cfg().base_url("https://127.0.0.1");
    assert_eq!(fail_code(run(&h, &j, &c, "get_issue", json!({"key": "AB-1"}), false).await).0, "SSRF_BLOCKED");
}

#[tokio::test]
async fn jira_writes_send_adf_documents() {
    let (h, c) = jira();
    h.mock.push(MockResponse::json(201, json!({"id": "10", "key": "AB-9"})));
    let out = ok(run(&h, &JiraConnector::new(), &c, "create_issue", json!({"project_key": "AB", "summary": "S", "description": "hello"}), true).await);
    assert_eq!(out["data"], json!({"id": "10", "key": "AB-9"}));
    let r = only_request(&h);
    assert_eq!((r.method, r.url.as_str()), (Method::Post, "https://corp.atlassian.net/rest/api/3/issue"));
    assert_eq!(
        r.json_body().unwrap(),
        json!({"fields": {"project": {"key": "AB"}, "summary": "S", "issuetype": {"name": "Task"},
            "description": {"type": "doc", "version": 1, "content": [{"type": "paragraph", "content": [{"type": "text", "text": "hello"}]}]}}})
    );
    assert_eq!(r.header_value("idempotency-key"), Some("idem-1"));

    let (h, c) = jira();
    h.mock.push(MockResponse::json(201, json!({"id": "77"})));
    ok(run(&h, &JiraConnector::new(), &c, "add_comment", json!({"key": "AB_C-12", "body": "note"}), true).await);
    let r = only_request(&h);
    assert_eq!(r.url, "https://corp.atlassian.net/rest/api/3/issue/AB_C-12/comment");
    assert_eq!(r.json_body().unwrap()["body"]["content"][0]["content"][0]["text"], "note");

    // no description -> no ADF field
    let (h, c) = jira();
    h.mock.push(MockResponse::json(201, json!({"id": "1", "key": "AB-1"})));
    ok(run(&h, &JiraConnector::new(), &c, "create_issue", json!({"project_key": "AB", "summary": "S"}), true).await);
    assert!(only_request(&h).json_body().unwrap()["fields"].get("description").is_none());
}

// ---- Notion -------------------------------------------------------------------------------------

fn notion() -> H {
    harness("notion_token", "ntn_secret_token_value_1")
}

#[tokio::test]
async fn notion_query_database_paginates_as_a_post_read() {
    let h = notion();
    h.mock.push(MockResponse::json(200, json!({"results": [{"id": "1"}], "has_more": true, "next_cursor": "cur2"})));
    h.mock.push(MockResponse::json(200, json!({"results": [{"id": "2"}], "has_more": false, "next_cursor": null})));
    let out = ok(run(&h, &NotionConnector::new(), &cfg(), "query_database", json!({"database_id": "db1", "filter": {"property": "x"}, "page_size": 10}), false).await);
    assert_eq!(out["data"], json!([{"id": "1"}, {"id": "2"}]));
    assert_eq!(out["truncated"], false);
    let reqs = h.mock.requests();
    assert_eq!((reqs[0].method, reqs[0].url.as_str()), (Method::Post, "https://api.notion.com/v1/databases/db1/query"));
    assert_eq!(reqs[0].json_body().unwrap(), json!({"page_size": 10, "filter": {"property": "x"}}));
    assert_eq!(reqs[1].json_body().unwrap(), json!({"page_size": 10, "filter": {"property": "x"}, "start_cursor": "cur2"}));
    assert_eq!(reqs[0].header_value("notion-version"), Some("2022-06-28"));
    assert!(reqs[0].header_value("idempotency-key").is_none(), "a POST read is not a write");
}

#[tokio::test]
async fn notion_page_cap_leaves_cursor_and_alias_conflict_is_rejected() {
    let h = notion();
    for i in 0..3 {
        h.mock.push(MockResponse::json(200, json!({"results": [{"i": i}], "has_more": true, "next_cursor": format!("c{i}")})));
    }
    let out = ok(run(&h, &NotionConnector::new(), &cfg(), "query_database", json!({"database_id": "db1"}), false).await);
    assert_eq!((out["truncated"].clone(), out["next_cursor"].clone()), (json!(true), json!("c2")));
    assert_eq!(h.mock.requests().len(), 3);
    let (code, msg) = fail_code(run(&h, &NotionConnector::new(), &cfg(), "query_database", json!({"database_id": "db1", "cursor": "a", "start_cursor": "b"}), false).await);
    assert_eq!(code, "INVALID_PARAMS");
    assert!(msg.contains("disagree"));
}

#[tokio::test]
async fn notion_writes() {
    let h = notion();
    h.mock.push(MockResponse::json(200, json!({"id": "p1", "url": "https://notion.so/p1"})));
    let out = ok(run(&h, &NotionConnector::new(), &cfg(), "create_page", json!({"parent_database_id": "db1", "properties": {"Name": {"title": []}}}), true).await);
    assert_eq!(out["data"], json!({"id": "p1", "url": "https://notion.so/p1"}));
    let r = only_request(&h);
    assert_eq!((r.method, r.url.as_str()), (Method::Post, "https://api.notion.com/v1/pages"));
    assert_eq!(r.json_body().unwrap(), json!({"parent": {"database_id": "db1"}, "properties": {"Name": {"title": []}}, "children": []}));
    assert_eq!(r.header_value("idempotency-key"), Some("idem-1"));

    let h = notion();
    h.mock.push(MockResponse::json(200, json!({"results": [{}, {}]})));
    let out = ok(run(&h, &NotionConnector::new(), &cfg(), "append_blocks", json!({"block_id": "b1", "children": [{"a": 1}, {"b": 2}]}), true).await);
    assert_eq!(out["data"], json!({"count": 2}));
    let r = only_request(&h);
    assert_eq!((r.method, r.url.as_str()), (Method::Patch, "https://api.notion.com/v1/blocks/b1/children"));

    let n = NotionConnector::new();
    let (c1, _) = fail_code(run(&h, &n, &cfg(), "append_blocks", json!({"block_id": "b1", "children": []}), true).await);
    let (c2, _) = fail_code(run(&h, &n, &cfg(), "append_blocks", json!({"block_id": "b1", "children": vec![json!({}); 101]}), true).await);
    let (c3, _) = fail_code(run(&h, &n, &cfg(), "create_page", json!({"parent_database_id": "d", "properties": {}, "children": vec![json!({}); 101]}), true).await);
    assert_eq!((c1.as_str(), c2.as_str(), c3.as_str()), ("INVALID_PARAMS", "INVALID_PARAMS", "INVALID_PARAMS"));
    let (c4, _) = fail_code(run(&h, &n, &cfg(), "get_page", json!({"page_id": "a/b"}), false).await);
    assert_eq!(c4, "INVALID_PARAMS");
}

#[tokio::test]
async fn notion_get_page() {
    let h = notion();
    h.mock.push(MockResponse::json(200, json!({"id": "pg"})));
    let out = ok(run(&h, &NotionConnector::new(), &cfg(), "get_page", json!({"page_id": "abc-123"}), false).await);
    assert_eq!(out["data"]["id"], "pg");
    assert_eq!(only_request(&h).url, "https://api.notion.com/v1/pages/abc-123");
}

// ---- Airtable ----------------------------------------------------------------------------------------

fn at() -> H {
    harness("airtable_token", "patABCDEF.123456")
}

#[tokio::test]
async fn airtable_list_follows_offsets() {
    let h = at();
    h.mock.push(MockResponse::json(200, json!({"records": [{"id": "r1"}], "offset": "off1"})));
    h.mock.push(MockResponse::json(200, json!({"records": [{"id": "r2"}]})));
    let out = ok(run(&h, &AirtableConnector::new(), &cfg(), "list_records", json!({"base_id": "app1", "table": "Tasks", "page_size": 50, "filter_by_formula": "{a}=1"}), false).await);
    assert_eq!(out["data"], json!([{"id": "r1"}, {"id": "r2"}]));
    let reqs = h.mock.requests();
    assert_eq!(reqs[0].url, "https://api.airtable.com/v0/app1/Tasks?pageSize=50&filterByFormula=%7Ba%7D%3D1");
    assert_eq!(reqs[1].url, "https://api.airtable.com/v0/app1/Tasks?pageSize=50&filterByFormula=%7Ba%7D%3D1&offset=off1");
    assert_eq!(reqs[0].header_value("authorization"), Some("Bearer patABCDEF.123456"));
}

#[tokio::test]
async fn airtable_get_create_update_and_limits() {
    let h = at();
    h.mock.push(MockResponse::json(200, json!({"id": "r1", "fields": {}})));
    ok(run(&h, &AirtableConnector::new(), &cfg(), "get_record", json!({"base_id": "app1", "table": "T", "record_id": "rec1"}), false).await);
    assert_eq!(only_request(&h).url, "https://api.airtable.com/v0/app1/T/rec1");

    let h = at();
    h.mock.push(MockResponse::json(200, json!({"records": [{"id": "rA"}, {"id": "rB"}]})));
    let out = ok(run(&h, &AirtableConnector::new(), &cfg(), "create_records", json!({"base_id": "app1", "table": "T", "records": [{"fields": {"a": 1}}, {"fields": {"a": 2}}]}), true).await);
    assert_eq!(out["data"], json!(["rA", "rB"]));
    let r = only_request(&h);
    assert_eq!((r.method, r.url.as_str()), (Method::Post, "https://api.airtable.com/v0/app1/T"));
    assert_eq!(r.json_body().unwrap(), json!({"records": [{"fields": {"a": 1}}, {"fields": {"a": 2}}]}));
    assert_eq!(r.header_value("idempotency-key"), Some("idem-1"));

    let h = at();
    h.mock.push(MockResponse::json(200, json!({"records": [{"id": "rA"}]})));
    ok(run(&h, &AirtableConnector::new(), &cfg(), "update_records", json!({"base_id": "app1", "table": "T", "records": [{"id": "rA", "fields": {}}]}), true).await);
    assert_eq!(only_request(&h).method, Method::Patch);

    let a = AirtableConnector::new();
    assert_eq!(fail_code(run(&h, &a, &cfg(), "create_records", json!({"base_id": "a", "table": "t", "records": vec![json!({}); 11]}), true).await).0, "INVALID_PARAMS");
    assert_eq!(fail_code(run(&h, &a, &cfg(), "create_records", json!({"base_id": "a", "table": "t", "records": []}), true).await).0, "INVALID_PARAMS");
    let huge = json!([{"fields": {"blob": "x".repeat(262_200)}}]);
    let (code, msg) = fail_code(run(&h, &a, &cfg(), "create_records", json!({"base_id": "a", "table": "t", "records": huge}), true).await);
    assert_eq!(code, "INVALID_PARAMS");
    assert!(msg.contains("request cap"));
    assert_eq!(fail_code(run(&h, &a, &cfg(), "list_records", json!({"base_id": "a/b", "table": "t"}), false).await).0, "INVALID_PARAMS");
}

// ---- Google Drive ---------------------------------------------------------------------------------------

fn gd() -> H {
    harness("google_oauth_token", "ya29.google-access-token-abc")
}

#[tokio::test]
async fn drive_list_get_and_download() {
    let h = gd();
    h.mock.push(MockResponse::json(200, json!({"files": [{"id": "f1"}], "nextPageToken": "tok2"})));
    h.mock.push(MockResponse::json(200, json!({"files": [{"id": "f2"}]})));
    let out = ok(run(&h, &GoogleDriveConnector::new(), &cfg(), "list_files", json!({"query": "name contains 'x'", "page_size": 10}), false).await);
    assert_eq!(out["data"], json!([{"id": "f1"}, {"id": "f2"}]));
    let reqs = h.mock.requests();
    let fields = "nextPageToken%2CincompleteSearch%2Cfiles%28id%2Cname%2CmimeType%2Csize%2CmodifiedTime%29";
    assert_eq!(reqs[0].url, format!("https://www.googleapis.com/drive/v3/files?pageSize=10&fields={fields}&q=name%20contains%20%27x%27"));
    assert!(reqs[1].url.ends_with("&pageToken=tok2"));
    assert_eq!(reqs[0].header_value("authorization"), Some("Bearer ya29.google-access-token-abc"));

    let h = gd();
    h.mock.push(MockResponse::json(200, json!({"id": "f1", "name": "n"})));
    ok(run(&h, &GoogleDriveConnector::new(), &cfg(), "get_file", json!({"file_id": "f1"}), false).await);
    assert_eq!(only_request(&h).url, "https://www.googleapis.com/drive/v3/files/f1?fields=id%2Cname%2CmimeType%2Csize%2CmodifiedTime");

    let h = gd();
    h.mock.push(MockResponse::text(200, "file-bytes"));
    let out = ok(run(&h, &GoogleDriveConnector::new(), &cfg(), "download_file", json!({"file_id": "f1"}), false).await);
    assert_eq!(out["data"], json!({"size_bytes": 10, "content_base64": "ZmlsZS1ieXRlcw=="}));
    assert_eq!(only_request(&h).url, "https://www.googleapis.com/drive/v3/files/f1?alt=media");
}

#[tokio::test]
async fn drive_incomplete_search_and_pagination_loop_flags() {
    let h = gd();
    h.mock.push(MockResponse::json(200, json!({"files": [], "incompleteSearch": true, "nextPageToken": "t"})));
    let out = ok(run(&h, &GoogleDriveConnector::new(), &cfg(), "list_files", json!({}), false).await);
    assert_eq!((out["incomplete_search"].clone(), out["truncated"].clone()), (json!(true), json!(true)));
    let h = gd();
    h.mock.push(MockResponse::json(200, json!({"files": [{"id": "1"}], "nextPageToken": "same"})));
    h.mock.push(MockResponse::json(200, json!({"files": [{"id": "2"}], "nextPageToken": "same"})));
    let out = ok(run(&h, &GoogleDriveConnector::new(), &cfg(), "list_files", json!({}), false).await);
    assert_eq!(out["pagination_loop"], true);
}

#[tokio::test]
async fn drive_download_respects_the_response_cap() {
    let h = gd();
    h.mock.push(MockResponse::text(200, "0123456789"));
    let mut c = cfg();
    c.max_response_bytes = Some(5);
    assert_eq!(fail_code(run(&h, &GoogleDriveConnector::new(), &c, "download_file", json!({"file_id": "f1"}), false).await).0, "RESPONSE_TOO_LARGE");
    // declared content-length refuses before reading
    let h = gd();
    h.mock.push(MockResponse::text(200, "0123456789").with_header("content-length", "999999999"));
    assert_eq!(fail_code(run(&h, &GoogleDriveConnector::new(), &cfg(), "download_file", json!({"file_id": "f1"}), false).await).0, "RESPONSE_TOO_LARGE");
}

#[tokio::test]
async fn drive_upload_builds_the_multipart_related_body() {
    let h = gd();
    h.mock.push(MockResponse::json(200, json!({"id": "new1", "name": "a.txt"})));
    let out = ok(run(&h, &GoogleDriveConnector::new(), &cfg(), "upload_text", json!({"name": "a.txt", "content": "hello", "parent_id": "p1", "file_id": "pre1"}), true).await);
    assert_eq!(out["data"], json!({"id": "new1", "name": "a.txt"}));
    let r = only_request(&h);
    assert_eq!((r.method, r.url.as_str()), (Method::Post, "https://www.googleapis.com/upload/drive/v3/files?uploadType=multipart&fields=id%2Cname"));
    let b = "nexura-connector-boundary-7c1e";
    assert_eq!(r.header_value("content-type"), Some(format!("multipart/related; boundary={b}").as_str()));
    let body = String::from_utf8(r.body.clone().unwrap().to_vec()).unwrap();
    let meta = r#"{"name":"a.txt","mimeType":"text/plain","id":"pre1","parents":["p1"]}"#;
    assert_eq!(body, format!("--{b}\r\nContent-Type: application/json; charset=UTF-8\r\n\r\n{meta}\r\n--{b}\r\nContent-Type: text/plain\r\n\r\nhello\r\n--{b}--"));
    assert_eq!(r.header_value("idempotency-key"), Some("idem-1"));
}

#[tokio::test]
async fn drive_upload_refuses_boundary_collisions_and_bad_input() {
    let h = gd();
    let d = GoogleDriveConnector::new();
    let (code, msg) = fail_code(run(&h, &d, &cfg(), "upload_text", json!({"name": "a", "content": "x nexura-connector-boundary-7c1e y"}), true).await);
    assert_eq!(code, "INVALID_PARAMS");
    assert!(msg.contains("boundary"));
    assert_eq!(fail_code(run(&h, &d, &cfg(), "upload_text", json!({"name": "nexura-connector-boundary-7c1e", "content": "x"}), true).await).0, "INVALID_PARAMS");
    assert_eq!(fail_code(run(&h, &d, &cfg(), "upload_text", json!({"name": "a", "content": "x", "mime_type": "text/plain\r\nX: y"}), true).await).0, "INVALID_PARAMS");
    assert_eq!(fail_code(run(&h, &d, &cfg(), "upload_text", json!({"name": "a", "content": "x".repeat(1_000_001)}), true).await).0, "INVALID_PARAMS");
    assert_eq!(fail_code(run(&h, &d, &cfg(), "get_file", json!({"file_id": "../x"}), false).await).0, "INVALID_PARAMS");
    assert!(h.mock.requests().is_empty());
}

#[tokio::test]
async fn drive_google_rate_limit_body_on_403_is_retried_for_reads() {
    let h = gd();
    h.mock.push(MockResponse::json(403, json!({"error": {"errors": [{"reason": "rateLimitExceeded"}]}})).with_header("retry-after", "1"));
    h.mock.push(MockResponse::json(200, json!({"id": "f"})));
    ok(run(&h, &GoogleDriveConnector::new(), &cfg(), "get_file", json!({"file_id": "f"}), false).await);
    assert_eq!(h.mock.requests().len(), 2);
    // a plain 403 is an auth failure
    let h = gd();
    h.mock.push(MockResponse::json(403, json!({"error": {"errors": [{"reason": "forbidden"}]}})));
    assert_eq!(fail_code(run(&h, &GoogleDriveConnector::new(), &cfg(), "get_file", json!({"file_id": "f"}), false).await).0, "AUTH_FAILED");
}

#[tokio::test]
async fn drive_refreshes_google_oauth_records_with_the_google_token_endpoint() {
    let rec = json!({"access_token": "old-access-token", "expires_at": NOW - 1.0, "refresh_token": "rt-google-1", "client_id": "gid", "client_secret": "gsecret-1"}).to_string();
    let h = harness("google_oauth_token", &rec);
    h.mock.push(MockResponse::json(200, json!({"access_token": "ya29.fresh", "expires_in": 3599})));
    h.mock.push(MockResponse::json(200, json!({"id": "f"})));
    ok(run(&h, &GoogleDriveConnector::new(), &cfg(), "get_file", json!({"file_id": "f"}), false).await);
    let reqs = h.mock.requests();
    assert_eq!(reqs[0].url, "https://oauth2.googleapis.com/token");
    assert_eq!(reqs[1].header_value("authorization"), Some("Bearer ya29.fresh"));
}

// ---- Google Sheets ----------------------------------------------------------------------------------------

#[tokio::test]
async fn sheets_read_range_encodes_the_range() {
    let h = gd();
    h.mock.push(MockResponse::json(200, json!({"values": [["a", 1], ["b", 2], ["c", 3]]})));
    let out = ok(run(&h, &GoogleSheetsConnector::new(), &cfg(), "read_range", json!({"spreadsheet_id": "sid1", "range": "Sheet 1!A1:B3", "max_items": 2}), false).await);
    assert_eq!(out["data"], json!([["a", 1], ["b", 2]]));
    assert_eq!(out["truncated"], true);
    assert_eq!(only_request(&h).url, "https://sheets.googleapis.com/v4/spreadsheets/sid1/values/Sheet%201%21A1%3AB3");
    let h = gd();
    h.mock.push(MockResponse::json(200, json!({})));
    let out = ok(run(&h, &GoogleSheetsConnector::new(), &cfg(), "read_range", json!({"spreadsheet_id": "sid1", "range": "A1"}), false).await);
    assert_eq!(out["data"], json!([]));
}

#[tokio::test]
async fn sheets_append_and_update() {
    let h = gd();
    h.mock.push(MockResponse::json(200, json!({"updates": {"updatedRange": "Sheet1!A5:B5", "updatedRows": 1}})));
    let out = ok(run(&h, &GoogleSheetsConnector::new(), &cfg(), "append_rows", json!({"spreadsheet_id": "sid1", "range": "Sheet1!A1", "values": [["x", 1, true, null]]}), true).await);
    assert_eq!(out["data"], json!({"updated_range": "Sheet1!A5:B5", "updated_rows": 1}));
    let r = only_request(&h);
    assert_eq!(r.method, Method::Post);
    assert_eq!(r.url, "https://sheets.googleapis.com/v4/spreadsheets/sid1/values/Sheet1%21A1:append?valueInputOption=USER_ENTERED&insertDataOption=INSERT_ROWS");
    assert_eq!(r.json_body().unwrap(), json!({"values": [["x", 1, true, null]]}));
    assert_eq!(r.header_value("idempotency-key"), Some("idem-1"));

    let h = gd();
    h.mock.push(MockResponse::json(200, json!({"updatedRange": "Sheet1!A1:A1", "updatedCells": 1})));
    let out = ok(run(&h, &GoogleSheetsConnector::new(), &cfg(), "update_range", json!({"spreadsheet_id": "sid1", "range": "Sheet1!A1", "values": [["v"]]}), true).await);
    assert_eq!(out["data"], json!({"updated_range": "Sheet1!A1:A1", "updated_cells": 1}));
    let r = only_request(&h);
    assert_eq!((r.method, r.url.as_str()), (Method::Put, "https://sheets.googleapis.com/v4/spreadsheets/sid1/values/Sheet1%21A1?valueInputOption=USER_ENTERED"));
    assert_eq!(r.json_body().unwrap(), json!({"range": "Sheet1!A1", "values": [["v"]]}));
}

#[tokio::test]
async fn sheets_limits() {
    let h = gd();
    let s = GoogleSheetsConnector::new();
    let rows: Vec<Value> = vec![json!(["x"]); 1001];
    assert_eq!(fail_code(run(&h, &s, &cfg(), "append_rows", json!({"spreadsheet_id": "s", "range": "A1", "values": rows}), true).await).0, "INVALID_PARAMS");
    assert_eq!(fail_code(run(&h, &s, &cfg(), "append_rows", json!({"spreadsheet_id": "s", "range": "A1", "values": []}), true).await).0, "INVALID_PARAMS");
    assert_eq!(fail_code(run(&h, &s, &cfg(), "append_rows", json!({"spreadsheet_id": "s", "range": "A1", "values": [[{"nested": 1}]]}), true).await).0, "INVALID_PARAMS");
    assert_eq!(fail_code(run(&h, &s, &cfg(), "read_range", json!({"spreadsheet_id": "s", "range": "x".repeat(201)}), false).await).0, "INVALID_PARAMS");
    assert_eq!(fail_code(run(&h, &s, &cfg(), "update_range", json!({"spreadsheet_id": "s", "range": "A1", "values": [["a"]]}), false).await).0, "APPROVAL_REQUIRED");
}
