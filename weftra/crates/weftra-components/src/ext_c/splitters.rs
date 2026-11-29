//! Text splitters (`nexura-text`): `CharacterTextSplitter`, `RecursiveCharacterTextSplitter`,
//! `LanguageRecursiveTextSplitter`, `NaturalLanguageTextSplitter`, `SemanticTextSplitter`, `HtmlLinkExtractor`.
//!
//! Chunk boundaries follow LangChain's `TextSplitter._merge_splits` (the `nexura-text` port). Separators typed in the
//! UI are unescaped (`\n` -> newline). `NaturalLanguageTextSplitter` replaces NLTK with the rule-based sentence
//! splitter of `nexura-text` (the `language` field is accepted and ignored). `LanguageRecursiveTextSplitter` has the
//! separator tables of the five languages `nexura-text` ships (python, js, markdown, html, rust) plus a table of the
//! other LangChain languages kept in this file.

use async_trait::async_trait;
use nexura_core::{Document, EmbedPurpose, EmbeddingModel};
use weftra_core::value::Data;
use weftra_core::{Component, ComponentContext, ComponentError, ComponentTemplate, FlowValue, InputSpec, OutputDef};
use nexura_text::splitter::{CharacterTextSplitter, KeepSeparator, RecursiveCharacterTextSplitter, SentenceSplitter, TextSplitter};
use regex::Regex;
use serde_json::{json, Value};

use crate::options::BuiltinOptions;
use crate::processing::documents_from;
use crate::util::*;

/// Replace `\n`, `\t`, `\r` and `\\` escapes typed as text.
fn unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars();
    while let Some(c) = it.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match it.next() {
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some('r') => out.push('\r'),
            Some('\\') => out.push('\\'),
            Some(o) => {
                out.push('\\');
                out.push(o);
            }
            None => out.push('\\'),
        }
    }
    out
}

