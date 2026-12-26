//! Stores built by an older extractor (`INDEX_DERIVATION_VERSION`).
use std::collections::HashMap;
use std::sync::{atomic::AtomicU64, Arc, Mutex};

use gitcortex_core::store::GraphStore;
use gitcortex_indexer::INDEX_DERIVATION_VERSION;
use gitcortex_store::{branch, kuzu::KuzuGraphStore};
use serde_json::json;

use super::readiness::{inspect, inspect_commit, IndexReadiness};
use super::test_support::{commit_file, lock_stores, run_async, TempRepo};
use super::tree_jobs::apply_tree_index;
use super::watcher::{reconcile_disk, sync_commit};

const OUTDATED: &str = "index_derivation_outdated";

fn forget(store: &KuzuGraphStore, key: &str) {
    let _ = std::fs::remove_file(branch::derivation_version_path(store.repo_id(), key));
}

fn version(store: &KuzuGraphStore, key: &str) -> Option<u32> {
    store.index_derivation_version(key).expect("version")
}

fn assert_outdated(state: &IndexReadiness) {
    assert_eq!(state.state, "degraded", "{state:?}");
    assert_eq!(state.reason, Some(OUTDATED), "{state:?}");
    assert!(state.next_action.contains("gcx init"), "{state:?}");
    assert!(!state.working_tree_verified);
}

fn indexed_repo() -> (TempRepo, KuzuGraphStore, String) {
    let repo = TempRepo::init();
    let sha = commit_file(repo.path(), "a.rs", "pub fn original() {}\n", "first");
    let mut store = KuzuGraphStore::open(repo.path()).expect("store");
    apply_tree_index(repo.path(), &mut store, "main", &sha).expect("index");
    (repo, store, sha)
}

#[test]
fn full_index_records_current_version_and_is_ready() {
    let _stores = lock_stores();
    let (repo, store, _) = indexed_repo();
    assert_eq!(version(&store, "main"), Some(INDEX_DERIVATION_VERSION));
    let state = inspect(repo.path(), &store, "main");
    assert_eq!(state.state, "ready");
    assert_eq!(state.reason, None);
}

#[test]
fn missing_or_older_version_is_degraded() {
    let _stores = lock_stores();
    let (repo, mut store, _) = indexed_repo();
    forget(&store, "main");
    assert_outdated(&inspect(repo.path(), &store, "main"));
    store
        .set_index_derivation_version("main", INDEX_DERIVATION_VERSION - 1)
        .expect("older");
    assert_outdated(&inspect(repo.path(), &store, "main"));
}

#[test]
fn never_indexed_branch_is_missing_not_outdated() {
    let _stores = lock_stores();
    let repo = TempRepo::init();
    commit_file(repo.path(), "a.rs", "pub fn original() {}\n", "first");
    let store = KuzuGraphStore::open(repo.path()).expect("store");
    let state = inspect(repo.path(), &store, "main");
    assert_eq!(state.state, "missing");
    assert_eq!(state.reason, None);
}

#[test]
fn stale_takes_precedence_over_outdated() {
    let _stores = lock_stores();
    let (repo, store, sha) = indexed_repo();
    forget(&store, "main");
    let next = commit_file(repo.path(), "a.rs", "pub fn updated() {}\n", "second");
    let state = inspect(repo.path(), &store, "main");
    assert_eq!(state.state, "stale", "{state:?}");
    assert_eq!(state.reason, None);
    assert_eq!(inspect_commit(&store, "main", &next).state, "stale");
    assert_eq!(inspect_commit(&store, "main", &sha).state, "degraded");
}

#[test]
fn commit_readiness_reports_outdated() {
    let _stores = lock_stores();
    let (_repo, store, sha) = indexed_repo();
    forget(&store, "main");
    let state = inspect_commit(&store, "main", &sha);
    assert_eq!(state.state, "degraded");
    assert_eq!(state.reason, Some(OUTDATED));
}

#[test]
fn tree_index_of_outdated_key_rebuilds_and_records_version() {
    let _stores = lock_stores();
    let (repo, mut store, _) = indexed_repo();
    forget(&store, "main");
    let next = commit_file(repo.path(), "b.rs", "pub fn added() {}\n", "second");
    apply_tree_index(repo.path(), &mut store, "main", &next).expect("index");
    assert_eq!(version(&store, "main"), Some(INDEX_DERIVATION_VERSION));
    assert_eq!(inspect(repo.path(), &store, "main").state, "ready");
}

