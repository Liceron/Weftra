//! RFC 4180 CSV parsing and one-document-per-row loading.

use std::path::PathBuf;

use async_trait::async_trait;
use nexura_core::{Document, NexuraError, Result};
use serde_json::Value;

use super::{read_text, DocumentLoader};

/// Parse CSV text into rows of fields.
///
/// Supports quoted fields, doubled quotes (`""`) inside quoted fields, delimiters and line
/// breaks inside quotes, and `\r\n` / `\n` / `\r` line endings. A leading byte-order mark is
/// ignored and blank lines are skipped. A quote that appears in the middle of an unquoted field
/// is kept literally. An unterminated quoted field is an error.
pub fn parse_csv(text: &str, delimiter: char) -> Result<Vec<Vec<String>>> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut rows: Vec<Vec<String>> = Vec::new();
    let mut row: Vec<String> = Vec::new();
    let mut field = String::new();
    let mut in_quotes = false;
    let mut field_started_quoted = false;
    let mut row_has_quotes = false;
    let mut chars = text.chars().peekable();

    fn end_row(rows: &mut Vec<Vec<String>>, row: &mut Vec<String>, field: &mut String, quoted: bool) {
        row.push(std::mem::take(field));
        let blank = row.len() == 1 && row[0].is_empty() && !quoted;
        if !blank {
            rows.push(std::mem::take(row));
        } else {
            row.clear();
        }
    }

    while let Some(c) = chars.next() {
        if in_quotes {
            if c == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    field.push('"');
                } else {
                    in_quotes = false;
                }
            } else {
                field.push(c);
            }
            continue;
        }
        match c {
            '"' if field.is_empty() && !field_started_quoted => {
                in_quotes = true;
                field_started_quoted = true;
                row_has_quotes = true;
            }
            c if c == delimiter => {
                row.push(std::mem::take(&mut field));
                field_started_quoted = false;
            }
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                end_row(&mut rows, &mut row, &mut field, row_has_quotes);
                field_started_quoted = false;
                row_has_quotes = false;
            }
            '\n' => {
                end_row(&mut rows, &mut row, &mut field, row_has_quotes);
                field_started_quoted = false;
                row_has_quotes = false;
            }
            other => field.push(other),
        }
    }
    if in_quotes {
        return Err(NexuraError::validation("unterminated quoted field in CSV input"));
    }
    if !field.is_empty() || !row.is_empty() || row_has_quotes {
        end_row(&mut rows, &mut row, &mut field, row_has_quotes);
    }
    Ok(rows)
}

/// Loads a CSV file with one document per data row.
///
/// Each document's content is one `column: value` line per selected column, in column order.
/// Metadata holds `source` (the file path, or the value of `source_column` when set) and `row`
/// (the zero-based index of the data row, excluding the header).
#[derive(Debug, Clone)]
pub struct CsvLoader {
    path: PathBuf,
    delimiter: char,
    has_header: bool,
    content_columns: Option<Vec<String>>,
    source_column: Option<String>,
    lossy: bool,
}

