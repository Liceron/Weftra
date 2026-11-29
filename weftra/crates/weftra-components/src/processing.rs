//! Text and data processing components.

use async_trait::async_trait;
use weftra_core::value::{Data, LfMessage, Table};
use weftra_core::{Component, ComponentContext, ComponentError, ComponentTemplate, FlowValue, InputKind, InputSpec, OutputDef};
use nexura_text::{CharacterTextSplitter, Document, KeepSeparator, TextSplitter};
use regex::Regex;
use serde_json::{json, Map, Value};
use unicode_normalization::UnicodeNormalization;

use crate::io::table_to_markdown;
use crate::util::*;

const DATA: &[&str] = &["Data", "JSON"];
const FRAME: &[&str] = &["DataFrame", "Table"];

fn data_list(items: Vec<Data>) -> FlowValue {
    FlowValue::List(items.into_iter().map(FlowValue::Data).collect())
}

/// `CombineText`.
pub struct CombineText;

#[async_trait]
impl Component for CombineText {
    fn template(&self) -> ComponentTemplate {
        ComponentTemplate::new("CombineText", "Combine Text", "processing")
            .description("Concatenate two text sources into a single text chunk using a specified delimiter.")
            .icon("merge")
            .input(InputSpec::message_text("text1", "First Text").info("The first text input to concatenate."))
            .input(InputSpec::message_text("text2", "Second Text").info("The second text input to concatenate."))
            .input(InputSpec::message_text("delimiter", "Delimiter").value(json!(" ")).info("A string used to separate the two text inputs. Defaults to a whitespace."))
            .output(OutputDef::new("combined_text", "Combined Text", &["Message"]).method("combine_texts"))
    }
    async fn run_output(&self, _o: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        let d = text_or(ctx, "delimiter", " ")?;
        Ok(message_value(format!("{}{}{}", ctx.text("text1")?, d, ctx.text("text2")?)))
    }
}

/// `ParserComponent`: template over Data / Table rows, or stringify.
pub struct Parser;

fn stringify(v: &FlowValue) -> Result<String, ComponentError> {
    Ok(match v {
        FlowValue::Table(t) => table_to_markdown(t, false),
        FlowValue::Data(d) => serde_json::to_string_pretty(&Value::Object(d.data.clone())).map_err(err)?,
        FlowValue::Message(m) => m.text.clone(),
        FlowValue::List(l) => l.iter().map(stringify).collect::<Result<Vec<_>, _>>()?.join("\n"),
        other => other.to_text()?,
    })
}

#[async_trait]
impl Component for Parser {
    fn template(&self) -> ComponentTemplate {
        ComponentTemplate::new("ParserComponent", "Parser", "processing")
            .description("Format a JSON or Table as text using a template, or stringify it.")
            .icon("braces")
            .input(InputSpec::handle("input_data", "JSON or Table", &["DataFrame", "Table", "Data", "JSON"]).info("Accepts either a Table or a JSON."))
            .input(InputSpec::new("mode", "Mode", InputKind::Tab { options: vec!["Parser".into(), "Stringify".into()] }).value(json!("Parser")).info("Convert into raw string instead of using a template."))
            .input(InputSpec::multiline("pattern", "Template").value(json!("Text: {text}")).info("Use variables within curly brackets {}. For Table input, use column names."))
            .input(InputSpec::message_text("sep", "Separator").value(json!("\n")).advanced().info("String used to separate rows/items."))
            .output(OutputDef::new("parsed_text", "Parsed Text", &["Message"]).method("parse_combined_text").info("Formatted text output."))
    }
    async fn run_output(&self, _o: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        let input = ctx.require("input_data")?;
        let sep = text_or(ctx, "sep", "\n")?;
        let text = if opt(ctx, "mode")?.as_deref() == Some("Stringify") {
            stringify(input)?
        } else {
            let pattern = text_or(ctx, "pattern", "Text: {text}")?;
            data_items(input)?.iter().map(|d| format_data(&pattern, d)).collect::<Vec<_>>().join(&sep)
        };
        Ok(message_value(text))
    }
}

/// `ParseData` ("Data to Message").
pub struct ParseData;

