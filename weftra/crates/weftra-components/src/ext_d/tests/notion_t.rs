use super::*;

fn assert_notion(r: &HttpRequest, method: M, url: &str) {
    assert_eq!(r.method, method);
    assert_eq!(r.url, url);
    assert_eq!(r.header_value("authorization"), Some("Bearer ntn-secret"));
    assert_eq!(r.header_value("notion-version"), Some("2022-06-28"));
}

fn ins(extra: Vec<(&str, FlowValue)>) -> indexmap::IndexMap<String, FlowValue> {
    let mut v = vec![("notion_secret", secret("ntn-secret"))];
    v.extend(extra);
    inp(v)
}

#[tokio::test]
async fn search_and_list_pages() {
    let m = MockTransport::new();
    m.push(json_ok(json!({"results": [
        {"object": "page", "id": "p1", "url": "https://notion.so/p1", "last_edited_time": "2024-01-01"},
        {"object": "database", "id": "d1", "title": [{"plain_text": "Tasks"}], "last_edited_time": "2024-01-02"},
        {"object": "database", "id": "d2", "title": [], "last_edited_time": "2024-01-03"}]})));
    let d = list_data(run(&m, "NotionSearch", "api_run_model", ins(vec![("query", t("plan")), ("filter_value", t("database"))])).await.unwrap());
    assert_eq!(d[0].data["title_or_url"], "https://notion.so/p1");
    assert_eq!(d[1].data["title_or_url"], "Tasks");
    assert_eq!(d[2].data["title_or_url"], "N/A");
    assert!(d[0].get_text().starts_with("id: p1\ntitle_or_url: https://notion.so/p1\ntype: page"));
    let r = get(&m, 0);
    assert_notion(&r, M::Post, "https://api.notion.com/v1/search");
    assert_eq!(body(&r), json!({"query": "plan", "filter": {"value": "database", "property": "object"}, "sort": {"direction": "descending", "timestamp": "last_edited_time"}}));

    let m = MockTransport::new();
    m.push(json_ok(json!({"results": [{"id": "x", "url": "u", "created_time": "c", "last_edited_time": "l", "properties": {"Name": {"title": []}}}]})));
    let d = list_data(run(&m, "NotionListPages", "api_run_model", ins(vec![("database_id", t("db-123")), ("query_json", t("{\"filter\": {\"property\": \"S\"}}"))])).await.unwrap());
    assert_eq!(d[0].data["properties"], json!({"Name": {"title": []}}));
    assert_notion(&get(&m, 0), M::Post, "https://api.notion.com/v1/databases/db-123/query");
    assert_eq!(body(&get(&m, 0)), json!({"filter": {"property": "S"}}));
    // bad JSON never reaches the API, API errors become text, ids cannot escape the path
    let d = list_data(run(&m, "NotionListPages", "api_run_model", ins(vec![("database_id", t("db")), ("query_json", t("{nope"))])).await.unwrap());
    assert!(d[0].get_text().starts_with("Invalid JSON format for query"));
    assert_eq!(m.requests().len(), 1);
    let e = run(&m, "NotionListPages", "api_run_model", ins(vec![("database_id", t("../users"))])).await.unwrap_err().to_string();
    assert!(e.contains("not a valid Notion id"));
    let m = MockTransport::new();
    m.push(MockResponse::text(401, "unauthorized ntn-secret"));
    let d = list_data(run(&m, "NotionListPages", "api_run_model", ins(vec![("database_id", t("db"))])).await.unwrap());
    assert!(d[0].get_text().contains("401") && !d[0].get_text().contains("ntn-secret"));
}

#[tokio::test]
async fn create_update_and_tools() {
    let m = MockTransport::new();
    m.push(json_ok(json!({"id": "np", "properties": {"Name": "x"}})));
    let d = data(run(&m, "NotionPageCreator", "api_run_model", ins(vec![("database_id", t("db1")), ("properties_json", t("{\"Name\": {\"title\": []}}"))])).await.unwrap());
    assert!(d.get_text().starts_with("Created page properties:\nName:"));
    assert_eq!(d.data["id"], "np");
    let r = get(&m, 0);
    assert_notion(&r, M::Post, "https://api.notion.com/v1/pages");
    assert_eq!(body(&r), json!({"parent": {"database_id": "db1"}, "properties": {"Name": {"title": []}}}));
    let d = data(run(&m, "NotionPageCreator", "api_run_model", ins(vec![("database_id", t("db1"))])).await.unwrap());
    assert_eq!(d.get_text(), "Invalid input. Please provide 'database_id' and 'properties_json'.");

    let m = MockTransport::new();
    m.push(json_ok(json!({"id": "pg", "properties": {"S": "Done"}})));
    let d = data(run(&m, "NotionPageUpdate", "api_run_model", ins(vec![("page_id", t("pg")), ("properties", t("{\"S\": {\"select\": {\"name\": \"Done\"}}}"))])).await.unwrap());
    assert!(d.get_text().starts_with("Updated page properties:"));
    assert_notion(&get(&m, 0), M::Patch, "https://api.notion.com/v1/pages/pg");
    assert_eq!(body(&get(&m, 0)), json!({"properties": {"S": {"select": {"name": "Done"}}}}));

    // the tool variant runs the same request with the call arguments
    let m = MockTransport::new();
    m.push(json_ok(json!({"id": "n", "properties": {}})));
    let FlowValue::Tools(tools) = run(&m, "NotionPageCreator", "api_build_tool", ins(vec![])).await.unwrap() else { panic!() };
    assert_eq!(tools[0].name(), "create_notion_page");
    let o = tools[0].call(json!({"database_id": "dbx", "properties_json": "{}"}), &Default::default()).await.unwrap();
    assert!(!o.is_error);
    assert_eq!(body(&get(&m, 0))["parent"], json!({"database_id": "dbx"}));
}

