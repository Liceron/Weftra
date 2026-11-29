//! ZIP export/import of flows (Langflow's multi-flow download and project download/upload).
//!
//! Import guards: at most [`MAX_ENTRIES`] entries, [`MAX_UNCOMPRESSED`] bytes in total (counted while
//! reading, not trusted from the header), no absolute or `..` paths, JSON files only (macOS `__MACOSX`
//! metadata and directories are skipped).

use std::io::{Cursor, Read, Write};

use serde_json::Value;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

use crate::error::ApiError;

/// Maximum number of entries in an uploaded archive.
pub const MAX_ENTRIES: usize = 100;
/// Maximum total uncompressed size of an uploaded archive.
pub const MAX_UNCOMPRESSED: u64 = 50 * 1024 * 1024;

/// True when `bytes` start with a ZIP local file header.
pub fn is_zip(bytes: &[u8]) -> bool {
    bytes.starts_with(b"PK\x03\x04")
}

/// `name` reduced to a safe file name (`[A-Za-z0-9 ._-]`, at most 100 characters, never empty).
pub fn sanitize(name: &str) -> String {
    let s: String = name.chars().map(|c| if c.is_ascii_alphanumeric() || matches!(c, ' ' | '.' | '_' | '-') { c } else { '_' }).collect();
    let s = s.trim().trim_matches('.').chars().take(100).collect::<String>();
    if s.is_empty() {
        "flow".into()
    } else {
        s
    }
}

/// A ZIP with one `<sanitized name>.json` per `(name, document)` (duplicates get ` (n)`).
pub fn write_flows(entries: &[(String, Value)]) -> Result<Vec<u8>, ApiError> {
    let mut zw = ZipWriter::new(Cursor::new(Vec::new()));
    let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
    let mut used: Vec<String> = vec![];
    for (name, doc) in entries {
        let base = sanitize(name);
        let mut file = format!("{base}.json");
        let mut n = 1;
        while used.contains(&file) {
            file = format!("{base} ({n}).json");
            n += 1;
        }
        used.push(file.clone());
        let body = serde_json::to_vec_pretty(doc).map_err(|e| ApiError::internal(e.to_string()))?;
        zw.start_file(file, opts).map_err(|e| ApiError::internal(format!("zip: {e}")))?;
        zw.write_all(&body).map_err(|e| ApiError::internal(format!("zip: {e}")))?;
    }
    Ok(zw.finish().map_err(|e| ApiError::internal(format!("zip: {e}")))?.into_inner())
}

/// A ZIP of raw files `(name, bytes)`; repeated names (compared case-insensitively) get ` (n)`.
pub fn write_files(entries: &[(String, Vec<u8>)]) -> Result<Vec<u8>, ApiError> {
    let mut zw = ZipWriter::new(Cursor::new(Vec::new()));
    let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
    let mut used: Vec<String> = vec![];
    for (name, bytes) in entries {
        let base: String = name.chars().filter(|c| !c.is_control() && !matches!(c, '/' | '\\')).collect();
        let base = if base.trim().is_empty() || base == "." || base == ".." { "file".to_owned() } else { base };
        let mut file = base.clone();
        let mut n = 1;
        while used.contains(&file.to_lowercase()) {
            file = match base.rsplit_once('.') {
                Some((stem, ext)) if !stem.is_empty() => format!("{stem} ({n}).{ext}"),
                _ => format!("{base} ({n})"),
            };
            n += 1;
        }
        used.push(file.to_lowercase());
        zw.start_file(file, opts).map_err(|e| ApiError::internal(format!("zip: {e}")))?;
        zw.write_all(bytes).map_err(|e| ApiError::internal(format!("zip: {e}")))?;
    }
    Ok(zw.finish().map_err(|e| ApiError::internal(format!("zip: {e}")))?.into_inner())
}