#[async_trait]
impl Component for ParseData {
    fn template(&self) -> ComponentTemplate {
        ComponentTemplate::new("ParseData", "Data to Message", "processing")
            .description("Convert Data objects into Messages using any {field_name} from input data.")
            .icon("message-square")
            .input(InputSpec::data("data", "JSON").list().info("The data to convert to text."))
            .input(InputSpec::multiline("template", "Template").value(json!("{text}")).info("The template to use for formatting the data. Use {text} or any key of the data."))
            .input(InputSpec::str("sep", "Separator").value(json!("\n")).advanced())
            .output(OutputDef::new("text", "Message", &["Message"]).method("parse_data").info("Data as a single Message, with each input Data separated by Separator"))
            .output(OutputDef::new("data_list", "JSON List", &["Data", "JSON"]).method("parse_data_as_list").info("Data as a list of new Data, each having `text` formatted by Template"))
    }
    async fn run_output(&self, output: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        let items = input_data_items(ctx, "data")?;
        let template = text_or(ctx, "template", "{text}")?;
        let formatted: Vec<String> = items.iter().map(|d| format_data(&template, d)).collect();
        if output == "data_list" {
            let out = items
                .into_iter()
                .zip(formatted)
                .map(|(mut d, t)| {
                    let key = d.text_key.clone();
                    d.data.insert(key, Value::String(t));
                    d
                })
                .collect();
            return Ok(data_list(out));
        }
        let sep = text_or(ctx, "sep", "\n")?;
        let text = formatted.join(&sep);
        ctx.set_status(json!(text));
        Ok(message_value(text))
    }
}

/// Documents from any value (messages, data, rows).
pub(crate) fn documents_from(items: &[Data], text_key: &str) -> Vec<Document> {
    items
        .iter()
        .map(|d| {
            let mut m = d.data.clone();
            let text = match m.remove(text_key) {
                Some(Value::String(s)) => s,
                Some(Value::Null) | None => d.get_text(),
                Some(o) => o.to_string(),
            };
            let mut doc = Document::new(text);
            doc.metadata = m;
            doc
        })
        .collect()
}

/// `SplitText`.
pub struct SplitText;

#[async_trait]
impl Component for SplitText {
    fn template(&self) -> ComponentTemplate {
        ComponentTemplate::new("SplitText", "Split Text", "processing")
            .description("Split text into chunks based on specified criteria.")
            .icon("scissors-line-dashed")
            .input(InputSpec::handle("data_inputs", "Input", &["Data", "JSON", "DataFrame", "Table", "Message"]).info("The data with texts to split in chunks."))
            .input(InputSpec::int("chunk_overlap", "Chunk Overlap").value(json!(200)).info("Number of characters to overlap between chunks."))
            .input(InputSpec::int("chunk_size", "Chunk Size").value(json!(1000)).info("The maximum length of each chunk."))
            .input(InputSpec::message_text("separator", "Separator").value(json!("\n")).info("The character to split on. Defaults to newline."))
            .input(InputSpec::message_text("text_key", "Text Key").value(json!("text")).advanced().info("The key to use for the text column."))
            .input(InputSpec::dropdown("keep_separator", "Keep Separator", &["False", "True", "Start", "End"]).value(json!("False")).advanced().info("Whether to keep the separator in the output chunks and where to place it."))
            .input(InputSpec::bool("clean_output", "Clean Output").value(json!(false)).advanced().info("Whether to remove leading and trailing whitespace from the chunks."))
            .output(OutputDef::new("dataframe", "Chunks", &["DataFrame", "Table"]).method("split_text"))
    }
    async fn run_output(&self, _o: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        let text_key = text_or(ctx, "text_key", "text")?;
        let size = int_or(ctx, "chunk_size", 1000)?.max(1) as usize;
        let overlap = (int_or(ctx, "chunk_overlap", 200)?.max(0) as usize).min(size.saturating_sub(1));
        let sep_raw = ctx.text_opt("separator")?.filter(|s| !s.is_empty()).unwrap_or_else(|| "\n".to_owned());
        let sep = sep_raw.replace("\\n", "\n").replace("\\t", "\t");
        let keep = match opt(ctx, "keep_separator")?.as_deref().map(str::to_ascii_lowercase).as_deref() {
            Some("true" | "start") => KeepSeparator::Start,
            Some("end") => KeepSeparator::End,
            _ => KeepSeparator::Off,
        };
        let clean = bool_or(ctx, "clean_output", false)?;
        let splitter = CharacterTextSplitter::new()
            .with_chunk_size(size)
            .with_chunk_overlap(overlap)
            .with_separator(sep, false)
            .with_keep_separator(keep)
            .with_strip_whitespace(clean);
        let items = input_data_items(ctx, "data_inputs")?;
        let docs = splitter.split_documents(&documents_from(&items, &text_key)).map_err(err)?;
        let rows = docs
            .into_iter()
            .map(|d| {
                let mut m = d.metadata;
                m.insert(text_key.clone(), Value::String(d.page_content));
                m
            })
            .collect();
        Ok(FlowValue::Table(Table::from_rows(rows)))
    }
}

