mod common;

use common::{message, Fixture};
use serde_json::Value;
use std::fs;

#[test]
fn summary_attributes_files_without_disclosing_paths_or_following_symlinks() {
    let fixture = Fixture::new();
    let store = fixture.data.path().join("private-repo");
    let backup = fixture.data.path().join("private-repo.bak-old");
    fs::create_dir(&store).unwrap();
    fs::create_dir(&backup).unwrap();
    fs::write(store.join("graph.kuzu"), [0; 64]).unwrap();
    fs::write(store.join("graph.kuzu.wal"), [0; 20]).unwrap();
    fs::write(store.join("embeddings_main.bin"), [0; 80]).unwrap();
    fs::write(store.join("graph.kuzu.pre-compact-old"), [0; 150]).unwrap();
    fs::write(store.join("graph.kuzu.discard-5"), [0; 50]).unwrap();
    fs::write(backup.join("graph.kuzu"), [0; 100]).unwrap();
    fs::write(store.join("repo.json"), b"sensitive-path").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(store.join("graph.kuzu"), store.join("copy")).unwrap();

    let output = std::process::Command::new(common::GCX)
        .args(["storage", "summary"])
        .env("GCX_STORE_PATH", fixture.data.path())
        .env("GCX_CACHE_PATH", fixture.home.path().join("cache"))
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", message(&output));
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    let components = &report["by_component"];
    assert_eq!(components["graph"]["apparent_bytes"], 64);
    assert_eq!(components["wal"]["apparent_bytes"], 20);
    assert_eq!(components["embeddings"]["apparent_bytes"], 80);
    assert_eq!(components["backups"]["apparent_bytes"], 300);
    assert_eq!(components["other"]["apparent_bytes"], 14);
    assert_eq!(report["total"]["apparent_bytes"], 478);
    #[cfg(unix)]
    assert!(report["total"]["allocated_bytes"].is_u64());
    let text = message(&output);
    assert!(!text.contains("private-repo"));
    assert!(!text.contains("sensitive-path"));
}

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    time::SystemTime,
};

#[derive(PartialEq, Eq)]
enum EntryKind {
    Dir,
    File(Vec<u8>),
    Symlink(PathBuf),
}

#[derive(PartialEq, Eq)]
struct EntrySnapshot {
    kind: EntryKind,
    modified: SystemTime,
    permissions: fs::Permissions,
}

fn snapshot_tree(root: &Path) -> BTreeMap<PathBuf, EntrySnapshot> {
    let mut entries = BTreeMap::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(path) = pending.pop() {
        let meta = fs::symlink_metadata(&path).unwrap();
        let rel = path.strip_prefix(root).unwrap().to_path_buf();
        let file_type = meta.file_type();
        let kind = if file_type.is_symlink() {
            EntryKind::Symlink(fs::read_link(&path).unwrap())
        } else if file_type.is_dir() {
            for child in fs::read_dir(&path).unwrap() {
                pending.push(child.unwrap().path());
            }
            EntryKind::Dir
        } else if file_type.is_file() {
            EntryKind::File(fs::read(&path).unwrap())
        } else {
            panic!("unexpected file type: {}", path.display());
        };
        entries.insert(
            rel,
            EntrySnapshot {
                kind,
                modified: meta.modified().unwrap(),
                permissions: meta.permissions(),
            },
        );
    }
    entries
}

#[test]
fn summary_leaves_initialized_store_and_cache_unchanged() {
    let fixture = Fixture::new();
    fixture.init();
    let cache = fixture.home.path().join("cache-with-models");
    fs::create_dir_all(cache.join("models")).unwrap();
    fs::write(cache.join("models/weights.bin"), b"sentinel-cache").unwrap();
    let data = fixture.data.path();
    let before_data = snapshot_tree(data);
    let before_cache = snapshot_tree(&cache);
    let output = std::process::Command::new(common::GCX)
        .args(["storage", "summary"])
        .current_dir(fixture.home.path())
        .env("GCX_STORE_PATH", data)
        .env("GCX_CACHE_PATH", &cache)
        .env("HOME", fixture.home.path())
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", message(&output));
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["by_component"]["models"]["apparent_bytes"], 14);
    assert!(!message(&output).contains("weights.bin"));
    assert!(before_data == snapshot_tree(data), "store mutated");
    assert!(before_cache == snapshot_tree(&cache), "cache mutated");
}
