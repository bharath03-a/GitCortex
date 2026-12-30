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

fn commit_sources(f: &Fixture, extra: &str) {
    for file in 0..120 {
        let functions: String = (0..20)
            .map(|n| format!("pub fn f{file}_{n}{extra}() {{ hub(); }}\n"))
            .collect();
        std::fs::write(f.repo.path().join(format!("m{file}.rs")), functions).unwrap();
    }
    f.git(&["add", "."]);
    let user = ["-c", "user.name=Test", "-c", "user.email=t@t"];
    f.git(&[&user[..], &["commit", "-m", "sources"]].concat());
}

fn marker_in(dir: &std::path::Path) -> Option<PathBuf> {
    std::fs::read_dir(dir).ok()?.flatten().find_map(|entry| {
        let marker = entry.path().join("main.mutating");
        marker.exists().then_some(marker)
    })
}

#[test]
fn the_next_hook_repairs_a_killed_rebuild() {
    let mut f = Fixture::new();
    std::fs::write(f.repo.path().join("sample.rs"), "pub fn hub() {}\n").unwrap();
    commit_sources(&f, "_old");
    f.init();
    commit_sources(&f, "_new");

    let mut hook = std::process::Command::new(common::GCX)
        .arg("hook")
        .current_dir(f.repo.path())
        .env("GCX_STORE_PATH", f.data.path())
        .env("HOME", f.home.path())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    while marker_in(f.data.path()).is_none() {
        assert!(hook.try_wait().unwrap().is_none(), "hook ended too early");
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    std::thread::sleep(std::time::Duration::from_millis(20));
    hook.kill().unwrap();
    hook.wait().unwrap();
    assert!(marker_in(f.data.path()).is_some(), "killed after the write");
    let query = ["query", "find-callers", "hub", "--include-inferred"];
    assert!(!f.run(&query).status.success());

    let repair = f.run(&["hook"]);
    assert!(repair.status.success(), "{}", message(&repair));
    assert!(marker_in(f.data.path()).is_none());
    let repaired = f.run(&query);
    assert!(repaired.status.success(), "{}", message(&repaired));
    let status = f.run(&["status"]);
    assert!(status.status.success(), "{}", message(&status));

    f.data = tempfile::tempdir().unwrap();
    f.init();
    let fresh = f.run(&query);
    assert!(message(&fresh).contains("_new"), "{}", message(&fresh));
    assert_eq!(message(&repaired), message(&fresh));
}

#[test]
fn a_repair_that_never_finishes_is_given_up_until_init() {
    let f = Fixture::new();
    f.init();
    let store = std::fs::read_dir(f.data.path())
        .unwrap()
        .flatten()
        .find(|entry| entry.path().join("graph.kuzu").exists())
        .unwrap();
    // Three repairs were started and none finished.
    let marker = store.path().join("main.mutating");
    std::fs::write(&marker, "rrr").unwrap();
    let refused = f.run(&["hook"]);
    assert!(!refused.status.success(), "{}", message(&refused));
    assert!(
        message(&refused).contains("gcx init"),
        "{}",
        message(&refused)
    );
    assert_eq!(std::fs::read(&marker).unwrap(), b"rrr");
    f.init();
    assert!(!marker.exists());

    std::fs::write(&marker, "rr").unwrap();
    let repaired = f.run(&["hook"]);
    assert!(repaired.status.success(), "{}", message(&repaired));
    assert!(!marker.exists());
}