/// `DataToDataFrame`.
pub struct DataToDataFrame;

#[async_trait]
impl Component for DataToDataFrame {
    fn template(&self) -> ComponentTemplate {
        ComponentTemplate::new("DataToDataFrame", "Data → DataFrame", "processing")
            .description("Converts one or multiple Data objects into a DataFrame.")
            .icon("table")
            .input(InputSpec::data("data_list", "Data or Data List").list().info("One or multiple Data objects to transform into a DataFrame."))
            .output(OutputDef::new("dataframe", "Table", FRAME).method("build_dataframe").info("A DataFrame built from each Data object's fields plus a 'text' column."))
    }
    async fn run_output(&self, _o: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        let rows = input_data_items(ctx, "data_list")?
            .into_iter()
            .map(|d| {
                let mut m = d.data.clone();
                if !m.contains_key("text") {
                    m.insert("text".into(), Value::String(d.get_text()));
                }
                m
            })
            .collect();
        Ok(FlowValue::Table(Table::from_rows(rows)))
    }
}

/// `FilterData`: keep only the listed keys.
pub struct FilterData;

#[async_trait]
impl Component for FilterData {
    fn template(&self) -> ComponentTemplate {
        ComponentTemplate::new("FilterData", "Filter Data", "processing")
            .description("Filters a Data object based on a list of keys.")
            .icon("filter")
            .input(InputSpec::data("data", "JSON").info("Data object to filter."))
            .input(InputSpec::message_text("filter_criteria", "Filter Criteria").list().info("List of keys to filter by."))
            .output(OutputDef::new("filtered_data", "Filtered Data", DATA).method("filter_data"))
    }
    async fn run_output(&self, _o: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        let d = ctx.data("data")?;
        let keys: Vec<String> = ctx.list("filter_criteria").iter().filter_map(|v| v.to_text().ok()).flat_map(|s| s.split(',').map(|x| x.trim().to_owned()).collect::<Vec<_>>()).filter(|s| !s.is_empty()).collect();
        let m: Map<String, Value> = d.data.iter().filter(|(k, _)| keys.contains(k)).map(|(k, v)| (k.clone(), v.clone())).collect();
        Ok(FlowValue::Data(Data { data: m, ..d }))
    }
}

/// `SelectData`: pick one item of a list.
pub struct SelectData;

#[async_trait]
impl Component for SelectData {
    fn template(&self) -> ComponentTemplate {
        ComponentTemplate::new("SelectData", "Select Data", "processing")
            .description("Select a single Data from a list of Data.")
            .icon("prototypes")
            .input(InputSpec::data("data_list", "JSON List").list().info("List of data to select from."))
            .input(InputSpec::int("data_index", "Data Index").value(json!(0)).info("Index of the data to select."))
            .output(OutputDef::new("selected_data", "Selected Data", DATA).method("select_data"))
    }
    async fn run_output(&self, _o: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        let items = input_data_items(ctx, "data_list")?;
        let idx = int_or(ctx, "data_index", 0)?;
        usize::try_from(idx)
            .ok()
            .and_then(|i| items.get(i).cloned())
            .map(FlowValue::Data)
            .ok_or_else(|| ComponentError::build(format!("Selected index {idx} is out of range (the list has {} items)", items.len())))
    }
}

/// `JSONCleaner`.
pub struct JsonCleaner;

