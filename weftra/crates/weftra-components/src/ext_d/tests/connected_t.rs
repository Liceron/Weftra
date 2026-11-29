//! Connection-backed components: the token comes from the `connection` variable and is sent as a Bearer header.

use super::*;

fn bearer(r: &HttpRequest, tok: &str) {
    assert_eq!(r.header_value("authorization"), Some(format!("Bearer {tok}").as_str()), "{}", r.url);
}

fn dd(v: Value) -> FlowValue {
    FlowValue::Data(weftra_core::value::Data::from_map(v.as_object().unwrap().clone()))
}

#[tokio::test]
async fn slack_post_react_canvas() {
    let m = MockTransport::new();
    m.push(json_ok(json!({"ok": true, "channel": "C1", "ts": "1.2", "message": {"text": "hi"}})));
    let d = data(
        run(&m, "SlackPostAsApp", "message", inp(vec![("connection", secret("xoxb-bot")), ("channel", t("#general")), ("text", t("hi")), ("thread_ts", t("9.9")), ("reply_broadcast", t("true")), ("blocks", FlowValue::List(vec![dd(json!({"type": "divider"})), FlowValue::Null])), ("unfurl_links", t("false"))])).await.unwrap(),
    );
    assert_eq!(d.data["ts"], "1.2");
    let r = get(&m, 0);
    assert_eq!((r.method, r.url.as_str()), (M::Post, "https://slack.com/api/chat.postMessage"));
    bearer(&r, "xoxb-bot");
    assert_eq!(body(&r), json!({"channel": "#general", "text": "hi", "thread_ts": "9.9", "reply_broadcast": true, "blocks": [{"type": "divider"}], "unfurl_links": false}));
    // identity guard: a user token cannot post as the app, an app-level token never works
    let e = run(&m, "SlackPostAsApp", "message", inp(vec![("connection", secret("xoxp-user")), ("channel", t("C")), ("text", t("x"))])).await.unwrap_err().to_string();
    assert!(e.contains("holds a user token; this action requires a bot token"), "{e}");
    let e = run(&m, "SlackSendAsUser", "message", inp(vec![("connection", secret("xapp-1")), ("channel", t("C")), ("text", t("x"))])).await.unwrap_err().to_string();
    assert!(e.contains("app-level token"), "{e}");
    let e = run(&m, "SlackSendAsUser", "message", inp(vec![("connection", secret("weird")), ("channel", t("C")), ("text", t("x"))])).await.unwrap_err().to_string();
    assert!(e.contains("could not be verified"), "{e}");
    assert_eq!(m.requests().len(), 1);
    // Slack's ok:false body becomes an error without the token
    let m = MockTransport::new();
    m.push(json_ok(json!({"ok": false, "error": "channel_not_found"})));
    let e = run(&m, "SlackSendAsUser", "message", inp(vec![("connection", secret("xoxp-user")), ("channel", t("C")), ("text", t("x"))])).await.unwrap_err().to_string();
    assert!(e.contains("channel_not_found") && !e.contains("xoxp-user"), "{e}");

    let m = MockTransport::new();
    m.push(json_ok(json!({"ok": true})));
    let d = data(run(&m, "SlackAddReaction", "result", inp(vec![("connection", secret("xoxb-bot")), ("channel", t("C1")), ("timestamp", t("1.2")), ("emoji_name", t(":thumbsup:"))])).await.unwrap());
    assert_eq!(d.data, json!({"ok": true, "channel": "C1", "timestamp": "1.2", "name": "thumbsup"}).as_object().unwrap().clone());
    assert_eq!(get(&m, 0).url, "https://slack.com/api/reactions.add");

    let m = MockTransport::new();
    m.push(json_ok(json!({"ok": true, "canvas_id": "F123"})));
    let d = data(run(&m, "SlackCanvas", "canvas", inp(vec![("connection", secret("xoxp-u")), ("title", t("Plan")), ("markdown", t("# hi")), ("channel_id", t("C9"))])).await.unwrap());
    assert_eq!(d.data["canvas_id"], "F123");
    assert_eq!(body(&get(&m, 0)), json!({"document_content": {"type": "markdown", "markdown": "# hi"}, "title": "Plan", "channel_id": "C9"}));
    assert_eq!(get(&m, 0).url, "https://slack.com/api/canvases.create");
}

