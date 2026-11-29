//! Microsoft Graph components: Outlook mail and calendar, SharePoint / OneDrive items, Teams messages. The
//! `connection` field names a variable holding an OAuth access token, sent as `Authorization: Bearer` (spec 10, 2.15).
//!
//! Sources: request shapes, field names and response mapping follow the Langflow component (MIT) named by each row of spec 10
//! 1.6.4; where the vendor documentation was opened to confirm an endpoint, its URL is cited below. Anything not listed
//! as confirmed was NOT checked against the vendor's own documentation.
//!
//! No Microsoft documentation page was opened; the Graph v1.0 paths are those the Langflow components call
//! (`/me/sendMail`, `/me/messages`, `/me/calendarView`, `/me/events`, drive `children` / `content`, Teams `messages`).

use std::time::Duration;

use base64::Engine as _;
use nexura_core::http::{HttpRequest, Method};
use weftra_core::value::Data;
use weftra_core::{ComponentContext, ComponentError, ComponentRegistry, ComponentTemplate, FlowValue, InputSpec, OutputDef};
use serde_json::{json, Value};

use super::kit::*;
use super::search::rows_of;
use crate::options::BuiltinOptions;
use crate::util::*;

const GRAPH: &str = "https://graph.microsoft.com/v1.0";

fn token(c: &ComponentContext) -> Result<String, ComponentError> {
    need_secret(c, "connection", "Microsoft connection")
}

fn seg(v: &str) -> String {
    quote(v, "!,")
}

fn conn(name: &str, display: &str, cat: &str, icon: &str, desc: &str) -> ComponentTemplate {
    tpl(name, display, cat, icon, desc).input(connection("Connection"))
}

async fn graph(o: &BuiltinOptions, c: &ComponentContext, tok: &str, req: HttpRequest) -> Result<Option<Value>, ComponentError> {
    let resp = send(o, c, req.bearer(tok).timeout(Some(Duration::from_secs(60))), &[tok]).await?;
    let status = resp.status;
    let ok = resp.is_success();
    let text = resp.text().await.map_err(|e| ComponentError::build(scrub(&e.to_string(), &[tok])))?;
    if !ok {
        return Err(ComponentError::build(format!("Microsoft Graph request failed (HTTP {status}): {}", scrub(&text, &[tok]))));
    }
    if text.trim().is_empty() {
        return Ok(None);
    }
    serde_json::from_str(&text).map(Some).map_err(|_| ComponentError::build("Microsoft Graph returned a response that is not JSON"))
}

fn list_of(c: &ComponentContext, name: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut push = |s: &str| out.extend(s.split(',').map(|x| x.trim().to_owned()).filter(|x| !x.is_empty()));
    match c.input(name) {
        Some(FlowValue::List(l)) => l.iter().filter_map(|v| v.to_text().ok()).for_each(|t| push(&t)),
        Some(v) => {
            if let Ok(t) = v.to_text() {
                push(&t);
            }
        }
        None => {}
    }
    out
}

fn recipients(v: &[String]) -> Vec<Value> {
    v.iter().map(|a| json!({"emailAddress": {"address": a}})).collect()
}

fn odata(top: i64, select: &[String], filter: Option<String>, search: Option<String>, order: Option<String>, extra: &[(&str, Option<String>)]) -> Vec<(String, Option<String>)> {
    let mut p = vec![("$top".to_owned(), Some(top.clamp(1, 999).to_string()))];
    if !select.is_empty() {
        p.push(("$select".into(), Some(select.join(","))));
    }
    p.push(("$filter".into(), filter));
    p.push(("$search".into(), search.map(|s| format!("\"{s}\""))));
    p.push(("$orderby".into(), order));
    p.extend(extra.iter().map(|(k, v)| ((*k).to_owned(), v.clone())));
    p
}

fn url_with(base: &str, params: &[(String, Option<String>)]) -> String {
    let refs: Vec<(&str, Option<String>)> = params.iter().map(|(k, v)| (k.as_str(), v.clone())).collect();
    // `$` stays literal in OData names
    with_query(base, &refs)
}