/// The JSON documents of an uploaded archive, in archive order.
pub fn read_json_entries(bytes: &[u8]) -> Result<Vec<Value>, ApiError> {
    let bad = |m: String| ApiError::unprocessable(m);
    let mut za = ZipArchive::new(Cursor::new(bytes)).map_err(|e| bad(format!("invalid zip archive: {e}")))?;
    if za.len() > MAX_ENTRIES {
        return Err(bad(format!("the archive has more than {MAX_ENTRIES} entries")));
    }
    let mut total: u64 = 0;
    let mut out = vec![];
    for i in 0..za.len() {
        let mut f = za.by_index(i).map_err(|e| bad(format!("invalid zip entry: {e}")))?;
        let raw = f.name().to_owned();
        let absolute = raw.starts_with('/') || raw.starts_with('\\') || raw.contains(':');
        let Some(path) = f.enclosed_name().filter(|_| !absolute) else { return Err(bad(format!("unsafe path in archive: {raw}"))) };
        if f.is_dir() || path.components().any(|c| c.as_os_str() == "__MACOSX") {
            continue;
        }
        if !path.extension().is_some_and(|e| e.eq_ignore_ascii_case("json")) {
            return Err(bad(format!("only .json files are accepted in an archive (found {raw})")));
        }
        let mut buf = Vec::new();
        let budget = MAX_UNCOMPRESSED - total;
        f.by_ref().take(budget + 1).read_to_end(&mut buf).map_err(|e| bad(format!("cannot read {raw}: {e}")))?;
        total += buf.len() as u64;
        if total > MAX_UNCOMPRESSED {
            return Err(bad(format!("the archive expands to more than {} MiB", MAX_UNCOMPRESSED / (1024 * 1024))));
        }
        out.push(serde_json::from_slice(&buf).map_err(|e| bad(format!("{raw} is not valid JSON: {e}")))?);
    }
    if out.is_empty() {
        return Err(bad("the archive contains no flow".into()));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn raw_zip(files: &[(&str, &[u8])]) -> Vec<u8> {
        let mut zw = ZipWriter::new(Cursor::new(Vec::new()));
        for (n, b) in files {
            zw.start_file(*n, SimpleFileOptions::default()).unwrap();
            zw.write_all(b).unwrap();
        }
        zw.finish().unwrap().into_inner()
    }

    #[test]
    fn round_trip_with_duplicate_names() {
        let z = write_flows(&[("A/b".into(), json!({"name": "1"})), ("A/b".into(), json!({"name": "2"}))]).unwrap();
        assert!(is_zip(&z));
        let back = read_json_entries(&z).unwrap();
        assert_eq!(back, vec![json!({"name": "1"}), json!({"name": "2"})]);
        let mut za = ZipArchive::new(Cursor::new(z)).unwrap();
        assert_eq!(za.by_index(1).unwrap().name(), "A_b (1).json");
        assert_eq!(sanitize("../.."), "_");
        assert_eq!(sanitize(""), "flow");
    }

    #[test]
    fn guards_reject_traversal_non_json_too_many_and_too_big() {
        assert!(read_json_entries(&raw_zip(&[("../evil.json", b"{}")])).unwrap_err().detail.as_str().unwrap().contains("unsafe path"));
        assert!(read_json_entries(&raw_zip(&[("/abs.json", b"{}")])).is_err());
        assert!(read_json_entries(&raw_zip(&[("x.sh", b"echo")])).unwrap_err().detail.as_str().unwrap().contains("only .json"));
        let many: Vec<(String, Vec<u8>)> = (0..=MAX_ENTRIES).map(|i| (format!("{i}.json"), b"{}".to_vec())).collect();
        let refs: Vec<(&str, &[u8])> = many.iter().map(|(n, b)| (n.as_str(), b.as_slice())).collect();
        assert!(read_json_entries(&raw_zip(&refs)).unwrap_err().detail.as_str().unwrap().contains("entries"));
        // a highly compressible entry beyond the limit (zip bomb shape)
        let mut zw = ZipWriter::new(Cursor::new(Vec::new()));
        zw.start_file("big.json", SimpleFileOptions::default().compression_method(CompressionMethod::Deflated)).unwrap();
        let chunk = vec![b' '; 1024 * 1024];
        for _ in 0..51 {
            zw.write_all(&chunk).unwrap();
        }
        let bomb = zw.finish().unwrap().into_inner();
        assert!(bomb.len() < 1024 * 1024);
        assert!(read_json_entries(&bomb).unwrap_err().detail.as_str().unwrap().contains("MiB"));
        assert!(read_json_entries(&raw_zip(&[("__MACOSX/._a.json", b"x"), ("a.json", b"{\"ok\":1}")])).unwrap() == vec![json!({"ok": 1})]);
        assert!(read_json_entries(b"PK\x03\x04garbage").is_err());
    }
}