impl CsvLoader {
    /// Load `path` with a comma delimiter and a header row.
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            delimiter: ',',
            has_header: true,
            content_columns: None,
            source_column: None,
            lossy: false,
        }
    }

    /// Use another field delimiter, such as `'\t'` or `';'`.
    pub fn with_delimiter(mut self, delimiter: char) -> Self {
        self.delimiter = delimiter;
        self
    }

    /// Whether the first row names the columns (default: true). Without a header, columns are
    /// named `column_1`, `column_2`, ...
    pub fn with_has_header(mut self, has_header: bool) -> Self {
        self.has_header = has_header;
        self
    }

    /// Only include these columns in the content, in the given order.
    pub fn with_content_columns<I, S>(mut self, columns: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.content_columns = Some(columns.into_iter().map(Into::into).collect());
        self
    }

    /// Use this column's value as the `source` metadata instead of the file path.
    pub fn with_source_column(mut self, column: impl Into<String>) -> Self {
        self.source_column = Some(column.into());
        self
    }

    /// Replace invalid UTF-8 instead of failing (default: false).
    pub fn with_lossy(mut self, lossy: bool) -> Self {
        self.lossy = lossy;
        self
    }

    /// Build documents from CSV text. `source` is used when no source column is configured.
    pub fn documents_from_str(&self, text: &str, source: &str) -> Result<Vec<Document>> {
        if self.delimiter == '"' || self.delimiter == '\n' || self.delimiter == '\r' {
            return Err(NexuraError::validation("CSV delimiter must not be a quote or line break"));
        }
        let mut rows = parse_csv(text, self.delimiter)?;
        if rows.is_empty() {
            return Ok(Vec::new());
        }
        let width = rows.iter().map(Vec::len).max().unwrap_or(0);
        let headers: Vec<String> = if self.has_header {
            rows.remove(0)
        } else {
            (1..=width).map(|i| format!("column_{i}")).collect()
        };
        let header_name = |idx: usize| -> String {
            headers.get(idx).cloned().unwrap_or_else(|| format!("column_{}", idx + 1))
        };

        let selected: Vec<usize> = match &self.content_columns {
            Some(names) => names
                .iter()
                .map(|name| {
                    headers.iter().position(|h| h == name).ok_or_else(|| {
                        NexuraError::validation(format!("content column '{name}' is not in the CSV header"))
                    })
                })
                .collect::<Result<_>>()?,
            None => (0..headers.len().max(width)).collect(),
        };
        let source_idx = match &self.source_column {
            Some(name) => Some(headers.iter().position(|h| h == name).ok_or_else(|| {
                NexuraError::validation(format!("source column '{name}' is not in the CSV header"))
            })?),
            None => None,
        };

        let mut docs = Vec::with_capacity(rows.len());
        for (row_index, row) in rows.iter().enumerate() {
            let content = selected
                .iter()
                .filter_map(|&idx| row.get(idx).map(|value| format!("{}: {}", header_name(idx), value)))
                .collect::<Vec<_>>()
                .join("\n");
            let source = match source_idx.and_then(|idx| row.get(idx)) {
                Some(value) => Value::String(value.clone()),
                None => Value::String(source.to_string()),
            };
            docs.push(
                Document::new(content)
                    .with_metadata("source", source)
                    .with_metadata("row", Value::from(row_index)),
            );
        }
        Ok(docs)
    }
}

