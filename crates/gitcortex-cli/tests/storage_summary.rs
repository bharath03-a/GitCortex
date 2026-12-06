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
    fs::write(store.join("graph.kuzu.pre-compact-old"), [0; 200]).unwrap();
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
