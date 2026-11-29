//! Multi-user file isolation: with a host `FileStore`, every component that takes a user path resolves it through the
//! store alone. The shared `file_root` holds every user's files, so there is no fallback to it.

use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use indexmap::IndexMap;
use weftra_core::value::LfMessage;
use weftra_core::{ComponentContext, ComponentError, FlowValue};
use parking_lot::Mutex;

use crate::*;

/// `(user, name, bytes)` of a saved file.
type SavedFile = (Option<String>, String, Vec<u8>);

/// A store over one shared directory that only resolves keys registered for the asking user.
struct OwnFilesStore {
    root: PathBuf,
    /// `(user, key)` -> path below `root`.
    owned: Vec<(String, String, PathBuf)>,
    saved: Mutex<Vec<SavedFile>>,
}

#[async_trait]
impl FileStore for OwnFilesStore {
    async fn resolve(&self, user: Option<&str>, id_or_path: &str) -> Result<PathBuf, ComponentError> {
        self.owned
            .iter()
            .find(|(u, k, _)| Some(u.as_str()) == user && k == id_or_path)
            .map(|(_, _, p)| p.clone())
            .ok_or_else(|| ComponentError::build(format!("file '{id_or_path}' was not found")))
    }
    async fn save(&self, user: Option<&str>, name: &str, bytes: Vec<u8>, _mime: Option<&str>) -> Result<FileRecord, ComponentError> {
        let size = bytes.len() as u64;
        self.saved.lock().push((user.map(str::to_owned), name.to_owned(), bytes));
        Ok(FileRecord { id: "saved-id".into(), name: name.to_owned(), path: self.root.join("saved").join(name), size, mime: None })
    }
}

struct World {
    _dir: tempfile::TempDir,
    store: Arc<OwnFilesStore>,
    reg: weftra_core::ComponentRegistry,
}

/// Users `a` and `b` each own a text file, a csv, a json and a video in the shared root; the root is also the
/// `file_root` of the options, as on a real host.
fn world() -> World {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    let mut owned = Vec::new();
    for (user, flow) in [("a", "flow-a"), ("b", "flow-b")] {
        std::fs::create_dir_all(root.join("v2").join(user)).unwrap();
        std::fs::create_dir_all(root.join(flow)).unwrap();
        for (name, body) in [("note.txt", format!("secret of {user}")), ("t.csv", format!("c\n{user}")), ("t.json", format!("{{\"owner\": \"{user}\"}}")), ("clip.mp4", "xx".to_owned())] {
            let p = root.join("v2").join(user).join(name);
            std::fs::write(&p, &body).unwrap();
            owned.push((user.to_owned(), format!("v2/{user}/{name}"), p.clone()));
            let q = root.join(flow).join(name);
            std::fs::write(&q, &body).unwrap();
            owned.push((user.to_owned(), format!("{flow}/{name}"), q));
        }
        owned.push((user.to_owned(), format!("dir-{user}"), root.join(flow)));
    }
    let store = Arc::new(OwnFilesStore { root: root.clone(), owned, saved: Mutex::new(vec![]) });
    let reg = builtin_registry(BuiltinOptions::default().with_file_root(&root).with_file_store(store.clone()));
    World { _dir: dir, store, reg }
}

async fn run(w: &World, user: &str, ty: &str, output: &str, pairs: Vec<(&str, FlowValue)>) -> Result<FlowValue, ComponentError> {
    let inp: IndexMap<String, FlowValue> = pairs.into_iter().map(|(k, v)| (k.to_owned(), v)).collect();
    let ctx = ComponentContext::standalone(&format!("{ty}-1"), inp).with_user_id(user);
    w.reg.get(ty).unwrap().run_output(output, &ctx).await
}

fn list(items: &[&str]) -> FlowValue {
    FlowValue::List(items.iter().map(|s| (*s).into()).collect())
}

#[tokio::test]
async fn file_component_reads_only_the_callers_files() {
    let w = world();
    let ok = run(&w, "a", "File", "message", vec![("path", list(&["v2/a/note.txt"]))]).await.unwrap().to_text().unwrap();
    assert_eq!(ok, "secret of a");
    let ok = run(&w, "a", "File", "message", vec![("path", list(&["flow-a/note.txt"]))]).await.unwrap().to_text().unwrap();
    assert_eq!(ok, "secret of a");
    for other in ["v2/b/note.txt", "flow-b/note.txt", "../flow-b/note.txt"] {
        let e = run(&w, "a", "File", "message", vec![("path", list(&[other]))]).await.err().unwrap_or_else(|| panic!("{other} must be refused"));
        assert!(!e.to_string().contains("secret of b"), "{e}");
    }
    // an absolute path of the shared root is no way around the store either
    let abs = w.store.root.join("flow-b/note.txt").to_string_lossy().into_owned();
    assert!(run(&w, "a", "File", "message", vec![("path", list(&[&abs]))]).await.is_err());
    // no user at all: nothing resolves
    let ctx = ComponentContext::standalone("File-1", [("path".to_owned(), list(&["v2/a/note.txt"]))].into_iter().collect());
    assert!(w.reg.get("File").unwrap().run_output("message", &ctx).await.is_err());
}

