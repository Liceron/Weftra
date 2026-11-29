//! Google action components: Gmail send, Calendar create / list, Drive fetch / list (connection token) and BigQuery
//! (service-account JWT via `nexura-gemini`). The `connection` field names a variable holding an OAuth access token
//! (or an auth record JSON with an `access_token`), sent as `Authorization: Bearer` (spec 10, 2.15).
//!
//! Sources: request shapes, field names and response mapping follow the Langflow component (MIT) named by each row of spec 10
//! 1.6.4; where the vendor documentation was opened to confirm an endpoint, its URL is cited below. Anything not listed
//! as confirmed was NOT checked against the vendor's own documentation.
//!
//! No Google documentation page was opened: the Gmail / Calendar / Drive / BigQuery REST paths are those of the public
//! discovery documents as used by the Langflow components' API client calls (`messages.send`, `events.insert|list`,
//! `files.list|get|export`, `jobs.query`).

use std::time::Duration;

use base64::Engine as _;
use nexura_core::http::{HttpRequest, Method};
use weftra_core::value::Data;
use weftra_core::{ComponentContext, ComponentError, ComponentRegistry, ComponentTemplate, FlowValue, InputSpec, OutputDef};
use serde_json::{json, Map, Value};

use super::kit::*;
use super::search::rows_of;
use crate::options::BuiltinOptions;
use crate::util::*;

/// The access token held by the `connection` variable.
fn token(c: &ComponentContext) -> Result<String, ComponentError> {
    let raw = need_secret(c, "connection", "Google connection")?;
    if raw.starts_with('{') {
        let v: Value = serde_json::from_str(&raw).map_err(|_| ComponentError::build("The Google connection is not a valid auth record"))?;
        return v.get("access_token").and_then(Value::as_str).map(str::to_owned).ok_or_else(|| ComponentError::build("The Google auth record has no access_token"));
    }
    Ok(raw)
}

async fn g(o: &BuiltinOptions, c: &ComponentContext, tok: &str, method: Method, url: String, body: Option<Value>) -> Result<Value, ComponentError> {
    let mut req = HttpRequest::new(method, url).bearer(tok).timeout(Some(Duration::from_secs(60)));
    if let Some(b) = body {
        req = req.json(&b);
    }
    json_call(o, c, req, "Google", &[tok]).await
}

/// A path segment for an id: keeps ids from escaping the URL path.
fn seg(v: &str) -> String {
    quote(v, "")
}

fn conn_template(name: &str, display: &str, cat: &str, icon: &str, desc: &str) -> ComponentTemplate {
    tpl(name, display, cat, icon, desc).input(connection("Connection"))
}

// ---------------------------------------------------------------------------------------------
// Gmail
// ---------------------------------------------------------------------------------------------

fn gmail_template() -> ComponentTemplate {
    conn_template("GmailSendComponent", "Gmail: Send Email", "google", "Gmail", "Sends an email from the connected Google account's mailbox.")
        .input(InputSpec::message_text("to", "To").list().required().info("Recipient addresses."))
        .input(InputSpec::message_text("cc", "Cc").list().advanced().info("Carbon-copy addresses."))
        .input(InputSpec::message_text("bcc", "Bcc").list().advanced().info("Blind carbon-copy addresses."))
        .input(InputSpec::message_text("subject", "Subject").required())
        .input(InputSpec::message_text("body", "Body").required().info("Plain text or HTML body."))
        .input(InputSpec::bool("body_is_html", "Body Is HTML").value(json!(false)).info("Send the body as text/html instead of text/plain."))
        .input(InputSpec::file("attachments", "Attachments", &[]).list().advanced().info("Files to attach."))
        .input(InputSpec::message_text("thread_id", "Thread ID").advanced().info("Reply into an existing Gmail thread. Also set In Reply To and match the subject."))
        .input(InputSpec::message_text("in_reply_to", "In Reply To").advanced().info("The original email's Message-ID header, including angle brackets."))
        .input(InputSpec::message_text("references", "References").advanced().info("Space-separated Message-ID headers from the conversation."))
        .output(OutputDef::new("message", "Message", DATA).method("send_email"))
}