#[tokio::test]
async fn slack_reads() {
    let m = MockTransport::new();
    m.push(json_ok(json!({"ok": true, "members": ["U1", "U2"], "response_metadata": {"next_cursor": "NC"}})));
    m.push(json_ok(json!({"ok": true, "members": ["U1"], "response_metadata": {"next_cursor": "NC"}})));
    m.push(json_ok(json!({"ok": true, "user": {"id": "U1", "name": "ada", "real_name": "Ada L", "is_bot": false, "profile": {"display_name": "ada!"}}})));
    let ins = |extra: Vec<(&str, FlowValue)>| {
        let mut v = vec![("connection", secret("xoxb-bot")), ("channel", t("C1")), ("limit", t("2"))];
        v.extend(extra);
        inp(v)
    };
    let d = list_data(run(&m, "SlackListChannelMembers", "members", ins(vec![])).await.unwrap());
    assert_eq!(d.iter().map(|x| x.data["id"].clone()).collect::<Vec<_>>(), [json!("U1"), json!("U2")]);
    assert_eq!(get(&m, 0).url, "https://slack.com/api/conversations.members?channel=C1&limit=2");
    bearer(&get(&m, 0), "xoxb-bot");
    let p = data(run(&m, "SlackListChannelMembers", "pagination", ins(vec![])).await.unwrap());
    assert_eq!(p.data["next_cursor"], "NC");
    let m2 = MockTransport::new();
    m2.push(json_ok(json!({"ok": true, "members": ["U1"]})));
    m2.push(json_ok(json!({"ok": true, "user": {"id": "U1", "name": "ada", "real_name": "Ada L", "is_bot": false, "profile": {"display_name": "ada!"}}})));
    let d = list_data(run(&m2, "SlackListChannelMembers", "members", ins(vec![("resolve_names", t("true"))])).await.unwrap());
    assert_eq!(d[0].data["real_name"], "Ada L");
    assert_eq!(d[0].data["display_name"], "ada!");
    assert_eq!(get(&m2, 1).url, "https://slack.com/api/users.info?user=U1");

    let m = MockTransport::new();
    m.push(json_ok(json!({"ok": true, "messages": [{"ts": "1.0", "text": "root"}, {"ts": "1.1", "text": "reply"}], "has_more": true, "response_metadata": {"next_cursor": "N2"}})));
    m.push(json_ok(json!({"ok": true, "messages": [], "has_more": true, "response_metadata": {"next_cursor": "N2"}})));
    let ins = || inp(vec![("connection", secret("xoxp-u")), ("channel", t("C1")), ("ts", t("1.0")), ("oldest", t("0.5"))]);
    assert_eq!(list_data(run(&m, "SlackReadThread", "messages", ins()).await.unwrap()).len(), 2);
    assert_eq!(get(&m, 0).url, "https://slack.com/api/conversations.replies?channel=C1&ts=1.0&oldest=0.5");
    let p = data(run(&m, "SlackReadThread", "pagination", ins()).await.unwrap());
    assert_eq!((p.data["has_more"].clone(), p.data["next_cursor"].clone()), (json!(true), json!("N2")));
    let e = run(&m, "SlackReadThread", "messages", inp(vec![("connection", secret("xoxp-u")), ("channel", t("C")), ("ts", t("1")), ("limit", t("-1"))])).await.unwrap_err().to_string();
    assert!(e.contains("must be positive"));

    let m = MockTransport::new();
    m.push(json_ok(json!({"ok": true, "messages": {"matches": [{"text": "found"}], "pagination": {"total_count": 1}}, "response_metadata": {"next_cursor": "S2"}})));
    let d = list_data(run(&m, "SlackSearch", "matches", inp(vec![("connection", secret("xoxp-u")), ("query", t("in:#general hello")), ("count", t("5")), ("sort", t("timestamp"))])).await.unwrap());
    assert_eq!(d[0].data["text"], "found");
    assert_eq!(get(&m, 0).url, "https://slack.com/api/search.messages?query=in%3A%23general+hello&count=5&sort=timestamp&sort_dir=desc&cursor=%2A");
    let e = run(&m, "SlackSearch", "matches", inp(vec![("connection", secret("xoxp-u")), ("query", t("x")), ("count", t("500"))])).await.unwrap_err().to_string();
    assert!(e.contains("between 1 and 100"));
}