/// LangChain's per-language separator tables for the languages `nexura-text` has no preset for.
fn language_separators(lang: &str) -> Option<Vec<&'static str>> {
    Some(match lang {
        "cpp" | "c" => vec!["\nclass ", "\nvoid ", "\nint ", "\nfloat ", "\ndouble ", "\nif ", "\nfor ", "\nwhile ", "\nswitch ", "\ncase ", "\n\n", "\n", " ", ""],
        "go" => vec!["\nfunc ", "\nvar ", "\nconst ", "\ntype ", "\nif ", "\nfor ", "\nswitch ", "\ncase ", "\n\n", "\n", " ", ""],
        "java" => vec!["\nclass ", "\npublic ", "\nprotected ", "\nprivate ", "\nstatic ", "\nif ", "\nfor ", "\nwhile ", "\nswitch ", "\ncase ", "\n\n", "\n", " ", ""],
        "kotlin" => vec!["\nclass ", "\npublic ", "\nprotected ", "\nprivate ", "\ninternal ", "\ncompanion ", "\nfun ", "\nval ", "\nvar ", "\nif ", "\nfor ", "\nwhile ", "\nwhen ", "\ncase ", "\nelse ", "\n\n", "\n", " ", ""],
        "php" => vec!["\nfunction ", "\nclass ", "\nif ", "\nforeach ", "\nwhile ", "\ndo ", "\nswitch ", "\ncase ", "\n\n", "\n", " ", ""],
        "ruby" => vec!["\ndef ", "\nclass ", "\nif ", "\nunless ", "\nwhile ", "\nfor ", "\ndo ", "\nbegin ", "\nrescue ", "\n\n", "\n", " ", ""],
        "scala" => vec!["\nclass ", "\nobject ", "\ndef ", "\nval ", "\nvar ", "\nif ", "\nfor ", "\nwhile ", "\nmatch ", "\ncase ", "\n\n", "\n", " ", ""],
        "swift" => vec!["\nfunc ", "\nclass ", "\nstruct ", "\nenum ", "\nif ", "\nfor ", "\nwhile ", "\ndo ", "\nswitch ", "\ncase ", "\n\n", "\n", " ", ""],
        "csharp" => vec!["\ninterface ", "\nenum ", "\nimplements ", "\ndelegate ", "\nevent ", "\nclass ", "\nabstract ", "\npublic ", "\nprotected ", "\nprivate ", "\nstatic ", "\nreturn ", "\nif ", "\ncontinue ", "\nfor ", "\nforeach ", "\nwhile ", "\nswitch ", "\nbreak ", "\ncase ", "\nelse ", "\ntry ", "\nthrow ", "\nfinally ", "\ncatch ", "\n\n", "\n", " ", ""],
        "sol" => vec!["\npragma ", "\nusing ", "\ncontract ", "\ninterface ", "\nlibrary ", "\nconstructor ", "\ntype ", "\nfunction ", "\nevent ", "\nmodifier ", "\nerror ", "\nstruct ", "\nenum ", "\nif ", "\nfor ", "\nwhile ", "\ndo while ", "\nassembly ", "\n\n", "\n", " ", ""],
        "lua" => vec!["\nlocal ", "\nfunction ", "\nif ", "\nfor ", "\nwhile ", "\nrepeat ", "\n\n", "\n", " ", ""],
        "perl" => vec!["\nsub ", "\npackage ", "\nif ", "\nunless ", "\nwhile ", "\nfor ", "\nforeach ", "\n\n", "\n", " ", ""],
        "haskell" => vec!["\nmain :: ", "\nmain = ", "\nlet ", "\nin ", "\ndo ", "\nwhere ", "\n:: ", "\n= ", "\ndata ", "\nnewtype ", "\ntype ", "\n\n", "\n", " ", ""],
        "latex" => vec!["\n\\\\chapter{", "\n\\\\section{", "\n\\\\subsection{", "\n\\\\subsubsection{", "\n\\\\begin{enumerate}", "\n\\\\begin{itemize}", "\n\\\\begin{description}", "\n\\\\begin{list}", "\n\\\\begin{quote}", "\n\\\\begin{quotation}", "\n\\\\begin{verse}", "\n\\\\begin{verbatim}", "\n\\\\begin{align}", "$$", "$", "\n\n", "\n", " ", ""],
        "rst" => vec!["\n=+\n", "\n-+\n", "\n\\*+\n", "\n\n.. *\n\n", "\n\n", "\n", " ", ""],
        "proto" => vec!["\nmessage ", "\nservice ", "\nenum ", "\noption ", "\nimport ", "\nsyntax ", "\n\n", "\n", " ", ""],
        "cobol" => vec!["\nIDENTIFICATION DIVISION.", "\nENVIRONMENT DIVISION.", "\nDATA DIVISION.", "\nPROCEDURE DIVISION.", "\nWORKING-STORAGE SECTION.", "\nLINKAGE SECTION.", "\nFILE SECTION.", "\nINPUT-OUTPUT SECTION.", "\nOPEN ", "\nCLOSE ", "\nREAD ", "\nWRITE ", "\nIF ", "\nPERFORM ", "\nMOVE ", "\nCOMPUTE ", "\nCALL ", "\nSTOP RUN.", "\n\n", "\n", " ", ""],
        _ => return None,
    })
}

const LANGUAGES: &[&str] = &["cpp", "go", "java", "kotlin", "js", "ts", "php", "proto", "python", "rst", "ruby", "rust", "scala", "swift", "markdown", "latex", "html", "sol", "csharp", "cobol", "c", "lua", "perl", "haskell"];

fn split_inputs() -> Vec<InputSpec> {
    vec![
        InputSpec::int("chunk_size", "Chunk Size").value(json!(1000)),
        InputSpec::int("chunk_overlap", "Chunk Overlap").value(json!(200)),
        InputSpec::data("data_input", "Input").with_input_types(&["Document", "Data", "JSON"]).required(),
    ]
}

fn data_output() -> OutputDef {
    OutputDef::new("data", "JSON", &["Data", "JSON"]).method("transform_data")
}

/// Which splitter component.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SplitterKind {
    /// `CharacterTextSplitter`.
    Character,
    /// `RecursiveCharacterTextSplitter`.
    Recursive,
    /// `LanguageRecursiveTextSplitter`.
    Language,
    /// `NaturalLanguageTextSplitter`.
    NaturalLanguage,
}

