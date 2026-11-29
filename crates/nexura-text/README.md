# nexura-text

Text splitters, document loaders and prompt templates for Nexura.

Everything runs locally. There is no network access, no PDF or HTML parsing crate, and no
tokenizer dependency.

## Features

**Splitters** (`nexura_text::splitter`, all implement `TextSplitter`)

- `CharacterTextSplitter`: one separator (literal or regex), `KeepSeparator::{Off, Start, End}`.
- `RecursiveCharacterTextSplitter`: separators `["\n\n", "\n", " ", ""]` by default, custom or
  regex separators, and presets for `Language::{Rust, Python, JavaScript, Markdown, Html}`.
- `TokenTextSplitter`: word-level packing under a pluggable `LengthFunction`. Defaults to a
  whitespace-token count.
- `SentenceSplitter`: rule-based sentence segmentation (abbreviations, initials, decimals,
  closing quotes, CJK full stops, blank lines), then packing.
- `MarkdownHeaderTextSplitter`: one document per section, with heading text in metadata. Code
  fences are respected and `strip_headers` is configurable.
- `split_documents` keeps the source metadata and can add `start_index` (character offset).

Chunk merging handles overlap between chunks. A piece longer than
`chunk_size` is emitted alone with a `tracing::warn!` log line (see Dependencies below).

**Loaders** (`nexura_text::loader`, all implement the async `DocumentLoader` trait)

- `TextLoader`: one file as one document, strict or lossy UTF-8.
- `DirectoryLoader`: recursive directory walk with a glob (`*`, `?`, `**`), sorted output, and a
  pluggable per-file parser.
- `CsvLoader`: RFC 4180 parser (quoted fields, `""` escapes, line breaks in quotes). One document
  per row, content as `column: value` lines, optional `source_column` and `content_columns`.
- `JsonLoader` and `JsonLinesLoader`: jq-lite paths such as `.items[].text`, with `content_key`.
- `MarkdownLoader`: flat `key: value` front matter becomes metadata.
- `HtmlTextLoader`: tag stripping, script/style/comment removal, common entities, `<title>`
  metadata.

**Prompts** (`nexura_text::prompt`)

- `PromptTemplate`: f-string `{var}` fields with `{{` / `}}` escapes, input inference, partial
  variables, and errors that name every missing variable.
- `ChatPromptTemplate`: `(role, template)` pairs, `MessagesPlaceholder` (optional or required),
  and output as `Vec<nexura_core::Message>`.
- `FewShotPromptTemplate`: examples formatted by an example prompt, with prefix, suffix and
  separator.
- `serde` (de)serialization for all three templates. Input variables are re-derived on load and
  invalid templates are rejected.

## Example

```rust
use nexura_text::prompt::values;
use nexura_text::{ChatPromptTemplate, RecursiveCharacterTextSplitter, TextSplitter};

let splitter = RecursiveCharacterTextSplitter::new().with_chunk_size(200).with_chunk_overlap(20);
let chunks = splitter.split_text("First paragraph.\n\nSecond paragraph.")?;

let chat = ChatPromptTemplate::from_messages([
    ("system", "Answer using only the context."),
    ("human", "Context: {context}\n\nQuestion: {question}"),
])?;
let messages = chat.format(
    &values([("context", chunks.join("\n")), ("question", "What is in paragraph two?".to_string())]),
    &Default::default(),
)?;
```

This snippet is also the crate-level doctest in `src/lib.rs`, so it is compiled by `cargo test`.

## Testing

```
export CARGO_BUILD_JOBS=2
cargo test -p nexura-text
cargo clippy -p nexura-text --all-targets -- -D warnings
```

The unit tests cover the merge and overlap edge cases, unicode input, empty input, markdown
headings and fences, CSV quoting, JSON paths, HTML stripping, prompt errors and serde round-trips.
File-based loaders are tested against temporary directories.

## Dependencies

Only workspace dependencies are used: `nexura-core`, `serde`, `serde_json`, `async-trait`,
`tokio`, `regex`, `tracing`, and `tempfile` (dev only).

## Verified and not verified

Verified by the tests: splitting, merging and overlap logic (including `start_index` on repeated
text with overlap); the parsers (CSV, JSON path, front matter, HTML, glob); f-string parsing and
rendering; template serde; the crate-level doctest.

Heuristics (sentence boundaries, HTML text extraction, token counts) are approximations. Front
matter is flat `key: value` only; globs support `*`, `?` and `**`; loaders are file-based.

## Not implemented

- Custom Markdown header patterns, and `return_each_line` mode.
- Tokenizer-backed splitting (no tokenizer dependency; use `with_length_function`).
- Mustache and Jinja2 prompt formats.
- Callable partial variables and the `("placeholder", ...)` chat tuple form.
- PDF, DOCX and HTML layout parsing (by design: no such crates).
