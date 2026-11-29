//! Ingestion of real document formats through `KnowledgeBase` (offline; fixtures built in-test).

use std::io::{Cursor, Write};
use std::sync::Arc;

use lopdf::content::{Content, Operation};
use lopdf::{dictionary, Document, Object, Stream, StringFormat};
use nexura_core::{ExecutionContext, VectorStore};
use nexura_knowledge::{FixedWindowChunker, InMemoryFullTextIndex, KnowledgeBase, ParseLimits, SearchRequest};
use nexura_llm::fake::FakeEmbeddings;
use nexura_vectorstores::InMemoryVectorStore;

const WS: &str = "ws1";
const COL: &str = "docs";

fn ctx() -> ExecutionContext {
    ExecutionContext::new()
}

fn kb() -> Arc<KnowledgeBase> {
    let store: Arc<dyn VectorStore> = Arc::new(InMemoryVectorStore::new());
    Arc::new(KnowledgeBase::new(store, Arc::new(FakeEmbeddings::new(64)), Arc::new(InMemoryFullTextIndex::new())))
}

/// Build a PDF with one page per entry, each showing its text (WinAnsi bytes, so `é` is 0xE9).
/// An empty entry gives a blank page with no text operators.
fn build_pdf(pages: &[&[u8]]) -> Vec<u8> {
    let mut doc = Document::with_version("1.5");
    let pages_id = doc.new_object_id();
    let font_id = doc.add_object(dictionary! {
        "Type" => "Font",
        "Subtype" => "Type1",
        "BaseFont" => "Helvetica",
        "Encoding" => "WinAnsiEncoding",
    });
    let mut kids: Vec<Object> = Vec::new();
    for text in pages {
        let mut operations = Vec::new();
        if !text.is_empty() {
            operations.push(Operation::new("BT", vec![]));
            operations.push(Operation::new("Tf", vec!["F1".into(), 12.into()]));
            operations.push(Operation::new("Td", vec![50.into(), 300.into()]));
            operations.push(Operation::new("Tj", vec![Object::String(text.to_vec(), StringFormat::Literal)]));
            operations.push(Operation::new("ET", vec![]));
        }
        let content = Content { operations }.encode().expect("encode content");
        let content_id = doc.add_object(Stream::new(dictionary! {}, content));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Contents" => content_id,
            "MediaBox" => vec![0.into(), 0.into(), 400.into(), 400.into()],
            "Resources" => dictionary! { "Font" => dictionary! { "F1" => font_id } },
        });
        kids.push(page_id.into());
    }
    let count = i64::try_from(pages.len()).expect("page count");
    doc.objects.insert(pages_id, dictionary! { "Type" => "Pages", "Kids" => kids, "Count" => count }.into());
    let catalog_id = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages_id });
    doc.trailer.set("Root", catalog_id);
    let mut buf = Vec::new();
    doc.save_to(&mut buf).expect("save pdf");
    buf
}

/// Build a minimal DOCX container (only the parts the parser reads, plus content types).
fn build_docx(document_xml: &str) -> Vec<u8> {
    let mut buf = Vec::new();
    {
        let mut w = zip::ZipWriter::new(Cursor::new(&mut buf));
        let opts = zip::write::SimpleFileOptions::default();
        w.start_file("[Content_Types].xml", opts).unwrap();
        w.write_all(b"<?xml version=\"1.0\"?><Types/>").unwrap();
        w.start_file("word/document.xml", opts).unwrap();
        w.write_all(document_xml.as_bytes()).unwrap();
        w.finish().unwrap();
    }
    buf
}

fn zip_of(entries: &[(&str, &[u8])], method: zip::CompressionMethod) -> Vec<u8> {
    let mut buf = Vec::new();
    {
        let mut w = zip::ZipWriter::new(Cursor::new(&mut buf));
        for (name, body) in entries {
            w.start_file(*name, zip::write::SimpleFileOptions::default().compression_method(method)).unwrap();
            w.write_all(body).unwrap();
        }
        w.finish().unwrap();
    }
    buf
}