#[tokio::test]
async fn gmail_send_builds_the_mime_message() {
    let m = MockTransport::new();
    m.push(json_ok(json!({"id": "m1", "threadId": "t1"})));
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("note.txt"), "attached text").unwrap();
    let o = opts(&m).with_file_root(dir.path());
    let d = data(
        run_with(
            o,
            "GmailSendComponent",
            "message",
            inp(vec![
                ("connection", secret("ya29.token")),
                ("to", FlowValue::List(vec![t("a@x.com"), t("b@x.com, c@x.com")])),
                ("cc", t("d@x.com")),
                ("subject", t("Grüße")),
                ("body", t("<b>hi</b>")),
                ("body_is_html", t("true")),
                ("attachments", FlowValue::List(vec![t("note.txt")])),
                ("thread_id", t("t1")),
                ("in_reply_to", t("<orig@x>")),
            ]),
        )
        .await
        .unwrap(),
    );
    assert_eq!(d.data["id"], "m1");
    let r = get(&m, 0);
    assert_eq!(r.url, "https://gmail.googleapis.com/gmail/v1/users/me/messages/send");
    bearer(&r, "ya29.token");
    let b = body(&r);
    assert_eq!(b["threadId"], "t1");
    use base64::Engine as _;
    let raw = String::from_utf8(base64::engine::general_purpose::URL_SAFE.decode(b["raw"].as_str().unwrap()).unwrap()).unwrap();
    for needle in ["To: a@x.com, b@x.com, c@x.com\r\n", "Cc: d@x.com\r\n", "Subject: =?UTF-8?B?", "In-Reply-To: <orig@x>\r\nReferences: <orig@x>\r\n", "multipart/mixed", "multipart/alternative", "text/html", "filename=\"note.txt\""] {
        assert!(raw.contains(needle), "missing {needle:?} in\n{raw}");
    }
    assert!(raw.contains(&base64::engine::general_purpose::STANDARD.encode("attached text")));
    // validation happens before any request
    let m = MockTransport::new();
    let e = run(&m, "GmailSendComponent", "message", inp(vec![("connection", secret("t")), ("to", t("a@x.com")), ("subject", t("s\r\nBcc: evil@x.com")), ("body", t("b"))])).await.unwrap_err().to_string();
    assert!(e.contains("line breaks"));
    let e = run(&m, "GmailSendComponent", "message", inp(vec![("connection", secret("t")), ("to", t("a@x.com")), ("subject", t("s")), ("body", t("b")), ("thread_id", t("t"))])).await.unwrap_err().to_string();
    assert!(e.contains("In Reply To"));
    assert!(m.requests().is_empty());
}

