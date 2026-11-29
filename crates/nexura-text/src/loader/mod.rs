//! Document loaders for local files.
//!
//! Every loader reads its input with `tokio::fs`, decodes UTF-8 (strictly, or lossily when
//! asked) and returns [`Document`]s whose metadata always includes `source`, the file path the
//! content came from. Parsing is separate from I/O: each format also exposes a synchronous
//! `*_from_str` entry point so the logic can be tested without touching the filesystem.

use std::path::Path;

use async_trait::async_trait;
use nexura_core::{Document, NexuraError, Result};
use serde_json::Value;

mod csv;
mod directory;
mod html;
mod json;
mod markdown;
mod text;

pub use csv::{parse_csv, CsvLoader};
pub use directory::{glob_match, DirectoryLoader, FileParser};
pub use html::{strip_html, HtmlTextLoader};
pub use json::{JsonLinesLoader, JsonLoader, JsonPath, JsonPathSegment};
pub use markdown::{parse_front_matter, MarkdownLoader};
pub use text::TextLoader;

/// Something that produces documents from a source.
#[async_trait]
pub trait DocumentLoader: Send + Sync {
    /// Load all documents.
    async fn load(&self) -> Result<Vec<Document>>;
}

/// Decode file bytes as UTF-8. A leading byte-order mark is removed. With `lossy`, invalid
/// sequences become U+FFFD; otherwise they are an error naming the file.
pub(crate) fn decode(bytes: Vec<u8>, lossy: bool, path: &Path) -> Result<String> {
    let text = if lossy {
        String::from_utf8_lossy(&bytes).into_owned()
    } else {
        String::from_utf8(bytes).map_err(|_| {
            NexuraError::validation(format!(
                "{} is not valid UTF-8 (enable lossy decoding to replace invalid bytes)",
                path.display()
            ))
        })?
    };
    Ok(match text.strip_prefix('\u{feff}') {
        Some(rest) => rest.to_string(),
        None => text,
    })
}

/// Read a file and decode it as text.
pub(crate) async fn read_text(path: &Path, lossy: bool) -> Result<String> {
    let bytes = tokio::fs::read(path)
        .await
        .map_err(|e| NexuraError::Storage(format!("reading {}: {e}", path.display())))?;
    decode(bytes, lossy, path)
}

/// A document with the given content and a `source` entry for `path`.
pub(crate) fn document_for(path: &str, content: String) -> Document {
    Document::new(content).with_metadata("source", Value::String(path.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strict_decode_rejects_invalid_utf8_and_names_file() {
        let err = decode(vec![0x66, 0xff], false, Path::new("/x/y.txt")).unwrap_err();
        assert!(err.to_string().contains("/x/y.txt"));
    }

    #[test]
    fn lossy_decode_replaces_invalid_bytes() {
        assert_eq!(decode(vec![0x66, 0xff, 0x67], true, Path::new("f")).unwrap(), "f\u{fffd}g");
    }

    #[test]
    fn bom_is_removed() {
        let bytes = "\u{feff}hello".as_bytes().to_vec();
        assert_eq!(decode(bytes, false, Path::new("f")).unwrap(), "hello");
    }

    #[test]
    fn unicode_text_decodes() {
        let bytes = "héllo 世界".as_bytes().to_vec();
        assert_eq!(decode(bytes, false, Path::new("f")).unwrap(), "héllo 世界");
    }
}