/// A splitter component over `data_input`.
pub struct Splitter {
    kind: SplitterKind,
}

impl Splitter {
    /// Create the component of `kind`.
    pub fn new(kind: SplitterKind) -> Self {
        Self { kind }
    }

    fn splitter(&self, ctx: &ComponentContext, size: usize, overlap: usize) -> Result<Box<dyn TextSplitter>, ComponentError> {
        Ok(match self.kind {
            SplitterKind::Character => {
                let sep = ctx.text_opt("separator")?.filter(|s| !s.is_empty()).map(|s| unescape(&s)).unwrap_or_else(|| "\n\n".to_owned());
                Box::new(CharacterTextSplitter::new().with_separator(sep, false).with_chunk_size(size).with_chunk_overlap(overlap))
            }
            SplitterKind::Recursive => {
                let seps: Vec<String> = ctx.list("separators").iter().filter_map(|v| v.to_text().ok()).filter(|s| !s.is_empty()).map(|s| unescape(&s)).collect();
                let s = if seps.is_empty() { RecursiveCharacterTextSplitter::new() } else { RecursiveCharacterTextSplitter::with_separators(seps, false).map_err(nx)? };
                Box::new(s.with_keep_separator(KeepSeparator::Start).with_chunk_size(size).with_chunk_overlap(overlap))
            }
            SplitterKind::Language => {
                let lang = opt(ctx, "code_language")?.unwrap_or_else(|| "python".to_owned());
                let s = match language_separators(&lang) {
                    Some(seps) => RecursiveCharacterTextSplitter::with_separators(seps.into_iter().map(str::to_owned).collect(), lang == "latex" || lang == "rst").map_err(nx)?,
                    None => {
                        use nexura_text::splitter::Language as L;
                        let l = match lang.as_str() {
                            "rust" => L::Rust,
                            "python" => L::Python,
                            "js" | "ts" => L::JavaScript,
                            "markdown" => L::Markdown,
                            "html" => L::Html,
                            other => return Err(ComponentError::build(format!("unsupported code language '{other}'"))),
                        };
                        RecursiveCharacterTextSplitter::for_language(l).map_err(nx)?
                    }
                };
                Box::new(s.with_chunk_size(size).with_chunk_overlap(overlap))
            }
            SplitterKind::NaturalLanguage => {
                let sep = ctx.text_opt("separator")?.filter(|s| !s.is_empty()).map(|s| unescape(&s)).unwrap_or_else(|| "\n\n".to_owned());
                // sentences packed into chunks; the separator joins sentences inside a chunk
                Box::new(SentencesWithSeparator { inner: SentenceSplitter::new().with_chunk_size(size).with_chunk_overlap(overlap), sep })
            }
        })
    }
}

/// `SentenceSplitter` whose chunks are joined with a chosen separator (NLTK splitter parity).
struct SentencesWithSeparator {
    inner: SentenceSplitter,
    sep: String,
}

impl TextSplitter for SentencesWithSeparator {
    fn config(&self) -> &nexura_text::splitter::SplitterConfig {
        &self.inner.config
    }
    fn split_text(&self, text: &str) -> nexura_core::Result<Vec<String>> {
        let sentences = SentenceSplitter::sentences(text);
        let cfg = &self.inner.config;
        cfg.validate()?;
        // greedy packing by characters, joined with `sep`, with sentence-granular overlap
        let mut chunks: Vec<String> = Vec::new();
        let mut cur: Vec<&str> = Vec::new();
        let mut len = 0usize;
        for s in &sentences {
            let l = s.chars().count();
            let add = l + if cur.is_empty() { 0 } else { self.sep.chars().count() };
            if !cur.is_empty() && len + add > cfg.chunk_size {
                chunks.push(cur.join(&self.sep));
                while !cur.is_empty() && (len > cfg.chunk_overlap || len + l + self.sep.chars().count() > cfg.chunk_size) {
                    let first = cur.remove(0);
                    len = len.saturating_sub(first.chars().count() + if cur.is_empty() { 0 } else { self.sep.chars().count() });
                }
            }
            len += l + if cur.is_empty() { 0 } else { self.sep.chars().count() };
            cur.push(s);
        }
        if !cur.is_empty() {
            chunks.push(cur.join(&self.sep));
        }
        Ok(chunks)
    }
}