fn addresses(c: &ComponentContext, name: &str) -> Vec<String> {
    let mut out = Vec::new();
    let push = |s: &str, out: &mut Vec<String>| out.extend(s.split(',').map(|x| x.trim().to_owned()).filter(|x| !x.is_empty()));
    match c.input(name) {
        Some(FlowValue::List(l)) => {
            for v in l {
                if let Ok(t) = v.to_text() {
                    push(&t, &mut out);
                }
            }
        }
        Some(v) => {
            if let Ok(t) = v.to_text() {
                push(&t, &mut out);
            }
        }
        None => {}
    }
    out
}

fn header_safe(v: &str) -> Result<&str, ComponentError> {
    if v.contains(['\r', '\n']) {
        return Err(ComponentError::build("Mail headers must not contain line breaks"));
    }
    Ok(v)
}

fn b64_lines(bytes: &[u8]) -> String {
    let e = base64::engine::general_purpose::STANDARD.encode(bytes);
    e.as_bytes().chunks(76).map(|c| String::from_utf8_lossy(c).into_owned()).collect::<Vec<_>>().join("\r\n")
}

fn encode_subject(s: &str) -> String {
    if s.is_ascii() {
        s.to_owned()
    } else {
        format!("=?UTF-8?B?{}?=", base64::engine::general_purpose::STANDARD.encode(s.as_bytes()))
    }
}

struct Attachment {
    name: String,
    mime: String,
    bytes: Vec<u8>,
}

fn mime_of(name: &str) -> &'static str {
    match name.rsplit('.').next().unwrap_or("").to_ascii_lowercase().as_str() {
        "txt" | "log" => "text/plain",
        "csv" => "text/csv",
        "html" | "htm" => "text/html",
        "json" => "application/json",
        "pdf" => "application/pdf",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "zip" => "application/zip",
        _ => "application/octet-stream",
    }
}

/// Build the RFC 2822 message.
#[allow(clippy::too_many_arguments)]
fn build_mime(to: &[String], cc: &[String], bcc: &[String], subject: &str, body: &str, html: bool, reply: (&str, &str), atts: &[Attachment]) -> Result<Vec<u8>, ComponentError> {
    let mut h = String::new();
    h.push_str("MIME-Version: 1.0\r\n");
    h.push_str(&format!("To: {}\r\n", header_safe(&to.join(", "))?));
    if !cc.is_empty() {
        h.push_str(&format!("Cc: {}\r\n", header_safe(&cc.join(", "))?));
    }
    if !bcc.is_empty() {
        h.push_str(&format!("Bcc: {}\r\n", header_safe(&bcc.join(", "))?));
    }
    h.push_str(&format!("Subject: {}\r\n", encode_subject(header_safe(subject)?)));
    let (in_reply_to, references) = reply;
    if !in_reply_to.is_empty() {
        h.push_str(&format!("In-Reply-To: {}\r\nReferences: {}\r\n", header_safe(in_reply_to)?, header_safe(if references.is_empty() { in_reply_to } else { references })?));
    } else if !references.is_empty() {
        h.push_str(&format!("References: {}\r\n", header_safe(references)?));
    }
    let part = |ct: &str, text: &str| format!("Content-Type: {ct}; charset=\"utf-8\"\r\nContent-Transfer-Encoding: base64\r\n\r\n{}\r\n", b64_lines(text.as_bytes()));
    let new_boundary = || format!("=_nexura_{}", uuid::Uuid::new_v4().simple());
    let text_body = if html {
        let b = new_boundary();
        format!("Content-Type: multipart/alternative; boundary=\"{b}\"\r\n\r\n--{b}\r\n{}--{b}\r\n{}--{b}--\r\n", part("text/plain", "This message requires an HTML-capable mail client."), part("text/html", body))
    } else {
        part("text/plain", body)
    };
    let out = if atts.is_empty() {
        format!("{h}{text_body}")
    } else {
        let b = new_boundary();
        let mut s = format!("{h}Content-Type: multipart/mixed; boundary=\"{b}\"\r\n\r\n--{b}\r\n{text_body}");
        for a in atts {
            let fname = a.name.replace(['"', '\r', '\n', '\\'], "_");
            s.push_str(&format!("--{b}\r\nContent-Type: {}; name=\"{fname}\"\r\nContent-Disposition: attachment; filename=\"{fname}\"\r\nContent-Transfer-Encoding: base64\r\n\r\n{}\r\n", a.mime, b64_lines(&a.bytes)));
        }
        s.push_str(&format!("--{b}--\r\n"));
        s
    };
    Ok(out.into_bytes())
}