/// Follow complete pages until at least `limit` items; the unfollowed `@odata.nextLink` is returned.
async fn paginate(o: &BuiltinOptions, c: &ComponentContext, tok: &str, first: String, headers: &[(&str, String)], limit: usize) -> Result<(Vec<Value>, Option<String>), ComponentError> {
    let mut items = Vec::new();
    let mut url = first;
    loop {
        let mut req = HttpRequest::get(url.clone());
        for (k, v) in headers {
            req = req.header(*k, v.clone());
        }
        let v = graph(o, c, tok, req).await?.unwrap_or(Value::Null);
        items.extend(v.get("value").and_then(Value::as_array).cloned().unwrap_or_default());
        let next = v.get("@odata.nextLink").and_then(Value::as_str).map(str::to_owned);
        match next {
            Some(n) if items.len() < limit => {
                let u = url::Url::parse(&n).map_err(|_| ComponentError::build("Graph returned an invalid nextLink"))?;
                if u.host_str() != Some("graph.microsoft.com") {
                    return Err(ComponentError::build("Graph returned a nextLink on another host"));
                }
                url = n;
            }
            other => return Ok((items, other)),
        }
    }
}

fn prefer(tz: Option<&str>, text_body: bool) -> Vec<(&'static str, String)> {
    let mut p = Vec::new();
    if let Some(z) = tz {
        p.push(format!("outlook.timezone=\"{z}\""));
    }
    if text_body {
        p.push("outlook.body-content-type=text".into());
    }
    if p.is_empty() {
        vec![]
    } else {
        vec![("Prefer", p.join(", "))]
    }
}

fn top_in(c: &ComponentContext, default: i64) -> Result<i64, ComponentError> {
    let n = int_or(c, "top", default)?;
    if n <= 0 {
        return Err(ComponentError::build("Result Budget must be positive."));
    }
    Ok(n)
}

fn top_input(default: i64) -> InputSpec {
    InputSpec::int("top", "Result Budget").value(json!(default)).info("Stop after a complete page reaches this count; results can exceed it by part of a page.")
}

// ---- Outlook mail ----------------------------------------------------------------------------

fn send_template() -> ComponentTemplate {
    conn("OutlookSendMail", "Outlook: Send Mail", "microsoft", "Outlook", "Send an email as the connected Microsoft 365 user.")
        .input(InputSpec::message_text("to", "To").list().required().info("Recipient addresses."))
        .input(InputSpec::message_text("cc", "Cc").list().info("Carbon-copy addresses."))
        .input(InputSpec::message_text("bcc", "Bcc").list().info("Blind-carbon-copy addresses."))
        .input(InputSpec::message_text("subject", "Subject").required())
        .input(InputSpec::multiline("body", "Body").required())
        .input(InputSpec::bool("body_is_html", "Body is HTML").value(json!(false)).info("Send the body as HTML instead of plain text."))
        .input(InputSpec::file("attachments", "Attachments", &[]).list().advanced().info("Files attached as Graph fileAttachment entries. Exchange Online caps messages at 4 MiB inline."))
        .input(InputSpec::bool("save_to_sent_items", "Save to Sent Items").value(json!(true)).advanced())
        .output(OutputDef::new("result", "Result", DATA).method("send_mail"))
}