#[async_trait]
impl Component for Splitter {
    fn template(&self) -> ComponentTemplate {
        let (key, display, desc, extra): (&str, &str, &str, Vec<InputSpec>) = match self.kind {
            SplitterKind::Character => ("CharacterTextSplitter", "Character Text Splitter", "Split text by number of characters.", vec![InputSpec::message_text("separator", "Separator").info("The characters to split on.\nIf left empty defaults to \"\\n\\n\".")]),
            SplitterKind::Recursive => ("RecursiveCharacterTextSplitter", "Recursive Character Text Splitter", "Split text trying to keep all related text together.", vec![InputSpec::message_text("separators", "Separators").list().info("The characters to split on.\nIf left empty defaults to [\"\\n\\n\", \"\\n\", \" \", \"\"].")]),
            SplitterKind::Language => ("LanguageRecursiveTextSplitter", "Language Recursive Text Splitter", "Split text into chunks of a specified length based on language.", vec![InputSpec::dropdown("code_language", "Code Language", LANGUAGES).value(json!("python"))]),
            SplitterKind::NaturalLanguage => (
                "NaturalLanguageTextSplitter",
                "Natural Language Text Splitter",
                "Split text based on natural language boundaries, optimized for a specified language.",
                vec![
                    InputSpec::message_text("separator", "Separator").info("The character(s) to use as a delimiter when splitting text.\nDefaults to \"\\n\\n\" if left empty."),
                    InputSpec::message_text("language", "Language").info("The language of the text. Default is \"English\". Supports multiple languages for better text boundary recognition."),
                ],
            ),
        };
        let mut t = ComponentTemplate::new(key, display, "langchain_utilities").icon("LangChain").description(desc);
        for i in split_inputs() {
            t = t.input(i);
        }
        for i in extra {
            t = t.input(i);
        }
        t.output(data_output())
    }

    async fn run_output(&self, _o: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        let size = int_or(ctx, "chunk_size", 1000)?.max(1) as usize;
        let overlap = int_or(ctx, "chunk_overlap", 200)?.max(0) as usize;
        let splitter = self.splitter(ctx, size, overlap)?;
        let docs = documents_from(&input_data_items(ctx, "data_input")?, "text");
        let chunks = splitter.split_documents(&docs).map_err(nx)?;
        ctx.set_status(json!(format!("{} chunks", chunks.len())));
        Ok(FlowValue::List(chunks.iter().map(|d| FlowValue::Data(Data::from_document(d))).collect()))
    }
}

// ---------------------------------------------------------------------------------------------
// Semantic splitter
// ---------------------------------------------------------------------------------------------

/// Linear-interpolated percentile of `v` (numpy's default method), `q` in 0..=100.
fn percentile(v: &[f64], q: f64) -> f64 {
    if v.is_empty() {
        return 0.0;
    }
    let mut s = v.to_vec();
    s.sort_by(f64::total_cmp);
    let pos = (q / 100.0) * (s.len() as f64 - 1.0);
    let (lo, hi) = (pos.floor() as usize, pos.ceil() as usize);
    s[lo] + (s[hi] - s[lo]) * (pos - lo as f64)
}

fn cosine_distance(a: &[f32], b: &[f32]) -> f64 {
    let (mut dot, mut na, mut nb) = (0f64, 0f64, 0f64);
    for (x, y) in a.iter().zip(b) {
        dot += (*x as f64) * (*y as f64);
        na += (*x as f64).powi(2);
        nb += (*y as f64).powi(2);
    }
    if na == 0.0 || nb == 0.0 {
        1.0
    } else {
        1.0 - dot / (na.sqrt() * nb.sqrt())
    }
}