/// Clean a JSON string as the Langflow component does.
pub fn clean_json(s: &str, remove_control: bool, normalize: bool, validate: bool) -> Result<String, ComponentError> {
    let mut t = s.trim().to_owned();
    for fence in ["```json", "```JSON", "```"] {
        if let Some(r) = t.strip_prefix(fence) {
            t = r.trim_start().to_owned();
            break;
        }
    }
    if let Some(r) = t.strip_suffix("```") {
        t = r.trim_end().to_owned();
    }
    if let (Some(a), Some(b)) = (t.find(['{', '[']), t.rfind(['}', ']'])) {
        if a < b {
            t = t[a..=b].to_owned();
        }
    }
    if remove_control {
        t = t.chars().filter(|c| !c.is_control() || matches!(c, '\n' | '\r' | '\t')).collect();
    }
    if normalize {
        t = t.nfc().collect();
    }
    if validate {
        let v: Value = serde_json::from_str(&t).map_err(|e| ComponentError::build(format!("Invalid JSON string: {e}")))?;
        return Ok(v.to_string());
    }
    Ok(t)
}

#[async_trait]
impl Component for JsonCleaner {
    fn template(&self) -> ComponentTemplate {
        ComponentTemplate::new("JSONCleaner", "JSON Cleaner", "processing")
            .description("Cleans the messy and sometimes incorrect JSON strings produced by LLMs.")
            .icon("braces")
            .input(InputSpec::message_text("json_str", "JSON String").required().info("The JSON string to be cleaned."))
            .input(InputSpec::bool("remove_control_chars", "Remove Control Characters").value(json!(false)).advanced())
            .input(InputSpec::bool("normalize_unicode", "Normalize Unicode").value(json!(false)).advanced())
            .input(InputSpec::bool("validate_json", "Validate JSON").value(json!(false)).advanced())
            .output(OutputDef::new("output", "Cleaned JSON String", &["Message"]).method("clean_json"))
    }
    async fn run_output(&self, _o: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        let out = clean_json(&ctx.text("json_str")?, bool_or(ctx, "remove_control_chars", false)?, bool_or(ctx, "normalize_unicode", false)?, bool_or(ctx, "validate_json", false)?)?;
        Ok(message_value(out))
    }
}

/// `RegexExtractorComponent`.
pub struct RegexExtractor;

#[async_trait]
impl Component for RegexExtractor {
    fn template(&self) -> ComponentTemplate {
        ComponentTemplate::new("RegexExtractorComponent", "Regex Extractor", "processing")
            .description("Extract patterns from text using regular expressions.")
            .icon("regex")
            .input(InputSpec::message_text("input_text", "Input Text").required().info("The text to analyze").tool_mode())
            .input(InputSpec::message_text("pattern", "Regex Pattern").required().info("The regular expression pattern to match in the text").tool_mode())
            .output(OutputDef::new("data", "JSON", DATA).method("extract_matches"))
            .output(OutputDef::new("text", "Message", &["Message"]).method("get_matches_text"))
    }
    async fn run_output(&self, output: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        let text = ctx.text("input_text")?;
        let pattern = ctx.text("pattern")?;
        if pattern.is_empty() || text.is_empty() {
            return Ok(if output == "data" { FlowValue::Data(Data::from_map([("matches".to_owned(), json!([]))].into_iter().collect())) } else { message_value("") });
        }
        let re = Regex::new(&pattern).map_err(|e| ComponentError::build(format!("Invalid regex pattern: {e}")))?;
        let matches: Vec<Value> = re
            .captures_iter(&text)
            .map(|c| match c.len() {
                1 => json!(c.get(0).map(|m| m.as_str()).unwrap_or_default()),
                2 => json!(c.get(1).map(|m| m.as_str()).unwrap_or_default()),
                _ => Value::Array((1..c.len()).map(|i| json!(c.get(i).map(|m| m.as_str()).unwrap_or_default())).collect()),
            })
            .collect();
        if output == "data" {
            return Ok(FlowValue::Data(Data::from_map([("matches".to_owned(), Value::Array(matches))].into_iter().collect())));
        }
        Ok(message_value(matches.iter().map(json_to_string).collect::<Vec<_>>().join("\n")))
    }
}

/// `TextOperations`: word count, case, replace, extract, head, tail, strip, join, clean.
pub struct TextOperations;

const TEXT_OPS: &[&str] = &["Word Count", "Case Conversion", "Text Replace", "Text Extract", "Text Head", "Text Tail", "Text Strip", "Text Join", "Text Clean", "Text to DataFrame"];