#[tokio::test]
async fn directory_lists_only_the_callers_directories() {
    let w = world();
    let ok = run(&w, "a", "Directory", "dataframe", vec![("path", "dir-a".into()), ("types", list(&["txt"]))]).await.unwrap();
    let FlowValue::Table(t) = ok else { panic!("table expected") };
    assert_eq!(t.rows.len(), 1);
    assert_eq!(t.rows[0]["text"], "secret of a");
    assert!(run(&w, "a", "Directory", "dataframe", vec![("path", "dir-b".into())]).await.is_err());
    // the shared root itself is not reachable
    assert!(run(&w, "a", "Directory", "dataframe", vec![("path", ".".into())]).await.is_err());
}

#[tokio::test]
async fn file_content_retriever_csv_json_and_video_refuse_other_users_files() {
    let w = world();
    let t = run(&w, "a", "FileContentRetriever", "content", vec![("file_path", "v2/a/note.txt".into())]).await.unwrap().to_text().unwrap();
    assert_eq!(t, "secret of a");
    for other in ["v2/b/note.txt", "flow-b/note.txt"] {
        assert!(run(&w, "a", "FileContentRetriever", "content", vec![("file_path", other.into())]).await.is_err(), "{other}");
    }
    let ok = run(&w, "a", "CSVtoData", "data_list", vec![("csv_path", "v2/a/t.csv".into())]).await.unwrap();
    assert!(format!("{ok:?}").contains('a'));
    assert!(run(&w, "a", "CSVtoData", "data_list", vec![("csv_path", "v2/b/t.csv".into())]).await.is_err());
    assert!(run(&w, "a", "CSVtoData", "data_list", vec![("csv_path", "flow-b/t.csv".into())]).await.is_err());
    let ok = run(&w, "a", "JSONtoData", "data_list", vec![("json_path", "flow-a/t.json".into())]).await.unwrap();
    assert!(format!("{ok:?}").contains("owner"));
    assert!(run(&w, "a", "JSONtoData", "data_list", vec![("json_path", "v2/b/t.json".into())]).await.is_err());
    assert!(run(&w, "a", "VideoFile", "dataframe", vec![("file_path", "v2/a/clip.mp4".into())]).await.is_ok());
    assert!(run(&w, "a", "VideoFile", "dataframe", vec![("file_path", "v2/b/clip.mp4".into())]).await.is_err());
    assert!(run(&w, "a", "VideoFile", "dataframe", vec![("file_path", "flow-b/clip.mp4".into())]).await.is_err());
}

#[tokio::test]
async fn save_to_file_writes_through_the_store_and_nowhere_else() {
    let w = world();
    let m = run(&w, "a", "SaveToFile", "message", vec![("input", FlowValue::Message(LfMessage::new("hello"))), ("file_name", "out".into()), ("local_format", "txt".into())]).await.unwrap().to_text().unwrap();
    assert!(m.contains("out.txt"), "{m}");
    let saved = w.store.saved.lock().clone();
    assert_eq!(saved.len(), 1);
    assert_eq!((saved[0].0.as_deref(), saved[0].1.as_str(), saved[0].2.as_slice()), (Some("a"), "out.txt", b"hello".as_slice()));
    // nothing landed in the shared root
    assert!(!w.store.root.join("out.txt").exists());
    // a file name cannot reach into another user's folder
    assert!(run(&w, "a", "SaveToFile", "message", vec![("input", FlowValue::Message(LfMessage::new("x"))), ("file_name", "../flow-b/note".into()), ("local_format", "txt".into())]).await.is_err());
}

#[tokio::test]
async fn server_paths_and_workspace_tools_are_closed_on_a_store_host() {
    let w = world();
    // File System tools work on the shared root: refused
    #[cfg(feature = "integrations")]
    assert!(run(&w, "a", "FileSystemTool", "tool", vec![]).await.is_err());
    // a service-account / SQLite path below the shared root is refused
    let opts = BuiltinOptions::default().with_file_root(&w.store.root).with_file_store(w.store.clone());
    assert!(opts.resolve_server_path("flow-b/note.txt").is_err());
    assert!(opts.resolve_user_dir_for_write("flow-b").is_err());
    // without a store the plain file_root behaviour stays
    let plain = BuiltinOptions::default().with_file_root(&w.store.root);
    assert!(plain.resolve_server_path("flow-b/note.txt").is_ok());
    assert!(plain.resolve_user_path(Some("a"), "flow-b/note.txt").await.is_ok());
    assert!(plain.resolve_user_path(Some("a"), "../x").await.is_err());
}