handler!(send_run, |o, c, _out| {
    let tok = token(c)?;
    let to = list_of(c, "to");
    if to.is_empty() {
        return Err(ComponentError::build("At least one recipient address is required."));
    }
    let mut atts = Vec::new();
    let mut left = 3 * 1024 * 1024usize;
    let paths: Vec<String> = match c.input("attachments") {
        Some(FlowValue::List(l)) => l.iter().filter_map(|v| v.to_text().ok()).collect(),
        Some(v) => v.to_text().ok().into_iter().collect(),
        None => vec![],
    };
    for p in paths.into_iter().filter(|p| !p.trim().is_empty()) {
        let path = o.resolve_user_path(c.user_id(), &p).await?;
        let bytes = std::fs::read(&path).map_err(|e| ComponentError::build(format!("cannot read attachment '{p}': {}", e.kind())))?;
        if bytes.len() > left {
            return Err(ComponentError::build("Attachments exceed Microsoft Graph's inline size limit. Send fewer or smaller files."));
        }
        left -= bytes.len();
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        atts.push(json!({"@odata.type": "#microsoft.graph.fileAttachment", "name": name, "contentBytes": base64::engine::general_purpose::STANDARD.encode(&bytes)}));
    }
    let (cc, bcc) = (list_of(c, "cc"), list_of(c, "bcc"));
    let mut message = json!({"subject": text_or(c, "subject", "")?, "body": {"contentType": if bool_or(c, "body_is_html", false)? { "html" } else { "text" }, "content": text_or(c, "body", "")?}, "toRecipients": recipients(&to)});
    if !cc.is_empty() {
        message["ccRecipients"] = json!(recipients(&cc));
    }
    if !bcc.is_empty() {
        message["bccRecipients"] = json!(recipients(&bcc));
    }
    let n_att = atts.len();
    if !atts.is_empty() {
        message["attachments"] = json!(atts);
    }
    let save = bool_or(c, "save_to_sent_items", true)?;
    let payload = json!({"message": message, "saveToSentItems": save});
    if payload.to_string().len() > 4 * 1024 * 1024 {
        return Err(ComponentError::build("The message exceeds Microsoft Graph's 4 MiB inline request limit. Send a smaller body or attachments."));
    }
    let resp = send(o, c, json_req(Method::Post, format!("{GRAPH}/me/sendMail"), &payload).bearer(&tok), &[&tok]).await?;
    let status = resp.status;
    if !resp.is_success() {
        let t = resp.text().await.unwrap_or_default();
        return Err(ComponentError::build(format!("Microsoft Graph request failed (HTTP {status}): {}", scrub(&t, &[&tok]))));
    }
    Ok(data_val(json!({"accepted": status == 202, "status_code": status, "subject": text_or(c, "subject", "")?, "to": to, "cc": cc, "bcc": bcc, "attachment_count": n_att, "saved_to_sent_items": save})))
});

fn search_template() -> ComponentTemplate {
    conn("OutlookSearchMail", "Outlook: Search Mail", "microsoft", "Outlook", "Search the connected user's Outlook mailbox.")
        .input(InputSpec::message_text("search", "Search").info("Free-text $search expression. Graph rejects $search combined with $filter."))
        .input(InputSpec::message_text("filter", "Filter").info("OData $filter expression, for example isRead eq false."))
        .input(InputSpec::message_text("folder_id", "Mail Folder ID").advanced().info("Restrict the search to one mailFolders/{id}. Defaults to the whole mailbox."))
        .input(top_input(10))
        .input(InputSpec::message_text("select", "Select Fields").list().advanced().info("Message properties to return."))
        .input(InputSpec::bool("include_body", "Include Body").value(json!(false)).info("Return message bodies as plain text. Requires Mail.Read."))
        .output(OutputDef::new("messages", "Messages", DATA).method("search_messages"))
        .output(OutputDef::new("next_link", "Next Link", MSG).method("next_page_link"))
}

fn finish_page(out: &str, items: Vec<Value>, next: Option<String>) -> FlowValue {
    if out == "next_link" {
        message_value(next.unwrap_or_default())
    } else {
        data_list(items.into_iter().map(|i| Data::from_map(obj(i))).collect())
    }
}

handler!(search_run, |o, c, out| {
    let tok = token(c)?;
    let limit = top_in(c, 10)?;
    let (search, filter) = (opt(c, "search")?, opt(c, "filter")?);
    if search.is_some() && filter.is_some() {
        return Err(ComponentError::build("Use either Search or Filter; Microsoft Graph cannot combine them."));
    }
    let path = match opt(c, "folder_id")? {
        Some(f) => format!("/me/mailFolders/{}/messages", seg(&f)),
        None => "/me/messages".to_owned(),
    };
    let url = url_with(&format!("{GRAPH}{path}"), &odata(limit, &list_of(c, "select"), filter, search, None, &[]));
    let (items, next) = paginate(o, c, &tok, url, &prefer(None, bool_or(c, "include_body", false)?), limit as usize).await?;
    Ok(finish_page(out, items, next))
});

