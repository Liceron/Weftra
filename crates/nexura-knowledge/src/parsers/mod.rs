//! Document parsers: turn raw bytes into normalized text with page spans.
//!
//! Supported formats: plain text, Markdown, CSV, JSON, HTML, PDF (text layer only), DOCX
//! (paragraph text) and ZIP archives (each supported member becomes its own document).
//!
//! * [`detect_mime`]: MIME detection from magic bytes, extension and content structure.
//! * [`parse_document`]: one document to [`ParsedDocument`] (text, page spans, metadata).
//! * [`parse_archive`]: a ZIP archive to [`ArchiveMember`]s, with expansion, ratio, member-count
//!   and path-traversal guards. Every member is parsed before the caller ingests any of them.
//! * [`ParseLimits`]: raw size, page count and expansion limits (defaults mirror Python).
//!
//! Parsers never touch the network. HTML is read with `nexura_text::strip_html`.

mod archive;
mod docx;
mod mime;
mod pdf;
mod text;

use nexura_core::{NexuraError, Result};
use serde_json::{Map, Value};
use unicode_normalization::UnicodeNormalization;

use crate::chunk::PageSpan;

pub use archive::{parse_archive, ArchiveMember, ArchiveOutput};
pub use mime::detect_mime;

/// MIME type of PDF files.
pub const MIME_PDF: &str = "application/pdf";
/// MIME type of ZIP archives.
pub const MIME_ZIP: &str = "application/zip";
/// MIME type of Word (`.docx`) files.
pub const MIME_DOCX: &str = "application/vnd.openxmlformats-officedocument.wordprocessingml.document";
/// MIME type of HTML documents.
pub const MIME_HTML: &str = "text/html";
/// MIME type of Markdown documents.
pub const MIME_MARKDOWN: &str = "text/markdown";
/// MIME type of plain text documents.
pub const MIME_PLAIN: &str = "text/plain";
/// MIME type of CSV documents.
pub const MIME_CSV: &str = "text/csv";
/// MIME type of JSON documents.
pub const MIME_JSON: &str = "application/json";
/// MIME type of gzip files (detected, not parsed).
pub const MIME_GZIP: &str = "application/gzip";
/// Fallback MIME type for binary content.
pub const MIME_OCTET_STREAM: &str = "application/octet-stream";

/// Compression ratio above which a member is treated as a decompression bomb, once the member is
/// at least [`RATIO_CHECK_MIN_BYTES`] large.
const RATIO_CHECK_MIN_BYTES: u64 = 1_048_576;

/// Size, page and expansion limits for parsing.
///
/// `max_file_bytes`, `max_pages` and `max_expansion_bytes` default to the Python
/// `IngestionPipeline` values. `max_archive_members` and `max_compression_ratio` are Rust-side
/// additions (Python has no member-count or ratio guard).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseLimits {
    /// Largest raw input in bytes (Python `max_file_size_bytes`, 20 MB).
    pub max_file_bytes: usize,
    /// Largest page count of a PDF, or row pages of a CSV of 100 rows each (Python `max_pages`).
    pub max_pages: usize,
    /// Total uncompressed bytes read from one archive or DOCX container (Python
    /// `max_expansion_bytes`, 50 MB).
    pub max_expansion_bytes: usize,
    /// Largest number of entries in one ZIP archive (Rust-side addition).
    pub max_archive_members: usize,
    /// Largest uncompressed/compressed ratio of one entry, checked once the entry is at least
    /// 1 MiB (Rust-side addition; the default 100 rejects 1 MiB of repeated bytes, which deflate
    /// shrinks to about 1 KiB).
    pub max_compression_ratio: u64,
}

impl Default for ParseLimits {
    fn default() -> Self {
        Self {
            max_file_bytes: 20_000_000,
            max_pages: 500,
            max_expansion_bytes: 50_000_000,
            max_archive_members: 1_000,
            max_compression_ratio: 100,
        }
    }
}

/// A parsed document: normalized text, page spans and parser metadata.
#[derive(Debug, Clone, PartialEq)]
pub struct ParsedDocument {
    /// Normalized text (NFC, `\n` line endings, control characters removed).
    pub text: String,
    /// MIME type the bytes were parsed as.
    pub mime_type: &'static str,
    /// Page spans in code points of `text`. Empty when the format has no pages.
    pub pages: Vec<PageSpan>,
    /// Parser metadata (page count, row count, title, ...).
    pub metadata: Map<String, Value>,
}

/// Build a validation error whose message starts with a stable, machine-readable code.
pub(crate) fn parse_error(code: &str, message: impl Into<String>) -> NexuraError {
    NexuraError::validation(format!("{code}: {}", message.into()))
}

