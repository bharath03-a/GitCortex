//! Automatic rebuild of a checkout graph that an older extractor built.
use std::collections::HashMap;
use std::path::Path;
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc, Mutex,
};
use std::time::Duration;

use gitcortex_core::{schema::NodeKind, store::GraphStore};
use gitcortex_indexer::{IncrementalIndexer, INDEX_DERIVATION_VERSION};
use gitcortex_store::{branch, kuzu::KuzuGraphStore};
use rmcp::{
    model::CallToolRequestParams,
    service::{RoleClient, RunningService},
    ServiceExt,
};
use serde_json::{json, Value};

use super::ignore_rules::{persist_indexed_rules, rules_hash};
use super::readiness::{changed_sources, inspect};
use super::rebuild::{Failure, RebuildStatus, Rebuilder};
use super::test_support::{commit_file, git, lock_stores, run_async, TempRepo};
use super::tools::GitCortexServer;
use super::tree_jobs::apply_tree_index;
use super::watcher::reconcile_disk;

const OUTDATED: &str = "index_derivation_outdated";
const LIB: &str = "pub fn base() { helper(); }\npub fn helper() {}\n";
const GENERATED: &str = "pub fn emitted() {}\n";
const GHOST: &str = "pub fn ghost() { base(); }\n";

/// What `gcx init` of an older release leaves: untracked rules, and a graph
/// with symbols and edges that the current extractor does not produce.
fn outdated_checkout(root: &Path) -> String {
    commit_file(root, "src/target/gen.rs", GENERATED, "generated");
    let head = commit_file(root, "src/lib.rs", LIB, "lib");
    std::fs::create_dir_all(root.join(".gitcortex")).expect("mkdir");
    std::fs::write(root.join(".gitcortex/ignore"), "unused/\n").expect("rules");
    for (file, source) in [("src/lib.rs", LIB), ("src/target/gen.rs", GENERATED)] {
        std::fs::write(root.join(file), format!("{source}{GHOST}")).expect("ghost");
    }
    let mut store = KuzuGraphStore::open(root).expect("store");
    full_index(root, &mut store);
    store.set_last_indexed_sha("main", &head).expect("sha");
    store.set_working_tree_dirty("main", false).expect("clean");
    store
        .set_index_derivation_version("main", INDEX_DERIVATION_VERSION - 1)
        .expect("version");
    std::fs::write(root.join("src/lib.rs"), LIB).expect("restore");
    std::fs::write(root.join("src/target/gen.rs"), GENERATED).expect("restore");
    head
}

fn full_index(root: &Path, store: &mut KuzuGraphStore) {
    let (diff, _) = IncrementalIndexer::new(root)
        .expect("indexer")
        .run(None)
        .expect("index");
    store.apply_diff("main", &diff).expect("apply");
    persist_indexed_rules(root, "main", rules_hash(root).expect("hash").as_deref()).expect("rules");
}

/// Every node and edge, without the random parts.
fn dump(store: &KuzuGraphStore) -> (Vec<String>, Vec<String>) {
    let nodes = store.list_all_nodes("main").expect("nodes");
    let name = |id: &gitcortex_core::graph::NodeId| {
        nodes
            .iter()
            .find(|node| node.id == *id)
            .map(|node| format!("{}:{}", node.file.display(), node.qualified_name))
            .expect("edge end")
    };
    let mut edges: Vec<_> = store
        .list_all_edges("main")
        .expect("edges")
        .iter()
        .map(|edge| {
            let (src, dst) = (name(&edge.src), name(&edge.dst));
            format!("{src} -{:?}-> {dst}", edge.kind)
        })
        .collect();
    let mut names: Vec<_> = nodes
        .iter()
        .map(|node| {
            format!(
                "{:?} {}:{} {:?}",
                node.kind,
                node.file.display(),
                node.qualified_name,
                node.span
            )
        })
        .collect();
    names.sort();
    edges.sort();
    (names, edges)
}