// ---- Outlook calendar -------------------------------------------------------------------------

fn cal_list_template() -> ComponentTemplate {
    conn("OutlookCalendarListEvents", "Outlook Calendar: List Events", "microsoft", "Outlook", "List the connected user's calendar events in a time window.")
        .input(InputSpec::message_text("start_time", "Start").required().info("ISO 8601 start of the window, for example 2026-09-01T00:00:00."))
        .input(InputSpec::message_text("end_time", "End").required().info("ISO 8601 end of the window."))
        .input(InputSpec::message_text("calendar_id", "Calendar ID").advanced().info("Defaults to the user's default calendar."))
        .input(top_input(50))
        .input(InputSpec::message_text("select", "Select Fields").list().advanced())
        .input(InputSpec::message_text("time_zone", "Time Zone").advanced().info("Windows or IANA time zone for the returned times (Prefer: outlook.timezone)."))
        .output(OutputDef::new("events", "Events", DATA).method("list_events"))
        .output(OutputDef::new("next_link", "Next Link", MSG).method("next_page_link"))
}

handler!(cal_list_run, |o, c, out| {
    let tok = token(c)?;
    let limit = top_in(c, 50)?;
    let path = match opt(c, "calendar_id")? {
        Some(id) => format!("/me/calendars/{}/calendarView", seg(&id)),
        None => "/me/calendarView".to_owned(),
    };
    let url = url_with(&format!("{GRAPH}{path}"), &odata(limit, &list_of(c, "select"), None, None, None, &[("startDateTime", Some(need(c, "start_time", "Start")?)), ("endDateTime", Some(need(c, "end_time", "End")?))]));
    let tz = opt(c, "time_zone")?;
    let (items, next) = paginate(o, c, &tok, url, &prefer(tz.as_deref(), false), limit as usize).await?;
    Ok(finish_page(out, items, next))
});

fn cal_create_template() -> ComponentTemplate {
    conn("OutlookCalendarCreateEvent", "Outlook Calendar: Create Event", "microsoft", "Outlook", "Create a calendar event on the connected user's calendar.")
        .input(InputSpec::message_text("subject", "Subject").required())
        .input(InputSpec::message_text("start_time", "Start").required().info("ISO 8601 local start, for example 2026-09-01T09:00:00."))
        .input(InputSpec::message_text("end_time", "End").required().info("ISO 8601 local end."))
        .input(InputSpec::message_text("time_zone", "Time Zone").value(json!("UTC")).info("dateTimeTimeZone.timeZone for both ends. Defaults to UTC."))
        .input(InputSpec::multiline("body", "Body").advanced())
        .input(InputSpec::message_text("location", "Location").advanced())
        .input(InputSpec::message_text("attendees", "Attendees").list().advanced().info("Required attendee addresses."))
        .input(InputSpec::bool("is_online_meeting", "Online Meeting").value(json!(false)).advanced())
        .input(InputSpec::data("recurrence", "Recurrence").advanced().info("A Graph patternedRecurrence object."))
        .input(InputSpec::message_text("calendar_id", "Calendar ID").advanced().info("Defaults to the user's default calendar."))
        .input(InputSpec::message_text("transaction_id", "Transaction ID").advanced().info("Client-supplied id that makes a retried create idempotent."))
        .output(OutputDef::new("event", "Event", DATA).method("create_event"))
}