/// Parse one document with the parser for `mime_type`.
///
/// Archives must go through [`parse_archive`]; passing [`MIME_ZIP`] here is an error.
pub fn parse_document(name: &str, mime_type: &str, data: &[u8], limits: &ParseLimits) -> Result<ParsedDocument> {
    check_raw_size(name, data, limits)?;
    match mime_type {
        MIME_PLAIN => text::parse_plain(MIME_PLAIN, name, data),
        MIME_MARKDOWN => text::parse_plain(MIME_MARKDOWN, name, data),
        MIME_CSV => text::parse_csv(name, data, limits),
        MIME_JSON => text::parse_json(name, data),
        MIME_HTML => text::parse_html(name, data),
        MIME_PDF => pdf::parse_pdf(name, data, limits),
        MIME_DOCX => docx::parse_docx(name, data, limits),
        MIME_ZIP => Err(parse_error(
            "UNSUPPORTED_MIME_TYPE",
            format!("'{name}' is an archive; use parse_archive for {MIME_ZIP}"),
        )),
        other => Err(parse_error("UNSUPPORTED_MIME_TYPE", format!("'{other}' for '{name}' has no parser"))),
    }
}

/// Reject raw input larger than [`ParseLimits::max_file_bytes`].
pub(crate) fn check_raw_size(name: &str, data: &[u8], limits: &ParseLimits) -> Result<()> {
    if data.len() > limits.max_file_bytes {
        return Err(parse_error(
            "OVERSIZED_DOCUMENT",
            format!("'{name}' exceeded file_size limit: {} > {} bytes", data.len(), limits.max_file_bytes),
        ));
    }
    Ok(())
}

/// Normalize text the way Python `normalize_text` does: `\r\n` and `\r` become `\n`, Unicode NFC,
/// and control characters are removed except `\n`, `\t` and form feed (`\x0c`, the page separator).
///
/// Deviation: Python strips every Unicode category `C*`, including format characters such as
/// U+200D (ZWJ). Without a general-category table only `char::is_control` (Cc) and the byte order
/// mark are removed, so ZWJ and ZWNJ are kept (they matter for Indic scripts).
pub fn normalize_text(text: &str) -> String {
    let unified = text.replace("\r\n", "\n").replace('\r', "\n");
    unified
        .nfc()
        .filter(|c| matches!(c, '\n' | '\t' | '\x0c') || (!c.is_control() && *c != '\u{feff}'))
        .collect()
}

/// Join page texts with `separator` and compute code-point page spans into the joined text.
pub(crate) fn join_pages(pages: &[String], separator: &str) -> (String, Vec<PageSpan>) {
    let mut text = String::new();
    let mut spans = Vec::with_capacity(pages.len());
    let mut cursor = 0usize;
    for (idx, page) in pages.iter().enumerate() {
        if idx > 0 {
            text.push_str(separator);
            cursor += separator.chars().count();
        }
        let len = page.chars().count();
        spans.push(PageSpan { page_number: u32::try_from(idx + 1).unwrap_or(u32::MAX), span_start: cursor, span_end: cursor + len });
        text.push_str(page);
        cursor += len;
    }
    (text, spans)
}

/// Decode bytes as UTF-8, falling back to Latin-1 (which never fails), as the Python parsers do.
pub(crate) fn decode_text(data: &[u8]) -> String {
    match std::str::from_utf8(data) {
        Ok(s) => s.to_owned(),
        Err(_) => data.iter().map(|b| char::from(*b)).collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_converts_newlines_and_strips_controls() {
        let out = normalize_text("a\r\nb\rc\u{0007}d\te\x0cf\u{feff}");
        assert_eq!(out, "a\nb\ncd\te\x0cf");
    }

    #[test]
    fn normalize_is_nfc_and_keeps_indic_text() {
        // "e" + combining acute composes to a single code point.
        assert_eq!(normalize_text("Cafe\u{301}"), "Caf\u{e9}");
        let raw = "हिंदी पाठ और तमिल உரை, Español, Français \r\nNew line.";
        let norm = normalize_text(raw);
        assert!(!norm.contains('\r'));
        assert!(norm.contains("हिंदी पाठ"));
        assert!(norm.contains("உரை"));
        assert!(norm.contains("Español"));
    }

    #[test]
    fn join_pages_counts_code_points() {
        let (text, spans) = join_pages(&["héllo".to_string(), "ab".to_string()], "\n\n");
        assert_eq!(text, "héllo\n\nab");
        assert_eq!(spans[0], PageSpan { page_number: 1, span_start: 0, span_end: 5 });
        assert_eq!(spans[1], PageSpan { page_number: 2, span_start: 7, span_end: 9 });
        let chars: Vec<char> = text.chars().collect();
        assert_eq!(chars[spans[1].span_start..spans[1].span_end].iter().collect::<String>(), "ab");
    }

    #[test]
    fn decode_falls_back_to_latin1() {
        assert_eq!(decode_text("café".as_bytes()), "café");
        assert_eq!(decode_text(b"caf\xe9"), "café");
    }

    #[test]
    fn raw_size_limit_is_enforced_before_parsing() {
        let limits = ParseLimits { max_file_bytes: 10, ..ParseLimits::default() };
        let err = parse_document("big.txt", MIME_PLAIN, &[b'a'; 11], &limits).unwrap_err();
        assert!(err.to_string().contains("OVERSIZED_DOCUMENT"));
    }

    #[test]
    fn archive_mime_is_rejected_by_parse_document() {
        let err = parse_document("a.zip", MIME_ZIP, b"PK", &ParseLimits::default()).unwrap_err();
        assert!(err.to_string().contains("UNSUPPORTED_MIME_TYPE"));
    }
}
