//! PDF text extraction with `lopdf` (pure Rust). Text layer only: scanned pages need OCR.

use nexura_core::Result;
use serde_json::{json, Map};

use super::{join_pages, normalize_text, parse_error, ParseLimits, ParsedDocument, MIME_PDF};

/// Extract text from a PDF. Pages are joined with a blank line, as in the Python parser.
pub(super) fn parse_pdf(name: &str, data: &[u8], limits: &ParseLimits) -> Result<ParsedDocument> {
    let doc = lopdf::Document::load_mem(data).map_err(|e| match e {
        lopdf::Error::Decryption(_) | lopdf::Error::InvalidPassword => encrypted(name),
        other => parse_error("MALFORMED_DOCUMENT", format!("'{name}' ({MIME_PDF}): {other}")),
    })?;
    if doc.is_encrypted() {
        return Err(encrypted(name));
    }

    let page_ids = doc.get_pages();
    let total_pages = page_ids.len();
    if total_pages > limits.max_pages {
        return Err(parse_error(
            "OVERSIZED_DOCUMENT",
            format!("'{name}' exceeded page_count limit: {total_pages} > {}", limits.max_pages),
        ));
    }

    let mut page_texts = Vec::with_capacity(total_pages);
    for page_number in page_ids.keys() {
        let raw = doc.extract_text(&[*page_number]).map_err(|e| {
            parse_error("MALFORMED_DOCUMENT", format!("'{name}' ({MIME_PDF}): error on page {page_number}: {e}"))
        })?;
        // lopdf ends each page's text with a newline; trim it so spans match the page content.
        page_texts.push(normalize_text(&raw).trim_end().to_owned());
    }

    if page_texts.iter().all(|t| t.trim().is_empty()) {
        return Err(parse_error(
            "OCR_REQUIRED",
            format!("'{name}' contains {total_pages} page(s) with no extractable text (scanned or raster-only; OCR is required)"),
        ));
    }

    let (text, pages) = join_pages(&page_texts, "\n\n");
    let mut metadata = Map::new();
    metadata.insert("page_count".into(), json!(total_pages));
    Ok(ParsedDocument { text, mime_type: MIME_PDF, pages, metadata })
}

fn encrypted(name: &str) -> nexura_core::NexuraError {
    parse_error("ENCRYPTED_DOCUMENT", format!("'{name}' ({MIME_PDF}) is encrypted or password-protected"))
}