handler!(cal_create_run, |o, c, _out| {
    let tok = token(c)?;
    let tz = opt(c, "time_zone")?.unwrap_or_else(|| "UTC".into());
    let mut ev = json!({"subject": text_or(c, "subject", "")?, "start": {"dateTime": need(c, "start_time", "Start")?, "timeZone": tz}, "end": {"dateTime": need(c, "end_time", "End")?, "timeZone": tz}});
    if let Some(b) = opt(c, "body")? {
        ev["body"] = json!({"contentType": "text", "content": b});
    }
    if let Some(l) = opt(c, "location")? {
        ev["location"] = json!({"displayName": l});
    }
    let att = list_of(c, "attendees");
    if !att.is_empty() {
        ev["attendees"] = json!(att.iter().map(|a| json!({"emailAddress": {"address": a}, "type": "required"})).collect::<Vec<_>>());
    }
    if bool_or(c, "is_online_meeting", false)? {
        ev["isOnlineMeeting"] = json!(true);
    }
    if let Some(Value::Object(r)) = json_input(c, "recurrence")?.filter(|v| v.as_object().is_some_and(|m| !m.is_empty())) {
        ev["recurrence"] = Value::Object(r);
    }
    if let Some(t) = opt(c, "transaction_id")? {
        ev["transactionId"] = json!(t);
    }
    let path = match opt(c, "calendar_id")? {
        Some(id) => format!("/me/calendars/{}/events", seg(&id)),
        None => "/me/events".to_owned(),
    };
    let req = json_req(Method::Post, format!("{GRAPH}{path}"), &ev).header("Prefer", format!("outlook.timezone=\"{tz}\""));
    let v = graph(o, c, &tok, req).await?.unwrap_or(json!({}));
    Ok(match v {
        Value::Object(m) => FlowValue::Data(Data::from_map(m)),
        other => data_val(json!({"response": other})),
    })
});

// ---- SharePoint / OneDrive --------------------------------------------------------------------

fn drive_root(drive: &str, site: &str) -> String {
    if !drive.is_empty() {
        format!("/drives/{}", seg(drive))
    } else if !site.is_empty() {
        format!("/sites/{}/drive", seg(site))
    } else {
        "/me/drive".into()
    }
}

fn item_path(root: &str, item: &str, path: &str, suffix: &str) -> String {
    if !item.is_empty() {
        format!("{root}/items/{}{suffix}", seg(item))
    } else if !path.is_empty() {
        format!("{root}/root:/{}:{suffix}", quote(path.trim_matches('/'), "/"))
    } else {
        format!("{root}/root{suffix}")
    }
}

fn scope_inputs(t: ComponentTemplate, drive_info: &str) -> ComponentTemplate {
    t.input(InputSpec::message_text("drive_id", "Drive ID").info(drive_info)).input(InputSpec::message_text("site_id", "Site ID").info("A SharePoint site's default document library. Requires Sites.Read.All."))
}

fn sp_list_template() -> ComponentTemplate {
    scope_inputs(conn("SharePointListItems", "SharePoint/OneDrive: List Items", "microsoft", "Sharepoint", "List files and folders the connected user can read."), "Another user's or a shared drive. Requires Files.Read.All. Defaults to the user's OneDrive.")
        .input(InputSpec::message_text("item_id", "Folder Item ID").advanced().info("Defaults to the drive root."))
        .input(InputSpec::message_text("path", "Folder Path").advanced().info("Folder path relative to the drive root, used when no item id is given."))
        .input(top_input(100))
        .input(InputSpec::message_text("select", "Select Fields").list().advanced())
        .input(InputSpec::message_text("order_by", "Order By").advanced().info("OData $orderby expression, for example name asc."))
        .output(OutputDef::new("items", "Items", DATA).method("list_items"))
        .output(OutputDef::new("next_link", "Next Link", MSG).method("next_page_link"))
}

handler!(sp_list_run, |o, c, out| {
    let tok = token(c)?;
    let limit = top_in(c, 100)?;
    let (drive, site) = (text_or(c, "drive_id", "")?, text_or(c, "site_id", "")?);
    let root = drive_root(drive.trim(), site.trim());
    let target = item_path(&root, text_or(c, "item_id", "")?.trim(), text_or(c, "path", "")?.trim(), "/children");
    let url = url_with(&format!("{GRAPH}{target}"), &odata(limit, &list_of(c, "select"), None, None, opt(c, "order_by")?, &[]));
    let (items, next) = paginate(o, c, &tok, url, &[], limit as usize).await?;
    Ok(finish_page(out, items, next))
});

