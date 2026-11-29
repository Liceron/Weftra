//! Template shape tests of slice (c): type keys, field names, kinds, options and outputs (Langflow names).

use weftra_core::wire::FrontendNode;
use serde_json::json;

use crate::*;

fn node(ty: &str) -> FrontendNode {
    builtin_registry(BuiltinOptions::default()).frontend_node(ty).unwrap_or_else(|| panic!("{ty} not registered"))
}

fn outs(n: &FrontendNode) -> Vec<(String, String, Vec<String>)> {
    n.outputs().iter().map(|o| (o.name_str().to_owned(), o.method_str().to_owned(), o.types_slice().to_vec())).collect()
}

fn check(ty: &str, fields: &[&str]) -> FrontendNode {
    let n = node(ty);
    for f in fields {
        assert!(n.field(f).is_some(), "{ty} lacks field {f}");
    }
    n
}

fn kind(n: &FrontendNode, f: &str, input_type: &str) {
    assert_eq!(n.field(f).unwrap_or_else(|| panic!("missing field {f}")).input_type.as_str(), Some(input_type), "{f}");
}

#[test]
fn knowledge_family_templates() {
    let n = check("Knowledge", &["knowledge_base", "mode", "input_df", "column_config", "chunk_size", "api_key", "allow_duplicates", "metadata_json", "search_query", "top_k", "include_metadata", "include_embeddings", "metadata_filter"]);
    kind(&n, "knowledge_base", "DropdownInput");
    kind(&n, "mode", "TabInput");
    kind(&n, "column_config", "TableInput");
    kind(&n, "input_df", "HandleInput");
    assert_eq!(n.field("input_df").unwrap().input_types_slice(), ["Message", "Data", "JSON", "DataFrame", "Table"]);
    assert_eq!(n.field("mode").unwrap().options.get().unwrap(), &json!(["Ingest", "Retrieve"]));
    assert!(n.field("api_key").unwrap().is_secret());
    assert!(!n.field("search_query").unwrap().show.is_true());
    assert!(n.field("input_df").unwrap().show.is_true());
    assert_eq!(outs(&n), vec![("dataframe_output".into(), "build_kb_info".into(), vec!["JSON".into()]), ("retrieve_data".into(), "retrieve_data".into(), vec!["Table".into()])]);
    let n = check("KnowledgeIngestion", &["knowledge_base", "input_df", "column_config", "chunk_size", "api_key", "allow_duplicates", "metadata_json"]);
    assert_eq!(outs(&n), vec![("dataframe_output".into(), "build_kb_info".into(), vec!["JSON".into()])]);
    let n = check("MemoryBase", &["memory_base", "search_query", "top_k", "include_metadata", "filter_by_session"]);
    assert_eq!(outs(&n), vec![("retrieve_data".into(), "retrieve_memory".into(), vec!["Table".into()])]);
    assert!(n.field("search_query").unwrap().tool_mode.is_true());
    kind(&n, "filter_by_session", "BoolInput");
    check("KnowledgeBase", &["knowledge_base", "search_query", "top_k", "include_metadata", "include_embeddings", "metadata_filter"]);
}

