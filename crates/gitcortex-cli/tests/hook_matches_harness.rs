//! `index_hook_path` in the trust harness re-implements `gcx hook`; this test
//! keeps the copy honest by running both on identical repositories.
#[path = "../../gitcortex-mcp/tests/support/mod.rs"]
mod support;

use gitcortex_core::store::GraphStore;
use gitcortex_mcp::mcp::{
    readiness,
    tools::{GitCortexServer, WatcherContext},
};
use gitcortex_store::kuzu::KuzuGraphStore;
use std::{path::Path, process::Command, sync::atomic::Ordering, time::Duration};
use support::*;

const GCX: &str = env!("CARGO_BIN_EXE_gcx");

fn run_gcx_hook(repo: &TestRepo) {
    let out = Command::new(GCX)
        .arg("hook")
        .current_dir(repo.root())
        .env(
            "GCX_STORE_PATH",
            std::env::var_os("GCX_STORE_PATH").expect("GCX_STORE_PATH"),
        )
        .output()
        .expect("spawn gcx hook");
    assert!(
        out.status.success(),
        "gcx hook failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn assert_same_state(hooked: &TestRepo, harnessed: &TestRepo, harness_store: &KuzuGraphStore) {
    // The hook child has exited, so its process-exclusive store lock is free.
    let hook_store = KuzuGraphStore::open(hooked.root()).unwrap();
    let delta = fingerprint(&hook_store, "main").diff(&fingerprint(harness_store, "main"));
    assert!(delta.is_none(), "hook vs harness: {}", delta.unwrap());
    assert_eq!(
        hook_store.last_indexed_sha("main").unwrap(),
        Some(hooked.git(&["rev-parse", "HEAD"]))
    );
    assert_eq!(
        harness_store.last_indexed_sha("main").unwrap(),
        Some(harnessed.git(&["rev-parse", "HEAD"]))
    );
    assert_eq!(
        hook_store.working_tree_dirty("main").unwrap(),
        harness_store.working_tree_dirty("main").unwrap(),
    );
    assert!(!hook_store.working_tree_dirty("main").unwrap());
}

#[test]
fn gcx_hook_equals_harness_hook_path() {
    let hooked = TestRepo::new();
    hooked.write("a.rs", "pub fn target() -> u32 { 1 }\n");
    hooked.write("caller.rs", "pub fn caller() { crate::a::target(); }\n");
    hooked.commit("initial");
    let harnessed = hooked.snapshot_copy();
    let mut harness_store = KuzuGraphStore::open(harnessed.root()).unwrap();

    type Step = (&'static str, &'static dyn Fn(&TestRepo));
    let steps: [Step; 4] = [
        ("initial", &|_| {}),
        ("modify and add", &|r| {
            r.write("a.rs", "pub fn target() -> u32 { 2 }\n");
            r.write("new.rs", "pub fn added() { crate::a::target(); }\n");
        }),
        ("delete", &|r| r.remove("caller.rs")),
        ("empty commit", &|_| {}),
    ];
    for (name, mutate) in steps {
        if name != "initial" {
            for repo in [&hooked, &harnessed] {
                mutate(repo);
                repo.commit(name);
            }
        }
        run_gcx_hook(&hooked);
        index_hook_path(&harnessed, &mut harness_store, "main");
        assert_same_state(&hooked, &harnessed, &harness_store);
    }
}

async fn wait_for_watcher(ctx: &WatcherContext, min_revision: u64) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while ctx.graph_revision.load(Ordering::Acquire) < min_revision
            || ctx.unhealthy.load(Ordering::Acquire)
            || ctx.pending.load(Ordering::Acquire)
        {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("MCP watcher settled");
}

async fn settle_watcher(repo: &TestRepo) -> bool {
    let server = GitCortexServer::new(repo.root()).unwrap();
    let ctx = server.store_context();
    let watcher = server.store_context().spawn(repo.root().to_owned());
    wait_for_watcher(&ctx, 0).await;
    watcher.abort();
    let _ = watcher.await;
    let store = ctx.store.lock().unwrap();
    store.working_tree_dirty("main").unwrap()
}

async fn watch_edit(repo: &TestRepo, edit: impl FnOnce()) -> WatcherContext {
    run_gcx_hook(repo);
    let server = GitCortexServer::new(repo.root()).unwrap();
    let ctx = server.store_context();
    let watcher = server.store_context().spawn(repo.root().to_owned());
    wait_for_watcher(&ctx, 0).await;
    let revision = ctx.graph_revision.load(Ordering::Acquire);
    edit();
    wait_for_watcher(&ctx, revision + 1).await;
    watcher.abort();
    let _ = watcher.await;
    ctx
}

fn assert_overlay_ready(repo: &TestRepo, ctx: &WatcherContext) -> readiness::OverlayCheckpoint {
    let head = repo.git(&["rev-parse", "HEAD"]);
    let store = ctx.store.lock().unwrap();
    let state = readiness::inspect(repo.root(), &*store, "main");
    assert_eq!(state.state, "ready", "{state:?}");
    assert!(state.working_tree_verified);
    assert!(store.working_tree_dirty("main").unwrap());
    readiness::verify_overlay_checkpoint(
        repo.root(),
        "main",
        &head,
        &readiness::changed_sources(repo.root()).unwrap(),
    )
    .expect("MCP persisted a verified overlay checkpoint")
}

fn assert_file_indexed(ctx: &WatcherContext, path: &str, expected: bool) {
    let store = ctx.store.lock().unwrap();
    let nodes = store.list_definitions("main", Path::new(path)).unwrap();
    assert_eq!(!nodes.is_empty(), expected, "{path}: {nodes:?}");
}

#[tokio::test]
async fn watcher_certifies_code_edit_with_live_untracked_markdown() {
    let repo = TestRepo::new();
    repo.write("a.rs", "pub fn original() {}\n");
    repo.commit("initial");

    let ctx = watch_edit(&repo, || {
        repo.write("report.md", "# Generated report\n");
        repo.write("a.rs", "pub fn edited() {}\n");
    })
    .await;

    let overlay = assert_overlay_ready(&repo, &ctx);
    assert_eq!(overlay.files.len(), 1);
    assert!(overlay.files[Path::new("a.rs")].is_some());
    assert_file_indexed(&ctx, "report.md", false);
}

#[tokio::test]
async fn watcher_certifies_staged_markdown_deletion() {
    let repo = TestRepo::new();
    repo.write("README.md", "# Tracked heading\n");
    repo.commit("initial");

    let ctx = watch_edit(&repo, || {
        repo.git(&["rm", "README.md"]);
    })
    .await;

    assert_file_indexed(&ctx, "README.md", false);
    let overlay = assert_overlay_ready(&repo, &ctx);
    assert_eq!(overlay.files.get(Path::new("README.md")), Some(&None));
}

#[tokio::test]
async fn watcher_certifies_staged_markdown_rename() {
    let repo = TestRepo::new();
    repo.write("README.md", "# Tracked heading\n");
    repo.commit("initial");

    let ctx = watch_edit(&repo, || {
        repo.git(&["mv", "README.md", "GUIDE.markdown"]);
    })
    .await;

    assert_file_indexed(&ctx, "README.md", false);
    assert_file_indexed(&ctx, "GUIDE.markdown", true);
    let overlay = assert_overlay_ready(&repo, &ctx);
    assert_eq!(overlay.files.get(Path::new("README.md")), Some(&None));
    assert!(overlay.files[Path::new("GUIDE.markdown")].is_some());
}

#[tokio::test]
async fn watcher_certifies_markdown_removed_only_from_index() {
    let repo = TestRepo::new();
    repo.write("README.md", "# Tracked heading\n");
    repo.commit("initial");

    let ctx = watch_edit(&repo, || {
        repo.git(&["rm", "--cached", "README.md"]);
    })
    .await;

    assert_file_indexed(&ctx, "README.md", true);
    let overlay = assert_overlay_ready(&repo, &ctx);
    assert!(overlay.files[Path::new("README.md")].is_some());
}

#[tokio::test]
async fn watcher_preserves_conflicted_markdown_nodes() {
    let repo = TestRepo::new();
    repo.write("README.md", "# Original heading\n");
    repo.commit("initial");
    repo.git(&["checkout", "-b", "other"]);
    repo.write("README.md", "# Other heading\n");
    repo.commit("other heading");
    repo.git(&["checkout", "main"]);
    repo.write("README.md", "# Main heading\n");
    repo.commit("main heading");

    let ctx = watch_edit(&repo, || {
        let merge = Command::new("git")
            .args(["merge", "other"])
            .current_dir(repo.root())
            .output()
            .unwrap();
        assert_eq!(merge.status.code(), Some(1), "{merge:?}");
        assert!(!repo
            .git(&["ls-files", "--unmerged", "README.md"])
            .is_empty());
    })
    .await;

    assert_file_indexed(&ctx, "README.md", true);
    let overlay = assert_overlay_ready(&repo, &ctx);
    assert!(overlay.files[Path::new("README.md")].is_some());
}

fn assert_lookup(repo: &TestRepo, name: &str) {
    let out = Command::new(GCX)
        .args(["query", "lookup-symbol", name])
        .current_dir(repo.root())
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains(name) && !stdout.contains("no results"),
        "{out:?}"
    );
}