fn selected_operation(ctx: &ComponentContext) -> Option<String> {
    match ctx.input("operation") {
        Some(FlowValue::Json(Value::Array(a))) => a.first().and_then(|o| o.get("name").and_then(Value::as_str).or_else(|| o.as_str())).map(str::to_owned),
        Some(FlowValue::List(l)) => l.first().and_then(|v| v.to_text().ok()),
        Some(FlowValue::Json(Value::Object(o))) => o.get("name").and_then(Value::as_str).map(str::to_owned),
        Some(v) => v.to_text().ok().filter(|s| !s.is_empty()),
        None => None,
    }
}

fn apply_text_operation(op: &str, ctx: &ComponentContext, text: &str) -> Result<String, ComponentError> {
    Ok(match op {
        "Word Count" => {
            let mut parts = Vec::new();
            if bool_or(ctx, "count_words", true)? {
                parts.push(format!("words: {}", text.split_whitespace().count()));
            }
            if bool_or(ctx, "count_characters", true)? {
                parts.push(format!("characters: {}", text.chars().count()));
            }
            if bool_or(ctx, "count_lines", true)? {
                parts.push(format!("lines: {}", text.lines().count()));
            }
            parts.join(", ")
        }
        "Case Conversion" => match text_or(ctx, "case_type", "lowercase")?.as_str() {
            "uppercase" => text.to_uppercase(),
            "title" => text.split(' ').map(cap_word).map(|w| w.to_lowercase_tail()).collect::<Vec<_>>().join(" "),
            "capitalize" => cap_word(&text.to_lowercase()),
            "swapcase" => text.chars().map(|c| if c.is_lowercase() { c.to_uppercase().collect::<String>() } else { c.to_lowercase().collect() }).collect(),
            _ => text.to_lowercase(),
        },
        "Text Replace" => {
            let search = text_or(ctx, "search_pattern", "")?;
            let rep = text_or(ctx, "replacement_text", "")?;
            if search.is_empty() {
                text.to_owned()
            } else if bool_or(ctx, "use_regex", false)? {
                Regex::new(&search).map_err(|e| ComponentError::build(format!("Invalid regex pattern: {e}")))?.replace_all(text, rep.as_str()).into_owned()
            } else {
                text.replace(&search, &rep)
            }
        }
        "Text Extract" => {
            let pat = text_or(ctx, "extract_pattern", "")?;
            let max = int_or(ctx, "max_matches", 10)?.max(0) as usize;
            let re = Regex::new(&pat).map_err(|e| ComponentError::build(format!("Invalid regex pattern: {e}")))?;
            re.find_iter(text).take(max).map(|m| m.as_str()).collect::<Vec<_>>().join("\n")
        }
        "Text Head" => text.chars().take(int_or(ctx, "head_characters", 100)?.max(0) as usize).collect(),
        "Text Tail" => {
            let n = int_or(ctx, "tail_characters", 100)?.max(0) as usize;
            let total = text.chars().count();
            text.chars().skip(total.saturating_sub(n)).collect()
        }
        "Text Strip" => {
            let chars: Vec<char> = text_or(ctx, "strip_characters", "")?.chars().collect();
            let pred = |c: char| if chars.is_empty() { c.is_whitespace() } else { chars.contains(&c) };
            match text_or(ctx, "strip_mode", "both")?.as_str() {
                "left" => text.trim_start_matches(pred).to_owned(),
                "right" => text.trim_end_matches(pred).to_owned(),
                _ => text.trim_matches(pred).to_owned(),
            }
        }
        "Text Join" => format!("{}{}", text, text_or(ctx, "text_input_2", "")?),
        "Text Clean" => {
            let mut t = text.to_owned();
            if bool_or(ctx, "remove_extra_spaces", true)? {
                t = t.lines().map(|l| l.split_whitespace().collect::<Vec<_>>().join(" ")).collect::<Vec<_>>().join("\n");
            }
            if bool_or(ctx, "remove_special_chars", false)? {
                t = t.chars().filter(|c| c.is_alphanumeric() || c.is_whitespace()).collect();
            }
            if bool_or(ctx, "remove_empty_lines", false)? {
                t = t.lines().filter(|l| !l.trim().is_empty()).collect::<Vec<_>>().join("\n");
            }
            t
        }
        other => return Err(ComponentError::build(format!("Unknown text operation '{other}'"))),
    })
}