#[test]
fn splitter_templates() {
    for (ty, display, extra) in [
        ("CharacterTextSplitter", "Character Text Splitter", &["separator"][..]),
        ("RecursiveCharacterTextSplitter", "Recursive Character Text Splitter", &["separators"][..]),
        ("LanguageRecursiveTextSplitter", "Language Recursive Text Splitter", &["code_language"][..]),
        ("NaturalLanguageTextSplitter", "Natural Language Text Splitter", &["separator", "language"][..]),
    ] {
        let n = check(ty, &["chunk_size", "chunk_overlap", "data_input"]);
        for f in extra {
            assert!(n.field(f).is_some(), "{ty} lacks {f}");
        }
        assert_eq!(n.display_name.as_str(), Some(display));
        assert_eq!(n.field("chunk_size").unwrap().value, json!(1000).into());
        assert_eq!(n.field("chunk_overlap").unwrap().value, json!(200).into());
        kind(&n, "data_input", "DataInput");
        assert_eq!(n.field("data_input").unwrap().input_types_slice(), ["Document", "Data", "JSON"]);
        assert_eq!(outs(&n), vec![("data".into(), "transform_data".into(), vec!["Data".into(), "JSON".into()])]);
    }
    assert!(node("RecursiveCharacterTextSplitter").field("separators").unwrap().is_list_field());
    assert_eq!(node("LanguageRecursiveTextSplitter").field("code_language").unwrap().value, json!("python").into());
    let n = check("SemanticTextSplitter", &["data_inputs", "embeddings", "breakpoint_threshold_type", "breakpoint_threshold_amount", "number_of_chunks", "sentence_split_regex", "buffer_size"]);
    assert!(n.field("data_inputs").unwrap().is_list_field());
    assert_eq!(n.field("embeddings").unwrap().input_types_slice(), ["Embeddings"]);
    assert_eq!(n.field("breakpoint_threshold_type").unwrap().options.get().unwrap(), &json!(["percentile", "standard_deviation", "interquartile"]));
    assert_eq!(outs(&n)[0].0, "chunks");
    let n = check("HtmlLinkExtractor", &["kind", "drop_fragments", "data_input"]);
    assert_eq!(outs(&n)[0].0, "data");
}

#[test]
fn file_component_templates() {
    let n = check("SaveToFile", &["storage_location", "input", "file_name", "file_format", "append_mode", "local_format", "aws_format", "gdrive_format", "aws_access_key_id", "aws_secret_access_key", "bucket_name", "aws_region", "s3_prefix", "service_account_key", "folder_id"]);
    kind(&n, "storage_location", "SortableListInput");
    kind(&n, "input", "DataFrameInput");
    assert_eq!(n.field("input").unwrap().input_types_slice(), ["Data", "JSON", "DataFrame", "Table", "Message"]);
    assert!(n.field("input").unwrap().tool_mode.is_true());
    assert!(n.field("aws_secret_access_key").unwrap().is_secret());
    assert_eq!(n.display_name.as_str(), Some("Write File"));
    assert_eq!(outs(&n), vec![("message".into(), "save_to_file".into(), vec!["Message".into()])]);
    let n = check("FileContentRetriever", &["file_data", "persistent_dir", "file_path"]);
    kind(&n, "file_path", "QueryInput");
    assert!(n.field("file_data").unwrap().is_list_field());
    assert_eq!(outs(&n)[0].0, "content");
    assert_eq!(outs(&n)[1], ("dataframe".into(), "retrieve_content_as_dataframe".into(), vec!["DataFrame".into(), "Table".into()]));
    let n = check("CSVtoData", &["csv_file", "csv_path", "csv_string", "text_key"]);
    assert_eq!(outs(&n)[0].0, "data_list");
    assert_eq!(n.field("text_key").unwrap().value, json!("text").into());
    let n = check("JSONtoData", &["json_file", "json_path", "json_string"]);
    assert_eq!(outs(&n)[0].0, "data");
    let n = check("VideoFile", &["file_path"]);
    kind(&n, "file_path", "FileInput");
    assert_eq!(outs(&n)[0].0, "dataframe");
    let n = check("FileSystemTool", &["root_path", "read_only", "tool_mode_trigger"]);
    assert_eq!(outs(&n)[0], ("metadata".into(), "build_metadata".into(), vec!["Data".into()]));
}


