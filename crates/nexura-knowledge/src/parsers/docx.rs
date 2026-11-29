//! DOCX text extraction: unzip `word/document.xml` and walk its paragraphs.
//!
//! This is a tag scanner, not an XML parser. It reads `w:t` text, turns `w:tab` into a tab and
//! `w:br`/`w:cr` into newlines, and ends each `w:p` with a newline. Property blocks (`w:pPr`,
//! `w:rPr`, ...) and deleted text (`w:delText`) are skipped. Entities are decoded. Word has no
//! page information in this format, so the result has no page spans.

use std::io::Cursor;

use nexura_core::Result;
use serde_json::Map;

use super::archive::read_zip_entry;
use super::{normalize_text, parse_error, ParseLimits, ParsedDocument, MIME_DOCX};

const DOCUMENT_XML: &str = "word/document.xml";

/// Extract paragraph text from a DOCX container.
pub(super) fn parse_docx(name: &str, data: &[u8], limits: &ParseLimits) -> Result<ParsedDocument> {
    let mut archive = zip::ZipArchive::new(Cursor::new(data))
        .map_err(|e| parse_error("MALFORMED_DOCUMENT", format!("'{name}' ({MIME_DOCX}): {e}")))?;
    let xml_bytes = read_zip_entry(&mut archive, DOCUMENT_XML, limits)
        .map_err(|e| prefix_malformed(e, name))?
        .ok_or_else(|| parse_error("MALFORMED_DOCUMENT", format!("'{name}' ({MIME_DOCX}): missing {DOCUMENT_XML}")))?;
    let xml = std::str::from_utf8(&xml_bytes)
        .map_err(|e| parse_error("MALFORMED_DOCUMENT", format!("'{name}' ({MIME_DOCX}): {DOCUMENT_XML} is not UTF-8: {e}")))?;
    let text = docx_text(xml).map_err(|reason| parse_error("MALFORMED_DOCUMENT", format!("'{name}' ({MIME_DOCX}): {reason}")))?;
    Ok(ParsedDocument { text: normalize_text(&text), mime_type: MIME_DOCX, pages: Vec::new(), metadata: Map::new() })
}

/// Keep the error code of a limit error, and attach the document name to malformed-archive errors.
fn prefix_malformed(err: nexura_core::NexuraError, name: &str) -> nexura_core::NexuraError {
    let msg = err.to_string();
    if msg.contains("MALFORMED_DOCUMENT") {
        parse_error("MALFORMED_DOCUMENT", format!("'{name}' ({MIME_DOCX}): {msg}"))
    } else {
        err
    }
}

/// Walk WordprocessingML and return the paragraph text.
fn docx_text(xml: &str) -> std::result::Result<String, String> {
    let mut out = String::new();
    let mut in_text = false;
    let mut skip_depth = 0usize;
    let mut rest = xml;

    while let Some(start) = rest.find('<') {
        let (before, after_lt) = rest.split_at(start);
        if in_text && skip_depth == 0 {
            out.push_str(&decode_entities(before));
        }
        if let Some(cdata) = after_lt.strip_prefix("<![CDATA[") {
            let end = cdata.find("]]>").ok_or("unterminated CDATA section")?;
            if in_text && skip_depth == 0 {
                out.push_str(&cdata[..end]);
            }
            rest = &cdata[end + 3..];
            continue;
        }
        let end = after_lt.find('>').ok_or("unterminated tag")?;
        let tag = &after_lt[1..end];
        rest = &after_lt[end + 1..];

        if tag.starts_with('?') || tag.starts_with('!') {
            continue;
        }
        if let Some(closing) = tag.strip_prefix('/') {
            match local_name(closing) {
                "t" => in_text = false,
                "p" if skip_depth == 0 => out.push('\n'),
                name if is_property_block(name) => skip_depth = skip_depth.saturating_sub(1),
                _ => {}
            }
            continue;
        }

        let self_closing = tag.ends_with('/');
        let name = local_name(tag.split(|c: char| c.is_whitespace() || c == '/').next().unwrap_or(""));
        match name {
            "t" if !self_closing => in_text = true,
            "tab" if skip_depth == 0 => out.push('\t'),
            "br" | "cr" if skip_depth == 0 => out.push('\n'),
            "p" if self_closing && skip_depth == 0 => out.push('\n'),
            n if is_property_block(n) && !self_closing => skip_depth += 1,
            _ => {}
        }
    }
    if in_text && skip_depth == 0 {
        out.push_str(&decode_entities(rest));
    }
    Ok(out)
}