handler!(gmail_run, |o, c, _out| {
    let tok = token(c)?;
    let to = addresses(c, "to");
    if to.is_empty() {
        return Err(ComponentError::build("At least one recipient address is required."));
    }
    let (in_reply_to, references, thread) = (text_or(c, "in_reply_to", "")?.trim().to_owned(), text_or(c, "references", "")?.trim().to_owned(), text_or(c, "thread_id", "")?.trim().to_owned());
    if !thread.is_empty() && in_reply_to.is_empty() {
        return Err(ComponentError::build("In Reply To must contain the original email's Message-ID when Thread ID is set."));
    }
    let mut atts = Vec::new();
    let mut left: usize = 35 * 1024 * 1024;
    let paths: Vec<String> = match c.input("attachments") {
        Some(FlowValue::List(l)) => l.iter().filter_map(|v| v.to_text().ok()).collect(),
        Some(v) => v.to_text().ok().into_iter().collect(),
        None => vec![],
    };
    for p in paths.into_iter().filter(|p| !p.trim().is_empty()) {
        let path = o.resolve_user_path(c.user_id(), &p).await?;
        let bytes = std::fs::read(&path).map_err(|e| ComponentError::build(format!("cannot read attachment '{p}': {}", e.kind())))?;
        if bytes.len() > left {
            return Err(ComponentError::build("Attachments exceed Gmail's upload size limit. Send fewer or smaller attachments."));
        }
        left -= bytes.len();
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "attachment".into());
        atts.push(Attachment { mime: mime_of(&name).into(), name, bytes });
    }
    let raw = build_mime(&to, &addresses(c, "cc"), &addresses(c, "bcc"), &text_or(c, "subject", "")?, &text_or(c, "body", "")?, bool_or(c, "body_is_html", false)?, (&in_reply_to, &references), &atts)?;
    let v = if raw.len() <= 5 * 1024 * 1024 {
        let mut body = json!({"raw": base64::engine::general_purpose::URL_SAFE.encode(&raw)});
        if !thread.is_empty() {
            body["threadId"] = json!(thread);
        }
        g(o, c, &tok, Method::Post, "https://gmail.googleapis.com/gmail/v1/users/me/messages/send".into(), Some(body)).await?
    } else if raw.len() > 35 * 1024 * 1024 {
        return Err(ComponentError::build("The message is above Gmail's 35 MB limit. Send fewer or smaller attachments."));
    } else if !thread.is_empty() {
        return Err(ComponentError::build("Messages above 5 MB cannot be sent into an existing thread."));
    } else {
        let req = HttpRequest::new(Method::Post, "https://gmail.googleapis.com/upload/gmail/v1/users/me/messages/send?uploadType=media").bearer(&tok).header("Content-Type", "message/rfc822").body(raw).timeout(Some(Duration::from_secs(300)));
        json_call(o, c, req, "Google", &[&tok]).await?
    };
    Ok(match v {
        Value::Object(m) => FlowValue::Data(Data::from_map(m)),
        other => data_val(json!({"result": other})),
    })
});

// ---------------------------------------------------------------------------------------------
// Calendar
// ---------------------------------------------------------------------------------------------

fn cal_create_template() -> ComponentTemplate {
    conn_template("GoogleCalendarCreateComponent", "Calendar: Create Event", "google", "Googlecalendar", "Creates an event on a Google Calendar as the connected account.")
        .input(InputSpec::message_text("calendar_id", "Calendar ID").value(json!("primary")).info("Calendar to write to. 'primary' is the connected account's own calendar."))
        .input(InputSpec::message_text("summary", "Title").required())
        .input(InputSpec::message_text("start_time", "Start").required().info("RFC 3339 timestamp, or a bare YYYY-MM-DD date for an all-day event."))
        .input(InputSpec::message_text("end_time", "End").required().info("RFC 3339 timestamp, or a bare YYYY-MM-DD date for an all-day event."))
        .input(InputSpec::message_text("event_description", "Description").advanced())
        .input(InputSpec::message_text("time_zone", "Time Zone").advanced().info("IANA time zone, for example America/Los_Angeles. Required for recurring events."))
        .input(InputSpec::message_text("location", "Location").advanced())
        .input(InputSpec::message_text("attendees", "Attendees").list().advanced().info("Email addresses to invite."))
        .input(dropdown("send_updates", "Send Invitations", &["none", "all", "externalOnly"], "none").advanced().info("Who receives invitation email for this event."))
        .input(InputSpec::message_text("recurrence", "Recurrence").list().advanced().info("RRULE lines, for example 'RRULE:FREQ=WEEKLY;COUNT=4'."))
        .input(InputSpec::int("conference_data_version", "Conference Data Version").value(json!(0)).advanced().info("Controls conference-data processing. Setting this to 1 does not create a conference by itself."))
        .output(OutputDef::new("event", "Event", DATA).method("create_event"))
}