#[tokio::test]
async fn google_calendar_and_drive() {
    let m = MockTransport::new();
    m.push(json_ok(json!({"id": "ev1", "htmlLink": "l"})));
    let d = data(
        run(&m, "GoogleCalendarCreateComponent", "event", inp(vec![("connection", secret("ya29")), ("calendar_id", t("team@group.calendar.google.com")), ("summary", t("Sync")), ("start_time", t("2026-09-01")), ("end_time", t("2026-09-02")), ("attendees", t("a@x.com, b@x.com")), ("send_updates", t("all")), ("time_zone", t("Europe/Berlin")), ("recurrence", t("RRULE:FREQ=WEEKLY;COUNT=4")), ("conference_data_version", t("1"))])).await.unwrap(),
    );
    assert_eq!(d.data["id"], "ev1");
    let r = get(&m, 0);
    assert_eq!(r.url, "https://www.googleapis.com/calendar/v3/calendars/team%40group.calendar.google.com/events?sendUpdates=all&conferenceDataVersion=1");
    bearer(&r, "ya29");
    assert_eq!(body(&r), json!({"summary": "Sync", "start": {"date": "2026-09-01", "timeZone": "Europe/Berlin"}, "end": {"date": "2026-09-02", "timeZone": "Europe/Berlin"}, "attendees": [{"email": "a@x.com"}, {"email": "b@x.com"}], "recurrence": ["RRULE:FREQ=WEEKLY;COUNT=4"]}));
    let e = run(&m, "GoogleCalendarCreateComponent", "event", inp(vec![("connection", secret("t")), ("summary", t("s")), ("start_time", t("2026-09-01T10:00:00Z")), ("end_time", t("2026-09-01T11:00:00Z")), ("recurrence", t("RRULE:FREQ=DAILY"))])).await.unwrap_err().to_string();
    assert!(e.contains("time_zone is required"));

    let m = MockTransport::new();
    m.push(json_ok(json!({"items": [{"id": "e1", "summary": "A"}], "nextPageToken": "P2", "timeZone": "UTC"})));
    m.push(json_ok(json!({"items": [], "nextSyncToken": "S"})));
    let ins = || inp(vec![("connection", secret("ya29")), ("time_min", t("2026-01-01T00:00:00Z")), ("query", t("sync")), ("max_results", t("10"))]);
    let tb = table(run(&m, "GoogleCalendarListComponent", "events", ins()).await.unwrap());
    assert_eq!(tb.rows[0]["summary"], "A");
    assert_eq!(get(&m, 0).url, "https://www.googleapis.com/calendar/v3/calendars/primary/events?maxResults=10&singleEvents=true&orderBy=startTime&timeMin=2026-01-01T00%3A00%3A00Z&q=sync");
    let l = data(run(&m, "GoogleCalendarListComponent", "listing", ins()).await.unwrap());
    assert_eq!(l.data["next_sync_token"], "S");
    let e = run(&m, "GoogleCalendarListComponent", "events", inp(vec![("connection", secret("t")), ("single_events", t("false"))])).await.unwrap_err().to_string();
    assert!(e.contains("requires 'Expand Recurring Events'"));

    let m = MockTransport::new();
    m.push(json_ok(json!({"files": [{"id": "f1", "name": "r.pdf"}], "nextPageToken": "N", "incompleteSearch": false})));
    let tb = table(run(&m, "GoogleDriveListComponent", "files", inp(vec![("connection", secret("ya29")), ("query", t("name contains 'report'")), ("page_size", t("5")), ("include_shared_drives", t("true"))])).await.unwrap());
    assert_eq!(tb.rows[0]["name"], "r.pdf");
    let u = get(&m, 0).url;
    assert!(u.starts_with("https://www.googleapis.com/drive/v3/files?pageSize=5&fields=nextPageToken%2C+incompleteSearch%2C+files%28id%2C+name%2C+mimeType%2C+modifiedTime%2C+size%2C+webViewLink%29&q=name+contains+%27report%27"), "{u}");
    assert!(u.ends_with("includeItemsFromAllDrives=true&supportsAllDrives=true"));

    // fetch: media download of a text file, export of a Google Doc, and the export requirement
    let m = MockTransport::new();
    m.push(json_ok(json!({"id": "f1", "name": "a.txt", "mimeType": "text/plain", "size": "5"})));
    m.push(MockResponse::text(200, "hello"));
    let d = data(run(&m, "GoogleDriveFetchComponent", "file", inp(vec![("connection", secret("ya29")), ("file_id", t("f1"))])).await.unwrap());
    assert_eq!((d.data["content"].clone(), d.data["content_encoding"].clone(), d.data["exported"].clone()), (json!("hello"), json!("utf-8"), json!(false)));
    assert_eq!(get(&m, 1).url, "https://www.googleapis.com/drive/v3/files/f1?alt=media");
    let m = MockTransport::new();
    m.push(json_ok(json!({"id": "d1", "name": "Doc", "mimeType": "application/vnd.google-apps.document"})));
    let e = run(&m, "GoogleDriveFetchComponent", "file", inp(vec![("connection", secret("t")), ("file_id", t("d1"))])).await.unwrap_err().to_string();
    assert!(e.contains("require an export format"));
    let m = MockTransport::new();
    m.push(json_ok(json!({"id": "d1", "name": "Doc", "mimeType": "application/vnd.google-apps.document"})));
    m.push(MockResponse::text(200, "exported text"));
    let d = data(run(&m, "GoogleDriveFetchComponent", "file", inp(vec![("connection", secret("t")), ("file_id", t("d1")), ("export_mime_type", t("text/plain"))])).await.unwrap());
    assert_eq!(d.data["exported"], true);
    assert_eq!(get(&m, 1).url, "https://www.googleapis.com/drive/v3/files/d1/export?mimeType=text%2Fplain");
    // an auth record JSON works as the connection value
    let m = MockTransport::new();
    m.push(json_ok(json!({"files": []})));
    run(&m, "GoogleDriveListComponent", "files", inp(vec![("connection", secret("{\"access_token\": \"ya29.rec\", \"refresh_token\": \"r\"}"))])).await.unwrap();
    bearer(&get(&m, 0), "ya29.rec");
}

