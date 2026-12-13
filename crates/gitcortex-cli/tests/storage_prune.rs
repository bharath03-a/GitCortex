mod common;

use common::{message, Fixture};
use std::{fs, path::PathBuf};

fn store_dir(fixture: &Fixture) -> PathBuf {
    fs::read_dir(fixture.data.path())
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p.join("graph.kuzu").is_file())
        .expect("initialized store")
}

/// Index a second commit that deletes `old.rs` and adds `brandnew`, after
/// copying the first commit's graph aside as `backup`.
fn index_past_a_backup(fixture: &Fixture, backup: Option<&str>) -> PathBuf {
    let repo = fixture.repo.path();
    let commit = |message: &str| {
        fixture.git(&["add", "-A"]);
        fixture.git(&[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=t@t",
            "commit",
            "-m",
            message,
        ]);
    };
    fs::write(repo.join("old.rs"), "pub fn retired() {}\n").unwrap();
    commit("first");
    fixture.init();
    let store = store_dir(fixture);
    if let Some(name) = backup {
        fs::copy(store.join("graph.kuzu"), store.join(name)).unwrap();
    }
    fs::remove_file(repo.join("old.rs")).unwrap();
    fs::write(repo.join("new.rs"), "pub fn brandnew() {}\n").unwrap();
    commit("second");
    fixture.init();
    store
}

fn lose_live_graph(store: &std::path::Path) {
    fs::remove_file(store.join("graph.kuzu")).unwrap();
    let _ = fs::remove_file(store.join("graph.kuzu.wal"));
}

fn assert_not_ready_until_rebuilt_by(fixture: &Fixture, repair: &[&str]) {
    let status = fixture.run(&["status"]);
    assert!(!status.status.success(), "{}", message(&status));

    let output = fixture.run(repair);
    assert!(output.status.success(), "{}", message(&output));
    let status = fixture.run(&["status"]);
    assert!(status.status.success(), "{}", message(&status));
    let found = fixture.run(&["query", "lookup-symbol", "brandnew"]);
    assert!(message(&found).contains("new.rs"), "{}", message(&found));
    let gone = fixture.run(&["query", "lookup-symbol", "retired"]);
    assert!(!message(&gone).contains("old.rs"), "{}", message(&gone));
}

#[test]
fn restored_stale_backup_is_not_ready_until_rebuilt() {
    for repair in [&["hook"][..], &["init", "--editor", "none"]] {
        let fixture = Fixture::new();
        let store = index_past_a_backup(&fixture, Some("graph.kuzu.pre-compact-5"));
        lose_live_graph(&store);
        assert_not_ready_until_rebuilt_by(&fixture, repair);
    }
}

#[test]
fn lost_graph_without_a_backup_is_not_ready() {
    let fixture = Fixture::new();
    let store = index_past_a_backup(&fixture, None);
    lose_live_graph(&store);
    assert_not_ready_until_rebuilt_by(&fixture, &["hook"]);
}

#[test]
fn prune_keeps_the_only_usable_graph_copy() {
    let fixture = Fixture::new();
    fixture.init();
    let store = store_dir(&fixture);
    let live = store.join("graph.kuzu");
    let backup = store.join("graph.kuzu.pre-compact-123456");
    fs::rename(&live, &backup).unwrap();
    fs::write(&live, b"invalid replacement").unwrap();
    let saved = fs::read(&backup).unwrap();

    let preview = message(&fixture.run(&["storage", "prune", "--backups"]));
    assert!(preview.contains("same rows"), "{preview}");
    assert!(preview.contains("Index pages are not checked"), "{preview}");
    assert!(!preview.contains("verifies"), "{preview}");

    let output = fixture.run(&["storage", "prune", "--backups", "--apply"]);
    let text = message(&output);
    assert!(output.status.success(), "{text}");
    assert!(text.contains("the live graph cannot be read"), "{text}");
    assert!(text.contains("delete them by hand"), "{text}");
    assert_eq!(fs::read(&backup).unwrap(), saved);

    fs::copy(&backup, &live).unwrap();
    let output = fixture.run(&["storage", "prune", "--backups", "--apply"]);
    assert!(output.status.success(), "{}", message(&output));
    assert!(!backup.exists(), "{}", message(&output));
}