/// Group sentences at the embedding-distance breakpoints (LangChain `SemanticChunker`).
pub(crate) fn semantic_chunks(sentences: &[String], vectors: &[Vec<f32>], kind: &str, amount: f64, number_of_chunks: Option<usize>, buffer: usize) -> Vec<String> {
    let _ = buffer;
    if sentences.len() <= 1 {
        return sentences.to_vec();
    }
    let distances: Vec<f64> = vectors.windows(2).map(|w| cosine_distance(&w[0], &w[1])).collect();
    let threshold = if let Some(n) = number_of_chunks.filter(|n| *n > 0) {
        // interpolate between (len(distances) chunks -> percentile 0) and (1 chunk -> percentile 100)
        let x1 = distances.len() as f64;
        let y = if x1 <= 1.0 { 100.0 } else { 100.0 * (n as f64 - x1) / (1.0 - x1) };
        percentile(&distances, y.clamp(0.0, 100.0))
    } else {
        let mean = distances.iter().sum::<f64>() / distances.len() as f64;
        match kind {
            "standard_deviation" => {
                let var = distances.iter().map(|d| (d - mean).powi(2)).sum::<f64>() / distances.len() as f64;
                mean + amount * var.sqrt()
            }
            "interquartile" => mean + amount * (percentile(&distances, 75.0) - percentile(&distances, 25.0)),
            _ => percentile(&distances, amount),
        }
    };
    let mut out = Vec::new();
    let mut start = 0usize;
    for (i, d) in distances.iter().enumerate() {
        if *d > threshold {
            out.push(sentences[start..=i].join(" "));
            start = i + 1;
        }
    }
    if start < sentences.len() {
        out.push(sentences[start..].join(" "));
    }
    out
}

/// `SemanticTextSplitter`: embedding-distance breakpoints over sentences.
pub struct SemanticSplitter;

#[async_trait]
impl Component for SemanticSplitter {
    fn template(&self) -> ComponentTemplate {
        ComponentTemplate::new("SemanticTextSplitter", "Semantic Text Splitter", "langchain_utilities")
            .icon("LangChain")
            .description("Split text into semantically meaningful chunks using semantic similarity.")
            .input(InputSpec::handle("data_inputs", "Data Inputs", &["Data", "JSON"]).list().required().info("List of Data objects containing text and metadata to split."))
            .input(InputSpec::handle("embeddings", "Embeddings", &["Embeddings"]).required().info("Embeddings model to use for semantic similarity. Required."))
            .input(InputSpec::dropdown("breakpoint_threshold_type", "Breakpoint Threshold Type", &["percentile", "standard_deviation", "interquartile"]).value(json!("percentile")).info("Method to determine breakpoints. Options: 'percentile', 'standard_deviation', 'interquartile'. Defaults to 'percentile'."))
            .input(InputSpec::float("breakpoint_threshold_amount", "Breakpoint Threshold Amount").value(json!(0.5)).info("Numerical amount for the breakpoint threshold."))
            .input(InputSpec::int("number_of_chunks", "Number of Chunks").value(json!(5)).info("Number of chunks to split the text into."))
            .input(InputSpec::message_text("sentence_split_regex", "Sentence Split Regex").value(json!("")).advanced().info("Regular expression to split sentences. Optional."))
            .input(InputSpec::int("buffer_size", "Buffer Size").value(json!(0)).advanced().info("Size of the buffer."))
            .output(OutputDef::new("chunks", "Chunks", &["Data", "JSON"]).method("split_text"))
    }