#[tokio::test]
async fn bigquery_with_a_service_account() {
    let pem = include_str!("../../../tests/fixtures/ext_d/throwaway_sa_key.pem");
    let sa = json!({"type": "service_account", "project_id": "my-proj", "private_key_id": "k1", "private_key": pem, "client_email": "sa@my-proj.iam.gserviceaccount.com", "token_uri": "https://oauth2.googleapis.com/token"}).to_string();
    let m = MockTransport::new();
    m.push(json_ok(json!({"access_token": "ya29.sa-token", "expires_in": 3600, "token_type": "Bearer"})));
    m.push(json_ok(json!({"jobComplete": false, "jobReference": {"jobId": "job1", "location": "EU"}})));
    m.push(json_ok(json!({"jobComplete": true, "jobReference": {"jobId": "job1", "location": "EU"}, "schema": {"fields": [{"name": "n", "type": "INTEGER"}, {"name": "label", "type": "STRING"}, {"name": "ok", "type": "BOOLEAN"}, {"name": "x", "type": "FLOAT"}]}, "rows": [{"f": [{"v": "7"}, {"v": "seven"}, {"v": "true"}, {"v": "1.5"}]}, {"f": [{"v": "8"}, {"v": null}, {"v": "false"}, {"v": "2"}]}]})));
    let tb = table(run(&m, "BigQueryExecutor", "query_results", inp(vec![("service_account_json_file", secret(&sa)), ("query", t("```sql\nSELECT n FROM `p.d.t`\n```"))])).await.unwrap());
    assert_eq!(tb.rows[0]["n"], 7);
    assert_eq!(tb.rows[0]["ok"], true);
    assert_eq!(tb.rows[0]["x"], 1.5);
    assert_eq!(tb.rows[1]["label"], Value::Null);
    let tok = get(&m, 0);
    assert_eq!(tok.url, "https://oauth2.googleapis.com/token");
    assert!(String::from_utf8_lossy(tok.body.as_ref().unwrap()).contains("jwt-bearer"));
    let q = get(&m, 1);
    assert_eq!(q.url, "https://bigquery.googleapis.com/bigquery/v2/projects/my-proj/queries");
    bearer(&q, "ya29.sa-token");
    assert_eq!(body(&q)["query"], "SELECT n FROM p.d.t");
    assert_eq!(body(&q)["useLegacySql"], false);
    assert_eq!(get(&m, 2).url, "https://bigquery.googleapis.com/bigquery/v2/projects/my-proj/queries/job1?location=EU&maxResults=10000");
    // writes are refused before any token request, and a missing project id is reported
    let m = MockTransport::new();
    let e = run(&m, "BigQueryExecutor", "query_results", inp(vec![("service_account_json_file", secret(&sa)), ("query", t("DROP TABLE d.t"))])).await.unwrap_err().to_string();
    assert!(e.contains("read-only"), "{e}");
    assert!(m.requests().is_empty());
    let e = run(&m, "BigQueryExecutor", "query_results", inp(vec![("service_account_json_file", secret("{\"type\": \"service_account\"}")), ("query", t("SELECT 1"))])).await.unwrap_err().to_string();
    assert!(e.contains("No project_id"));
}