#[test]
fn new_vector_store_templates() {
    let shape = |ty: &str| {
        let n = node(ty);
        kind(&n, "embedding", "HandleInput");
        assert_eq!(n.field("embedding").unwrap().input_types_slice(), ["Embeddings"]);
        kind(&n, "ingest_data", "HandleInput");
        assert!(n.field("ingest_data").unwrap().is_list_field());
        kind(&n, "search_query", "QueryInput");
        assert!(n.field("search_query").unwrap().tool_mode.is_true());
        kind(&n, "number_of_results", "IntInput");
        let o = outs(&n);
        assert_eq!(o[0], ("search_results".into(), "search_documents".into(), vec!["Data".into(), "JSON".into()]));
        assert_eq!(o[1].0, "dataframe");
        n
    };
    let n = shape("Cassandra");
    for f in ["database_ref", "username", "token", "keyspace", "table_name", "ttl_seconds", "batch_size", "setup_mode", "cluster_kwargs", "search_type", "search_score_threshold", "search_filter", "body_search", "enable_body_search", "should_cache_vector_store"] {
        assert!(n.field(f).is_some(), "Cassandra lacks {f}");
    }
    assert!(n.field("token").unwrap().is_secret());
    assert_eq!(n.field("setup_mode").unwrap().options.get().unwrap(), &json!(["Sync", "Async", "Off"]));
    let n = shape("SupabaseVectorStore");
    for f in ["supabase_url", "supabase_service_key", "table_name", "query_name"] {
        assert!(n.field(f).is_some(), "Supabase lacks {f}");
    }
    assert!(n.field("supabase_service_key").unwrap().is_secret());
    let n = shape("HCD");
    for f in ["collection_name", "username", "password", "api_endpoint", "namespace", "ca_certificate", "metric", "batch_size", "bulk_insert_batch_concurrency", "bulk_insert_overwrite_concurrency", "bulk_delete_concurrency", "setup_mode", "pre_delete_collection", "metadata_indexing_include", "metadata_indexing_exclude", "collection_indexing_policy", "search_type", "search_score_threshold", "search_filter"] {
        assert!(n.field(f).is_some(), "HCD lacks {f}");
    }
    assert!(n.field("api_endpoint").unwrap().is_secret());
    assert_eq!(n.field("metric").unwrap().options.get().unwrap(), &json!(["cosine", "dot_product", "euclidean"]));
    let n = shape("Valkey");
    assert!(n.field("valkey_server_url").unwrap().is_secret());
    assert!(n.field("valkey_index_name").is_some());
    let n = shape("FAISS");
    for f in ["index_name", "persist_directory", "allow_dangerous_deserialization"] {
        assert!(n.field(f).is_some(), "FAISS lacks {f}");
    }
    kind(&n, "allow_dangerous_deserialization", "BoolInput");
}


#[test]
fn conversion_service_templates() {
    for (ty, types_has, extra) in [("Unstructured", "pdf", &["api_key", "api_url", "chunking_strategy", "unstructured_args"][..]), ("DoclingRemote", "docx", &["api_url", "task_id", "max_concurrency", "max_poll_timeout", "api_headers", "docling_serve_opts"][..])] {
        let n = check(ty, &["path", "file_path", "separator", "silent_errors", "delete_server_file_after_processing", "ignore_unsupported_extensions", "ignore_unspecified_files"]);
        for f in extra {
            assert!(n.field(f).is_some(), "{ty} lacks {f}");
        }
        kind(&n, "path", "FileInput");
        assert!(n.field("path").unwrap().is_list_field() && n.field("path").unwrap().tool_mode.is_true());
        assert!(n.field("path").unwrap().file_types.get().unwrap().iter().any(|t| t == types_has));
        assert_eq!(n.field("file_path").unwrap().input_types_slice(), ["Data", "JSON", "Message"]);
        assert_eq!(n.field("separator").unwrap().value, json!("\n\n").into());
        assert_eq!(outs(&n), vec![("dataframe".into(), "load_files_dataframe".into(), vec!["DataFrame".into(), "Table".into()])]);
    }
    let n = node("Unstructured");
    assert_eq!(n.field("chunking_strategy").unwrap().options.get().unwrap(), &json!(["", "basic", "by_title", "by_page", "by_similarity"]));
    assert!(n.field("api_key").unwrap().is_secret());
    kind(&n, "unstructured_args", "NestedDictInput");
    kind(&node("DoclingRemote"), "api_headers", "TableInput");
}

#[test]
fn chat_memory_templates() {
    for (ty, display) in [("RedisChatMemory", "Redis Chat Memory"), ("ValkeyChatMemory", "Valkey Chat Memory")] {
        let n = check(ty, &["host", "port", "database", "username", "password", "key_prefix", "session_id"]);
        assert_eq!(n.display_name.as_str(), Some(display));
        assert!(n.field("password").unwrap().is_secret());
        kind(&n, "port", "IntInput");
        assert_eq!(n.field("port").unwrap().value, json!(6379).into());
        assert_eq!(outs(&n), vec![("memory".into(), "build_message_history".into(), vec!["Memory".into()])]);
    }
}