fn event_time(v: &str) -> Value {
    let t = v.trim();
    if t.len() == 10 && t.matches('-').count() == 2 {
        json!({"date": t})
    } else {
        json!({"dateTime": t})
    }
}

handler!(cal_create_run, |o, c, _out| {
    let tok = token(c)?;
    let summary = opt(c, "summary")?.ok_or_else(|| ComponentError::build("summary is required."))?;
    let (Some(start), Some(end)) = (opt(c, "start_time")?, opt(c, "end_time")?) else { return Err(ComponentError::build("start_time and end_time are required.")) };
    let mut body = json!({"summary": summary, "start": event_time(&start), "end": event_time(&end)});
    if let Some(d) = opt(c, "event_description")? {
        body["description"] = json!(d);
    }
    if let Some(l) = opt(c, "location")? {
        body["location"] = json!(l);
    }
    let attendees = addresses(c, "attendees");
    if !attendees.is_empty() {
        body["attendees"] = json!(attendees.iter().map(|e| json!({"email": e})).collect::<Vec<_>>());
    }
    let mut recurrence: Vec<String> = match c.input("recurrence") {
        Some(FlowValue::List(l)) => l.iter().filter_map(|v| v.to_text().ok()).collect(),
        Some(v) => v.to_text().ok().map(|t| t.lines().map(str::to_owned).collect()).unwrap_or_default(),
        None => vec![],
    };
    recurrence.retain(|r| !r.trim().is_empty());
    let tz = opt(c, "time_zone")?;
    if !recurrence.is_empty() && tz.is_none() {
        return Err(ComponentError::build("A time_zone is required for recurring events, for example America/Los_Angeles."));
    }
    if let Some(z) = tz {
        body["start"]["timeZone"] = json!(z);
        body["end"]["timeZone"] = json!(z);
    }
    if !recurrence.is_empty() {
        body["recurrence"] = json!(recurrence.iter().map(|r| r.trim()).collect::<Vec<_>>());
    }
    let send = text_or(c, "send_updates", "none")?;
    if !["none", "all", "externalOnly"].contains(&send.as_str()) {
        return Err(ComponentError::build(format!("send_updates must be one of [none, all, externalOnly], got '{send}'")));
    }
    let cdv = int_or(c, "conference_data_version", 0)?;
    if !(0..=1).contains(&cdv) {
        return Err(ComponentError::build("conference_data_version must be 0 or 1"));
    }
    let cal = opt(c, "calendar_id")?.unwrap_or_else(|| "primary".into());
    let url = with_query(&format!("https://www.googleapis.com/calendar/v3/calendars/{}/events", seg(&cal)), &[("sendUpdates", Some(send)), ("conferenceDataVersion", Some(cdv.to_string()))]);
    Ok(data_val(g(o, c, &tok, Method::Post, url, Some(body)).await?))
});

fn cal_list_template() -> ComponentTemplate {
    conn_template("GoogleCalendarListComponent", "Calendar: List Events", "google", "Googlecalendar", "Lists events from a Google Calendar the connected account can read.")
        .input(InputSpec::message_text("calendar_id", "Calendar ID").value(json!("primary")).info("Calendar to read. 'primary' is the connected account's own calendar."))
        .input(InputSpec::message_text("time_min", "Start Time").info("RFC 3339 lower bound on an event's end time, for example 2026-01-01T00:00:00Z."))
        .input(InputSpec::message_text("time_max", "End Time").info("RFC 3339 upper bound on an event's start time."))
        .input(InputSpec::message_text("query", "Query").info("Free-text search across event fields."))
        .input(InputSpec::int("max_results", "Max Results").value(json!(250)).advanced().info("Events per page, maximum 2500."))
        .input(InputSpec::bool("single_events", "Expand Recurring Events").value(json!(true)).advanced().info("Return individual occurrences instead of recurring-event masters."))
        .input(dropdown("order_by", "Order By", &["startTime", "updated"], "startTime").advanced().info("startTime requires expanded recurring events."))
        .input(InputSpec::message_text("page_token", "Page Token").advanced().info("Continue a previous listing."))
        .output(OutputDef::new("events", "Events", FRAME).method("list_events"))
        .output(OutputDef::new("listing", "Listing", DATA).method("list_page"))
}