    async fn run_output(&self, _o: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        let Some(FlowValue::Embeddings(emb)) = ctx.input("embeddings") else { return Err(ComponentError::MissingInput("embeddings".into())) };
        let emb: std::sync::Arc<dyn EmbeddingModel> = emb.clone();
        let items = input_data_items(ctx, "data_inputs")?;
        if items.is_empty() {
            return Err(ComponentError::build("Data inputs cannot be empty."));
        }
        let kind = opt(ctx, "breakpoint_threshold_type")?.unwrap_or_else(|| "percentile".to_owned());
        let amount = float_opt(ctx, "breakpoint_threshold_amount")?.unwrap_or(0.5);
        let n = int_opt(ctx, "number_of_chunks")?.filter(|n| *n > 0).map(|n| n as usize);
        let buffer = int_or(ctx, "buffer_size", 0)?.max(0) as usize;
        let re = match opt(ctx, "sentence_split_regex")? {
            Some(r) => Some(Regex::new(&r).map_err(|e| ComponentError::build(format!("invalid sentence split regex: {e}")))?),
            None => None,
        };
        let docs = documents_from(&items, "text");
        let mut out = Vec::new();
        for doc in docs {
            let sentences: Vec<String> = match &re {
                Some(r) => r.split(&doc.page_content).map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned).collect(),
                None => SentenceSplitter::sentences(&doc.page_content),
            };
            // buffer: each sentence is embedded together with `buffer` neighbours on both sides
            let combined: Vec<String> = (0..sentences.len()).map(|i| sentences[i.saturating_sub(buffer)..(i + buffer + 1).min(sentences.len())].join(" ")).collect();
            let vectors = if combined.is_empty() { vec![] } else { emb.embed(&combined, EmbedPurpose::Document, &exec_ctx(ctx)).await.map_err(nx)?.vectors };
            for c in semantic_chunks(&sentences, &vectors, &kind, amount, n, buffer) {
                let mut d = Document::new(c);
                d.metadata = doc.metadata.clone();
                out.push(FlowValue::Data(Data::from_document(&d)));
            }
        }
        Ok(FlowValue::List(out))
    }
}

// ---------------------------------------------------------------------------------------------
// HtmlLinkExtractor
// ---------------------------------------------------------------------------------------------

/// `HtmlLinkExtractor`: hyperlinks of the HTML text as `links` metadata.
pub struct HtmlLinkExtractor;

#[async_trait]
impl Component for HtmlLinkExtractor {
    fn template(&self) -> ComponentTemplate {
        ComponentTemplate::new("HtmlLinkExtractor", "HTML Link Extractor", "langchain_utilities")
            .icon("LangChain")
            .description("Extract hyperlinks from HTML content.")
            .input(InputSpec::str("kind", "Kind of edge").value(json!("hyperlink")))
            .input(InputSpec::bool("drop_fragments", "Drop URL fragments").value(json!(true)))
            .input(InputSpec::data("data_input", "Input").with_input_types(&["Document", "Data", "JSON"]).required().info("The texts from which to extract links."))
            .output(data_output())
    }

    async fn run_output(&self, _o: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        let kind = opt(ctx, "kind")?.unwrap_or_else(|| "hyperlink".to_owned());
        let drop_fragments = bool_or(ctx, "drop_fragments", true)?;
        let re = Regex::new(r#"(?is)<a\s[^>]*?href\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s>]+))"#).expect("static regex");
        let mut out = Vec::new();
        for mut d in input_data_items(ctx, "data_input")? {
            let html = d.get_text();
            let mut seen = std::collections::BTreeSet::new();
            let mut links = Vec::new();
            for c in re.captures_iter(&html) {
                let raw = c.get(1).or_else(|| c.get(2)).or_else(|| c.get(3)).map(|m| m.as_str().trim().to_owned()).unwrap_or_default();
                let url = if drop_fragments { raw.split('#').next().unwrap_or("").to_owned() } else { raw };
                if url.is_empty() || !seen.insert(url.clone()) {
                    continue;
                }
                links.push(json!({"kind": kind, "direction": "out", "tag": url}));
            }
            d.data.insert("links".into(), Value::Array(links));
            out.push(FlowValue::Data(d));
        }
        Ok(FlowValue::List(out))
    }
}

/// Register the splitters.
pub(crate) fn register(r: &mut weftra_core::ComponentRegistry, _opts: &BuiltinOptions) {
    for k in [SplitterKind::Character, SplitterKind::Recursive, SplitterKind::Language, SplitterKind::NaturalLanguage] {
        r.register(Splitter::new(k));
    }
    r.register(SemanticSplitter).register(HtmlLinkExtractor);
}
