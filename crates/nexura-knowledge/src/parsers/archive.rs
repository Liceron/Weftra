//! ZIP archives: every supported member becomes its own parsed document.
//!
//! Guards, in the order they run:
//! 1. raw size (`max_file_bytes`) and entry count (`max_archive_members`);
//! 2. every entry name is checked for traversal (`..`, absolute or drive-prefixed paths,
//!    backslashes, NUL) and the declared sizes are summed against `max_expansion_bytes`, all
//!    before any entry body is read;
//! 3. each entry is read through a byte budget shared by the archive, so the bytes actually
//!    produced are capped whatever the headers claim, and the per-entry compression ratio is
//!    checked on both the declared and the produced size;
//! 4. each entry is typed with [`detect_mime`] and parsed. Unsupported entries (binary, nested
//!    archives, empty text) are skipped and counted. Nested archives are never expanded.
//!
//! Parsing finishes for every member before the caller ingests anything, so a bad member aborts
//! the archive as a whole.

use std::io::{Cursor, Read, Seek};

use nexura_core::Result;
use serde_json::json;

use super::mime::detect_mime;
use super::{
    check_raw_size, parse_document, parse_error, ParseLimits, ParsedDocument, MIME_CSV, MIME_DOCX, MIME_HTML, MIME_JSON, MIME_MARKDOWN,
    MIME_PDF, MIME_PLAIN, RATIO_CHECK_MIN_BYTES,
};

/// One parsed archive member.
#[derive(Debug, Clone, PartialEq)]
pub struct ArchiveMember {
    /// Member path inside the archive, as stored (for example `docs/readme.md`).
    pub path: String,
    /// The parsed member. Its metadata includes `archive_member`.
    pub parsed: ParsedDocument,
}

/// The result of parsing an archive.
#[derive(Debug, Clone, PartialEq)]
pub struct ArchiveOutput {
    /// Supported members, in archive order.
    pub members: Vec<ArchiveMember>,
    /// Entries skipped as unsupported, empty or directories are not counted.
    pub skipped_entries: usize,
}

/// Parse a ZIP archive into its supported members. See the module docs for the guards.
pub fn parse_archive(name: &str, data: &[u8], limits: &ParseLimits) -> Result<ArchiveOutput> {
    check_raw_size(name, data, limits)?;
    let mut archive = zip::ZipArchive::new(Cursor::new(data))
        .map_err(|e| parse_error("MALFORMED_DOCUMENT", format!("'{name}' (application/zip): {e}")))?;

    let count = archive.len();
    if count > limits.max_archive_members {
        return Err(parse_error(
            "OVERSIZED_DOCUMENT",
            format!("'{name}' exceeded archive_members limit: {count} > {}", limits.max_archive_members),
        ));
    }

    // Pass 1: names and declared sizes, before any body is read.
    let mut declared_total: u64 = 0;
    for idx in 0..count {
        let entry = archive
            .by_index_raw(idx)
            .map_err(|e| parse_error("MALFORMED_DOCUMENT", format!("'{name}' (application/zip): entry {idx}: {e}")))?;
        check_entry_name(name, entry.name())?;
        declared_total = declared_total.saturating_add(entry.size());
    }
    let max_expansion = u64::try_from(limits.max_expansion_bytes).unwrap_or(u64::MAX);
    if declared_total > max_expansion {
        return Err(decompression_bomb(name, declared_total, max_expansion));
    }

    // Pass 2: read, type and parse every supported member.
    let mut produced: u64 = 0;
    let mut members = Vec::new();
    let mut skipped_entries = 0usize;
    for idx in 0..count {
        let mut entry = archive
            .by_index(idx)
            .map_err(|e| parse_error("MALFORMED_DOCUMENT", format!("'{name}' (application/zip): entry {idx}: {e}")))?;
        if entry.is_dir() {
            continue;
        }
        let path = entry.name().to_owned();
        let compressed = entry.compressed_size();
        let declared = entry.size();
        let bytes = read_capped(&mut entry, &path, compressed, declared, &mut produced, max_expansion, limits)?;
        drop(entry);

        let mime = detect_mime(&bytes, &path);
        if !is_supported_member(mime) {
            skipped_entries += 1;
            continue;
        }
        let mut parsed = parse_document(&path, mime, &bytes, limits)?;
        if parsed.text.trim().is_empty() {
            skipped_entries += 1;
            continue;
        }
        parsed.metadata.insert("archive_member".into(), json!(path));
        members.push(ArchiveMember { path, parsed });
    }
    Ok(ArchiveOutput { members, skipped_entries })
}

