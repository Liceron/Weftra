//! Text-family parsers: plain text and Markdown, CSV, JSON and HTML.

use nexura_core::Result;
use serde_json::{json, Map, Value};

use super::{decode_text, join_pages, normalize_text, parse_error, ParseLimits, ParsedDocument, MIME_CSV, MIME_HTML, MIME_JSON};
use crate::chunk::PageSpan;

/// Rows per CSV page, as in the Python parser.
const CSV_ROWS_PER_PAGE: usize = 100;

fn single_page(text: String, mime_type: &'static str, metadata: Map<String, Value>) -> ParsedDocument {
    let len = text.chars().count();
    let pages = vec![PageSpan { page_number: 1, span_start: 0, span_end: len }];
    ParsedDocument { text, mime_type, pages, metadata }
}

/// Plain text and Markdown. Form feeds (`\x0c`) separate pages, as in the Python parser.
pub(super) fn parse_plain(mime_type: &'static str, _name: &str, data: &[u8]) -> Result<ParsedDocument> {
    let normalized = normalize_text(&decode_text(data));
    let page_texts: Vec<String> = normalized.split('\x0c').map(str::to_owned).collect();
    let (text, pages) = join_pages(&page_texts, "\x0c");
    Ok(ParsedDocument { text, mime_type, pages, metadata: Map::new() })
}

/// CSV: header and rows become `, `-joined lines; pages are groups of 100 rows.
pub(super) fn parse_csv(name: &str, data: &[u8], limits: &ParseLimits) -> Result<ParsedDocument> {
    let raw = decode_text(data);
    let rows = nexura_text::loader::parse_csv(&raw, ',')
        .map_err(|e| parse_error("MALFORMED_DOCUMENT", format!("'{name}' ({MIME_CSV}): {e}")))?;
    let Some((header, body)) = rows.split_first() else {
        return Ok(ParsedDocument { text: String::new(), mime_type: MIME_CSV, pages: Vec::new(), metadata: Map::new() });
    };

    let header_line = normalize_text(&header.join(", "));
    let lines: Vec<String> = body.iter().map(|r| normalize_text(&r.join(", "))).collect();
    let page_count = lines.len().div_ceil(CSV_ROWS_PER_PAGE).max(1);
    if page_count > limits.max_pages {
        return Err(parse_error(
            "OVERSIZED_DOCUMENT",
            format!("'{name}' exceeded page_count limit: {page_count} > {}", limits.max_pages),
        ));
    }

    // Page 1 starts with the header line; each later page covers its own slice of rows. The text
    // is the header followed by every row, so page spans index into it exactly.
    let mut page_texts: Vec<String> = Vec::with_capacity(page_count);
    for (idx, chunk) in lines.chunks(CSV_ROWS_PER_PAGE).enumerate() {
        let mut lines_for_page: Vec<&str> = Vec::with_capacity(chunk.len() + 1);
        if idx == 0 {
            lines_for_page.push(&header_line);
        }
        lines_for_page.extend(chunk.iter().map(String::as_str));
        page_texts.push(lines_for_page.join("\n"));
    }
    if page_texts.is_empty() {
        page_texts.push(header_line.clone());
    }
    let (text, pages) = join_pages(&page_texts, "\n");

    let mut metadata = Map::new();
    metadata.insert("total_rows".into(), json!(body.len()));
    metadata.insert("columns".into(), json!(header));
    Ok(ParsedDocument { text, mime_type: MIME_CSV, pages, metadata })
}

/// JSON: validated, then re-serialized pretty-printed with two-space indentation.
pub(super) fn parse_json(name: &str, data: &[u8]) -> Result<ParsedDocument> {
    let raw = std::str::from_utf8(data)
        .map_err(|e| parse_error("MALFORMED_DOCUMENT", format!("'{name}' ({MIME_JSON}): {e}")))?;
    let value: Value =
        serde_json::from_str(raw).map_err(|e| parse_error("MALFORMED_DOCUMENT", format!("'{name}' ({MIME_JSON}): {e}")))?;
    let pretty = serde_json::to_string_pretty(&value)
        .map_err(|e| parse_error("MALFORMED_DOCUMENT", format!("'{name}' ({MIME_JSON}): {e}")))?;
    Ok(single_page(normalize_text(&pretty), MIME_JSON, Map::new()))
}