handler!(cal_list_run, |o, c, out| {
    let tok = token(c)?;
    let max = int_or(c, "max_results", 250)?;
    if !(1..=2500).contains(&max) {
        return Err(ComponentError::build(format!("max_results must be between 1 and 2500, got {max}")));
    }
    let single = bool_or(c, "single_events", true)?;
    let order = text_or(c, "order_by", "startTime")?;
    if order == "startTime" && !single {
        return Err(ComponentError::build("Ordering by startTime requires 'Expand Recurring Events' to be enabled."));
    }
    let cal = opt(c, "calendar_id")?.unwrap_or_else(|| "primary".into());
    let url = with_query(&format!("https://www.googleapis.com/calendar/v3/calendars/{}/events", seg(&cal)), &[("maxResults", Some(max.to_string())), ("singleEvents", Some(single.to_string())), ("orderBy", Some(order)), ("timeMin", opt(c, "time_min")?), ("timeMax", opt(c, "time_max")?), ("q", opt(c, "query")?), ("pageToken", opt(c, "page_token")?)]);
    let v = g(o, c, &tok, Method::Get, url, None).await?;
    let items = v.get("items").and_then(Value::as_array).cloned().unwrap_or_default();
    if out == "listing" {
        return Ok(data_val(json!({"events": items, "next_page_token": v.get("nextPageToken").cloned().unwrap_or(Value::Null), "next_sync_token": v.get("nextSyncToken").cloned().unwrap_or(Value::Null), "time_zone": v.get("timeZone").cloned().unwrap_or(Value::Null)})));
    }
    Ok(rows_of(items.into_iter().map(|i| Data::from_map(obj(i))).collect()))
});

// ---------------------------------------------------------------------------------------------
// Drive
// ---------------------------------------------------------------------------------------------

fn drive_list_template() -> ComponentTemplate {
    conn_template("GoogleDriveListComponent", "Drive: List Files (app files)", "google", "GoogleDrive", "Lists Google Drive files this app created or the user opened with it. The drive.file scope cannot see the rest of the user's Drive.")
        .input(InputSpec::message_text("query", "Query").info("Drive query (q) syntax, for example \"name contains 'report'\"."))
        .input(InputSpec::int("page_size", "Page Size").value(json!(100)).advanced().info("Files per page, maximum 1000."))
        .input(InputSpec::message_text("page_token", "Page Token").advanced().info("Continue a previous listing."))
        .input(InputSpec::message_text("order_by", "Order By").advanced().info("Drive orderBy expression, for example 'modifiedTime desc'."))
        .input(InputSpec::bool("include_shared_drives", "Include Shared Drives").value(json!(false)).advanced().info("Sets includeItemsFromAllDrives and supportsAllDrives."))
        .input(InputSpec::message_text("fields", "Fields").advanced().info("Partial-response selector. Leave empty for the default field set."))
        .output(OutputDef::new("files", "Files", FRAME).method("list_files"))
        .output(OutputDef::new("listing", "Listing", DATA).method("list_page"))
}

handler!(drive_list_run, |o, c, out| {
    let tok = token(c)?;
    let size = int_or(c, "page_size", 100)?;
    if !(1..=1000).contains(&size) {
        return Err(ComponentError::build(format!("page_size must be between 1 and 1000, got {size}")));
    }
    let shared = bool_or(c, "include_shared_drives", false)?;
    let url = with_query(
        "https://www.googleapis.com/drive/v3/files",
        &[
            ("pageSize", Some(size.to_string())),
            ("fields", Some(opt(c, "fields")?.unwrap_or_else(|| "nextPageToken, incompleteSearch, files(id, name, mimeType, modifiedTime, size, webViewLink)".into()))),
            ("q", opt(c, "query")?),
            ("pageToken", opt(c, "page_token")?),
            ("orderBy", opt(c, "order_by")?),
            ("includeItemsFromAllDrives", shared.then(|| "true".to_owned())),
            ("supportsAllDrives", shared.then(|| "true".to_owned())),
        ],
    );
    let v = g(o, c, &tok, Method::Get, url, None).await?;
    let files = v.get("files").and_then(Value::as_array).cloned().unwrap_or_default();
    if out == "listing" {
        return Ok(data_val(json!({"files": files, "next_page_token": v.get("nextPageToken").cloned().unwrap_or(Value::Null), "incomplete_search": v.get("incompleteSearch").and_then(Value::as_bool).unwrap_or(false)})));
    }
    Ok(rows_of(files.into_iter().map(|i| Data::from_map(obj(i))).collect()))
});