/// Read the named entry of a container (used for DOCX). Returns `None` when it is absent.
pub(super) fn read_zip_entry<R: Read + Seek>(
    archive: &mut zip::ZipArchive<R>,
    entry_name: &str,
    limits: &ParseLimits,
) -> Result<Option<Vec<u8>>> {
    let Some(idx) = archive.index_for_name(entry_name) else {
        return Ok(None);
    };
    let mut entry = archive
        .by_index(idx)
        .map_err(|e| parse_error("MALFORMED_DOCUMENT", format!("cannot open {entry_name}: {e}")))?;
    let compressed = entry.compressed_size();
    let declared = entry.size();
    let max_expansion = u64::try_from(limits.max_expansion_bytes).unwrap_or(u64::MAX);
    let mut produced = 0u64;
    let bytes = read_capped(&mut entry, entry_name, compressed, declared, &mut produced, max_expansion, limits)?;
    Ok(Some(bytes))
}

/// Read one entry to memory under the shared byte budget and the ratio guard.
fn read_capped<R: Read>(
    entry: &mut R,
    name: &str,
    compressed: u64,
    declared: u64,
    produced: &mut u64,
    max_expansion: u64,
    limits: &ParseLimits,
) -> Result<Vec<u8>> {
    check_ratio(name, declared, compressed, limits)?;
    let remaining = max_expansion.saturating_sub(*produced);
    let mut buf = Vec::new();
    // One byte past the budget is enough to detect an overrun without reading the whole bomb.
    entry
        .take(remaining.saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(|e| parse_error("MALFORMED_DOCUMENT", format!("cannot read '{name}': {e}")))?;
    let got = u64::try_from(buf.len()).unwrap_or(u64::MAX);
    if got > remaining {
        return Err(decompression_bomb(name, produced.saturating_add(got), max_expansion));
    }
    *produced += got;
    check_ratio(name, got, compressed, limits)?;
    Ok(buf)
}

fn check_ratio(name: &str, uncompressed: u64, compressed: u64, limits: &ParseLimits) -> Result<()> {
    if uncompressed < RATIO_CHECK_MIN_BYTES {
        return Ok(());
    }
    let ratio = uncompressed / compressed.max(1);
    if ratio > limits.max_compression_ratio {
        return Err(parse_error(
            "DECOMPRESSION_BOMB",
            format!("'{name}' compression ratio {ratio}:1 exceeds the {}:1 limit", limits.max_compression_ratio),
        ));
    }
    Ok(())
}

fn decompression_bomb(name: &str, uncompressed: u64, max_expansion: u64) -> nexura_core::NexuraError {
    parse_error(
        "DECOMPRESSION_BOMB",
        format!("'{name}' uncompressed size {uncompressed} bytes exceeds limit {max_expansion} bytes"),
    )
}

/// Reject entry names that could escape the extraction root or confuse path handling.
fn check_entry_name(archive_name: &str, entry_name: &str) -> Result<()> {
    let bytes = entry_name.as_bytes();
    let drive_prefixed = bytes.len() >= 2 && bytes[1] == b':' && bytes[0].is_ascii_alphabetic();
    let unsafe_name = entry_name.is_empty()
        || entry_name.contains('\0')
        || entry_name.contains('\\')
        || entry_name.starts_with('/')
        || drive_prefixed
        || entry_name.split('/').any(|part| part == "..");
    if unsafe_name {
        return Err(parse_error(
            "UNSAFE_ARCHIVE_ENTRY",
            format!("'{archive_name}' contains an unsafe entry name {entry_name:?}"),
        ));
    }
    Ok(())
}

/// Members of these types are parsed; anything else is skipped.
fn is_supported_member(mime: &str) -> bool {
    matches!(mime, MIME_PLAIN | MIME_MARKDOWN | MIME_CSV | MIME_JSON | MIME_HTML | MIME_PDF | MIME_DOCX)
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::*;
    use crate::parsers::MIME_ZIP;

    fn build_zip(entries: &[(&str, &[u8])], method: zip::CompressionMethod) -> Vec<u8> {
        let mut buf = Vec::new();
        {
            let mut w = zip::ZipWriter::new(Cursor::new(&mut buf));
            for (name, body) in entries {
                let opts = zip::write::SimpleFileOptions::default().compression_method(method);
                w.start_file(*name, opts).unwrap();
                w.write_all(body).unwrap();
            }
            w.finish().unwrap();
        }
        buf
    }

    #[test]
    fn members_are_parsed_by_type_and_unsupported_ones_skipped() {
        let zip_bytes = build_zip(
            &[
                ("notes/readme.md", b"# Readme\n\nHello"),
                ("data/rows.csv", b"a,b\n1,2"),
                ("image.png", &[0x89, b'P', b'N', b'G', 0, 1, 2, 255]),
                ("empty.txt", b"   "),
                ("nested.zip", b"PK\x03\x04 nested"),
            ],
            zip::CompressionMethod::Deflated,
        );
        let out = parse_archive("bundle.zip", &zip_bytes, &ParseLimits::default()).unwrap();
        let paths: Vec<&str> = out.members.iter().map(|m| m.path.as_str()).collect();
        assert_eq!(paths, ["notes/readme.md", "data/rows.csv"]);
        assert_eq!(out.skipped_entries, 3);
        assert_eq!(out.members[0].parsed.text, "# Readme\n\nHello");
        assert_eq!(out.members[0].parsed.metadata["archive_member"], json!("notes/readme.md"));
    }

    #[test]
    fn path_traversal_names_reject_the_whole_archive() {
        for bad in ["../escape.txt", "docs/../../x.txt", "/abs/path.txt", "C:/win.txt", "back\\slash.txt"] {
            let zip_bytes = build_zip(&[("ok.txt", b"fine"), (bad, b"evil")], zip::CompressionMethod::Stored);
            let err = parse_archive("evil.zip", &zip_bytes, &ParseLimits::default()).unwrap_err();
            assert!(err.to_string().contains("UNSAFE_ARCHIVE_ENTRY"), "name {bad:?} was not rejected: {err}");
        }
    }

    #[test]
    fn traversal_late_in_archive_still_rejects_everything() {
        // The bad entry is the fifth one; pass 1 validates names before any member is parsed.
        let mut entries: Vec<(String, Vec<u8>)> = (0..4).map(|i| (format!("ok{i}.txt"), b"x".to_vec())).collect();
        entries.push(("../../etc/passwd".into(), b"root".to_vec()));
        let refs: Vec<(&str, &[u8])> = entries.iter().map(|(n, b)| (n.as_str(), b.as_slice())).collect();
        let zip_bytes = build_zip(&refs, zip::CompressionMethod::Stored);
        let err = parse_archive("late.zip", &zip_bytes, &ParseLimits::default()).unwrap_err();
        assert!(err.to_string().contains("UNSAFE_ARCHIVE_ENTRY"));
    }

    #[test]
    fn declared_expansion_over_the_limit_is_a_bomb() {
        let body = vec![b'x'; 500_000];
        let zip_bytes = build_zip(&[("huge.txt", &body)], zip::CompressionMethod::Deflated);
        let limits = ParseLimits { max_expansion_bytes: 100_000, ..ParseLimits::default() };
        let err = parse_archive("bomb.zip", &zip_bytes, &limits).unwrap_err();
        assert!(err.to_string().contains("DECOMPRESSION_BOMB"), "{err}");
    }

    #[test]
    fn high_ratio_member_is_rejected_by_the_ratio_guard() {
        // 2 MiB of one byte deflates to a few kilobytes: ratio far above 100:1.
        let body = vec![b'a'; 2 * 1024 * 1024];
        let zip_bytes = build_zip(&[("zeros.txt", &body)], zip::CompressionMethod::Deflated);
        let err = parse_archive("ratio.zip", &zip_bytes, &ParseLimits::default()).unwrap_err();
        assert!(err.to_string().contains("DECOMPRESSION_BOMB"), "{err}");
        assert!(err.to_string().contains("ratio"), "{err}");
    }

    #[test]
    fn member_count_limit_is_enforced() {
        let zip_bytes = build_zip(&[("a.txt", b"a"), ("b.txt", b"b"), ("c.txt", b"c")], zip::CompressionMethod::Stored);
        let limits = ParseLimits { max_archive_members: 2, ..ParseLimits::default() };
        let err = parse_archive("many.zip", &zip_bytes, &limits).unwrap_err();
        assert!(err.to_string().contains("OVERSIZED_DOCUMENT"));
    }

    #[test]
    fn corrupt_archive_is_malformed() {
        let err = parse_archive("junk.zip", b"PK\x03\x04 not really a zip", &ParseLimits::default()).unwrap_err();
        assert!(err.to_string().contains("MALFORMED_DOCUMENT"));
        assert_eq!(detect_mime(b"PK\x03\x04", "x.zip"), MIME_ZIP);
    }

    #[test]
    fn name_checks_accept_ordinary_paths() {
        assert!(check_entry_name("a.zip", "dir/sub/file.txt").is_ok());
        assert!(check_entry_name("a.zip", "dir/").is_ok());
        assert!(check_entry_name("a.zip", "..notdots/file.txt").is_ok());
    }
}