#[tokio::test]
async fn pdf_pages_are_ingested_with_spans_and_chunk_page_numbers() {
    let kb = Arc::new(
        KnowledgeBase::new(Arc::new(InMemoryVectorStore::new()), Arc::new(FakeEmbeddings::new(64)), Arc::new(InMemoryFullTextIndex::new()))
            .with_chunker(Arc::new(FixedWindowChunker::new(24, 0).unwrap())),
    );
    // Page 1 holds non-ASCII text (WinAnsi "café"), so code-point spans differ from byte offsets.
    let pdf = build_pdf(&[b"Caf\xe9 au lait et pain", b"Second page body text"]);

    let outcomes = kb.ingest_bytes(WS, COL, "report.pdf", &pdf, &ctx()).await.unwrap();
    assert_eq!(outcomes.len(), 1);
    let doc = &outcomes[0].document;
    assert_eq!(doc.mime_type, "application/pdf");
    assert_eq!(doc.pages.len(), 2);
    assert_eq!(doc.pages[0].page_number, 1);
    assert_eq!(doc.pages[1].page_number, 2);

    let chars: Vec<char> = doc.text.chars().collect();
    let page2: String = chars[doc.pages[1].span_start..doc.pages[1].span_end].iter().collect();
    assert_eq!(page2, "Second page body text");
    let page1: String = chars[doc.pages[0].span_start..doc.pages[0].span_end].iter().collect();
    assert!(page1.starts_with("Café"), "page 1 text was {page1:?}");

    let mut req = SearchRequest::new(WS, COL, "second page body");
    req.keyword_weight = 1.0;
    let hits = kb.search(&req, &ctx()).await.unwrap();
    let hit = hits
        .iter()
        .find(|h| h.text.contains("page body"))
        .unwrap_or_else(|| panic!("page 2 chunk is searchable; hits: {:?}", hits.iter().map(|h| (&h.text, h.citation.page_start)).collect::<Vec<_>>()));
    assert_eq!(hit.citation.page_start, Some(2));
}

#[tokio::test]
async fn pdf_without_text_requires_ocr_and_pdf_limits_are_enforced() {
    let kb = kb();
    let blank = build_pdf(&[b""]);
    let err = kb.ingest_bytes(WS, COL, "scan.pdf", &blank, &ctx()).await.unwrap_err();
    assert!(err.to_string().contains("OCR_REQUIRED"), "{err}");

    let three = build_pdf(&[b"one", b"two", b"three"]);
    let kb_small = Arc::new(
        KnowledgeBase::new(Arc::new(InMemoryVectorStore::new()), Arc::new(FakeEmbeddings::new(64)), Arc::new(InMemoryFullTextIndex::new()))
            .with_parse_limits(ParseLimits { max_pages: 2, ..ParseLimits::default() }),
    );
    let err = kb_small.ingest_bytes(WS, COL, "three.pdf", &three, &ctx()).await.unwrap_err();
    assert!(err.to_string().contains("OVERSIZED_DOCUMENT"), "{err}");
    assert!(kb_small.list_documents(WS, COL).is_empty());
}

#[tokio::test]
async fn corrupt_pdf_is_malformed() {
    let kb = kb();
    let err = kb.ingest_bytes(WS, COL, "corrupt.pdf", b"%PDF-1.4 corrupt header garbage", &ctx()).await.unwrap_err();
    assert!(err.to_string().contains("MALFORMED_DOCUMENT"), "{err}");
}

#[tokio::test]
async fn docx_paragraphs_are_extracted_and_ingested() {
    let kb = kb();
    let xml = "<w:document><w:body>\
        <w:p><w:pPr><w:tabs><w:tab w:val=\"left\"/></w:tabs></w:pPr><w:r><w:t>Quarterly &amp; yearly</w:t></w:r></w:p>\
        <w:p><w:r><w:t>Revenue grew.</w:t><w:tab/><w:t>Margins held.</w:t></w:r></w:p>\
        </w:body></w:document>";
    let docx = build_docx(xml);
    let outcomes = kb.ingest_bytes(WS, COL, "plan.docx", &docx, &ctx()).await.unwrap();
    let doc = &outcomes[0].document;
    assert_eq!(doc.mime_type, "application/vnd.openxmlformats-officedocument.wordprocessingml.document");
    assert_eq!(doc.text, "Quarterly & yearly\nRevenue grew.\tMargins held.\n");
    assert!(doc.pages.is_empty());
}