fn drive_fetch_template() -> ComponentTemplate {
    conn_template("GoogleDriveFetchComponent", "Drive: Fetch File (app files)", "google", "GoogleDrive", "Fetches one Google Drive file this app created or the user opened with it. Google-native documents are exported to the requested MIME type.")
        .input(InputSpec::message_text("file_id", "File ID").required())
        .input(InputSpec::message_text("export_mime_type", "Export MIME Type").info("Set for Docs, Sheets and Slides, for example 'text/plain' or 'application/pdf'."))
        .input(InputSpec::bool("acknowledge_abuse", "Acknowledge Abuse").value(json!(false)).advanced().info("Download a file Google flagged as potentially malicious."))
        .input(InputSpec::bool("supports_all_drives", "Supports All Drives").value(json!(false)).advanced())
        .output(OutputDef::new("file", "File", DATA).method("fetch_file"))
}

const MAX_CONTENT: usize = 25 * 1024 * 1024;

handler!(drive_fetch_run, |o, c, _out| {
    let tok = token(c)?;
    let id = opt(c, "file_id")?.ok_or_else(|| ComponentError::build("file_id is required."))?;
    let export = opt(c, "export_mime_type")?;
    let all = bool_or(c, "supports_all_drives", false)?;
    let sid = seg(&id);
    let meta_url = with_query(&format!("https://www.googleapis.com/drive/v3/files/{sid}"), &[("fields", Some("id, name, mimeType, size, modifiedTime, webViewLink".into())), ("supportsAllDrives", all.then(|| "true".to_owned()))]);
    let meta = g(o, c, &tok, Method::Get, meta_url, None).await?;
    let mime = field(&meta, "mimeType");
    let content_url = match &export {
        Some(m) => with_query(&format!("https://www.googleapis.com/drive/v3/files/{sid}/export"), &[("mimeType", Some(m.clone()))]),
        None => {
            if mime.starts_with("application/vnd.google-apps.") {
                return Err(ComponentError::build("Google Workspace files require an export format. Set Export MIME Type to a supported format for this document."));
            }
            if meta.get("size").map(|s| s.as_str().and_then(|x| x.parse::<usize>().ok()).or_else(|| s.as_u64().map(|n| n as usize)).unwrap_or(0)).unwrap_or(0) > MAX_CONTENT {
                return Err(ComponentError::build("The file is larger than the 25 MiB download limit."));
            }
            with_query(&format!("https://www.googleapis.com/drive/v3/files/{sid}"), &[("alt", Some("media".into())), ("supportsAllDrives", all.then(|| "true".to_owned())), ("acknowledgeAbuse", bool_or(c, "acknowledge_abuse", false)?.then(|| "true".to_owned()))])
        }
    };
    let resp = send(o, c, HttpRequest::get(content_url).bearer(&tok).timeout(Some(Duration::from_secs(120))), &[&tok]).await?;
    if !resp.is_success() {
        let st = resp.status;
        let t = resp.text().await.unwrap_or_default();
        return Err(ComponentError::build(format!("Google request failed (HTTP {st}): {}", scrub(&t, &[&tok]))));
    }
    let bytes = resp.bytes().await.map_err(|e| ComponentError::build(scrub(&e.to_string(), &[&tok])))?;
    if bytes.len() > MAX_CONTENT {
        return Err(ComponentError::build("The file is larger than the 25 MiB download limit."));
    }
    let content_mime = export.clone().unwrap_or(mime);
    let is_text = content_mime.starts_with("text/") || ["application/json", "application/xml", "application/javascript", "application/x-yaml", "application/csv"].contains(&content_mime.as_str()) || content_mime.ends_with("+json") || content_mime.ends_with("+xml");
    let mut rec = obj(meta);
    if is_text {
        rec.insert("content".into(), json!(String::from_utf8_lossy(&bytes)));
        rec.insert("content_encoding".into(), json!("utf-8"));
    } else {
        rec.insert("content".into(), json!(base64::engine::general_purpose::STANDARD.encode(&bytes)));
        rec.insert("content_encoding".into(), json!("base64"));
    }
    rec.insert("content_mime_type".into(), json!(content_mime));
    rec.insert("exported".into(), json!(export.is_some()));
    Ok(FlowValue::Data(Data::from_map(rec)))
});