#[tokio::test]
async fn outlook_mail_and_calendar() {
    let m = MockTransport::new();
    m.push(MockResponse::text(202, ""));
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), "data").unwrap();
    let d = data(
        run_with(opts(&m).with_file_root(dir.path()), "OutlookSendMail", "result", inp(vec![("connection", secret("eyJ.graph")), ("to", t("a@x.com, b@x.com")), ("cc", FlowValue::List(vec![t("c@x.com")])), ("subject", t("Hi")), ("body", t("<p>x</p>")), ("body_is_html", t("true")), ("attachments", FlowValue::List(vec![t("a.txt")])), ("save_to_sent_items", t("false"))])).await.unwrap(),
    );
    assert_eq!((d.data["accepted"].clone(), d.data["attachment_count"].clone(), d.data["saved_to_sent_items"].clone()), (json!(true), json!(1), json!(false)));
    let r = get(&m, 0);
    assert_eq!(r.url, "https://graph.microsoft.com/v1.0/me/sendMail");
    bearer(&r, "eyJ.graph");
    let b = body(&r);
    assert_eq!(b["saveToSentItems"], false);
    assert_eq!(b["message"]["body"], json!({"contentType": "html", "content": "<p>x</p>"}));
    assert_eq!(b["message"]["toRecipients"][1]["emailAddress"]["address"], "b@x.com");
    assert_eq!(b["message"]["attachments"][0]["name"], "a.txt");
    assert_eq!(b["message"]["attachments"][0]["contentBytes"], "ZGF0YQ==");

    // search: paging until the budget is met, the next link stays unfollowed; $search and $filter do not mix
    let m = MockTransport::new();
    m.push(json_ok(json!({"value": [{"id": "1"}, {"id": "2"}], "@odata.nextLink": "https://graph.microsoft.com/v1.0/me/messages?$skiptoken=a"})));
    m.push(json_ok(json!({"value": [{"id": "3"}], "@odata.nextLink": "https://graph.microsoft.com/v1.0/me/messages?$skiptoken=b"})));
    let ins = || inp(vec![("connection", secret("tok")), ("search", t("invoice")), ("top", t("3")), ("select", t("subject,from")), ("include_body", t("true"))]);
    let d = list_data(run(&m, "OutlookSearchMail", "messages", ins()).await.unwrap());
    assert_eq!(d.len(), 3);
    let r = get(&m, 0);
    assert_eq!(r.url, "https://graph.microsoft.com/v1.0/me/messages?$top=3&$select=subject%2Cfrom&$search=%22invoice%22");
    assert_eq!(r.header_value("prefer"), Some("outlook.body-content-type=text"));
    assert_eq!(get(&m, 1).url, "https://graph.microsoft.com/v1.0/me/messages?$skiptoken=a");
    let m2 = MockTransport::new();
    m2.push(json_ok(json!({"value": [{"id": "1"}], "@odata.nextLink": "https://graph.microsoft.com/v1.0/me/messages?$skiptoken=z"})));
    let FlowValue::Message(nl) = run(&m2, "OutlookSearchMail", "next_link", inp(vec![("connection", secret("tok")), ("top", t("1"))])).await.unwrap() else { panic!() };
    assert_eq!(nl.text, "https://graph.microsoft.com/v1.0/me/messages?$skiptoken=z");
    let e = run(&m, "OutlookSearchMail", "messages", inp(vec![("connection", secret("tok")), ("search", t("a")), ("filter", t("b"))])).await.unwrap_err().to_string();
    assert!(e.contains("either Search or Filter"));
    // credentials never follow a nextLink to another host
    let m3 = MockTransport::new();
    m3.push(json_ok(json!({"value": [], "@odata.nextLink": "https://evil.example/x"})));
    let e = run(&m3, "OutlookSearchMail", "messages", inp(vec![("connection", secret("tok")), ("top", t("5"))])).await.unwrap_err().to_string();
    assert!(e.contains("another host"));

    let m = MockTransport::new();
    m.push(json_ok(json!({"value": [{"id": "ev"}]})));
    let d = list_data(run(&m, "OutlookCalendarListEvents", "events", inp(vec![("connection", secret("tok")), ("start_time", t("2026-09-01T00:00:00")), ("end_time", t("2026-09-08T00:00:00")), ("calendar_id", t("cal 1")), ("time_zone", t("Pacific Standard Time"))])).await.unwrap());
    assert_eq!(d.len(), 1);
    let r = get(&m, 0);
    assert_eq!(r.url, "https://graph.microsoft.com/v1.0/me/calendars/cal%201/calendarView?$top=50&startDateTime=2026-09-01T00%3A00%3A00&endDateTime=2026-09-08T00%3A00%3A00");
    assert_eq!(r.header_value("prefer"), Some("outlook.timezone=\"Pacific Standard Time\""));

    let m = MockTransport::new();
    m.push(MockResponse::json(201, json!({"id": "new"})));
    let d = data(run(&m, "OutlookCalendarCreateEvent", "event", inp(vec![("connection", secret("tok")), ("subject", t("S")), ("start_time", t("2026-09-01T09:00:00")), ("end_time", t("2026-09-01T10:00:00")), ("attendees", t("a@x.com")), ("is_online_meeting", t("true")), ("transaction_id", t("tx1")), ("recurrence", FlowValue::Json(json!({"pattern": {"type": "daily"}})))])).await.unwrap());
    assert_eq!(d.data["id"], "new");
    let r = get(&m, 0);
    assert_eq!(r.url, "https://graph.microsoft.com/v1.0/me/events");
    assert_eq!(body(&r)["start"], json!({"dateTime": "2026-09-01T09:00:00", "timeZone": "UTC"}));
    assert_eq!((body(&r)["isOnlineMeeting"].clone(), body(&r)["transactionId"].clone(), body(&r)["attendees"][0]["type"].clone()), (json!(true), json!("tx1"), json!("required")));
    assert_eq!(body(&r)["recurrence"]["pattern"]["type"], "daily");
}

