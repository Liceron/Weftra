//! Loads every matching file under a directory.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use nexura_core::{Document, Result};
use serde_json::Value;

use super::{document_for, read_text, DocumentLoader};

/// Turns a file's path and text into documents. Parsers that do not set `source` get the path.
pub type FileParser = Arc<dyn Fn(&Path, &str) -> Result<Vec<Document>> + Send + Sync>;

/// Loads all files under a root directory whose names or relative paths match a glob.
///
/// * A pattern without `/` matches the file name at any depth (`*.md`).
/// * A pattern with `/` matches the path relative to the root (`docs/**/*.md`).
/// * Supported syntax: `*` (any run of characters except `/`), `?` (one such character),
///   `**` (any number of directories, including none). Character classes are not supported.
/// * Hidden entries (names starting with `.`) and symbolic links are skipped.
///
/// By default each file is loaded as one text document. Use
/// [`with_parser`](Self::with_parser) to parse files with another loader's logic.
#[derive(Clone)]
pub struct DirectoryLoader {
    root: PathBuf,
    glob: String,
    recursive: bool,
    lossy: bool,
    parser: FileParser,
}

impl std::fmt::Debug for DirectoryLoader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DirectoryLoader")
            .field("root", &self.root)
            .field("glob", &self.glob)
            .field("recursive", &self.recursive)
            .field("lossy", &self.lossy)
            .finish_non_exhaustive()
    }
}

impl DirectoryLoader {
    /// Load every file under `root` (recursively, glob `**/*`, one document per file).
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            glob: "**/*".to_string(),
            recursive: true,
            lossy: false,
            parser: Arc::new(|path, text| Ok(vec![document_for(&path.to_string_lossy(), text.to_string())])),
        }
    }

    /// Only files matching `pattern` are loaded.
    pub fn with_glob(mut self, pattern: impl Into<String>) -> Self {
        self.glob = pattern.into();
        self
    }

    /// Descend into subdirectories (default: true). When false, only files directly in the root
    /// are considered.
    pub fn with_recursive(mut self, recursive: bool) -> Self {
        self.recursive = recursive;
        self
    }

    /// Replace invalid UTF-8 instead of failing (default: false).
    pub fn with_lossy(mut self, lossy: bool) -> Self {
        self.lossy = lossy;
        self
    }

    /// Parse each file with `parser` instead of loading it as plain text.
    pub fn with_parser<F>(mut self, parser: F) -> Self
    where
        F: Fn(&Path, &str) -> Result<Vec<Document>> + Send + Sync + 'static,
    {
        self.parser = Arc::new(parser);
        self
    }

    /// Collect matching file paths in sorted order.
    async fn matching_files(&self) -> Result<Vec<PathBuf>> {
        let mut files = Vec::new();
        let mut pending = vec![self.root.clone()];
        while let Some(dir) = pending.pop() {
            let mut entries = tokio::fs::read_dir(&dir).await?;
            while let Some(entry) = entries.next_entry().await? {
                let name = entry.file_name().to_string_lossy().into_owned();
                if name.starts_with('.') {
                    continue;
                }
                let path = entry.path();
                let file_type = entry.file_type().await?;
                if file_type.is_dir() {
                    if self.recursive {
                        pending.push(path);
                    }
                } else if file_type.is_file() {
                    let rel = relative_path(&self.root, &path);
                    let subject = if self.glob.contains('/') { rel.as_str() } else { name.as_str() };
                    if glob_match(&self.glob, subject) {
                        files.push(path);
                    }
                }
            }
        }
        files.sort();
        Ok(files)
    }
}

/// `path` relative to `root`, with `/` separators.
fn relative_path(root: &Path, path: &Path) -> String {
    let rel = path.strip_prefix(root).unwrap_or(path);
    rel.components().map(|c| c.as_os_str().to_string_lossy().into_owned()).collect::<Vec<_>>().join("/")
}

#[async_trait]
impl DocumentLoader for DirectoryLoader {
    async fn load(&self) -> Result<Vec<Document>> {
        let mut out = Vec::new();
        for path in self.matching_files().await? {
            let text = read_text(&path, self.lossy).await?;
            for mut doc in (self.parser)(&path, &text)? {
                if !doc.metadata.contains_key("source") {
                    doc.metadata.insert("source".to_string(), Value::String(path.to_string_lossy().into_owned()));
                }
                out.push(doc);
            }
        }
        Ok(out)
    }
}

/// Match `text` against a glob pattern (see [`DirectoryLoader`] for the syntax).
pub fn glob_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let s: Vec<char> = text.chars().collect();
    match_chars(&p, &s)
}