fn cap_word(w: &str) -> String {
    let mut c = w.chars();
    match c.next() {
        Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
        None => String::new(),
    }
}

trait LowerTail {
    fn to_lowercase_tail(&self) -> String;
}
impl LowerTail for String {
    fn to_lowercase_tail(&self) -> String {
        let mut c = self.chars();
        match c.next() {
            Some(f) => f.to_string() + &c.as_str().to_lowercase(),
            None => String::new(),
        }
    }
}

#[async_trait]
impl Component for TextOperations {
    fn template(&self) -> ComponentTemplate {
        let mut op = InputSpec::new("operation", "Operation", InputKind::SortableList { options: TEXT_OPS.iter().map(|n| json!({"name": n})).collect() }).real_time_refresh().info("Select the text operation to perform.");
        op.value = Some(json!([]));
        ComponentTemplate::new("TextOperations", "Text Operations", "processing")
            .description("Perform various text processing operations including text-to-DataFrame conversion.")
            .icon("type")
            .input(InputSpec::multiline("text_input", "Text Input").info("The input text to process.").tool_mode().with_input_types(&["Message"]))
            .input(op)
            .input(InputSpec::str("table_separator", "Table Separator").value(json!("|")))
            .input(InputSpec::bool("has_header", "Has Header").value(json!(true)).advanced())
            .input(InputSpec::bool("count_words", "Count Words").value(json!(true)))
            .input(InputSpec::bool("count_characters", "Count Characters").value(json!(true)))
            .input(InputSpec::bool("count_lines", "Count Lines").value(json!(true)))
            .input(dropdown("case_type", "Case Type", &["uppercase", "lowercase", "title", "capitalize", "swapcase"], "lowercase"))
            .input(InputSpec::bool("use_regex", "Use Regex").value(json!(false)))
            .input(InputSpec::str("search_pattern", "Search Pattern"))
            .input(InputSpec::str("replacement_text", "Replacement Text"))
            .input(InputSpec::str("extract_pattern", "Extract Pattern"))
            .input(InputSpec::int("max_matches", "Max Matches").value(json!(10)))
            .input(InputSpec::int("head_characters", "Characters from Start").value(json!(100)))
            .input(InputSpec::int("tail_characters", "Characters from End").value(json!(100)))
            .input(dropdown("strip_mode", "Strip Mode", &["both", "left", "right"], "both"))
            .input(InputSpec::str("strip_characters", "Characters to Strip").value(json!("")))
            .input(InputSpec::multiline("text_input_2", "Second Text Input"))
            .input(InputSpec::bool("remove_extra_spaces", "Remove Extra Spaces").value(json!(true)))
            .input(InputSpec::bool("remove_special_chars", "Remove Special Characters").value(json!(false)))
            .input(InputSpec::bool("remove_empty_lines", "Remove Empty Lines").value(json!(false)))
            .output(OutputDef::new("data", "JSON", DATA).method("get_data"))
            .output(OutputDef::new("dataframe", "Table", FRAME).method("get_dataframe"))
            .output(OutputDef::new("text", "Text", &["Message"]).method("get_text"))
            .output(OutputDef::new("message", "Message", &["Message"]).method("get_message"))
    }
    async fn run_output(&self, output: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        let text = ctx.text("text_input")?;
        let op = selected_operation(ctx).ok_or_else(|| ComponentError::build("No text operation selected"))?;
        if op == "Text to DataFrame" {
            let sep = text_or(ctx, "table_separator", "|")?;
            let header = bool_or(ctx, "has_header", true)?;
            let lines: Vec<Vec<String>> = text.lines().filter(|l| !l.trim().is_empty()).map(|l| l.trim().trim_start_matches(&sep[..]).trim_end_matches(&sep[..]).split(&sep[..]).map(|c| c.trim().to_owned()).collect()).filter(|r: &Vec<String>| !r.iter().all(|c| c.chars().all(|ch| ch == '-' || ch == ':') && !c.is_empty())).collect();
            let (cols, body): (Vec<String>, &[Vec<String>]) = match (header, lines.split_first()) {
                (true, Some((h, rest))) => (h.clone(), rest),
                (_, _) => ((0..lines.first().map(Vec::len).unwrap_or(0)).map(|i| format!("col_{i}")).collect(), &lines[..]),
            };
            let rows = body.iter().map(|r| cols.iter().enumerate().map(|(i, c)| (c.clone(), json!(r.get(i).cloned().unwrap_or_default()))).collect()).collect();
            let table = Table { columns: cols, rows };
            return Ok(match output {
                "dataframe" => FlowValue::Table(table),
                "data" => FlowValue::Data(Data::from_map([("rows".to_owned(), table.to_json())].into_iter().collect())),
                _ => message_value(table_to_markdown(&table, false)),
            });
        }
        let result = apply_text_operation(&op, ctx, &text)?;
        Ok(match output {
            "data" => FlowValue::Data(Data::from_map([("text".to_owned(), json!(result)), ("operation".to_owned(), json!(op))].into_iter().collect())),
            "dataframe" => FlowValue::Table(Table::from_rows(vec![[("text".to_owned(), json!(result))].into_iter().collect()])),
            _ => message_value(result),
        })
    }
}

