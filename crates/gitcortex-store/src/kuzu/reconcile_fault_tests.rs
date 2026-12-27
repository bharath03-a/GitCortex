use std::path::{Path, PathBuf};

use gitcortex_core::{
    graph::{GraphDiff, Node, NodeId, NodeMetadata, Span},
    schema::{EdgeKind, NodeKind, Visibility},
    store::GraphStore,
};

use super::{KuzuGraphStore, FAIL_RECONCILE_AFTER_CLEAR, FAULT_POINT};
use crate::branch;

fn func(name: &str, file: &str, line: u32) -> Node {
    Node {
        id: NodeId::new(),
        kind: NodeKind::Function,
        name: name.to_owned(),
        qualified_name: format!("crate::{name}"),
        file: PathBuf::from(file),
        span: Span {
            start_line: line,
            end_line: line + 2,
        },
        metadata: NodeMetadata {
            loc: 3,
            visibility: Visibility::Pub,
            ..Default::default()
        },
    }
}

type CallRow = (String, String, Option<u32>, String);

fn calls(store: &KuzuGraphStore) -> Vec<CallRow> {
    let names: std::collections::HashMap<String, String> = store
        .list_all_nodes("main")
        .expect("nodes")
        .into_iter()
        .map(|n| {
            (
                n.id.as_str(),
                format!("{}:{}", n.file.display(), n.qualified_name),
            )
        })
        .collect();
    let mut out: Vec<CallRow> = store
        .list_all_edges("main")
        .expect("edges")
        .into_iter()
        .filter(|e| e.kind == EdgeKind::Calls)
        .map(|e| {
            (
                names[&e.src.as_str()].clone(),
                names[&e.dst.as_str()].clone(),
                e.line,
                e.confidence.to_string(),
            )
        })
        .collect();
    out.sort();
    out
}

struct Fixture {
    auth: Node,
    login: Node,
    other: Node,
    fresh: Node,
}

impl Fixture {
    fn new() -> Self {
        Self {
            auth: func("validate", "src/auth.rs", 1),
            login: func("login", "src/login.rs", 1),
            other: func("validate", "src/other.rs", 1),
            fresh: func("fresh", "src/fresh.rs", 1),
        }
    }

    fn base(&self) -> GraphDiff {
        GraphDiff {
            added_nodes: vec![self.auth.clone(), self.login.clone()],
            deferred_calls: vec![(self.login.id.clone(), "validate".into(), 2)],
            ..Default::default()
        }
    }

    /// Adds a second `validate` (so `login`'s stored fact re-reconciles) and a
    /// new caller whose fact is persisted in the same transaction.
    fn change(&self) -> GraphDiff {
        GraphDiff {
            added_nodes: vec![self.other.clone(), self.fresh.clone()],
            deferred_calls: vec![(self.fresh.id.clone(), "validate".into(), 2)],
            ..Default::default()
        }
    }

    /// What a full rebuild of the post-change tree applies.
    fn rebuild(&self) -> GraphDiff {
        let mut diff = self.base();
        let change = self.change();
        diff.added_nodes.extend(change.added_nodes);
        diff.deferred_calls.extend(change.deferred_calls);
        diff.removed_files = [
            "src/auth.rs",
            "src/login.rs",
            "src/other.rs",
            "src/fresh.rs",
        ]
        .into_iter()
        .map(PathBuf::from)
        .collect();
        diff
    }
}

fn wipe(dir: &Path) {
    branch::wipe_repo_data(&branch::repo_id(dir)).expect("clean test data");
}

