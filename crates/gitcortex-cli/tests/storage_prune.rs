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
fn graph_that_may_have_lost_rows_is_refused_until_cleaned() {
    let fixture = Fixture::new();
    let store = index_past_a_backup(&fixture, None);
    // Left by gcx 0.8.x when a restore stopped before moving the WAL back.
    let wal = store.join("graph.kuzu.pre-compact-5.wal");
    fs::write(&wal, b"rows the graph may be missing").unwrap();
    let graph = fs::read(store.join("graph.kuzu")).unwrap();

    for refused in [
        &["query", "lookup-symbol", "brandnew"][..],
        &["status"],
        &["hook"],
        &["init", "--editor", "none"],
    ] {
        let output = fixture.run(refused);
        let text = message(&output);
        assert!(!output.status.success(), "{refused:?}: {text}");
        assert!(
            text.contains("gcx clean && gcx init"),
            "{refused:?}: {text}"
        );
    }
    assert!(wal.exists());
    assert!(fs::read(store.join("graph.kuzu")).unwrap() == graph);

    let cleaned = fixture.run(&["clean"]);
    assert!(cleaned.status.success(), "{}", message(&cleaned));
    fixture.init();
    let found = fixture.run(&["query", "lookup-symbol", "brandnew"]);
    assert!(message(&found).contains("new.rs"), "{}", message(&found));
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

#[test]
fn stores_open_and_clean_without_a_lifecycle_lock() {
    let f = Fixture::new();
    fs::write(f.data.path().join(".lifecycle"), "").unwrap();
    f.init();
    let store = store_dir(&f);
    for args in [&["status"][..], &["clean"]] {
        let output = f.run(args);
        assert!(output.status.success(), "{}", message(&output));
    }
    assert!(!store.join("graph.kuzu").exists());
}

#[test]
fn prune_finishes_an_interrupted_prune() {
    let f = Fixture::new();
    let left = f.data.path().join(".lifecycle/trash/00000000000000aa-1");
    fs::create_dir_all(&left).unwrap();
    fs::write(left.join("graph.kuzu"), vec![0u8; 2048]).unwrap();

    let preview = f.run(&["storage", "prune"]);
    assert!(message(&preview).contains("2.0 KiB left by an interrupted removal"));
    assert!(left.exists());
    let applied = f.run(&["storage", "prune", "--apply"]);
    assert!(
        message(&applied).contains("Deleted 2.0 KiB"),
        "{}",
        message(&applied)
    );
    assert!(!left.exists());
}
