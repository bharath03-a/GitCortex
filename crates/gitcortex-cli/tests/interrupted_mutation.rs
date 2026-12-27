mod common;

use std::path::PathBuf;

use common::{message, Fixture};
use gitcortex_core::{graph::GraphDiff, store::GraphStore};
use gitcortex_store::{branch::mutation_marker_path, kuzu::KuzuGraphStore};

#[test]
fn interrupted_mutation_refuses_cli_query_until_init_rebuilds() {
    let f = Fixture::new();
    std::fs::write(
        f.repo.path().join("sample.rs"),
        "pub fn greet() {}\npub fn caller() { greet(); }\n",
    )
    .unwrap();
    f.git(&["add", "sample.rs"]);
    f.git(&[
        "-c",
        "user.name=Test",
        "-c",
        "user.email=t@t",
        "commit",
        "-m",
        "add caller",
    ]);
    f.init();
    let query = ["query", "find-callers", "greet"];
    let before = f.run(&query);
    assert!(before.status.success(), "{}", message(&before));
    assert!(
        message(&before).contains("::caller "),
        "{}",
        message(&before)
    );

    // Reopen after the deletion half of an apply committed, with the marker
    // left behind as it would be if the writer died before inserting.
    std::env::set_var("GCX_STORE_PATH", f.data.path());
    let root = f.repo.path().canonicalize().unwrap();
    let mut store = KuzuGraphStore::open(&root).unwrap();
    let marker = mutation_marker_path(store.repo_id(), "main");
    store
        .apply_diff(
            "main",
            &GraphDiff {
                removed_files: vec![PathBuf::from("sample.rs")],
                ..GraphDiff::default()
            },
        )
        .unwrap();
    assert!(store.find_callers("main", "greet").unwrap().is_empty());
    std::fs::File::create(&marker).unwrap().sync_all().unwrap();
    drop(store);

    let refused = f.run(&query);
    assert!(!refused.status.success(), "{}", message(&refused));
    assert!(refused.stdout.is_empty(), "{}", message(&refused));
    assert!(
        message(&refused).contains("unavailable"),
        "{}",
        message(&refused)
    );
    assert!(
        message(&refused).contains("gcx init"),
        "{}",
        message(&refused)
    );

    let status = f.run(&["status"]);
    assert!(!status.status.success(), "{}", message(&status));
    assert!(
        message(&status).contains("unavailable"),
        "{}",
        message(&status)
    );
    assert!(
        message(&status).contains("gcx init"),
        "{}",
        message(&status)
    );

    f.init();
    assert!(!marker.exists());
    let recovered = f.run(&query);
    assert!(recovered.status.success(), "{}", message(&recovered));
    assert_eq!(recovered.stdout, before.stdout);
}