// ---------------------------------------------------------------------------------------------
// BigQuery
// ---------------------------------------------------------------------------------------------

#[cfg(feature = "vertex")]
fn bq_template() -> ComponentTemplate {
    tpl("BigQueryExecutor", "BigQuery", "google", "Google", "Execute SQL queries on Google BigQuery.")
        .input(InputSpec::file("service_account_json_file", "Upload Service Account JSON", &["json"]).required().info("Upload the JSON file containing Google Cloud service account credentials."))
        .input(InputSpec::message_text("query", "SQL Query").required().tool_mode().info("The SQL query to execute on BigQuery."))
        .input(InputSpec::bool("clean_query", "Clean Query").value(json!(false)).advanced().info("When enabled, this will automatically clean up your SQL query."))
        .output(OutputDef::new("query_results", "Query Results", FRAME).method("execute_sql"))
}

/// Strip markdown fences / quotes around a model-written query (Langflow `_clean_sql_query`).
#[cfg(feature = "vertex")]
fn clean_sql(q: &str) -> String {
    let fence = regex::Regex::new(r"(?is)```(?:sql)?\s*(.*?)\s*```").expect("static regex");
    let mut query = if let Some(m) = fence.captures(q) {
        m[1].to_owned()
    } else {
        let kw = regex::Regex::new(r"(?i)^(SELECT|INSERT|UPDATE|DELETE|CREATE|ALTER|DROP|WITH|MERGE)").expect("static regex");
        let (mut lines, mut in_sql) = (Vec::new(), false);
        for l in q.lines() {
            let l = l.trim();
            if kw.is_match(l) {
                in_sql = true;
            }
            if in_sql {
                lines.push(l.to_owned());
            }
            if l.ends_with(';') {
                in_sql = false;
            }
        }
        if lines.is_empty() {
            q.to_owned()
        } else {
            lines.join("\n")
        }
    };
    query = query.trim_matches('`').trim().to_owned();
    if (query.starts_with('"') && query.ends_with('"') || query.starts_with('\'') && query.ends_with('\'')) && query.len() >= 2 {
        query = query[1..query.len() - 1].to_owned();
    }
    // stray backticks (not between two word characters) are dropped, as Langflow's last cleaning step does
    let word = |ch: char| ch.is_ascii_alphanumeric() || ch == '_';
    let chars: Vec<char> = query.trim().chars().collect();
    chars.iter().enumerate().filter(|(i, ch)| **ch != '`' || (*i > 0 && word(chars[*i - 1]) && chars.get(*i + 1).is_some_and(|n| word(*n)))).map(|(_, ch)| *ch).collect()
}

#[cfg(feature = "vertex")]
fn bq_value(ty: &str, v: &Value) -> Value {
    let Some(s) = v.as_str() else { return v.clone() };
    match ty {
        "INTEGER" | "INT64" => s.parse::<i64>().map(Value::from).unwrap_or_else(|_| v.clone()),
        "FLOAT" | "FLOAT64" => s.parse::<f64>().map(Value::from).unwrap_or_else(|_| v.clone()),
        "BOOLEAN" | "BOOL" => Value::Bool(s == "true"),
        _ => v.clone(),
    }
}

