//! `File` / `Directory` parity deltas: PDF, DOCX, ZIP, images, host file ids, `load_hidden`, depth.

use std::sync::Arc;

use indexmap::IndexMap;
use weftra_core::value::Table;
use weftra_core::{ComponentContext, ComponentError, ComponentRegistry, FlowValue};

use crate::*;

fn inputs(pairs: Vec<(&str, FlowValue)>) -> IndexMap<String, FlowValue> {
    pairs.into_iter().map(|(k, v)| (k.to_owned(), v)).collect()
}

async fn run(reg: &ComponentRegistry, ty: &str, output: &str, inp: IndexMap<String, FlowValue>) -> Result<FlowValue, ComponentError> {
    let ctx = ComponentContext::standalone(&format!("{ty}-1"), inp);
    reg.get(ty).unwrap().run_output(output, &ctx).await
}

fn table(v: &FlowValue) -> Table {
    let FlowValue::Table(t) = v else { panic!("table expected, got {v:?}") };
    t.clone()
}

fn fixture(name: &str) -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/ext_bc").join(name)
}

#[tokio::test]
async fn file_component_reads_pdf_docx_zip_and_images() {
    let dir = tempfile::tempdir().unwrap();
    for n in ["sample.pdf", "sample.docx", "sample.zip"] {
        std::fs::copy(fixture(n), dir.path().join(n)).unwrap();
    }
    std::fs::write(dir.path().join("pic.png"), b"\x89PNG\r\n\x1a\nxx").unwrap();
    let reg = builtin_registry(BuiltinOptions::default().with_file_root(dir.path()));
    let go = |n: &'static str, out: &'static str| {
        let reg = &reg;
        async move { run(reg, "File", out, inputs(vec![("path", FlowValue::List(vec![n.into()]))])).await }
    };
    let pdf = go("sample.pdf", "message").await.unwrap().to_text().unwrap();
    assert!(pdf.contains("Hello PDF text layer"), "{pdf}");
    let docx = go("sample.docx", "message").await.unwrap().to_text().unwrap();
    assert!(docx.contains("Hello DOCX world") && docx.contains("Second paragraph"), "{docx}");
    let t = table(&go("sample.zip", "dataframe").await.unwrap());
    assert_eq!(t.rows.len(), 2);
    assert_eq!(t.rows[0]["text"], "first member text");
    assert_eq!(t.rows[0]["archive_member"], "a.txt");
    let t = table(&go("pic.png", "dataframe").await.unwrap());
    assert_eq!(t.rows[0]["text"], "");
    assert!(t.rows[0]["file_path"].as_str().unwrap().ends_with("pic.png"));
    // a v2 file id resolves through the host file store
    let store = Arc::new(DirFileStore::new(dir.path().join("store")));
    let rec = store.save(Some("u1"), "note.txt", b"stored file text".to_vec(), None).await.unwrap();
    let reg = builtin_registry(BuiltinOptions::default().with_file_store(store.clone()));
    let ctx = ComponentContext::standalone("File-1", inputs(vec![("path", FlowValue::List(vec![rec.id.clone().into()]))])).with_user_id("u1");
    assert_eq!(reg.get("File").unwrap().run_output("message", &ctx).await.unwrap().to_text().unwrap(), "stored file text");
    // an unsupported extension is an error when nothing else loads
    std::fs::write(dir.path().join("x.bin"), b"zz").unwrap();
    let reg = builtin_registry(BuiltinOptions::default().with_file_root(dir.path()));
    assert!(run(&reg, "File", "message", inputs(vec![("path", FlowValue::List(vec!["x.bin".into()]))])).await.is_err());
}

#[tokio::test]
async fn directory_load_hidden_and_depth() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), "visible").unwrap();
    std::fs::write(dir.path().join(".h.txt"), "hidden").unwrap();
    std::fs::create_dir_all(dir.path().join("sub/deeper")).unwrap();
    std::fs::write(dir.path().join("sub/b.txt"), "level one").unwrap();
    std::fs::write(dir.path().join("sub/deeper/c.txt"), "level two").unwrap();
    let reg = builtin_registry(BuiltinOptions::default().with_file_root(dir.path()));
    let list = |extra: Vec<(&'static str, FlowValue)>| {
        let reg = &reg;
        async move {
            let mut inp: Vec<(&str, FlowValue)> = vec![("path", ".".into())];
            inp.extend(extra);
            let t = table(&run(reg, "Directory", "dataframe", inputs(inp)).await.unwrap());
            let mut v: Vec<String> = t.rows.iter().map(|r| r["text"].as_str().unwrap().to_owned()).collect();
            v.sort();
            v
        }
    };
    assert_eq!(list(vec![]).await, ["level one", "level two", "visible"]);
    assert_eq!(list(vec![("load_hidden", FlowValue::Bool(true))]).await, ["hidden", "level one", "level two", "visible"]);
    assert_eq!(list(vec![("depth", FlowValue::Number(1.into()))]).await, ["visible"]);
    assert_eq!(list(vec![("recursive", FlowValue::Bool(false))]).await, ["visible"]);
    assert!(list(vec![("types", FlowValue::List(vec!["md".into()]))]).await.is_empty());
}