#[tokio::test]
async fn hook_keeps_index_ready_with_untracked_docs() {
    let repo = TestRepo::new();
    repo.write("a.rs", "pub fn base() {}\n");
    repo.commit("initial");
    run_gcx_hook(&repo);

    repo.write("docs/report.md", "# Generated report\n");
    repo.write("docs/summary.markdown", "# Generated summary\n");
    repo.write("docs/report.json", "{}\n");
    let dirty = settle_watcher(&repo).await;
    let checkpoint = readiness::overlay_checkpoint_path(repo.root(), "main").exists();

    repo.write("a.rs", "pub fn committed() {}\n");
    repo.git(&["commit", "-m", "update", "--", "a.rs"]);
    run_gcx_hook(&repo);

    assert!(!dirty, "untracked docs marked the stored graph dirty");
    assert!(
        !checkpoint,
        "untracked docs persisted an overlay checkpoint"
    );
    let store = KuzuGraphStore::open(repo.root()).unwrap();
    let readiness = readiness::inspect(repo.root(), &store, "main");
    assert_eq!(readiness.state, "ready", "{readiness:?}");
    assert!(readiness.working_tree_verified);
    drop(store);
    assert_lookup(&repo, "committed");
}

#[tokio::test]
async fn hook_rebuilds_mcp_overlay_from_committed_blobs() {
    let repo = TestRepo::new();
    repo.write("a.rs", "pub fn original() {}\n");
    repo.write("b.rs", "pub fn caller() { crate::a::original(); }\n");
    repo.write("README.md", "# Original heading\n");
    repo.commit("initial");
    run_gcx_hook(&repo);

    repo.write("a.rs", "pub fn overlay_edit() {}\n");
    repo.write("README.md", "# Working-tree heading\n");
    repo.write("scratch/overlay.rs", "pub fn overlay_only() {}\n");
    assert!(settle_watcher(&repo).await, "MCP left a dirty graph");
    let checkpoint = readiness::overlay_checkpoint_path(repo.root(), "main");
    let overlay = readiness::verify_overlay_checkpoint(
        repo.root(),
        "main",
        &repo.git(&["rev-parse", "HEAD"]),
        &readiness::changed_sources(repo.root()).unwrap(),
    )
    .expect("MCP persisted an overlay checkpoint");
    assert!(overlay.files.contains_key(Path::new("README.md")));

    repo.write("b.rs", "pub fn committed() { crate::a::original(); }\n");
    repo.git(&["add", "b.rs"]);
    repo.write("b.rs", "pub fn unstaged() {}\n");
    repo.git(&["commit", "-m", "update"]);
    let head = repo.git(&["rev-parse", "HEAD"]);
    run_gcx_hook(&repo);

    assert!(!checkpoint.exists(), "hook left the overlay checkpoint");
    let store = KuzuGraphStore::open(repo.root()).unwrap();
    assert_eq!(store.last_indexed_sha("main").unwrap(), Some(head));
    assert!(!store.working_tree_dirty("main").unwrap());
    assert!(readiness::inspect(repo.root(), &store, "main").only_uncommitted_edits);
    drop(store);
    assert_lookup(&repo, "committed");

    repo.git(&["restore", "a.rs", "b.rs", "README.md"]);
    repo.remove("scratch/overlay.rs");
    let store = KuzuGraphStore::open(repo.root()).unwrap();
    assert_matches_rebuild(&repo, &store, "main");
    let readiness = readiness::inspect(repo.root(), &store, "main");
    assert_eq!(readiness.state, "ready", "{readiness:?}");
}
