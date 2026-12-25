use std::path::{Path, PathBuf};

use gitcortex_core::{
    graph::{GraphDiff, Node, NodeId, NodeMetadata, Span},
    schema::{EdgeKind, NodeKind, Visibility},
    store::GraphStore,
};

use super::{KuzuGraphStore, FAIL_RECONCILE_AFTER_CLEAR};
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

        // The clear already ran when the failure hit; rollback restores the
        // cleared edge and drops the new caller's fact and edges.
        assert_eq!(calls(&store), before);
        assert_eq!(
            store.last_indexed_sha("main").expect("sha").as_deref(),
            Some("base-sha")
        );

        // Recovery path for a failed apply (dirty key → full rebuild) converges
        // on the same graph as a clean index.
        store.apply_diff("main", &fx.rebuild()).expect("rebuild");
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
