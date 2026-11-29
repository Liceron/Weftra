//! MIME detection from magic bytes, content structure and file extension.
//!
//! Order follows Python `detect_mime_type`: magic bytes first, then HTML sniffing, then the
//! extension, then JSON and CSV structure, then the UTF-8 check. Two additions: DOCX is recognised
//! by the `word/document.xml` entry inside a ZIP container, and Markdown has its own MIME type.

use std::io::Cursor;
use std::path::Path;

use super::{MIME_CSV, MIME_DOCX, MIME_GZIP, MIME_HTML, MIME_JSON, MIME_MARKDOWN, MIME_OCTET_STREAM, MIME_PDF, MIME_PLAIN, MIME_ZIP};

/// Detect the MIME type of `data`. `filename` is used only as a hint (its extension).
///
/// Returns one of the `MIME_*` constants of this module, or [`MIME_OCTET_STREAM`] for binary
/// content with no known signature.
pub fn detect_mime(data: &[u8], filename: &str) -> &'static str {
    let ext = Path::new(filename).extension().and_then(|e| e.to_str()).map(str::to_ascii_lowercase).unwrap_or_default();

    if data.starts_with(b"%PDF-") {
        return MIME_PDF;
    }
    if data.starts_with(b"PK\x03\x04") {
        return if is_docx(data) { MIME_DOCX } else { MIME_ZIP };
    }
    if data.starts_with(b"\x1f\x8b") {
        return MIME_GZIP;
    }

    let sample = trim_start_ascii(&data[..data.len().min(1024)]).to_ascii_lowercase();
    if sample.starts_with(b"<!doctype html") || sample.starts_with(b"<html") {
        return MIME_HTML;
    }

    match ext.as_str() {
        "pdf" => return MIME_PDF,
        "zip" => return MIME_ZIP,
        "docx" if is_docx(data) => return MIME_DOCX,
        "json" => return MIME_JSON,
        "csv" => return MIME_CSV,
        "html" | "htm" => return MIME_HTML,
        "md" | "markdown" => return MIME_MARKDOWN,
        "txt" | "log" => return MIME_PLAIN,
        _ => {}
    }

    let Ok(text) = std::str::from_utf8(data) else {
        return MIME_OCTET_STREAM;
    };
    if looks_like_json(text) {
        return MIME_JSON;
    }
    if looks_like_csv(text, ext == "csv") {
        return MIME_CSV;
    }
    MIME_PLAIN
}

/// True when `data` is a ZIP container with a `word/document.xml` entry.
pub(crate) fn is_docx(data: &[u8]) -> bool {
    zip::ZipArchive::new(Cursor::new(data)).is_ok_and(|archive| archive.index_for_name("word/document.xml").is_some())
}

fn trim_start_ascii(data: &[u8]) -> &[u8] {
    let start = data.iter().position(|b| !b.is_ascii_whitespace()).unwrap_or(data.len());
    &data[start..]
}

fn looks_like_json(text: &str) -> bool {
    let t = text.trim();
    let structured = (t.starts_with('{') && t.ends_with('}')) || (t.starts_with('[') && t.ends_with(']'));
    structured && serde_json::from_str::<serde_json::Value>(t).is_ok()
}

fn looks_like_csv(text: &str, csv_extension: bool) -> bool {
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).take(5).collect();
    if lines.len() < 2 || !lines.iter().all(|l| l.contains(',') || l.contains('\t')) {
        return false;
    }
    csv_extension || (lines[0].contains(',') && lines[0].split(',').count() > 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn magic_bytes_win() {
        assert_eq!(detect_mime(b"%PDF-1.4 ...", "doc.txt"), MIME_PDF);
        assert_eq!(detect_mime(b"\x1f\x8b\x08", "x"), MIME_GZIP);
        assert_eq!(detect_mime(b"PK\x03\x04junk", "file.zip"), MIME_ZIP);
    }

    #[test]
    fn html_is_sniffed_then_extension() {
        assert_eq!(detect_mime(b"  <!DOCTYPE html><p>x</p>", "x.txt"), MIME_HTML);
        assert_eq!(detect_mime(b"<html><body>test</body></html>", "index.html"), MIME_HTML);
        assert_eq!(detect_mime(b"anything", "page.HTM"), MIME_HTML);
    }

    #[test]
    fn extensions_map_to_types() {
        assert_eq!(detect_mime(b"{\"key\": \"value\"}", "data.json"), MIME_JSON);
        assert_eq!(detect_mime(b"a,b,c\n1,2,3", "table.csv"), MIME_CSV);
        assert_eq!(detect_mime(b"plain text content", "notes.txt"), MIME_PLAIN);
        assert_eq!(detect_mime(b"# Title", "README.md"), MIME_MARKDOWN);
        assert_eq!(detect_mime(b"# Title", "README.markdown"), MIME_MARKDOWN);
    }

    #[test]
    fn structure_is_used_without_extension() {
        assert_eq!(detect_mime(b"[1, 2, 3]", ""), MIME_JSON);
        assert_eq!(detect_mime(b"{not json}", ""), MIME_PLAIN);
        assert_eq!(detect_mime(b"name,age\nann,3\nbo,4", ""), MIME_CSV);
        assert_eq!(detect_mime(b"just a sentence", ""), MIME_PLAIN);
    }

    #[test]
    fn invalid_utf8_without_signature_is_binary() {
        assert_eq!(detect_mime(&[0xff, 0xfe, 0x00, 0x81], "blob.bin"), MIME_OCTET_STREAM);
    }

    #[test]
    fn docx_is_recognised_by_content() {
        let mut buf = Vec::new();
        {
            let mut w = zip::ZipWriter::new(Cursor::new(&mut buf));
            let opts: zip::write::SimpleFileOptions = zip::write::SimpleFileOptions::default();
            w.start_file("[Content_Types].xml", opts).unwrap();
            std::io::Write::write_all(&mut w, b"<Types/>").unwrap();
            w.start_file("word/document.xml", opts).unwrap();
            std::io::Write::write_all(&mut w, b"<w:document/>").unwrap();
            w.finish().unwrap();
        }
        assert_eq!(detect_mime(&buf, "report.bin"), MIME_DOCX);
        assert_eq!(detect_mime(&buf, "report.docx"), MIME_DOCX);
    }

    #[test]
    fn plain_zip_without_document_xml_is_zip() {
        let mut buf = Vec::new();
        {
            let mut w = zip::ZipWriter::new(Cursor::new(&mut buf));
            w.start_file("a.txt", zip::write::SimpleFileOptions::default()).unwrap();
            std::io::Write::write_all(&mut w, b"hi").unwrap();
            w.finish().unwrap();
        }
        assert_eq!(detect_mime(&buf, "bundle.zip"), MIME_ZIP);
    }
}