fn sp_fetch_template() -> ComponentTemplate {
    scope_inputs(conn("SharePointFetchItem", "SharePoint/OneDrive: Fetch Item", "microsoft", "Sharepoint", "Fetch a file's metadata and content from OneDrive or SharePoint.").input(InputSpec::message_text("item_id", "Item ID").info("The driveItem id to fetch.")).input(InputSpec::message_text("path", "Item Path").info("File path relative to the drive root, used when no item id is given.")), "Another user's or a shared drive. Requires Files.Read.All.")
        .input(InputSpec::message_text("range", "Byte Range").advanced().info("Optional HTTP Range value, for example bytes=0-1023."))
        .input(InputSpec::int("max_bytes", "Max Bytes").value(json!(10 * 1024 * 1024)).advanced().info("Truncate at this many bytes, up to a maximum of 25 MiB."))
        .output(OutputDef::new("file", "File", DATA).method("fetch_item"))
}

handler!(sp_fetch_run, |o, c, _out| {
    let tok = token(c)?;
    let (item, path) = (text_or(c, "item_id", "")?.trim().to_owned(), text_or(c, "path", "")?.trim().to_owned());
    if item.is_empty() && path.is_empty() {
        return Err(ComponentError::build("Provide either an item id or a path to fetch."));
    }
    let max = int_or(c, "max_bytes", 10 * 1024 * 1024)?;
    if max <= 0 {
        return Err(ComponentError::build("Max Bytes must be positive."));
    }
    let max = (max as usize).min(25 * 1024 * 1024);
    let (drive, site) = (text_or(c, "drive_id", "")?, text_or(c, "site_id", "")?);
    let root = drive_root(drive.trim(), site.trim());
    let meta = graph(o, c, &tok, HttpRequest::get(format!("{GRAPH}{}", item_path(&root, &item, &path, "")))).await?.unwrap_or(json!({}));
    let mut req = HttpRequest::get(format!("{GRAPH}{}", item_path(&root, &item, &path, "/content"))).bearer(&tok).timeout(Some(Duration::from_secs(120)));
    if let Some(r) = opt(c, "range")? {
        req = req.header("Range", r);
    }
    let mut resp = send(o, c, req.clone(), &[&tok]).await?;
    if matches!(resp.status, 301 | 302 | 303 | 307 | 308) {
        // Graph answers with a pre-authenticated download URL: follow it once, without the token
        let loc = resp.header("location").map(str::to_owned).ok_or_else(|| ComponentError::build("Graph redirect without a location"))?;
        let u = url::Url::parse(&loc).map_err(|_| ComponentError::build("Graph returned an invalid download URL"))?;
        if u.scheme() != "https" {
            return Err(ComponentError::build("Graph returned a non-HTTPS download URL"));
        }
        let mut r2 = HttpRequest::get(loc).timeout(Some(Duration::from_secs(120)));
        if let Some(r) = opt(c, "range")? {
            r2 = r2.header("Range", r);
        }
        resp = send(o, c, r2, &[&tok]).await?;
    }
    if !resp.is_success() {
        let st = resp.status;
        let t = resp.text().await.unwrap_or_default();
        return Err(ComponentError::build(format!("Microsoft Graph request failed (HTTP {st}): {}", scrub(&t, &[&tok]))));
    }
    let bytes = resp.bytes().await.map_err(|e| ComponentError::build(scrub(&e.to_string(), &[&tok])))?;
    let truncated = bytes.len() > max;
    let content = &bytes[..bytes.len().min(max)];
    let mut payload = serde_json::Map::new();
    for f in ["id", "name", "size", "webUrl", "eTag", "cTag", "createdDateTime", "lastModifiedDateTime", "parentReference", "file", "folder"] {
        if let Some(v) = meta.get(f) {
            payload.insert(f.into(), v.clone());
        }
    }
    payload.insert("content_bytes".into(), json!(content.len()));
    payload.insert("truncated".into(), json!(truncated));
    payload.insert("content_base64".into(), json!(base64::engine::general_purpose::STANDARD.encode(content)));
    payload.insert("text".into(), std::str::from_utf8(content).map(Value::from).unwrap_or(Value::Null));
    Ok(FlowValue::Data(Data::from_map(payload)))
});