fn match_chars(p: &[char], s: &[char]) -> bool {
    let Some((&head, rest)) = p.split_first() else {
        return s.is_empty();
    };
    if head == '*' && rest.first() == Some(&'*') {
        // "**": any number of whole directories, including none.
        let mut after = &rest[1..];
        if after.first() == Some(&'/') {
            after = &after[1..];
        }
        if after.is_empty() {
            return true;
        }
        for i in 0..=s.len() {
            if (i == 0 || s[i - 1] == '/') && match_chars(after, &s[i..]) {
                return true;
            }
        }
        return false;
    }
    match head {
        '*' => {
            for i in 0..=s.len() {
                if match_chars(rest, &s[i..]) {
                    return true;
                }
                if i < s.len() && s[i] == '/' {
                    break;
                }
            }
            false
        }
        '?' => !s.is_empty() && s[0] != '/' && match_chars(rest, &s[1..]),
        literal => !s.is_empty() && s[0] == literal && match_chars(rest, &s[1..]),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::loader::markdown::markdown_document;

    #[test]
    fn glob_star_stays_in_one_segment() {
        assert!(glob_match("*.md", "a.md"));
        assert!(!glob_match("*.md", "dir/a.md"));
        assert!(glob_match("a*", "abc"));
        assert!(glob_match("*", ""));
    }

    #[test]
    fn glob_double_star_crosses_directories() {
        assert!(glob_match("**/*.md", "a.md"));
        assert!(glob_match("**/*.md", "x/y/a.md"));
        assert!(!glob_match("**/*.md", "x/y/a.txt"));
        assert!(glob_match("docs/**", "docs/a/b/c"));
        assert!(glob_match("docs/**/*.md", "docs/a.md"));
        assert!(glob_match("docs/**/*.md", "docs/q/a.md"));
        assert!(!glob_match("docs/**/*.md", "other/a.md"));
    }

    #[test]
    fn glob_question_mark_and_literals() {
        assert!(glob_match("f?o.txt", "foo.txt"));
        assert!(!glob_match("f?o.txt", "fo.txt"));
        assert!(!glob_match("f?.txt", "f/.txt"));
        assert!(glob_match("exact.rs", "exact.rs"));
        assert!(glob_match("ü?.txt", "üx.txt"));
    }

    #[test]
    fn glob_empty_pattern_matches_only_empty() {
        assert!(glob_match("", ""));
        assert!(!glob_match("", "a"));
    }

    #[test]
    fn relative_paths_use_forward_slashes() {
        let root = Path::new("/r");
        assert_eq!(relative_path(root, Path::new("/r/a/b.md")), "a/b.md");
        assert_eq!(relative_path(root, Path::new("/r/c.md")), "c.md");
    }

    #[tokio::test]
    async fn loads_recursively_with_sources_sorted() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::write(root.join("b.txt"), "B").unwrap();
        std::fs::write(root.join("a.txt"), "A").unwrap();
        std::fs::write(root.join("sub").join("c.txt"), "C").unwrap();
        std::fs::write(root.join("skip.md"), "M").unwrap();
        let docs = DirectoryLoader::new(root).with_glob("*.txt").load().await.unwrap();
        let contents: Vec<&str> = docs.iter().map(|d| d.page_content.as_str()).collect();
        assert_eq!(contents, vec!["A", "B", "C"]);
        assert!(docs[2].metadata["source"].as_str().unwrap().ends_with("c.txt"));
    }

    #[tokio::test]
    async fn non_recursive_ignores_subdirectories() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("sub")).unwrap();
        std::fs::write(dir.path().join("top.txt"), "T").unwrap();
        std::fs::write(dir.path().join("sub").join("deep.txt"), "D").unwrap();
        let docs = DirectoryLoader::new(dir.path()).with_recursive(false).load().await.unwrap();
        assert_eq!(docs.len(), 1);
        assert_eq!(docs[0].page_content, "T");
    }

    #[tokio::test]
    async fn path_glob_matches_relative_location() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("docs")).unwrap();
        std::fs::write(dir.path().join("docs").join("guide.md"), "G").unwrap();
        std::fs::write(dir.path().join("guide.md"), "root").unwrap();
        let docs = DirectoryLoader::new(dir.path()).with_glob("docs/**/*.md").load().await.unwrap();
        assert_eq!(docs.len(), 1);
        assert_eq!(docs[0].page_content, "G");
    }

    #[tokio::test]
    async fn hidden_files_are_skipped() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(".secret.txt"), "hidden").unwrap();
        std::fs::write(dir.path().join("visible.txt"), "shown").unwrap();
        let docs = DirectoryLoader::new(dir.path()).load().await.unwrap();
        assert_eq!(docs.len(), 1);
        assert_eq!(docs[0].page_content, "shown");
    }

    #[tokio::test]
    async fn custom_parser_is_applied_per_file() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("post.md"), "---\ntitle: Hi\n---\nbody").unwrap();
        let docs = DirectoryLoader::new(dir.path())
            .with_glob("*.md")
            .with_parser(|path, text| Ok(vec![markdown_document(text, &path.to_string_lossy())]))
            .load()
            .await
            .unwrap();
        assert_eq!(docs.len(), 1);
        assert_eq!(docs[0].page_content, "body");
        assert_eq!(docs[0].metadata["title"], "Hi");
    }

    #[tokio::test]
    async fn parser_error_propagates() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("x.txt"), "x").unwrap();
        let res = DirectoryLoader::new(dir.path())
            .with_parser(|_, _| Err(nexura_core::NexuraError::validation("boom")))
            .load()
            .await;
        assert!(res.is_err());
    }

    #[tokio::test]
    async fn missing_root_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        assert!(DirectoryLoader::new(dir.path().join("missing")).load().await.is_err());
    }

    #[tokio::test]
    async fn empty_directory_gives_no_documents() {
        let dir = tempfile::tempdir().unwrap();
        assert!(DirectoryLoader::new(dir.path()).load().await.unwrap().is_empty());
    }
}
