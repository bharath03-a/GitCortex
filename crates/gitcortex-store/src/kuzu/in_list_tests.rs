//! A bare `x IN list` filter is unsafe in Kuzu 0.11.3: it has no select
//! function, so on a batch of one row the filter keeps the row position left by
//! the batch before, and the query reads or deletes that row instead. Comparing
//! the result with a boolean goes through `=`, which is sound.

use super::{schema_cache_tests::StoreRoot, KuzuGraphStore};
use gitcortex_core::{
    graph::{GraphDiff, Node, NodeId, Span},
    schema::{EdgeKind, NodeKind},
    store::GraphStore,
};

fn function(name: &str) -> Node {
    Node {
        id: NodeId::new(),
        kind: NodeKind::Function,
        name: name.to_owned(),
        qualified_name: name.to_owned(),
        file: format!("{name}.py").into(),
        span: Span {
            start_line: 1,
            end_line: 9,
        },
        metadata: Default::default(),
    }
}

fn apply(store: &mut KuzuGraphStore, nodes: &[Node], calls: &[(&Node, &str)]) {
    let diff = GraphDiff {
        added_nodes: nodes.to_vec(),
        deferred_calls: calls
            .iter()
            .map(|(caller, target)| (caller.id.clone(), (*target).to_owned(), 3))
            .collect(),
        ..Default::default()
    };
    store.apply_diff("main", &diff).expect("apply");
}

fn calls(store: &KuzuGraphStore) -> Vec<(String, String)> {
    let nodes = store.list_all_nodes("main").expect("nodes");
    let name = |id: &NodeId| {
        let node = nodes.iter().find(|node| node.id == *id);
        node.expect("endpoint").name.clone()
    };
    let mut calls: Vec<_> = store
        .list_all_edges("main")
        .expect("edges")
        .iter()
        .filter(|edge| edge.kind == EdgeKind::Calls)
        .map(|edge| (name(&edge.src), name(&edge.dst)))
        .collect();
    calls.sort();
    calls
}

/// One more row than Kuzu's scan batch, so the last batch holds one row.
const ONE_OVER_A_BATCH: usize = 2049;

fn reopened_after(nodes: &[Node], target: &str) -> (KuzuGraphStore, tempfile::TempDir) {
    let repo = tempfile::tempdir().expect("repo");
    let mut store = KuzuGraphStore::open(repo.path()).expect("open");
    let calls: Vec<_> = nodes.iter().map(|node| (node, target)).collect();
    apply(&mut store, nodes, &calls);
    drop(store);
    let store = KuzuGraphStore::open(repo.path()).expect("reopen");
    (store, repo)
}

fn numbered() -> Vec<Node> {
    (0..ONE_OVER_A_BATCH)
        .map(|index| function(&format!("f{index}")))
        .collect()
}

#[test]
fn a_node_alone_in_the_last_batch_is_found_by_id() {
    let _root = StoreRoot::new();
    let (store, _repo) = reopened_after(&numbered(), "absent");
    let stored = store.list_all_nodes("main").expect("nodes");
    let last = stored.last().expect("last");

    let found = store
        .get_nodes_by_ids("main", &[last.id.as_str(), NodeId::new().as_str()])
        .expect("nodes");
    let names: Vec<_> = found.iter().map(|node| &node.name).collect();
    assert_eq!(names, [&last.name]);
}

#[test]
fn removing_the_last_batch_deletes_only_its_own_stored_call() {
    let _root = StoreRoot::new();
    let nodes = numbered();
    let (mut store, _repo) = reopened_after(&nodes, "late");
    let last = nodes.last().expect("last");
    let gone = GraphDiff {
        removed_files: vec![last.file.clone()],
        ..Default::default()
    };
    store.apply_diff("main", &gone).expect("remove");
    apply(&mut store, &[function("late")], &[]);

    let callers: Vec<_> = calls(&store).into_iter().map(|(src, _)| src).collect();
    let mut expected: Vec<_> = nodes.iter().map(|node| node.name.clone()).collect();
    expected.pop();
    expected.sort();
    assert_eq!(callers, expected);
}

#[test]
fn no_query_spells_a_bare_in_list() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/kuzu");
    for entry in std::fs::read_dir(dir).expect("sources") {
        let path = entry.expect("entry").path();
        if path.ends_with("in_list_tests.rs") {
            continue;
        }
        let text = std::fs::read_to_string(&path).expect("source");
        for (index, line) in text.lines().enumerate() {
            let lists = line.matches(" IN ").count();
            let compared = [
                "$ids) = ",
                "$names) = ",
                "$files) = ",
                "$paths) = ",
                "]) = ",
            ]
            .iter()
            .map(|end| line.matches(end).count())
            .sum::<usize>();
            let at = format!("{}:{}", path.display(), index + 1);
            assert_eq!(lists, compared, "{at}: write `(x IN list) = true`");
        }
    }
}