#[tokio::test]
async fn html_csv_json_and_markdown_are_detected_and_ingested() {
    let kb = kb();
    let html = b"<!DOCTYPE html><html><head><title>Portal</title><script>var x=1;</script></head>\
                 <body><h1>Docs</h1><p>Welcome to Nexura.</p></body></html>";
    let out = kb.ingest_bytes(WS, COL, "portal.html", html, &ctx()).await.unwrap();
    assert_eq!(out[0].document.mime_type, "text/html");
    assert!(out[0].document.text.contains("Welcome to Nexura"));
    assert!(!out[0].document.text.contains("var x"));

    let csv = b"sku,price\nA1,3\nB2,5";
    let out = kb.ingest_bytes(WS, COL, "prices.csv", csv, &ctx()).await.unwrap();
    assert_eq!(out[0].document.mime_type, "text/csv");
    assert_eq!(out[0].document.text, "sku, price\nA1, 3\nB2, 5");

    let json = br#"{"name":"nexura","tags":["a","b"]}"#;
    let out = kb.ingest_bytes(WS, COL, "meta.json", json, &ctx()).await.unwrap();
    assert_eq!(out[0].document.mime_type, "application/json");
    assert!(out[0].document.text.contains("\"name\": \"nexura\""));

    let md = b"# Guide\n\nSteps follow.";
    let out = kb.ingest_bytes(WS, COL, "guide.md", md, &ctx()).await.unwrap();
    assert_eq!(out[0].document.mime_type, "text/markdown");
    assert_eq!(out.len(), 1);
    assert_eq!(kb.list_documents(WS, COL).len(), 4);
}

#[tokio::test]
async fn zip_yields_one_document_per_supported_member() {
    let kb = kb();
    let zip_bytes = zip_of(
        &[("notes/a.md", b"# A\n\nalpha"), ("data/b.csv", b"x,y\n1,2"), ("image.png", &[0x89, b'P', b'N', b'G', 0, 1, 2, 255])],
        zip::CompressionMethod::Deflated,
    );
    let out = kb.ingest_bytes(WS, COL, "bundle.zip", &zip_bytes, &ctx()).await.unwrap();
    let titles: Vec<&str> = out.iter().map(|o| o.document.title.as_str()).collect();
    assert_eq!(titles, ["bundle.zip/notes/a.md", "bundle.zip/data/b.csv"]);
    assert_eq!(out[0].document.metadata["archive_member"], serde_json::json!("notes/a.md"));
}

#[tokio::test]
async fn traversal_member_rejects_the_archive_without_ingesting_anything() {
    let kb = kb();
    let zip_bytes = zip_of(
        &[("ok1.txt", b"one"), ("ok2.txt", b"two"), ("ok3.txt", b"three"), ("ok4.txt", b"four"), ("../../escape.txt", b"evil")],
        zip::CompressionMethod::Stored,
    );
    let err = kb.ingest_bytes(WS, COL, "evil.zip", &zip_bytes, &ctx()).await.unwrap_err();
    assert!(err.to_string().contains("UNSAFE_ARCHIVE_ENTRY"), "{err}");
    assert!(kb.list_documents(WS, COL).is_empty(), "no member may be ingested");
}

#[tokio::test]
async fn zip_bomb_ratio_is_rejected_and_nothing_is_ingested() {
    let kb = kb();
    let body = vec![b'a'; 2 * 1024 * 1024];
    let bomb = zip_of(&[("small.txt", b"ok"), ("zeros.txt", &body)], zip::CompressionMethod::Deflated);
    let err = kb.ingest_bytes(WS, COL, "bomb.zip", &bomb, &ctx()).await.unwrap_err();
    assert!(err.to_string().contains("DECOMPRESSION_BOMB"), "{err}");
    assert!(kb.list_documents(WS, COL).is_empty());
}

#[tokio::test]
async fn oversized_raw_input_is_rejected_before_parsing() {
    let kb = Arc::new(
        KnowledgeBase::new(Arc::new(InMemoryVectorStore::new()), Arc::new(FakeEmbeddings::new(64)), Arc::new(InMemoryFullTextIndex::new()))
            .with_parse_limits(ParseLimits { max_file_bytes: 1000, ..ParseLimits::default() }),
    );
    let err = kb.ingest_bytes(WS, COL, "large.txt", &[b'A'; 1500], &ctx()).await.unwrap_err();
    assert!(err.to_string().contains("OVERSIZED_DOCUMENT"), "{err}");
}

