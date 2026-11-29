//! Loads a whole text file as one document.

use std::path::{Path, PathBuf};

use async_trait::async_trait;
use nexura_core::{Document, Result};

use super::{document_for, read_text, DocumentLoader};

/// Loads one file as a single document whose `source` metadata is the file path.
#[derive(Debug, Clone)]
pub struct TextLoader {
    path: PathBuf,
    lossy: bool,
}

impl TextLoader {
    /// Load `path` with strict UTF-8 decoding.
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into(), lossy: false }
    }

    /// Replace invalid UTF-8 sequences instead of failing (default: false).
    pub fn with_lossy(mut self, lossy: bool) -> Self {
        self.lossy = lossy;
        self
    }

    /// The file this loader reads.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

#[async_trait]
impl DocumentLoader for TextLoader {
    async fn load(&self) -> Result<Vec<Document>> {
        let content = read_text(&self.path, self.lossy).await?;
        Ok(vec![document_for(&self.path.to_string_lossy(), content)])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn loads_file_with_source_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("note.txt");
        tokio::fs::write(&path, "hello\nworld").await.unwrap();
        let docs = TextLoader::new(&path).load().await.unwrap();
        assert_eq!(docs.len(), 1);
        assert_eq!(docs[0].page_content, "hello\nworld");
        assert_eq!(docs[0].metadata["source"], path.to_string_lossy().as_ref());
    }

    #[tokio::test]
    async fn empty_file_gives_one_empty_document() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("empty.txt");
        tokio::fs::write(&path, "").await.unwrap();
        let docs = TextLoader::new(&path).load().await.unwrap();
        assert_eq!(docs.len(), 1);
        assert!(docs[0].page_content.is_empty());
    }

    #[tokio::test]
    async fn invalid_utf8_strict_vs_lossy() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bad.txt");
        tokio::fs::write(&path, [b'a', 0xff, b'b']).await.unwrap();
        assert!(TextLoader::new(&path).load().await.is_err());
        let docs = TextLoader::new(&path).with_lossy(true).load().await.unwrap();
        assert_eq!(docs[0].page_content, "a\u{fffd}b");
    }

    #[tokio::test]
    async fn missing_file_is_a_storage_error() {
        let dir = tempfile::tempdir().unwrap();
        let err = TextLoader::new(dir.path().join("nope.txt")).load().await.unwrap_err();
        assert_eq!(err.code(), "STORAGE_ERROR");
    }
}