/// `TypeConverterComponent`.
pub struct TypeConverter;

#[async_trait]
impl Component for TypeConverter {
    fn template(&self) -> ComponentTemplate {
        ComponentTemplate::new("TypeConverterComponent", "Type Convert", "processing")
            .description("Convert between different types (Message, Data, DataFrame).")
            .icon("repeat")
            .input(InputSpec::handle("input_data", "Input Data", &["Message", "Data", "JSON", "DataFrame", "Table"]).info("Accept Message, Data or DataFrame as input"))
            .input(InputSpec::bool("auto_parse", "Auto Parse").value(json!(false)).advanced().info("Detect and convert JSON/CSV strings automatically."))
            .input(InputSpec::new("output_type", "Output Type", InputKind::Tab { options: vec!["Message".into(), "Data".into(), "DataFrame".into()] }).value(json!("Message")))
            .output(OutputDef::new("message_output", "Message Output", &["Message"]).method("convert_to_message"))
            .output(OutputDef::new("data_output", "Data Output", DATA).method("convert_to_data"))
            .output(OutputDef::new("dataframe_output", "DataFrame Output", FRAME).method("convert_to_dataframe"))
    }
    async fn run_output(&self, output: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        let mut input = ctx.require("input_data")?.clone();
        if bool_or(ctx, "auto_parse", false)? {
            if let FlowValue::Message(m) = &input {
                if let Ok(v @ (Value::Object(_) | Value::Array(_))) = serde_json::from_str::<Value>(m.text.trim()) {
                    input = FlowValue::Json(v);
                }
            }
        }
        Ok(match output {
            "message_output" => FlowValue::Message(match &input {
                FlowValue::Message(m) => m.clone(),
                FlowValue::Json(v) => LfMessage::new(v.to_string()),
                other => LfMessage::new(other.to_text()?),
            }),
            "data_output" => FlowValue::Data(input.to_data()?),
            _ => FlowValue::Table(input.to_table()?),
        })
    }
}

/// `MessagetoData`.
pub struct MessageToData;

#[async_trait]
impl Component for MessageToData {
    fn template(&self) -> ComponentTemplate {
        ComponentTemplate::new("MessagetoData", "Message to Data", "processing")
            .description("Convert a Message object to a Data object")
            .icon("message-square-share")
            .input(InputSpec::message("message", "Message").info("The Message object to convert to a Data object"))
            .output(OutputDef::new("data", "JSON", DATA).method("convert_message_to_data"))
    }
    async fn run_output(&self, _o: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        let m = ctx.message("message")?;
        let mut d = FlowValue::Message(m).to_data()?;
        d.data.retain(|_, v| !v.is_null());
        Ok(FlowValue::Data(d))
    }
}

/// `Pass`: forward the input message, ignoring the other one.
pub struct Pass;

#[async_trait]
impl Component for Pass {
    fn template(&self) -> ComponentTemplate {
        ComponentTemplate::new("Pass", "Pass", "flow_controls")
            .description("Forwards the input message, unchanged.")
            .icon("arrow-right")
            .input(InputSpec::message("input_message", "Input Message").info("The message to be passed forward."))
            .input(InputSpec::message("ignored_message", "Ignored Message").advanced().info("A second message to be ignored. Used as a workaround for continuity."))
            .output(OutputDef::new("output_message", "Output Message", &["Message"]).method("pass_message"))
    }
    async fn run_output(&self, _o: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        Ok(FlowValue::Message(ctx.message("input_message")?))
    }
}