/// The part of a qualified name after the prefix (`w:p` gives `p`).
fn local_name(qualified: &str) -> &str {
    qualified.rsplit(':').next().unwrap_or(qualified)
}

/// Blocks whose children are formatting metadata rather than document text.
fn is_property_block(name: &str) -> bool {
    matches!(name, "pPr" | "rPr" | "sectPr" | "tblPr" | "trPr" | "tcPr" | "tblGrid" | "delText" | "instrText")
}

/// Decode the five predefined XML entities and numeric character references. Unknown entities
/// are kept as written.
fn decode_entities(raw: &str) -> String {
    if !raw.contains('&') {
        return raw.to_owned();
    }
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let tail = &rest[amp..];
        let Some(semi) = tail.find(';').filter(|&i| i <= 12) else {
            out.push('&');
            rest = &tail[1..];
            continue;
        };
        let entity = &tail[1..semi];
        let decoded = match entity {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            _ => entity.strip_prefix('#').and_then(|num| {
                let code = match num.strip_prefix(['x', 'X']) {
                    Some(hex) => u32::from_str_radix(hex, 16).ok(),
                    None => num.parse::<u32>().ok(),
                }?;
                char::from_u32(code)
            }),
        };
        match decoded {
            Some(c) => {
                out.push(c);
                rest = &tail[semi + 1..];
            }
            None => {
                out.push('&');
                rest = &tail[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paragraphs_become_lines_and_entities_decode() {
        let xml = r#"<?xml version="1.0"?><w:document><w:body>
            <w:p><w:r><w:t>Hello</w:t></w:r><w:r><w:t xml:space="preserve"> &amp; </w:t></w:r><w:r><w:t>world</w:t></w:r></w:p>
            <w:p><w:pPr><w:tabs><w:tab w:val="left"/></w:tabs></w:pPr><w:r><w:t>Caf&#233; &#x2713; &lt;ok&gt;</w:t></w:r></w:p>
            <w:p/>
            </w:body></w:document>"#;
        assert_eq!(docx_text(xml).unwrap(), "Hello & world\nCafé ✓ <ok>\n\n");
    }

    #[test]
    fn tabs_breaks_and_deleted_text() {
        let xml = "<w:p><w:r><w:t>a</w:t><w:tab/><w:t>b</w:t><w:br/><w:t>c</w:t></w:r>\
                   <w:del><w:r><w:delText>gone</w:delText></w:r></w:del></w:p>";
        assert_eq!(docx_text(xml).unwrap(), "a\tb\nc\n");
    }

    #[test]
    fn unknown_entities_are_kept() {
        assert_eq!(decode_entities("Tom &amp; Jerry &nbsp; & more"), "Tom & Jerry &nbsp; & more");
    }

    #[test]
    fn unterminated_tag_is_an_error() {
        assert!(docx_text("<w:p><w:t").is_err());
        assert_eq!(docx_text("<w:p><w:t>x").unwrap(), "x");
    }

    #[test]
    fn cdata_inside_text_is_kept() {
        let xml = "<w:p><w:t><![CDATA[1 < 2]]></w:t></w:p>";
        assert_eq!(docx_text(xml).unwrap(), "1 < 2\n");
    }
}