// ---- Teams ------------------------------------------------------------------------------------

fn dict_list(c: &ComponentContext, name: &str) -> Vec<Value> {
    match c.input(name) {
        Some(FlowValue::List(l)) => l.iter().map(FlowValue::to_json_value).filter(|v| v.as_object().is_some_and(|m| !m.is_empty())).collect(),
        Some(FlowValue::Data(d)) if !d.data.is_empty() => vec![Value::Object(d.data.clone())],
        Some(FlowValue::Json(Value::Array(a))) => a.iter().filter(|v| v.is_object()).cloned().collect(),
        _ => vec![],
    }
}

fn teams_template(name: &str, display: &str, desc: &str, ids: Vec<InputSpec>) -> ComponentTemplate {
    let mut t = conn(name, display, "microsoft", "Teams", desc);
    for i in ids {
        t = t.input(i);
    }
    t.input(InputSpec::multiline("content", "Message").required())
        .input(dropdown("content_type", "Content Type", &["text", "html"], "text").advanced())
        .input(InputSpec::data("mentions", "Mentions").list().advanced())
        .input(InputSpec::data("attachments", "Attachments").list().advanced())
        .output(OutputDef::new("message", "Message", DATA).method("post_message"))
}

async fn teams_post(o: &BuiltinOptions, c: &ComponentContext, path: String) -> Result<FlowValue, ComponentError> {
    let tok = token(c)?;
    let ct = text_or(c, "content_type", "text")?;
    let mut payload = json!({"body": {"contentType": if ct == "html" { "html" } else { "text" }, "content": text_or(c, "content", "")?}});
    let (m, a) = (dict_list(c, "mentions"), dict_list(c, "attachments"));
    if !m.is_empty() {
        payload["mentions"] = json!(m);
    }
    if !a.is_empty() {
        payload["attachments"] = json!(a);
    }
    let v = graph(o, c, &tok, json_req(Method::Post, format!("{GRAPH}{path}"), &payload)).await?.unwrap_or(json!({}));
    Ok(match v {
        Value::Object(m) => FlowValue::Data(Data::from_map(m)),
        other => data_val(json!({"response": other})),
    })
}

handler!(teams_channel_run, |o, c, _out| { teams_post(o, c, format!("/teams/{}/channels/{}/messages", seg(&need(c, "team_id", "Team ID")?), seg(&need(c, "channel_id", "Channel ID")?))).await });
handler!(teams_chat_run, |o, c, _out| { teams_post(o, c, format!("/chats/{}/messages", seg(&need(c, "chat_id", "Chat ID")?))).await });

/// Register the Microsoft components.
pub(crate) fn register(r: &mut ComponentRegistry, o: &BuiltinOptions) {
    r.register(Def::new(o, send_template(), send_run))
        .register(Def::new(o, search_template(), search_run))
        .register(Def::new(o, cal_list_template(), cal_list_run))
        .register(Def::new(o, cal_create_template(), cal_create_run))
        .register(Def::new(o, sp_list_template(), sp_list_run))
        .register(Def::new(o, sp_fetch_template(), sp_fetch_run))
        .register(Def::new(o, teams_template("TeamsPostChannelMessage", "Teams: Post Channel Message", "Post a message into a Microsoft Teams channel.", vec![InputSpec::message_text("team_id", "Team ID").required(), InputSpec::message_text("channel_id", "Channel ID").required()]), teams_channel_run))
        .register(Def::new(o, teams_template("TeamsPostChatMessage", "Teams: Post Chat Message", "Post a message into an existing Microsoft Teams chat.", vec![InputSpec::message_text("chat_id", "Chat ID").required()]), teams_chat_run));
    let _ = rows_of;
}