struct Session {
    client: RunningService<RoleClient, ()>,
    server: GitCortexServer,
    watcher: tokio::task::JoinHandle<()>,
}

impl Session {
    /// Tasks of a stopped session can hold the store for a moment.
    async fn open(root: &Path) -> GitCortexServer {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            match GitCortexServer::new_with_mode(root, true) {
                Ok(server) => return server,
                Err(error) => assert!(tokio::time::Instant::now() < deadline, "{error:#}"),
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    async fn start(repo: &Arc<TempRepo>) -> Self {
        let server = Self::open(repo.path()).await;
        let watcher = server.store_context().spawn(repo.path().to_owned());
        let (near, far) = tokio::io::duplex(256 * 1024);
        let serving = server.clone_with_mode(true);
        tokio::spawn(async move {
            if let Ok(service) = serving.serve(near).await {
                let _ = service.waiting().await;
            }
        });
        let client = ().serve(far).await.expect("client");
        Self {
            client,
            server,
            watcher,
        }
    }

    async fn lookup(&self, name: &str) -> Value {
        let arguments = json!({"action": "lookup_symbol", "params": {"name": name}});
        self.client
            .call_tool(
                CallToolRequestParams::new("gcx")
                    .with_arguments(arguments.as_object().expect("object").clone()),
            )
            .await
            .expect("call")
            .structured_content
            .expect("structured")
    }

    /// Polls until ready. No answer before may claim to be complete.
    async fn until_ready(&self) -> Vec<Value> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(40);
        let mut before = Vec::new();
        loop {
            let data = self.lookup("ghost").await;
            if data["index"]["state"] == "ready" && data["status"] != "index_changed" {
                assert_eq!(data["items"].as_array().map(Vec::len), Some(0), "{data}");
                return before;
            }
            assert!(tokio::time::Instant::now() < deadline, "not ready: {data}");
            assert_ne!(data["evidence_complete"], true, "{data}");
            before.push(data);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    fn with_store<T>(&self, read: impl FnOnce(&mut KuzuGraphStore) -> T) -> T {
        let store = self.server.store_context().store;
        let mut store = store.lock().expect("store");
        read(&mut store)
    }

    fn has(&self, name: &str) -> bool {
        self.with_store(|store| {
            let found = store.lookup_symbol("main", name, false).expect("lookup");
            !found.is_empty()
        })
    }

    async fn stop(self) {
        self.watcher.abort();
        let _ = self.watcher.await;
        let _ = self.client.cancel().await;
    }
}

#[test]
fn an_outdated_checkout_becomes_ready_without_init() {
    run_async(|repo| async move {
        outdated_checkout(repo.path());
        let live = Session::start(&repo).await;
        let before = live.until_ready().await;
        assert!(
            before.iter().any(|data| {
                data["index"]["reason"] == OUTDATED
                    && data["status"] != "index_not_ready"
                    && data["warning"]
                        .as_str()
                        .is_some_and(|warning| warning.contains("rebuild"))
                    && data["index"]["next_action"]
                        .as_str()
                        .is_some_and(|action| action.contains("in the background"))
            }),
            "no answer with the rebuild notice: {before:#?}"
        );
        live.stop().await;
    });
}

#[test]
fn a_rebuilt_graph_equals_a_fresh_one() {
    run_async(|repo| async move {
        outdated_checkout(repo.path());
        let live = Session::start(&repo).await;
        live.until_ready().await;
        let rebuilt = live.with_store(|store| dump(store));
        live.stop().await;

        let fresh = TempRepo::bare_tempdir();
        let source = repo.path().to_str().expect("utf8");
        git(fresh.path(), &["clone", "-q", source, "."]);
        std::fs::create_dir_all(fresh.path().join(".gitcortex")).expect("mkdir");
        std::fs::write(fresh.path().join(".gitcortex/ignore"), "unused/\n").expect("rules");
        let mut store = KuzuGraphStore::open(fresh.path()).expect("store");
        full_index(fresh.path(), &mut store);
        let fresh = dump(&store);
        assert!(!fresh.1.is_empty());
        assert_eq!(rebuilt, fresh);
    });
}

#[test]
fn uncommitted_edits_survive_a_rebuild() {
    run_async(|repo| async move {
        outdated_checkout(repo.path());
        std::fs::write(repo.path().join("src/lib.rs"), "pub fn edited() {}\n").expect("edit");
        std::fs::write(repo.path().join("src/new.rs"), "pub fn untracked() {}\n").expect("new");
        let live = Session::start(&repo).await;
        live.until_ready().await;
        assert!(live.has("edited") && live.has("untracked"));
        assert!(!live.has("base"));
        live.stop().await;
    });
}

/// As `gcx init` does when a release changes the guide that users commit.
#[test]
fn an_edited_agent_guide_does_not_block_a_rebuild() {
    run_async(|repo| async move {
        let guide = ".gitcortex/AGENT_GUIDE.md";
        commit_file(repo.path(), guide, "# Old\n", "guide");
        outdated_checkout(repo.path());
        std::fs::write(repo.path().join(guide), "# New\n").expect("edit");
        let live = Session::start(&repo).await;
        live.until_ready().await;
        live.stop().await;
    });
}

#[test]
fn only_the_branch_in_use_is_rebuilt() {
    run_async(|repo| async move {
        let head = outdated_checkout(repo.path());
        git(repo.path(), &["branch", "idle"]);
        let old = INDEX_DERIVATION_VERSION - 1;
        {
            let mut store = KuzuGraphStore::open(repo.path()).expect("store");
            apply_tree_index(repo.path(), &mut store, "idle", &head).expect("index");
            store
                .set_index_derivation_version("idle", old)
                .expect("version");
        }
        let live = Session::start(&repo).await;
        live.until_ready().await;
        tokio::time::sleep(Duration::from_secs(3)).await;
        let version = live.with_store(|store| store.index_derivation_version("idle"));
        assert_eq!(version.expect("version"), Some(old));
        live.stop().await;
    });
}

#[test]
fn a_graph_from_a_newer_extractor_is_left_alone() {
    run_async(|repo| async move {
        outdated_checkout(repo.path());
        let newer = INDEX_DERIVATION_VERSION + 1;
        {
            let mut store = KuzuGraphStore::open(repo.path()).expect("store");
            store
                .set_index_derivation_version("main", newer)
                .expect("version");
        }
        let live = Session::start(&repo).await;
        let epoch = live.with_store(|store| store.mutation_epoch("main").expect("epoch"));
        tokio::time::sleep(Duration::from_secs(4)).await;
        live.with_store(|store| {
            assert_eq!(store.mutation_epoch("main").expect("epoch"), epoch);
            let version = store.index_derivation_version("main").expect("version");
            assert_eq!(version, Some(newer));
        });
        assert!(live.has("ghost"), "the graph was rebuilt");
        live.stop().await;
    });
}

/// A kill while the graph is written leaves the mutation marker.
#[test]
fn a_rebuild_killed_while_writing_starts_again() {
    run_async(|repo| async move {
        outdated_checkout(repo.path());
        {
            let store = KuzuGraphStore::open(repo.path()).expect("store");
            let marker = branch::mutation_marker_path(store.repo_id(), "main");
            std::fs::write(marker, "").expect("marker");
            let state = inspect(repo.path(), &store, "main");
            assert_eq!(state.state, "unavailable", "{state:?}");
        }
        let live = Session::start(&repo).await;
        live.until_ready().await;
        assert!(live.has("base"));
        live.stop().await;
    });
}

#[test]
fn a_failing_rebuild_is_not_repeated_at_once() {
    run_async(|repo| async move {
        outdated_checkout(repo.path());
        let store = KuzuGraphStore::open(repo.path()).expect("store");
        let epoch = branch::mutation_epoch_path(store.repo_id(), "main");
        drop(store);
        std::fs::write(&epoch, "damaged").expect("damage");
        let live = Session::start(&repo).await;
        let attempts = || {
            std::fs::read_to_string(epoch.with_extension("rebuild"))
                .ok()
                .map(|text| text.trim().to_owned())
        };
        let once = format!("{INDEX_DERIVATION_VERSION} 1");
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        while attempts().as_deref() != Some(once.as_str()) {
            assert!(tokio::time::Instant::now() < deadline, "{:?}", attempts());
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        tokio::time::sleep(Duration::from_secs(4)).await;
        assert_eq!(attempts(), Some(once));
        assert!(!live
            .server
            .store_context()
            .unhealthy
            .load(Ordering::Acquire));
        let data = live.lookup("base").await;
        assert_eq!(data["index"]["reason"], OUTDATED, "{data}");
        assert_eq!(data["evidence_complete"], false, "{data}");
        assert!(data["index"]["next_action"]
            .as_str()
            .is_some_and(|action| action.contains("gcx init")));
        assert!(!data["items"].as_array().expect("items").is_empty());

        std::fs::write(&epoch, "1").expect("repair");
        live.stop().await;
        let live = Session::start(&repo).await;
        live.until_ready().await;
        assert_eq!(attempts(), None, "a finished rebuild clears its attempts");
        live.stop().await;
    });
}

#[test]
fn fixture_is_clean_and_outdated() {
    let _stores = lock_stores();
    let repo = TempRepo::init();
    outdated_checkout(repo.path());
    assert!(changed_sources(repo.path()).expect("changed").is_empty());
    let store = KuzuGraphStore::open(repo.path()).expect("store");
    let state = inspect(repo.path(), &store, "main");
    assert_eq!(state.reason, Some(OUTDATED), "{state:?}");
    let ghosts = store
        .list_all_nodes("main")
        .expect("nodes")
        .into_iter()
        .filter(|node| node.kind == NodeKind::Function && node.name == "ghost");
    assert_eq!(ghosts.count(), 2);
}

/// One rebuild without a watcher. `during` runs after the files are read.
struct Direct {
    repo: TempRepo,
    store: Arc<Mutex<KuzuGraphStore>>,
    head: String,
    rebuilder: Rebuilder,
    status: RebuildStatus,
}

impl Direct {
    fn new() -> Self {
        let repo = TempRepo::init();
        let head = outdated_checkout(repo.path());
        let store = KuzuGraphStore::open(repo.path()).expect("store");
        let status = RebuildStatus::default();
        Self {
            rebuilder: Rebuilder::new(repo.path(), status.clone()),
            store: Arc::new(Mutex::new(store)),
            repo,
            head,
            status,
        }
    }

    fn rebuild(&mut self, during: impl FnOnce()) -> Result<(), Failure> {
        self.rebuilder.run_with(
            self.repo.path(),
            &self.store,
            "main",
            &self.head,
            &AtomicU64::new(0),
            &mut HashMap::new(),
            during,
        )
    }

    fn reconcile(&self, head: &str) {
        reconcile_disk(
            self.repo.path(),
            &self.store,
            "main",
            head,
            &AtomicU64::new(0),
            &mut HashMap::new(),
        )
        .expect("reconcile");
    }

    fn state(&self) -> (&'static str, Option<&'static str>) {
        let store = self.store.try_lock().expect("the store is free");
        let state = inspect(self.repo.path(), &*store, "main");
        (state.state, state.reason)
    }

    fn has(&self, name: &str) -> bool {
        let store = self.store.lock().expect("store");
        let found = store.lookup_symbol("main", name, false).expect("lookup");
        !found.is_empty()
    }

    fn attempts(&self) -> Option<String> {
        let store = self.store.lock().expect("store");
        std::fs::read_to_string(branch::rebuild_attempts_path(store.repo_id(), "main")).ok()
    }
}

#[test]
fn the_store_is_free_while_files_are_read() {
    let _stores = lock_stores();
    let mut direct = Direct::new();
    assert!(direct.rebuilder.is_due("main") && direct.status.is_active());
    let (root, store) = (direct.repo.path().to_owned(), direct.store.clone());
    let status = direct.status.clone();
    let result = direct.rebuild(move || {
        let store = store.try_lock().expect("the store is free");
        assert!(status.is_active() && !status.is_applying());
        let state = inspect(&root, &*store, "main");
        assert_eq!(state.reason, Some(OUTDATED), "{state:?}");
    });
    assert!(result.is_ok());
    assert_eq!(direct.state(), ("ready", None));
    assert!(!direct.status.is_active() && !direct.status.is_applying());
    assert!(!direct.rebuilder.is_due("main"));
}

#[test]
fn an_edit_during_a_rebuild_is_not_lost() {
    let _stores = lock_stores();
    let mut direct = Direct::new();
    let file = direct.repo.path().join("src/lib.rs");
    let result = direct.rebuild(|| std::fs::write(file, "pub fn late() {}\n").expect("edit"));
    assert!(result.is_ok());
    assert!(direct.has("late") && !direct.has("base") && !direct.has("ghost"));
    assert_eq!(direct.state(), ("ready", None));
}

#[test]
fn a_commit_during_a_rebuild_is_not_a_failed_attempt() {
    let _stores = lock_stores();
    let mut direct = Direct::new();
    let root = direct.repo.path().to_owned();
    for limited in [false, false, false, false, false, true] {
        let result = direct.rebuild(|| {
            commit_file(&root, "src/next.rs", "pub fn next() {}\n", "next");
        });
        assert!(result.is_err_and(|failure| !failure.wrote));
        assert!(direct.has("ghost"), "nothing was written");
        assert_eq!(direct.state(), ("stale", None));
        assert_eq!(direct.attempts().is_some(), limited);
        assert_eq!(direct.rebuilder.is_due("main"), !limited);
    }
}

/// A kill while the files are read leaves only the claimed attempt.
#[test]
fn killed_rebuilds_start_again_until_the_limit() {
    let _stores = lock_stores();
    let direct = Direct::new();
    let repo_id = direct.store.lock().expect("store").repo_id().to_owned();
    for _ in 0..branch::MAX_AUTOMATIC_REBUILDS {
        let next = Rebuilder::new(direct.repo.path(), RebuildStatus::default());
        assert!(next.is_due("main"));
        assert_eq!(direct.state(), ("degraded", Some(OUTDATED)));
        assert!(branch::claim_rebuild(&repo_id, "main", INDEX_DERIVATION_VERSION).expect("claim"));
    }
    let status = RebuildStatus::default();
    assert!(!Rebuilder::new(direct.repo.path(), status.clone()).is_due("main"));
    assert!(!status.is_active());
    assert_eq!(direct.state(), ("degraded", Some(OUTDATED)));
}

/// A kill after the graph is written, before edits are compared with it.
#[test]
fn a_rebuild_killed_before_it_is_certified_is_not_ready() {
    let _stores = lock_stores();
    let direct = Direct::new();
    {
        let mut store = direct.store.lock().expect("store");
        store.set_working_tree_dirty("main", true).expect("dirty");
        full_index(direct.repo.path(), &mut store);
        store
            .set_index_derivation_version("main", INDEX_DERIVATION_VERSION)
            .expect("version");
    }
    assert_eq!(direct.state().0, "unverified");
    direct.reconcile(&direct.head);
    assert_eq!(direct.state(), ("ready", None));
}

/// The reconcile does not read `src/target`, so it cannot vouch for its edges.
#[test]
fn a_reconcile_does_not_certify_outdated_files_that_it_skips() {
    let _stores = lock_stores();
    let direct = Direct::new();
    direct.reconcile(&direct.head);
    assert!(direct.has("ghost"));
    assert_eq!(direct.state(), ("degraded", Some(OUTDATED)));
}