#[test]
fn reconcile_failure_rolls_back_the_edge_transaction_and_keeps_last_sha() {
    // Serialises with tests that redirect the process-global GCX_STORE_PATH.
    let _root = super::schema_cache_tests::StoreRoot::new();
    let fx = Fixture::new();
    let dir = tempfile::tempdir().expect("tempdir");
    let clean_dir = tempfile::tempdir().expect("clean tempdir");
    {
        let mut store = KuzuGraphStore::open_for_init(dir.path()).expect("open");
        store.apply_diff("main", &fx.base()).expect("base");
        store.set_last_indexed_sha("main", "base-sha").expect("sha");
        let before = calls(&store);
        assert_eq!(before.len(), 1, "{before:?}");

        FAIL_RECONCILE_AFTER_CLEAR.with(|f| f.set(true));
        let failed = store.apply_diff("main", &fx.change());
        FAIL_RECONCILE_AFTER_CLEAR.with(|f| f.set(false));
        assert!(failed.is_err(), "injected reconcile failure must surface");

        assert!(store.list_all_edges("main").is_err());
        // Check the rollback directly, behind the public read gate.
        let conn = store.conn().expect("connect");
        let rows: Vec<_> = conn
            .query(
                "MATCH (s:main_nodes)-[e:main_edges]->(d:main_nodes) WHERE e.kind = 'calls' \
                 RETURN s.qualified_name, d.qualified_name, e.line",
            )
            .expect("read rolled back edges")
            .collect();
        assert_eq!(
            rows,
            vec![vec![
                kuzu::Value::String("crate::login".into()),
                kuzu::Value::String("crate::validate".into()),
                kuzu::Value::Int64(2),
            ]]
        );
        drop(conn);
        assert_eq!(
            store.last_indexed_sha("main").expect("sha").as_deref(),
            Some("base-sha")
        );

        store
            .rebuild_interrupted_graph("main", &fx.rebuild())
            .expect("rebuild");
        let mut clean = KuzuGraphStore::open_for_init(clean_dir.path()).expect("open clean");
        clean.apply_diff("main", &fx.base()).expect("clean base");
        clean
            .apply_diff("main", &fx.change())
            .expect("clean change");
        let want = calls(&clean);
        assert_eq!(want.len(), 4, "{want:?}");
        assert_eq!(calls(&store), want);
    }
    wipe(dir.path());
    wipe(clean_dir.path());
}

fn marker_present(store: &KuzuGraphStore) -> bool {
    branch::mutation_marker_path(store.repo_id(), "main").exists()
}

fn with_fault<T>(point: &'static str, run: impl FnOnce() -> T) -> T {
    FAULT_POINT.with(|f| f.set(Some(point)));
    let out = run();
    FAULT_POINT.with(|f| f.set(None));
    out
}

#[test]
fn pre_write_failure_leaves_no_marker() {
    let _root = super::schema_cache_tests::StoreRoot::new();
    let fx = Fixture::new();
    let dir = tempfile::tempdir().expect("tempdir");
    {
        let mut store = KuzuGraphStore::open_for_init(dir.path()).expect("open");
        let failed = with_fault("before_write", || store.apply_diff("main", &fx.base()));
        assert!(failed.is_err());
        assert!(!marker_present(&store), "no write happened");
        store.list_all_nodes("main").expect("graph stays readable");
        store.apply_diff("main", &fx.base()).expect("retry works");
    }
    wipe(dir.path());
}

#[test]
fn clean_first_transaction_rollback_leaves_no_marker() {
    let _root = super::schema_cache_tests::StoreRoot::new();
    let fx = Fixture::new();
    let dir = tempfile::tempdir().expect("tempdir");
    {
        let mut store = KuzuGraphStore::open_for_init(dir.path()).expect("open");
        store.apply_diff("main", &fx.base()).expect("base");
        let failed = with_fault("after_tx1_begin", || store.apply_diff("main", &fx.change()));
        assert!(failed.is_err());
        assert!(!marker_present(&store), "deletes were rolled back");
        assert_eq!(store.list_all_nodes("main").expect("readable").len(), 2);
    }
    wipe(dir.path());
}

#[test]
fn marker_sync_failure_removes_the_new_marker() {
    let _root = super::schema_cache_tests::StoreRoot::new();
    let fx = Fixture::new();
    let dir = tempfile::tempdir().expect("tempdir");
    {
        let mut store = KuzuGraphStore::open_for_init(dir.path()).expect("open");
        branch::FAIL_MARKER_SYNC.with(|f| f.set(true));
        let failed = store.apply_diff("main", &fx.base());
        branch::FAIL_MARKER_SYNC.with(|f| f.set(false));
        assert!(failed.is_err());
        assert!(!marker_present(&store));
        store.apply_diff("main", &fx.base()).expect("retry works");
    }
    wipe(dir.path());
}