/// HTML: scripts, styles and markup are dropped by `nexura_text::strip_html`. No URL is fetched.
pub(super) fn parse_html(_name: &str, data: &[u8]) -> Result<ParsedDocument> {
    let (text, title) = nexura_text::loader::strip_html(&decode_text(data));
    let mut metadata = Map::new();
    if let Some(title) = title.filter(|t| !t.trim().is_empty()) {
        metadata.insert("title".into(), json!(normalize_text(&title)));
    }
    Ok(single_page(normalize_text(&text), MIME_HTML, metadata))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parsers::{parse_document, MIME_MARKDOWN, MIME_PLAIN};

    fn span_text(doc: &ParsedDocument, page: usize) -> String {
        let chars: Vec<char> = doc.text.chars().collect();
        let p = &doc.pages[page];
        chars[p.span_start..p.span_end].iter().collect()
    }

    #[test]
    fn plain_text_is_one_page_and_normalized() {
        let doc = parse_document("a.txt", MIME_PLAIN, "línea\r\ndos".as_bytes(), &ParseLimits::default()).unwrap();
        assert_eq!(doc.text, "línea\ndos");
        assert_eq!(doc.pages.len(), 1);
        assert_eq!(span_text(&doc, 0), "línea\ndos");
    }

    #[test]
    fn form_feed_splits_pages_with_code_point_spans() {
        let doc = parse_document("a.txt", MIME_PLAIN, "ñandú\x0cpágina dos".as_bytes(), &ParseLimits::default()).unwrap();
        assert_eq!(doc.pages.len(), 2);
        assert_eq!(span_text(&doc, 0), "ñandú");
        assert_eq!(span_text(&doc, 1), "página dos");
        assert_eq!(doc.pages[1].page_number, 2);
    }

    #[test]
    fn markdown_uses_the_plain_parser_with_its_own_mime() {
        let doc = parse_document("r.md", MIME_MARKDOWN, b"# Title\n\nBody", &ParseLimits::default()).unwrap();
        assert_eq!(doc.mime_type, MIME_MARKDOWN);
        assert_eq!(doc.text, "# Title\n\nBody");
    }

    #[test]
    fn csv_header_and_rows_become_lines() {
        let csv = b"name,city\n\"Ann, Jr\",Paris\nBo,\"Rio\"\"x\"";
        let doc = parse_document("t.csv", MIME_CSV, csv, &ParseLimits::default()).unwrap();
        assert_eq!(doc.text, "name, city\nAnn, Jr, Paris\nBo, Rio\"x");
        assert_eq!(doc.metadata["total_rows"], json!(2));
        assert_eq!(doc.pages.len(), 1);
    }

    #[test]
    fn csv_pages_group_100_rows_and_respect_max_pages() {
        let mut csv = String::from("id\n");
        for i in 0..250 {
            csv.push_str(&format!("{i}\n"));
        }
        let doc = parse_document("big.csv", MIME_CSV, csv.as_bytes(), &ParseLimits::default()).unwrap();
        assert_eq!(doc.pages.len(), 3);
        assert!(span_text(&doc, 0).starts_with("id\n0\n"));
        assert!(span_text(&doc, 2).starts_with("200\n"));
        assert!(span_text(&doc, 2).ends_with("249"));

        let tight = ParseLimits { max_pages: 2, ..ParseLimits::default() };
        let err = parse_document("big.csv", MIME_CSV, csv.as_bytes(), &tight).unwrap_err();
        assert!(err.to_string().contains("OVERSIZED_DOCUMENT"));
    }

    #[test]
    fn json_is_pretty_printed_and_validated() {
        let doc = parse_document("d.json", MIME_JSON, "{\"b\":1,\"a\":[true,\"é\"]}".as_bytes(), &ParseLimits::default()).unwrap();
        assert_eq!(doc.text, "{\n  \"b\": 1,\n  \"a\": [\n    true,\n    \"é\"\n  ]\n}");
        let bad = parse_document("corrupt.json", MIME_JSON, b"{\"unclosed_key\": 123", &ParseLimits::default()).unwrap_err();
        assert!(bad.to_string().contains("MALFORMED_DOCUMENT"));
    }

    #[test]
    fn html_drops_scripts_styles_and_keeps_text() {
        let html = "<!DOCTYPE html><html><head><title>Portal</title><script>alert('xss');</script>\
                    <style>body { color: red; }</style></head>\
                    <body><h1>Documentation Portal</h1><p>Welcome to <b>Nexura</b>!</p>\
                    <img src='https://tracker.invalid/pixel.png' /></body></html>";
        let doc = parse_document("portal.html", MIME_HTML, html.as_bytes(), &ParseLimits::default()).unwrap();
        assert!(doc.text.contains("Documentation Portal"));
        assert!(doc.text.contains("Welcome to Nexura"));
        assert!(!doc.text.contains("alert"));
        assert!(!doc.text.contains("color: red"));
        assert_eq!(doc.metadata["title"], json!("Portal"));
        assert_eq!(doc.pages.len(), 1);
    }
}