#[tokio::test]
async fn users_dbprops_and_page_content() {
    let m = MockTransport::new();
    m.push(json_ok(json!({"results": [{"id": "u1", "type": "person", "name": "Ada", "avatar_url": null}]})));
    let d = list_data(run(&m, "NotionUserList", "api_run_model", ins(vec![])).await.unwrap());
    assert_notion(&get(&m, 0), M::Get, "https://api.notion.com/v1/users");
    assert!(d[0].get_text().starts_with("User:\nId: u1\nType: person\nName: Ada\nAvatar Url: \n"));

    let m = MockTransport::new();
    m.push(json_ok(json!({"properties": {"Name": {"type": "title"}}})));
    let d = data(run(&m, "NotionDatabaseProperties", "api_run_model", ins(vec![("database_id", t("db9"))])).await.unwrap());
    assert_eq!(d.data["Name"], json!({"type": "title"}));
    assert_notion(&get(&m, 0), M::Get, "https://api.notion.com/v1/databases/db9");

    let m = MockTransport::new();
    m.push(json_ok(json!({"results": [
        {"type": "heading_1", "heading_1": {"rich_text": [{"plain_text": "Title"}]}},
        {"type": "paragraph", "paragraph": {"rich_text": [{"plain_text": "Hello "}, {"plain_text": "world"}]}},
        {"type": "bulleted_list_item", "bulleted_list_item": {"rich_text": [{"plain_text": "one"}]}},
        {"type": "divider", "divider": {}},
        {"type": "image", "image": {"external": {"url": "https://i/x.png"}}}]})));
    let d = data(run(&m, "NotionPageContent", "api_run_model", ins(vec![("page_id", t("pg1"))])).await.unwrap());
    assert_eq!(d.data["content"], "Title\n\nHello world\n\none\n---\n\n[Image: https://i/x.png]");
    assert_notion(&get(&m, 0), M::Get, "https://api.notion.com/v1/blocks/pg1/children?page_size=100");
}

#[tokio::test]
async fn add_content_converts_markdown_to_blocks() {
    let m = MockTransport::new();
    m.push(json_ok(json!({"results": []})));
    let md = "# Big\n\nSome *text*\n\n- item\n- [x] done\n- [ ] todo\n\n1. first\n\n> quote\n\n---\n\n```rust\nlet x = 1;\n```\n\n| a | b |\n|---|---|\n| 1 | 2 |\n\n![alt](https://i/p.png)";
    run(&m, "AddContentToPage", "api_run_model", ins(vec![("markdown_text", t(md)), ("block_id", t("page-1"))])).await.unwrap();
    let r = get(&m, 0);
    assert_notion(&r, M::Patch, "https://api.notion.com/v1/blocks/page-1/children");
    let kinds: Vec<String> = body(&r)["children"].as_array().unwrap().iter().map(|b| b["type"].as_str().unwrap().to_owned()).collect();
    assert_eq!(kinds, ["heading_1", "paragraph", "bulleted_list_item", "to_do", "to_do", "numbered_list_item", "quote", "divider", "code", "table", "table_row", "table_row", "image"]);
    let b = body(&r);
    let ch = b["children"].as_array().unwrap();
    assert_eq!(ch[3]["to_do"]["checked"], true);
    assert_eq!(ch[4]["to_do"]["checked"], false);
    assert_eq!(ch[8]["code"]["language"], "rust");
    assert_eq!(ch[8]["code"]["rich_text"][0]["text"]["content"], "let x = 1;");
    assert_eq!(ch[9]["table"], json!({"table_width": 2, "has_column_header": true, "has_row_header": false}));
    assert_eq!(ch[11]["table_row"]["cells"][0][1]["text"]["content"], "2");
    assert_eq!(ch[12]["image"]["external"]["url"], "https://i/p.png");
}