#[async_trait]
impl DocumentLoader for CsvLoader {
    async fn load(&self) -> Result<Vec<Document>> {
        let text = read_text(&self.path, self.lossy).await?;
        self.documents_from_str(&text, &self.path.to_string_lossy())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows(text: &str) -> Vec<Vec<String>> {
        parse_csv(text, ',').unwrap()
    }

    #[test]
    fn simple_rows() {
        assert_eq!(rows("a,b\n1,2\n"), vec![vec!["a", "b"], vec!["1", "2"]]);
    }

    #[test]
    fn crlf_and_cr_line_endings() {
        assert_eq!(rows("a,b\r\n1,2\r\n"), vec![vec!["a", "b"], vec!["1", "2"]]);
        assert_eq!(rows("a\rb"), vec![vec!["a"], vec!["b"]]);
    }

    #[test]
    fn no_trailing_newline() {
        assert_eq!(rows("a,b\n1,2"), vec![vec!["a", "b"], vec!["1", "2"]]);
    }

    #[test]
    fn quoted_field_with_delimiter() {
        assert_eq!(rows("\"a,b\",c\n"), vec![vec!["a,b", "c"]]);
    }

    #[test]
    fn escaped_quotes() {
        assert_eq!(rows("\"say \"\"hi\"\"\",x\n"), vec![vec!["say \"hi\"", "x"]]);
    }

    #[test]
    fn newline_inside_quotes() {
        assert_eq!(rows("\"line1\nline2\",z\n"), vec![vec!["line1\nline2", "z"]]);
        assert_eq!(rows("\"a\r\nb\"\n"), vec![vec!["a\r\nb"]]);
    }

    #[test]
    fn empty_fields() {
        assert_eq!(rows("a,,c\n,\n"), vec![vec!["a", "", "c"], vec!["", ""]]);
        assert_eq!(rows("\"\",x\n"), vec![vec!["", "x"]]);
    }

    #[test]
    fn blank_lines_are_skipped_but_quoted_empty_row_is_kept() {
        assert_eq!(rows("a\n\n\nb\n"), vec![vec!["a"], vec!["b"]]);
        assert_eq!(rows("\"\"\n"), vec![vec![""]]);
    }

    #[test]
    fn quote_inside_unquoted_field_is_literal() {
        assert_eq!(rows("5\"x,y\n"), vec![vec!["5\"x", "y"]]);
    }

    #[test]
    fn unterminated_quote_is_an_error() {
        let err = parse_csv("\"open,field\n", ',').unwrap_err();
        assert!(err.to_string().contains("unterminated"));
    }

    #[test]
    fn unicode_fields_and_bom() {
        assert_eq!(rows("\u{feff}名前,都市\nあい,東京\n"), vec![vec!["名前", "都市"], vec!["あい", "東京"]]);
    }

    #[test]
    fn empty_input() {
        assert!(rows("").is_empty());
        assert!(rows("\n\n").is_empty());
    }

    #[test]
    fn custom_delimiter() {
        assert_eq!(parse_csv("a;b\n1;2", ';').unwrap(), vec![vec!["a", "b"], vec!["1", "2"]]);
    }

    #[test]
    fn one_document_per_row_with_column_lines() {
        let loader = CsvLoader::new("unused.csv");
        let docs = loader.documents_from_str("name,city\nAda,London\nGrace,\"New York, NY\"\n", "data.csv").unwrap();
        assert_eq!(docs.len(), 2);
        assert_eq!(docs[0].page_content, "name: Ada\ncity: London");
        assert_eq!(docs[1].page_content, "name: Grace\ncity: New York, NY");
        assert_eq!(docs[0].metadata["source"], "data.csv");
        assert_eq!(docs[1].metadata["row"], 1);
    }

    #[test]
    fn content_columns_select_and_order() {
        let loader = CsvLoader::new("x").with_content_columns(["city", "name"]);
        let docs = loader.documents_from_str("name,city,id\nAda,London,7\n", "s").unwrap();
        assert_eq!(docs[0].page_content, "city: London\nname: Ada");
    }

    #[test]
    fn unknown_content_column_is_an_error() {
        let loader = CsvLoader::new("x").with_content_columns(["nope"]);
        assert!(loader.documents_from_str("a\n1\n", "s").is_err());
    }

    #[test]
    fn source_column_sets_source_metadata() {
        let loader = CsvLoader::new("x").with_source_column("url");
        let docs = loader.documents_from_str("url,text\nhttps://a,hello\n", "file.csv").unwrap();
        assert_eq!(docs[0].metadata["source"], "https://a");
        assert_eq!(docs[0].page_content, "url: https://a\ntext: hello");
    }

    #[test]
    fn unknown_source_column_is_an_error() {
        let loader = CsvLoader::new("x").with_source_column("missing");
        assert!(loader.documents_from_str("a\n1\n", "s").is_err());
    }

    #[test]
    fn no_header_names_columns() {
        let loader = CsvLoader::new("x").with_has_header(false);
        let docs = loader.documents_from_str("1,2\n3,4\n", "s").unwrap();
        assert_eq!(docs.len(), 2);
        assert_eq!(docs[0].page_content, "column_1: 1\ncolumn_2: 2");
    }

    #[test]
    fn header_only_gives_no_documents() {
        let docs = CsvLoader::new("x").documents_from_str("a,b\n", "s").unwrap();
        assert!(docs.is_empty());
    }

    #[test]
    fn short_rows_skip_missing_fields() {
        let docs = CsvLoader::new("x").documents_from_str("a,b\n1\n", "s").unwrap();
        assert_eq!(docs[0].page_content, "a: 1");
    }

    #[test]
    fn invalid_delimiter_is_rejected() {
        assert!(CsvLoader::new("x").with_delimiter('"').documents_from_str("a\n", "s").is_err());
    }

    #[tokio::test]
    async fn loads_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.csv");
        tokio::fs::write(&path, "q,a\n\"What, why?\",\"Because \"\"yes\"\"\"\n").await.unwrap();
        let docs = CsvLoader::new(&path).load().await.unwrap();
        assert_eq!(docs[0].page_content, "q: What, why?\na: Because \"yes\"");
        assert!(docs[0].metadata["source"].as_str().unwrap().ends_with("t.csv"));
    }
}