#[test]
fn post_commit_epoch_failure_clears_marker_and_surfaces_error() {
    let _root = super::schema_cache_tests::StoreRoot::new();
    let fx = Fixture::new();
    let dir = tempfile::tempdir().expect("tempdir");
    {
        let mut store = KuzuGraphStore::open_for_init(dir.path()).expect("open");
        store.apply_diff("main", &fx.base()).expect("base");
        let epoch = branch::mutation_epoch_path(store.repo_id(), "main");
        std::fs::remove_file(&epoch).expect("drop epoch");
        std::fs::create_dir(&epoch).expect("block epoch");
        let failed = store.apply_diff("main", &fx.change());
        std::fs::remove_dir(&epoch).expect("unblock epoch");
        assert!(failed.is_err(), "epoch failure must surface");
        assert!(!marker_present(&store), "graph was committed");
        assert_eq!(store.list_all_nodes("main").expect("readable").len(), 4);
    }
    wipe(dir.path());
}

#[test]
fn every_read_refuses_an_interrupted_graph() {
    let _root = super::schema_cache_tests::StoreRoot::new();
    let fx = Fixture::new();
    let dir = tempfile::tempdir().expect("tempdir");
    {
        let mut store = KuzuGraphStore::open_for_init(dir.path()).expect("open");
        store.apply_diff("main", &fx.base()).expect("base");
        std::fs::write(branch::mutation_marker_path(store.repo_id(), "main"), b"").expect("mark");
        let b = "main";
        let ids = vec![fx.auth.id.as_str()];
        let refused = [
            ("find_callees", store.find_callees(b, "login", 1).is_err()),
            ("find_callees_0", store.find_callees(b, "login", 0).is_err()),
            (
                "callees_by_id",
                store
                    .find_callees_by_id_with_confidence(b, &ids[0])
                    .is_err(),
            ),
            (
                "callers_by_id",
                store
                    .find_callers_by_id_with_confidence(b, &ids[0])
                    .is_err(),
            ),
            (
                "trace_path_by_id",
                store.trace_path_by_id(b, &ids[0], &ids[0], true).is_err(),
            ),
            (
                "trace_path",
                store.trace_path(b, "login", "validate").is_err(),
            ),
            (
                "callers_deep_0",
                store.find_callers_deep(b, "validate", 0).is_err(),
            ),
            (
                "callers_deep_1",
                store.find_callers_deep(b, "validate", 1).is_err(),
            ),
            ("get_nodes_empty", store.get_nodes_by_ids(b, &[]).is_err()),
            ("get_nodes", store.get_nodes_by_ids(b, &ids).is_err()),
            ("lookup", store.lookup_symbol(b, "login", false).is_err()),
            ("callers", store.find_callers(b, "validate").is_err()),
            (
                "definitions",
                store.list_definitions(b, Path::new("src/auth.rs")).is_err(),
            ),
            ("all_nodes", store.list_all_nodes(b).is_err()),
            ("all_edges", store.list_all_edges(b).is_err()),
            ("stats", store.graph_stats(b).is_err()),
            ("search", store.search_nodes(b, "login", 5).is_err()),
            ("implementors", store.find_implementors(b, "T").is_err()),
            ("importers", store.find_importers(b, "x").is_err()),
            ("call_sites", store.find_call_sites(b, "validate").is_err()),
            ("unused", store.find_unused_symbols(b, None).is_err()),
            ("nodes_page", store.list_nodes_page(b, 0, 10).is_err()),
            ("edges_page", store.list_edges_page(b, 0, 10).is_err()),
            ("has_tables", store.has_branch_tables(b).is_err()),
            ("source_paths", store.indexed_source_paths(b).is_err()),
            ("ref_facts", store.list_reference_facts(b).is_err()),
        ];
        let open: Vec<_> = refused
            .iter()
            .filter(|(_, r)| !r)
            .map(|(n, _)| *n)
            .collect();
        assert!(open.is_empty(), "reads bypass the gate: {open:?}");
    }
    wipe(dir.path());
}