#[test]
fn incremental_commit_sync_keeps_outdated_version() {
    let _stores = lock_stores();
    let (repo, store, _) = indexed_repo();
    forget(&store, "main");
    let head = commit_file(repo.path(), "b.rs", "pub fn added() {}\n", "second");
    let store = Arc::new(Mutex::new(store));
    sync_commit(
        repo.path(),
        &store,
        "main",
        &head,
        true,
        &mut HashMap::new(),
    )
    .expect("sync");
    let store = store.lock().expect("lock");
    assert_eq!(version(&store, "main"), None);
    store
        .last_indexed_sha("main")
        .expect("sha")
        .expect("indexed");
}

#[test]
fn reconcile_records_version_for_fresh_and_outdated_keys() {
    let _stores = lock_stores();
    let repo = TempRepo::init();
    let head = commit_file(repo.path(), "a.rs", "pub fn original() {}\n", "first");
    let store = Arc::new(Mutex::new(
        KuzuGraphStore::open(repo.path()).expect("store"),
    ));
    let reconcile = || {
        reconcile_disk(
            repo.path(),
            &store,
            "main",
            &head,
            &AtomicU64::new(0),
            &mut HashMap::new(),
        )
        .expect("reconcile")
    };
    reconcile();
    assert_eq!(
        version(&store.lock().expect("lock"), "main"),
        Some(INDEX_DERIVATION_VERSION)
    );
    forget(&store.lock().expect("lock"), "main");
    reconcile();
    let store = store.lock().expect("lock");
    assert_eq!(version(&store, "main"), Some(INDEX_DERIVATION_VERSION));
    assert_eq!(inspect(repo.path(), &*store, "main").state, "ready");
}

#[test]
fn failed_reconcile_does_not_record_version() {
    let _stores = lock_stores();
    let repo = TempRepo::init();
    commit_file(repo.path(), "a.rs", "pub fn original() {}\n", "first");
    let store = Arc::new(Mutex::new(
        KuzuGraphStore::open(repo.path()).expect("store"),
    ));
    let wrong_head = "0".repeat(40);
    let result = reconcile_disk(
        repo.path(),
        &store,
        "main",
        &wrong_head,
        &AtomicU64::new(0),
        &mut HashMap::new(),
    );
    assert!(
        result.is_err(),
        "a reconcile against another head must fail"
    );
    assert_eq!(version(&store.lock().expect("lock"), "main"), None);
}

fn call(
    client: &rmcp::service::RunningService<rmcp::RoleClient, ()>,
    action: &'static str,
) -> impl std::future::Future<Output = serde_json::Value> {
    let request = rmcp::model::CallToolRequestParams::new("gcx").with_arguments(
        json!({"action": action, "params": {"name": "present"}})
            .as_object()
            .cloned()
            .unwrap_or_default(),
    );
    let peer = client.peer().clone();
    async move {
        peer.call_tool(request)
            .await
            .expect("call")
            .structured_content
            .expect("structured")
    }
}

#[test]
fn outdated_answers_with_incomplete_evidence_and_full_block() {
    use crate::mcp::tools::GitCortexServer;
    use rmcp::ServiceExt;
    run_async(|repo| async move {
        let head = commit_file(repo.path(), "src/lib.rs", "pub fn present() {}\n", "init");
        let server = GitCortexServer::new_with_mode(repo.path(), true).expect("server");
        {
            let ctx = server.store_context();
            let mut store = ctx.store.lock().expect("store");
            apply_tree_index(repo.path(), &mut *store, "main", &head).expect("index");
            forget(&store, "main");
        }
        let (server_io, client_io) = tokio::io::duplex(256 * 1024);
        let handler = server.clone_with_mode(true);
        tokio::spawn(async move {
            let running = handler.serve(server_io).await.expect("serve");
            running.waiting().await.ok();
        });
        let client = ().serve(client_io).await.expect("client");
        for _ in 0..2 {
            let data = call(&client, "lookup_symbol").await;
            assert_ne!(data["status"], "index_not_ready", "{data}");
            assert_eq!(data["evidence_complete"], false, "{data}");
            assert!(
                data["warning"]
                    .as_str()
                    .is_some_and(|w| w.contains("gcx init")),
                "{data}"
            );
            assert!(
                !data["items"].as_array().expect("items").is_empty(),
                "{data}"
            );
            assert_eq!(data["index"]["state"], "degraded", "{data}");
            assert_eq!(data["index"]["reason"], OUTDATED, "{data}");
            assert!(data["index"].get("unchanged").is_none(), "{data}");
        }
        let unused = call(&client, "find_unused_symbols").await;
        assert_eq!(unused["status"], "index_not_ready", "{unused}");
    });
}