#[tokio::test]
async fn sharepoint_and_teams() {
    let m = MockTransport::new();
    m.push(json_ok(json!({"value": [{"id": "i1", "name": "a.docx"}]})));
    let d = list_data(run(&m, "SharePointListItems", "items", inp(vec![("connection", secret("tok")), ("site_id", t("contoso.sharepoint.com,1,2")), ("path", t("Shared Documents/Reports")), ("order_by", t("name asc"))])).await.unwrap());
    assert_eq!(d[0].data["name"], "a.docx");
    assert_eq!(get(&m, 0).url, "https://graph.microsoft.com/v1.0/sites/contoso.sharepoint.com,1,2/drive/root:/Shared%20Documents/Reports:/children?$top=100&$orderby=name+asc");

    let m = MockTransport::new();
    m.push(json_ok(json!({"id": "i1", "name": "a.txt", "size": 11, "webUrl": "u", "other": "dropped"})));
    m.push(MockResponse::text(200, "hello world"));
    let d = data(run(&m, "SharePointFetchItem", "file", inp(vec![("connection", secret("tok")), ("item_id", t("i1")), ("drive_id", t("b!abc")), ("max_bytes", t("5")), ("range", t("bytes=0-10"))])).await.unwrap());
    assert_eq!((d.data["text"].clone(), d.data["truncated"].clone(), d.data["content_bytes"].clone()), (json!("hello"), json!(true), json!(5)));
    assert!(d.data.get("other").is_none());
    assert_eq!(get(&m, 0).url, "https://graph.microsoft.com/v1.0/drives/b!abc/items/i1");
    let c = get(&m, 1);
    assert_eq!(c.url, "https://graph.microsoft.com/v1.0/drives/b!abc/items/i1/content");
    assert_eq!(c.header_value("range"), Some("bytes=0-10"));
    // a pre-authenticated redirect is followed without the token
    let m = MockTransport::new();
    m.push(json_ok(json!({"id": "i1", "name": "a.bin"})));
    m.push(MockResponse::text(302, "").with_header("location", "https://contoso.sharepoint.com/download?id=1"));
    m.push(MockResponse::text(200, "bytes"));
    let d = data(run(&m, "SharePointFetchItem", "file", inp(vec![("connection", secret("tok")), ("path", t("a.bin"))])).await.unwrap());
    assert_eq!(d.data["text"], "bytes");
    assert_eq!(get(&m, 2).url, "https://contoso.sharepoint.com/download?id=1");
    assert_eq!(get(&m, 2).header_value("authorization"), None);
    let e = run(&m, "SharePointFetchItem", "file", inp(vec![("connection", secret("tok"))])).await.unwrap_err().to_string();
    assert!(e.contains("either an item id or a path"));

    let m = MockTransport::new();
    m.push(MockResponse::json(201, json!({"id": "msg1", "webUrl": "w"})));
    m.push(MockResponse::json(201, json!({"id": "msg2"})));
    let d = data(run(&m, "TeamsPostChannelMessage", "message", inp(vec![("connection", secret("tok")), ("team_id", t("T1")), ("channel_id", t("19:abc@thread.tacv2")), ("content", t("<b>hi</b>")), ("content_type", t("html")), ("mentions", FlowValue::List(vec![dd(json!({"id": 0}))]))])).await.unwrap());
    assert_eq!(d.data["id"], "msg1");
    let r = get(&m, 0);
    assert_eq!(r.url, "https://graph.microsoft.com/v1.0/teams/T1/channels/19%3Aabc%40thread.tacv2/messages");
    bearer(&r, "tok");
    assert_eq!(body(&r), json!({"body": {"contentType": "html", "content": "<b>hi</b>"}, "mentions": [{"id": 0}]}));
    run(&m, "TeamsPostChatMessage", "message", inp(vec![("connection", secret("tok")), ("chat_id", t("19:chat@unq.gbl.spaces")), ("content", t("yo"))])).await.unwrap();
    assert_eq!(get(&m, 1).url, "https://graph.microsoft.com/v1.0/chats/19%3Achat%40unq.gbl.spaces/messages");
    assert_eq!(body(&get(&m, 1)), json!({"body": {"contentType": "text", "content": "yo"}}));
    // Graph errors never echo the token
    let m = MockTransport::new();
    m.push(MockResponse::text(401, "bad token tok-secret"));
    let e = run(&m, "TeamsPostChatMessage", "message", inp(vec![("connection", secret("tok-secret")), ("chat_id", t("c")), ("content", t("x"))])).await.unwrap_err().to_string();
    assert!(e.contains("401") && !e.contains("tok-secret"), "{e}");
}