#[tokio::test]
async fn ingest_file_reads_from_disk_with_source_uri() {
    let kb = kb();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("notes.txt");
    std::fs::write(&path, "Disk based notes about herons.").unwrap();
    let out = kb.ingest_file(WS, COL, &path, &ctx()).await.unwrap();
    assert_eq!(out[0].document.title, "notes.txt");
    assert_eq!(out[0].document.source_uri.as_deref(), Some(path.to_string_lossy().as_ref()));
    assert_eq!(out[0].document.mime_type, "text/plain");

    let missing = dir.path().join("missing.txt");
    assert!(kb.ingest_file(WS, COL, &missing, &ctx()).await.is_err());
    assert!(kb.ingest_file(WS, COL, dir.path(), &ctx()).await.unwrap_err().to_string().contains("INVALID_PATH"));
}

#[tokio::test]
async fn ingest_file_checks_size_before_reading() {
    let kb = Arc::new(
        KnowledgeBase::new(Arc::new(InMemoryVectorStore::new()), Arc::new(FakeEmbeddings::new(64)), Arc::new(InMemoryFullTextIndex::new()))
            .with_parse_limits(ParseLimits { max_file_bytes: 10, ..ParseLimits::default() }),
    );
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("big.txt");
    std::fs::write(&path, vec![b'x'; 50]).unwrap();
    let err = kb.ingest_file(WS, COL, &path, &ctx()).await.unwrap_err();
    assert!(err.to_string().contains("OVERSIZED_DOCUMENT"), "{err}");
}

#[tokio::test]
async fn max_scan_limits_the_vector_ranker_to_the_newest_chunks() {
    let store: Arc<dyn VectorStore> = Arc::new(InMemoryVectorStore::new());
    let kb = Arc::new(KnowledgeBase::new(store, Arc::new(FakeEmbeddings::new(64)), Arc::new(InMemoryFullTextIndex::new())).with_max_scan(2));
    for i in 0..4 {
        kb.ingest_bytes(WS, COL, &format!("d{i}.txt"), format!("zebra{i} shared").as_bytes(), &ctx()).await.unwrap();
    }
    let mut req = SearchRequest::new(WS, COL, "shared");
    req.keyword_weight = 0.0;
    req.top_k = 10;
    let hits = kb.search(&req, &ctx()).await.unwrap();
    let titles: std::collections::BTreeSet<&str> = hits.iter().map(|h| h.title.as_str()).collect();
    assert!(!titles.is_empty());
    assert!(titles.is_subset(&["d2.txt", "d3.txt"].into_iter().collect()), "titles were {titles:?}");
}

#[tokio::test]
async fn max_scan_keeps_the_highest_chunk_indexes_of_a_boundary_document() {
    let store: Arc<dyn VectorStore> = Arc::new(InMemoryVectorStore::new());
    let kb = Arc::new(
        KnowledgeBase::new(store, Arc::new(FakeEmbeddings::new(64)), Arc::new(InMemoryFullTextIndex::new()))
            .with_chunker(Arc::new(FixedWindowChunker::new(10, 0).unwrap()))
            .with_max_scan(2),
    );
    // Four chunks in one document: only the newest two (indexes 2 and 3) may be scored.
    let text = "aaaaaaaaaa bbbbbbbbbb cccccccccc dddddddddd";
    let out = kb.ingest_bytes(WS, COL, "long.txt", text.as_bytes(), &ctx()).await.unwrap();
    assert!(out[0].document.chunk_count >= 4, "chunk_count {}", out[0].document.chunk_count);
    let mut req = SearchRequest::new(WS, COL, "aaaaaaaaaa bbbbbbbbbb cccccccccc dddddddddd");
    req.keyword_weight = 0.0;
    req.top_k = 10;
    let hits = kb.search(&req, &ctx()).await.unwrap();
    let n = out[0].document.chunk_count;
    assert!(hits.iter().all(|h| h.chunk_index + 2 >= n), "only the newest chunks may be scored: {:?}", hits.iter().map(|h| h.chunk_index).collect::<Vec<_>>());
}