#[cfg(feature = "vertex")]
handler!(bq_run, |o, c, _out| {
    use nexura_gemini::{ServiceAccountTokenProvider, TokenProvider};
    let src = need(c, "service_account_json_file", "Service account JSON")?;
    let json_text = if src.trim_start().starts_with('{') { src } else { std::fs::read_to_string(o.resolve_user_path(c.user_id(), &src).await?).map_err(|e| ComponentError::build(format!("Service account file not found: {}", e.kind())))? };
    let creds: Value = serde_json::from_str(&json_text).map_err(|_| ComponentError::build("Invalid JSON string for service account credentials"))?;
    let project = creds.get("project_id").and_then(Value::as_str).filter(|p| !p.is_empty()).ok_or_else(|| ComponentError::build("No project_id found in service account credentials file."))?.to_owned();
    if !project.chars().all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | ':' | '.')) {
        return Err(ComponentError::build("The service account project_id is not valid"));
    }
    let raw_query = text_or(c, "query", "")?;
    if raw_query.trim().is_empty() {
        return Err(ComponentError::build("No valid SQL query found in input text."));
    }
    let sql = if raw_query.contains("```") || raw_query.contains('"') || raw_query.contains('\'') || bool_or(c, "clean_query", false)? { clean_sql(&raw_query) } else { raw_query.trim().to_owned() };
    // queries from flows and agents run read-only
    super::sql::assert_read_only_bq(&sql)?;
    let provider = ServiceAccountTokenProvider::from_json(&json_text, o.transport_or_default()).map_err(|_| ComponentError::build("Error loading service account credentials"))?.with_scope("https://www.googleapis.com/auth/bigquery");
    let tok = provider.token().await.map_err(|_| ComponentError::build("Authentication error: Unable to refresh authentication token. Please try to reauthenticate."))?;
    let secrets = [tok.as_str()];
    let base = format!("https://bigquery.googleapis.com/bigquery/v2/projects/{}/queries", seg(&project));
    let mut v = json_call(o, c, json_req(Method::Post, base.clone(), &json!({"query": sql, "useLegacySql": false, "maxResults": 10000, "timeoutMs": 30000})).bearer(&tok), "BigQuery", &secrets).await.map_err(|e| ComponentError::build(format!("Error executing BigQuery SQL query: {e}")))?;
    let job = v.pointer("/jobReference/jobId").and_then(Value::as_str).map(str::to_owned);
    let location = v.pointer("/jobReference/location").and_then(Value::as_str).map(str::to_owned);
    let mut polls = 0;
    while v.get("jobComplete").and_then(Value::as_bool) == Some(false) {
        polls += 1;
        let Some(j) = &job else { return Err(ComponentError::build("BigQuery did not return a job id")) };
        if polls > 600 {
            return Err(ComponentError::build("The BigQuery job did not finish in time"));
        }
        pause(c, Duration::from_secs(1)).await?;
        let url = with_query(&format!("{base}/{}", seg(j)), &[("location", location.clone()), ("maxResults", Some("10000".into()))]);
        v = json_call(o, c, HttpRequest::get(url).bearer(&tok), "BigQuery", &secrets).await.map_err(|e| ComponentError::build(format!("Error executing BigQuery SQL query: {e}")))?;
    }
    let fields: Vec<(String, String)> = v.pointer("/schema/fields").and_then(Value::as_array).map(|f| f.iter().map(|x| (field(x, "name"), field(x, "type"))).collect()).unwrap_or_default();
    let mut rows: Vec<Value> = Vec::new();
    loop {
        for r in v.get("rows").and_then(Value::as_array).cloned().unwrap_or_default() {
            let cells = r.get("f").and_then(Value::as_array).cloned().unwrap_or_default();
            let m: Map<String, Value> = fields.iter().zip(cells).map(|((n, t), cell)| (n.clone(), bq_value(t, cell.get("v").unwrap_or(&Value::Null)))).collect();
            rows.push(Value::Object(m));
        }
        let (Some(pt), Some(j)) = (v.get("pageToken").and_then(Value::as_str).map(str::to_owned), &job) else { break };
        if rows.len() >= 100_000 {
            break;
        }
        let url = with_query(&format!("{base}/{}", seg(j)), &[("location", location.clone()), ("pageToken", Some(pt)), ("maxResults", Some("10000".into()))]);
        v = json_call(o, c, HttpRequest::get(url).bearer(&tok), "BigQuery", &secrets).await.map_err(|e| ComponentError::build(format!("Error executing BigQuery SQL query: {e}")))?;
    }
    Ok(table_val(rows))
});

/// Register the Google components.
pub(crate) fn register(r: &mut ComponentRegistry, o: &BuiltinOptions) {
    r.register(Def::new(o, gmail_template(), gmail_run))
        .register(Def::new(o, cal_create_template(), cal_create_run))
        .register(Def::new(o, cal_list_template(), cal_list_run))
        .register(Def::new(o, drive_list_template(), drive_list_run))
        .register(Def::new(o, drive_fetch_template(), drive_fetch_run));
    #[cfg(feature = "vertex")]
    r.register(Def::new(o, bq_template(), bq_run));
}
