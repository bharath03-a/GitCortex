#![cfg(feature = "kuzu-backend")]

use std::path::{Path, PathBuf};

use gitcortex_core::{
    graph::{Edge, GraphDiff, Node, NodeId, NodeMetadata, Span},
    schema::{EdgeConfidence, EdgeKind, NodeKind, Visibility, SCHEMA_VERSION},
    store::GraphStore,
};
use gitcortex_store::{branch, kuzu::KuzuGraphStore};

fn make_node(name: &str, kind: NodeKind, file: &str, line: u32) -> Node {
    Node {
        id: NodeId::new(),
        kind,
        name: name.to_owned(),
        qualified_name: format!("crate::{name}"),
        file: PathBuf::from(file),
        span: Span {
            start_line: line,
            end_line: line + 5,
        },
        metadata: NodeMetadata {
            loc: 6,
            visibility: Visibility::Pub,
            is_async: false,
            is_unsafe: false,
            ..Default::default()
        },
    }
}

/// Opens a KuzuGraphStore backed by a fresh temp directory.
fn tmp_store() -> (KuzuGraphStore, tempfile::TempDir) {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = KuzuGraphStore::open(dir.path()).expect("open store");
    (store, dir)
}

#[test]
fn repository_lock_rejects_a_second_store_owner() {
    let repo = tempfile::tempdir().expect("repo tempdir");
    let first = KuzuGraphStore::open(repo.path()).expect("first store owner");
    let error = KuzuGraphStore::open(repo.path())
        .err()
        .expect("second owner must be rejected");
    assert!(error.to_string().contains("repository graph is busy"));
    drop(first);
    let reopened = KuzuGraphStore::open(repo.path()).expect("lock released on drop");
    drop(reopened);
}

#[test]
fn insert_and_lookup_node() {
    let (mut store, _dir) = tmp_store();

    let node = make_node("greet", NodeKind::Function, "src/lib.rs", 1);
    let node_id = node.id.clone();

    let diff = GraphDiff {
        added_nodes: vec![node],
        ..Default::default()
    };
    store.apply_diff("main", &diff).expect("apply_diff");

    let results = store
        .lookup_symbol("main", "greet", false)
        .expect("lookup_symbol");
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].id, node_id);
    assert_eq!(results[0].name, "greet");
    assert_eq!(results[0].kind, NodeKind::Function);
}

#[test]
fn search_nodes_honors_limit_with_stable_ordering() {
    let (mut store, _dir) = tmp_store();
    let nodes = vec![
        make_node("match_z", NodeKind::Function, "z.rs", 1),
        make_node("match_a", NodeKind::Function, "a.rs", 1),
        make_node("match_m", NodeKind::Function, "m.rs", 1),
    ];
    store
        .apply_diff(
            "main",
            &GraphDiff {
                added_nodes: nodes,
                ..Default::default()
            },
        )
        .expect("insert nodes");

    let first = store
        .search_nodes("main", "match_", 2)
        .expect("first search");
    let second = store
        .search_nodes("main", "match_", 2)
        .expect("second search");
    assert_eq!(first.len(), 2);
    assert_eq!(
        first.iter().map(|node| &node.id).collect::<Vec<_>>(),
        second.iter().map(|node| &node.id).collect::<Vec<_>>()
    );
    assert_eq!(
        first
            .iter()
            .map(|node| node.name.as_str())
            .collect::<Vec<_>>(),
        vec!["match_a", "match_m"]
    );

    let structs = vec![
        make_node("match_struct_z", NodeKind::Struct, "z.rs", 1),
        make_node("match_struct_a", NodeKind::Struct, "a.rs", 1),
    ];
    store
        .apply_diff(
            "main",
            &GraphDiff {
                added_nodes: structs,
                ..Default::default()
            },
        )
        .expect("insert structs");
    let filtered = store
        .search_nodes_filtered("main", "match_", Some("struct"), None, 1)
        .expect("filtered search");
    assert_eq!(filtered.len(), 1);
    assert_eq!(filtered[0].name, "match_struct_a");
}

#[test]
fn list_definitions_ordered_by_line() {
    let (mut store, _dir) = tmp_store();

    let nodes = vec![
        make_node("baz", NodeKind::Function, "src/lib.rs", 20),
        make_node("foo", NodeKind::Function, "src/lib.rs", 1),
        make_node("bar", NodeKind::Struct, "src/lib.rs", 10),
    ];
    let diff = GraphDiff {
        added_nodes: nodes,
        ..Default::default()
    };
    store.apply_diff("main", &diff).expect("apply_diff");

    let defs = store
        .list_definitions("main", Path::new("src/lib.rs"))
        .expect("list_definitions");
    assert_eq!(defs.len(), 3);
    assert_eq!(defs[0].name, "foo");
    assert_eq!(defs[1].name, "bar");
    assert_eq!(defs[2].name, "baz");
}

#[test]
fn find_callers_via_calls_edge() {
    let (mut store, _dir) = tmp_store();

    let caller = make_node("announce", NodeKind::Function, "src/lib.rs", 10);
    let callee = make_node("greet", NodeKind::Method, "src/lib.rs", 1);
    let edge = Edge::call(caller.id.clone(), callee.id.clone(), 12);

    let diff = GraphDiff {
        added_nodes: vec![caller.clone(), callee],
        added_edges: vec![edge],
        ..Default::default()
    };
    store.apply_diff("main", &diff).expect("apply_diff");

    let callers = store.find_callers("main", "greet").expect("find_callers");
    assert_eq!(callers.len(), 1);
    assert_eq!(callers[0].name, "announce");
}

#[test]
fn duplicate_replacement_node_id_does_not_drop_preserved_incoming_edge() {
    let (mut store, _dir) = tmp_store();
    let caller = make_node("caller", NodeKind::Function, "src/caller.rs", 1);
    let callee = make_node("callee", NodeKind::Function, "src/callee.rs", 1);
    store
        .apply_diff(
            "main",
            &GraphDiff {
                added_nodes: vec![caller.clone(), callee.clone()],
                added_edges: vec![Edge::call(caller.id.clone(), callee.id.clone(), 3)],
                ..Default::default()
            },
        )
        .expect("apply initial graph");

    store
        .apply_diff(
            "main",
            &GraphDiff {
                removed_files: vec![PathBuf::from("src/callee.rs")],
                added_nodes: vec![callee.clone(), callee],
                ..Default::default()
            },
        )
        .expect("replace callee with duplicate node entries");

    let callers = store.find_callers("main", "callee").expect("find callers");
    assert_eq!(
        callers.len(),
        1,
        "duplicate copies of one replacement node ID are not ambiguity"
    );
    assert_eq!(callers[0].id, caller.id);
}

#[test]
fn replacement_edge_is_not_duplicated_when_already_present_in_diff() {
    let (mut store, _dir) = tmp_store();
    let caller = make_node("caller", NodeKind::Function, "src/caller.rs", 1);
    let old_callee = make_node("callee", NodeKind::Function, "src/callee.rs", 1);
    store
        .apply_diff(
            "main",
            &GraphDiff {
                added_nodes: vec![caller.clone(), old_callee.clone()],
                added_edges: vec![Edge::call(caller.id.clone(), old_callee.id.clone(), 3)],
                ..Default::default()
            },
        )
        .expect("apply initial graph");

    let replacement = make_node("callee", NodeKind::Function, "src/callee.rs", 1);
    store
        .apply_diff(
            "main",
            &GraphDiff {
                removed_files: vec![PathBuf::from("src/callee.rs")],
                added_nodes: vec![replacement.clone()],
                added_edges: vec![Edge::call(caller.id.clone(), replacement.id.clone(), 3)],
                ..Default::default()
            },
        )
        .expect("replace callee with explicit edge");

    let matching_edges = store
        .list_all_edges("main")
        .expect("list edges")
        .into_iter()
        .filter(|edge| {
            edge.src == caller.id
                && edge.dst == replacement.id
                && edge.kind == EdgeKind::Calls
                && edge.line == Some(3)
        })
        .count();
    assert_eq!(
        matching_edges, 1,
        "an edge emitted by the diff must not also be restored"
    );
}

#[test]
fn incremental_single_edge_preserves_remapping_and_skips_missing_endpoints() {
    let (mut store, _dir) = tmp_store();
    let folder = make_node("src", NodeKind::Folder, "src", 1);
    let file = make_node("lib.rs", NodeKind::File, "src/lib.rs", 1);
    store
        .apply_diff(
            "main",
            &GraphDiff {
                added_nodes: vec![folder.clone(), file.clone()],
                ..Default::default()
            },
        )
        .expect("seed endpoints");

    let parsed_folder = make_node("src", NodeKind::Folder, "src", 1);
    let edge = Edge::new(
        parsed_folder.id.clone(),
        file.id.clone(),
        EdgeKind::Contains,
    )
    .with_confidence(EdgeConfidence::Inferred);
    store
        .apply_diff(
            "main",
            &GraphDiff {
                added_nodes: vec![parsed_folder],
                added_edges: vec![edge.clone(), edge.clone()],
                ..Default::default()
            },
        )
        .expect("insert a single eligible edge after deduplication");
    let expected = Edge {
        src: folder.id,
        ..edge
    };
    assert_eq!(
        store.list_all_edges("main").expect("list edges").as_slice(),
        std::slice::from_ref(&expected)
    );

    store
        .apply_diff(
            "main",
            &GraphDiff {
                added_edges: vec![Edge::new(
                    expected.src.clone(),
                    NodeId::new(),
                    EdgeKind::Contains,
                )],
                ..Default::default()
            },
        )
        .expect("skip a single edge whose destination is absent");
    assert_eq!(
        store.list_all_edges("main").expect("list edges"),
        [expected]
    );
}

#[test]
fn incremental_single_replacement_preserves_unwritten_folder_and_caller_edges() {
    let (mut store, _dir) = tmp_store();
    let folder = make_node("src", NodeKind::Folder, "src", 1);
    let file = make_node("target.rs", NodeKind::File, "src/target.rs", 1);
    let target = make_node("target", NodeKind::Function, "src/target.rs", 2);
    let caller = make_node("caller", NodeKind::Function, "caller.rs", 1);
    let removed_source = make_node("obsolete", NodeKind::Function, "obsolete.rs", 1);
    let removed_source_id = removed_source.id.clone();
    let folder_edge = Edge::new(folder.id.clone(), file.id.clone(), EdgeKind::Contains);
    let call = Edge::call(caller.id.clone(), target.id.clone(), 3)
        .with_confidence(EdgeConfidence::Inferred);
    store
        .apply_diff(
            "main",
            &GraphDiff {
                added_edges: vec![
                    folder_edge.clone(),
                    Edge::new(file.id.clone(), target.id.clone(), EdgeKind::Contains),
                    call.clone(),
                    Edge::new(file.id.clone(), file.id.clone(), EdgeKind::References),
                    Edge::call(removed_source_id.clone(), caller.id.clone(), 8),
                ],
                added_nodes: vec![folder, file.clone(), target, caller, removed_source],
                ..Default::default()
            },
        )
        .expect("seed folder, file and incoming call");

    let replacement = make_node("target", NodeKind::Function, "src/target.rs", 5);
    let new_contains = Edge::new(file.id.clone(), replacement.id.clone(), EdgeKind::Contains);
    let expected_call = Edge {
        dst: replacement.id.clone(),
        ..call
    };
    store
        .apply_diff(
            "main",
            &GraphDiff {
                removed_files: vec![file.file.clone()],
                removed_node_ids: vec![removed_source_id],
                added_nodes: vec![file, replacement],
                added_edges: vec![folder_edge.clone(), new_contains.clone()],
                ..Default::default()
            },
        )
        .expect("replace one symbol while retaining the file");

    let edges = store.list_all_edges("main").expect("read updated edges");
    assert_eq!(edges.len(), 3);
    for expected in [folder_edge, new_contains, expected_call] {
        assert!(edges.contains(&expected), "missing edge {expected:?}");
    }
}

#[test]
fn incremental_references_survive_late_write_failure_and_reopen() {
    let (mut store, dir) = tmp_store();
    let caller = make_node("caller", NodeKind::Function, "caller.rs", 1);
    store
        .apply_diff(
            "main",
            &GraphDiff {
                added_nodes: vec![caller.clone()],
                ..Default::default()
            },
        )
        .expect("seed an empty reference table");

    // The catalog aliases both spellings. Fail after the write transaction
    // commits to verify the previous empty proof was discarded before it.
    let epoch = branch::mutation_epoch_path(store.repo_id(), "MAIN");
    std::fs::write(&epoch, "invalid").expect("inject a late failure");
    let error = store
        .apply_diff(
            "MAIN",
            &GraphDiff {
                removed_files: vec![caller.file.clone()],
                added_nodes: vec![caller.clone()],
                deferred_calls: vec![
                    (caller.id.clone(), "first_target".into(), 3),
                    (caller.id.clone(), "second_target".into(), 4),
                ],
                ..Default::default()
            },
        )
        .expect_err("invalid epoch must fail");
    assert!(
        error.to_string().contains("corrupt mutation epoch"),
        "{error}"
    );
    assert!(
        !branch::mutation_marker_path(store.repo_id(), "main").exists(),
        "the graph committed; only the epoch write failed"
    );
    store
        .list_reference_facts("main")
        .expect("committed graph stays readable");
    std::fs::remove_file(epoch).expect("remove the injected failure");

    for name in ["first_target", "second_target"] {
        if name == "second_target" {
            drop(store);
            store = KuzuGraphStore::open(dir.path()).expect("reopen existing graph");
        }
        store
            .apply_diff(
                "main",
                &GraphDiff {
                    added_nodes: vec![make_node(name, NodeKind::Function, "target.rs", 1)],
                    ..Default::default()
                },
            )
            .expect("add a definition without new reference facts");
        let callers = store
            .find_callers("main", name)
            .expect("read resolved callers");
        assert_eq!(callers.as_slice(), std::slice::from_ref(&caller));
    }
}

#[test]
fn singleton_reference_reconciliation_keeps_one_call_and_other_edge_kinds() {
    let (mut store, _dir) = tmp_store();
    let name = r"callee's\name";
    let caller = make_node("caller", NodeKind::Function, "src/caller.rs", 1);
    let old_target = make_node(name, NodeKind::Function, "src/target.rs", 1);
    store
        .apply_diff(
            "main",
            &GraphDiff {
                added_nodes: vec![caller.clone(), old_target.clone()],
                added_edges: vec![Edge::new(
                    caller.id.clone(),
                    old_target.id,
                    EdgeKind::References,
                )],
                deferred_calls: vec![(caller.id.clone(), name.to_owned(), 3)],
                ..Default::default()
            },
        )
        .expect("seed a caller with one stored call fact");

    let replacement = make_node(name, NodeKind::Function, "src/target.rs", 5);
    store
        .apply_diff(
            "main",
            &GraphDiff {
                removed_files: vec![replacement.file.clone()],
                added_nodes: vec![replacement.clone()],
                ..Default::default()
            },
        )
        .expect("replace target and reconcile its incoming edges");

    let edges = store.list_all_edges("main").expect("read reconciled edges");
    let expected_call = Edge::call(caller.id.clone(), replacement.id.clone(), 3)
        .with_confidence(EdgeConfidence::Inferred);
    let expected_reference = Edge::new(caller.id, replacement.id, EdgeKind::References);
    assert_eq!(edges.len(), 2);
    assert!(edges.contains(&expected_call), "edges={edges:?}");
    assert!(edges.contains(&expected_reference), "edges={edges:?}");
}

#[test]
fn delete_file_removes_nodes() {
    let (mut store, _dir) = tmp_store();

    let node = make_node("old_fn", NodeKind::Function, "src/old.rs", 1);
    let add_diff = GraphDiff {
        added_nodes: vec![node],
        ..Default::default()
    };
    store.apply_diff("main", &add_diff).expect("apply_diff");

    assert_eq!(
        store.lookup_symbol("main", "old_fn", false).unwrap().len(),
        1
    );

    let del_diff = GraphDiff {
        removed_files: vec![PathBuf::from("src/old.rs")],
        ..Default::default()
    };
    store
        .apply_diff("main", &del_diff)
        .expect("apply_diff remove");

    assert_eq!(
        store.lookup_symbol("main", "old_fn", false).unwrap().len(),
        0
    );
}

#[test]
fn removed_paths_never_delete_folders_and_ignore_extensions() {
    let (mut store, _dir) = tmp_store();
    let folder = make_node("v1.2", NodeKind::Folder, "v1.2", 1);
    let extensionless = make_node("build_rule", NodeKind::Function, "Makefile", 1);
    let setup = GraphDiff {
        added_nodes: vec![folder.clone(), extensionless],
        ..GraphDiff::default()
    };
    store.apply_diff("main", &setup).expect("seed");
    let removal = GraphDiff {
        removed_files: vec![PathBuf::from("v1.2"), PathBuf::from("Makefile")],
        ..GraphDiff::default()
    };
    store.apply_diff("main", &removal).expect("remove");
    let remaining = store.list_all_nodes("main").expect("list");
    assert_eq!(remaining.len(), 1, "{remaining:?}");
    assert_eq!(remaining[0].id, folder.id);
}

#[test]
fn removed_file_prunes_empty_ancestors_and_keeps_sibling_folder() {
    let (mut store, _dir) = tmp_store();
    let src = make_node("src", NodeKind::Folder, "src", 1);
    let a = make_node("a", NodeKind::Folder, "src/a", 1);
    let b = make_node("b", NodeKind::Folder, "src/a/b", 1);
    let b_dup = make_node("b", NodeKind::Folder, "src/a/b", 1);
    let c = make_node("c", NodeKind::Folder, "src/c", 1);
    let x = make_node("x.rs", NodeKind::File, "src/a/b/x.rs", 1);
    let y = make_node("y.rs", NodeKind::File, "src/c/y.rs", 1);
    let contains = |p: &Node, ch: &Node| Edge::new(p.id.clone(), ch.id.clone(), EdgeKind::Contains);
    let setup = GraphDiff {
        added_edges: vec![
            contains(&src, &a),
            contains(&src, &c),
            contains(&a, &b),
            contains(&a, &b_dup),
            contains(&b, &x),
            contains(&b_dup, &x),
            contains(&c, &y),
        ],
        added_nodes: vec![src.clone(), a, b, b_dup, c.clone(), x, y.clone()],
        ..GraphDiff::default()
    };
    store.apply_diff("main", &setup).expect("seed");
    let removal = GraphDiff {
        removed_files: vec![PathBuf::from("src/a/b/x.rs")],
        ..GraphDiff::default()
    };
    store.apply_diff("main", &removal).expect("remove");
    let mut ids: Vec<_> = store
        .list_all_nodes("main")
        .expect("list")
        .into_iter()
        .map(|n| n.id)
        .collect();
    ids.sort_by_key(|id| id.as_str());
    let mut expected = vec![src.id, c.id, y.id];
    expected.sort_by_key(|id| id.as_str());
    assert_eq!(ids, expected);
}

#[test]
fn duplicate_folders_at_one_path_share_one_prune_snapshot() {
    let (mut store, _dir) = tmp_store();
    let src = make_node("src", NodeKind::Folder, "src", 1);
    let first = make_node("first", NodeKind::Folder, "src/nested", 1);
    let second = make_node("second", NodeKind::Folder, "src/nested", 1);
    let file = make_node("file.rs", NodeKind::File, "src/nested/file.rs", 1);
    let contains = |parent: &Node, child: &Node| {
        Edge::new(parent.id.clone(), child.id.clone(), EdgeKind::Contains)
    };
    store
        .apply_diff(
            "main",
            &GraphDiff {
                added_edges: vec![
                    contains(&src, &first),
                    contains(&first, &second),
                    contains(&second, &file),
                ],
                added_nodes: vec![src.clone(), first.clone(), second.clone(), file.clone()],
                ..Default::default()
            },
        )
        .expect("seed existing noncanonical containment");
    assert_eq!(store.list_all_nodes("main").expect("seeded nodes").len(), 4);
    store
        .apply_diff(
            "main",
            &GraphDiff {
                removed_files: vec![file.file],
                ..Default::default()
            },
        )
        .expect("remove file");
    let ids = store
        .list_all_nodes("main")
        .expect("pruned nodes")
        .into_iter()
        .map(|node| node.id)
        .collect::<std::collections::HashSet<_>>();
    assert_eq!(ids, [src.id, first.id].into_iter().collect());
}

#[test]
fn last_indexed_sha_round_trip() {
    let (mut store, _dir) = tmp_store();

    assert!(store.last_indexed_sha("main").unwrap().is_none());

    store
        .set_last_indexed_sha("main", "abc123")
        .expect("set sha");
    assert_eq!(
        store.last_indexed_sha("main").unwrap().as_deref(),
        Some("abc123")
    );
    assert!(!store.working_tree_dirty("main").unwrap());
    store.set_working_tree_dirty("main", true).unwrap();
    assert!(store.working_tree_dirty("main").unwrap());
    assert!(!store.working_tree_dirty("feature").unwrap());
    assert_eq!(
        store.last_indexed_sha("main").unwrap().as_deref(),
        Some("abc123")
    );
    store.set_working_tree_dirty("main", false).unwrap();
    assert!(!store.working_tree_dirty("main").unwrap());
}

#[test]
fn paged_graph_reads_are_stable_and_complete() {
    let (mut store, _dir) = tmp_store();
    let nodes = vec![
        make_node("alpha", NodeKind::Function, "src/lib.rs", 1),
        make_node("beta", NodeKind::Function, "src/lib.rs", 10),
        make_node("gamma", NodeKind::Function, "src/lib.rs", 20),
    ];
    let edges = vec![
        Edge::call(nodes[0].id.clone(), nodes[1].id.clone(), 3),
        Edge::call(nodes[1].id.clone(), nodes[2].id.clone(), 12),
    ];
    store
        .apply_diff(
            "main",
            &GraphDiff {
                added_nodes: nodes,
                added_edges: edges,
                ..Default::default()
            },
        )
        .expect("apply graph");

    let first_nodes = store.list_nodes_page("main", 0, 2).expect("first nodes");
    let second_nodes = store.list_nodes_page("main", 2, 2).expect("second nodes");
    assert_eq!(first_nodes.len(), 2);
    assert_eq!(second_nodes.len(), 1);
    assert!(first_nodes[0].id.as_str() < first_nodes[1].id.as_str());

    let first_edge = store.list_edges_page("main", 0, 1).expect("first edge");
    let second_edge = store.list_edges_page("main", 1, 1).expect("second edge");
    assert_eq!(first_edge.len(), 1);
    assert_eq!(second_edge.len(), 1);
    assert_ne!(first_edge[0].src, second_edge[0].src);
}

#[test]
fn bounded_exact_neighborhood_respects_direction_and_limit() {
    let (mut store, _dir) = tmp_store();
    let seed = make_node("seed", NodeKind::Function, "src/lib.rs", 1);
    let incoming = make_node("incoming", NodeKind::Function, "src/lib.rs", 10);
    let outgoing = make_node("outgoing", NodeKind::Function, "src/lib.rs", 20);
    store
        .apply_diff(
            "main",
            &GraphDiff {
                added_nodes: vec![seed.clone(), incoming.clone(), outgoing.clone()],
                added_edges: vec![
                    Edge::call(incoming.id.clone(), seed.id.clone(), 12),
                    Edge::call(seed.id.clone(), outgoing.id.clone(), 3),
                ],
                ..Default::default()
            },
        )
        .expect("apply graph");

    let inbound = store
        .get_neighborhood_by_id("main", &seed.id.as_str(), "in", 10)
        .expect("inbound neighborhood");
    assert_eq!(inbound.edges.len(), 1);
    assert_eq!(inbound.edges[0].src, incoming.id);

    let limited = store
        .get_neighborhood_by_id("main", &seed.id.as_str(), "both", 1)
        .expect("limited neighborhood");
    assert_eq!(limited.edges.len(), 1);
    assert_eq!(limited.nodes.len(), 2);
}

#[test]
fn apply_diff_bumps_mutation_epoch_on_empty_and_incremental_paths() {
    let (mut store, _dir) = tmp_store();
    assert_eq!(store.mutation_epoch("main").expect("initial epoch"), 0);

    // First apply hits the empty-table bulk_apply fast path.
    let first = make_node("alpha", NodeKind::Function, "src/lib.rs", 1);
    store
        .apply_diff(
            "main",
            &GraphDiff {
                added_nodes: vec![first],
                ..Default::default()
            },
        )
        .expect("bulk apply");
    let after_bulk = store.mutation_epoch("main").expect("epoch after bulk");
    assert!(
        after_bulk > 0,
        "empty-table apply_diff fast path must bump mutation_epoch"
    );
    assert!(!store
        .mutation_interrupted("main")
        .expect("after bulk apply"));

    // Second apply hits the incremental path.
    let second = make_node("beta", NodeKind::Function, "src/other.rs", 1);
    store
        .apply_diff(
            "main",
            &GraphDiff {
                added_nodes: vec![second],
                ..Default::default()
            },
        )
        .expect("incremental apply");
    let after_inc = store
        .mutation_epoch("main")
        .expect("epoch after incremental");
    assert!(
        after_inc > after_bulk,
        "incremental apply_diff must advance mutation_epoch ({after_inc} <= {after_bulk})"
    );
    assert!(!store
        .mutation_interrupted("main")
        .expect("after incremental apply"));
}

#[test]
fn branch_diff_detects_added_and_removed_nodes() {
    let (mut store, _dir) = tmp_store();

    let node_a = make_node("shared", NodeKind::Function, "src/lib.rs", 1);
    let node_b = make_node("only_main", NodeKind::Function, "src/lib.rs", 10);
    let node_c = make_node("only_feat", NodeKind::Function, "src/lib.rs", 20);

    // main has shared + only_main
    let main_diff = GraphDiff {
        added_nodes: vec![node_a.clone(), node_b.clone()],
        added_edges: vec![Edge::call(node_a.id.clone(), node_b.id.clone(), 3)],
        ..Default::default()
    };
    store.apply_diff("main", &main_diff).expect("apply main");

    // feat has shared + only_feat
    let feat_diff = GraphDiff {
        added_nodes: vec![node_a.clone(), node_c.clone()],
        added_edges: vec![Edge::call(node_a.id.clone(), node_c.id.clone(), 4)],
        ..Default::default()
    };
    store
        .apply_diff("feat/new", &feat_diff)
        .expect("apply feat");

    let diff = store.branch_diff("main", "feat/new").expect("branch_diff");

    // only_feat is in feat but not main → added
    assert!(diff.added_nodes.iter().any(|n| n.name == "only_feat"));
    // only_main is in main but not feat → removed
    assert!(!diff.removed_node_ids.is_empty());
    assert_eq!(diff.added_edges.len(), 1);
    assert_eq!(diff.added_edges[0].dst, node_c.id);
    assert_eq!(diff.removed_edges.len(), 1);
    assert_eq!(diff.removed_edges[0].1, node_b.id);
}

#[test]
fn schema_mismatch_requires_explicit_initialization_before_rebuild() {
    let repo = tempfile::tempdir().expect("repo tempdir");
    let repo_id = branch::repo_id(repo.path());
    let db_path = branch::db_path(&repo_id);
    std::fs::create_dir_all(db_path.parent().expect("data parent")).expect("create data dir");
    std::fs::write(&db_path, b"existing graph data").expect("fake existing graph");
    branch::write_schema_version(&repo_id, SCHEMA_VERSION.saturating_sub(1))
        .expect("old schema marker");

    let error = KuzuGraphStore::open(repo.path())
        .err()
        .expect("ordinary open must reject incompatible schema");
    assert!(error.to_string().contains("run `gcx init`"));
    assert_eq!(
        std::fs::read(&db_path).expect("preserved graph"),
        b"existing graph data"
    );

    let store = KuzuGraphStore::open_for_init(repo.path()).expect("explicit rebuild");
    drop(store);
    assert_eq!(branch::read_schema_version(&repo_id), SCHEMA_VERSION);
    branch::wipe_repo_data(&repo_id).expect("clean test data");
}

#[test]
fn full_index_bulk_reconciliation_matches_incremental_cypher_path() {
    let dir_bulk = tempfile::tempdir().expect("bulk tempdir");
    let dir_incr = tempfile::tempdir().expect("incr tempdir");
    let bulk_repo_id = branch::repo_id(dir_bulk.path());
    let incr_repo_id = branch::repo_id(dir_incr.path());
    let mut store_bulk = KuzuGraphStore::open_for_init(dir_bulk.path()).expect("open bulk");
    let mut store_incr = KuzuGraphStore::open_for_init(dir_incr.path()).expect("open incr");

    let mod_caller = make_node("mod_a", NodeKind::Module, "src/a.rs", 1);
    let caller = make_node("caller", NodeKind::Function, "src/a.rs", 5);
    let target_rs = make_node("helper", NodeKind::Function, "src/b.rs", 1);
    let target_py = make_node("helper", NodeKind::Function, "scripts/b.py", 1);
    let unimported = make_node("local_only", NodeKind::Function, "src/c.rs", 1);
    let widget_type = make_node("Widget", NodeKind::Struct, "src/types.rs", 1);

    let full_diff = GraphDiff {
        added_nodes: vec![
            mod_caller.clone(),
            caller.clone(),
            target_rs.clone(),
            target_py.clone(),
            unimported.clone(),
            widget_type.clone(),
        ],
        // Include a pre-existing Inferred edge that reconciliation must upgrade
        // to Resolved once the Imports fact is reconciled.
        added_edges: vec![Edge {
            src: caller.id.clone(),
            dst: target_rs.id.clone(),
            kind: EdgeKind::Calls,
            line: Some(10),
            confidence: gitcortex_core::schema::EdgeConfidence::Inferred,
        }],
        deferred_imports: vec![(mod_caller.id.clone(), "helper".into())],
        deferred_calls: vec![
            (caller.id.clone(), "helper".into(), 10),
            (caller.id.clone(), "helper".into(), 25),
            (caller.id.clone(), "local_only".into(), 30),
            (caller.id.clone(), "future_fn".into(), 40),
        ],
        deferred_uses: vec![(caller.id.clone(), "Widget".into())],
        ..Default::default()
    };

    // Store A: fresh empty branch takes the in-memory + CSV COPY bulk path.
    store_bulk
        .apply_diff("main", &full_diff)
        .expect("bulk apply_diff");

    // Store B: seed with an unrelated sentinel node first so the second diff
    // runs through the non-empty Cypher persist_reference_facts +
    // reconcile_reference_names path.
    let sentinel = make_node("sentinel", NodeKind::Function, "src/sentinel.rs", 1);
    store_incr
        .apply_diff(
            "main",
            &GraphDiff {
                added_nodes: vec![sentinel.clone()],
                ..Default::default()
            },
        )
        .expect("seed sentinel");
    let mut incr_diff = full_diff.clone();
    incr_diff.removed_node_ids.push(sentinel.id.clone());
    store_incr
        .apply_diff("main", &incr_diff)
        .expect("incremental apply_diff");

    let collect_edges = |store: &KuzuGraphStore| {
        let mut edges = store
            .list_edges_page("main", 0, 500)
            .expect("list_edges_page")
            .into_iter()
            .map(|e| {
                (
                    e.src.as_str(),
                    e.dst.as_str(),
                    e.kind.to_string(),
                    e.line,
                    e.confidence.to_string(),
                )
            })
            .collect::<Vec<_>>();
        edges.sort();
        edges
    };

    let bulk_edges = collect_edges(&store_bulk);
    let incr_edges = collect_edges(&store_incr);
    assert_eq!(bulk_edges, incr_edges);

    // Sanity-check key properties:
    // - Both call-site lines (10, 25) to Rust `helper` are Resolved.
    // - Python `helper` was excluded by language scoping.
    // - Unimported `local_only` is Inferred.
    // - `Widget` Uses edge exists.
    assert!(bulk_edges.iter().any(|(_, dst, k, ln, cf)| {
        dst == &target_rs.id.as_str() && k == "calls" && *ln == Some(10) && cf == "resolved"
    }));
    assert!(bulk_edges.iter().any(|(_, dst, k, ln, cf)| {
        dst == &target_rs.id.as_str() && k == "calls" && *ln == Some(25) && cf == "resolved"
    }));
    assert!(!bulk_edges
        .iter()
        .any(|(_, dst, _, _, _)| dst == &target_py.id.as_str()));
    assert!(bulk_edges.iter().any(|(_, dst, k, ln, cf)| {
        dst == &unimported.id.as_str() && k == "calls" && *ln == Some(30) && cf == "inferred"
    }));
    assert!(bulk_edges
        .iter()
        .any(|(_, dst, k, _, _)| { dst == &widget_type.id.as_str() && k == "uses" }));

    // Verify raw reference facts loaded via COPY refs.csv reconcile on a later
    // incremental edit when `future_fn` is introduced in a new file.
    let future_fn = make_node("future_fn", NodeKind::Function, "src/future.rs", 1);
    store_bulk
        .apply_diff(
            "main",
            &GraphDiff {
                added_nodes: vec![future_fn.clone()],
                ..Default::default()
            },
        )
        .expect("incremental add future_fn");
    let callers = store_bulk
        .find_callers("main", "future_fn")
        .expect("find_callers");
    assert_eq!(callers.len(), 1);
    assert_eq!(callers[0].id, caller.id);
    let updated_edges = collect_edges(&store_bulk);
    assert!(updated_edges.iter().any(|(src, dst, k, ln, _)| {
        src == &caller.id.as_str()
            && dst == &future_fn.id.as_str()
            && k == "calls"
            && *ln == Some(40)
    }));

    drop(store_bulk);
    drop(store_incr);
    branch::wipe_repo_data(&bulk_repo_id).expect("clean bulk test data");
    branch::wipe_repo_data(&incr_repo_id).expect("clean incr test data");
}

#[test]
fn incremental_file_edit_preserves_repeated_incoming_calls_and_import_verification() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo_id = branch::repo_id(dir.path());
    let mut store = KuzuGraphStore::open(dir.path()).expect("open store");

    let caller = make_node("run_all", NodeKind::Function, "src/caller.rs", 1);
    let target = make_node("target_fn", NodeKind::Function, "src/target.rs", 1);
    let util = make_node("util_fn", NodeKind::Function, "src/util.rs", 1);
    let util_inferred = make_node("other_fn", NodeKind::Function, "src/util.rs", 10);

    // Seed graph so `caller` imports and calls `target_fn` on two lines.
    store
        .apply_diff(
            "main",
            &GraphDiff {
                added_nodes: vec![
                    caller.clone(),
                    target.clone(),
                    util.clone(),
                    util_inferred.clone(),
                ],
                deferred_imports: vec![(caller.id.clone(), "target_fn".to_owned())],
                deferred_calls: vec![
                    (caller.id.clone(), "target_fn".to_owned(), 10),
                    (caller.id.clone(), "target_fn".to_owned(), 20),
                ],
                ..Default::default()
            },
        )
        .expect("initial index");

    // Incrementally replace `src/target.rs`: keep `target_fn`, add `helper_fn`
    // which imports `util_fn` and calls both `util_fn` (import-verified) and
    // `other_fn` (inferred).
    let helper = make_node("helper_fn", NodeKind::Function, "src/target.rs", 25);
    store
        .apply_diff(
            "main",
            &GraphDiff {
                removed_files: vec![PathBuf::from("src/target.rs")],
                added_nodes: vec![target.clone(), helper.clone()],
                deferred_imports: vec![(helper.id.clone(), "util_fn".to_owned())],
                deferred_calls: vec![
                    (helper.id.clone(), "util_fn".to_owned(), 28),
                    (helper.id.clone(), "other_fn".to_owned(), 30),
                ],
                ..Default::default()
            },
        )
        .expect("incremental update");

    let edges = store
        .list_edges_page("main", 0, 500)
        .expect("list_edges_page");
    let incoming_call_lines: Vec<(Option<u32>, String)> = edges
        .iter()
        .filter(|e| e.src == caller.id && e.dst == target.id && e.kind == EdgeKind::Calls)
        .map(|e| (e.line, e.confidence.to_string()))
        .collect();
    assert_eq!(incoming_call_lines.len(), 2);
    assert!(incoming_call_lines.contains(&(Some(10), "resolved".to_owned())));
    assert!(incoming_call_lines.contains(&(Some(20), "resolved".to_owned())));

    let util_call = edges
        .iter()
        .find(|e| e.src == helper.id && e.dst == util.id && e.kind == EdgeKind::Calls)
        .expect("helper -> util_fn call edge");
    assert_eq!(util_call.line, Some(28));
    assert_eq!(
        util_call.confidence.to_string(),
        "resolved",
        "edges={edges:?}"
    );

    let other_call = edges
        .iter()
        .find(|e| e.src == helper.id && e.dst == util_inferred.id && e.kind == EdgeKind::Calls)
        .expect("helper -> other_fn call edge");
    assert_eq!(other_call.line, Some(30));
    assert_eq!(other_call.confidence.to_string(), "inferred");

    drop(store);
    branch::wipe_repo_data(&repo_id).expect("clean test data");
}

#[test]
fn go_package_qualified_calls_stay_in_their_package_on_every_store_path() {
    let dir_bulk = tempfile::tempdir().expect("bulk tempdir");
    let dir_incr = tempfile::tempdir().expect("incr tempdir");
    let repo_ids = [
        branch::repo_id(dir_bulk.path()),
        branch::repo_id(dir_incr.path()),
    ];
    let mut store_bulk = KuzuGraphStore::open_for_init(dir_bulk.path()).expect("open bulk");
    let mut store_incr = KuzuGraphStore::open_for_init(dir_incr.path()).expect("open incr");

    let auth = make_node("Validate", NodeKind::Function, "auth/auth.go", 2);
    let billing = make_node("Validate", NodeKind::Function, "billing/billing.go", 2);
    let login = make_node("Login", NodeKind::Function, "app/login.go", 3);
    let bill = make_node("Bill", NodeKind::Function, "app/bill.go", 3);
    let full_diff = GraphDiff {
        added_nodes: vec![auth.clone(), login.clone(), bill.clone()],
        deferred_calls: vec![
            (login.id.clone(), "//auth.Validate".into(), 3),
            (bill.id.clone(), "//billing.Validate".into(), 3),
            (bill.id.clone(), "//vendor/fmt.Println".into(), 4),
        ],
        ..Default::default()
    };
    store_bulk.apply_diff("main", &full_diff).expect("bulk");
    let sentinel = make_node("sentinel", NodeKind::Function, "sentinel.go", 1);
    store_incr
        .apply_diff(
            "main",
            &GraphDiff {
                added_nodes: vec![sentinel.clone()],
                ..Default::default()
            },
        )
        .expect("seed sentinel");
    let mut incr_diff = full_diff.clone();
    incr_diff.removed_node_ids.push(sentinel.id.clone());
    store_incr.apply_diff("main", &incr_diff).expect("incr");

    // The billing package appears later: stored `//billing.Validate` facts must
    // reconcile against it and never against `//auth.Validate`.
    for store in [&mut store_bulk, &mut store_incr] {
        store
            .apply_diff(
                "main",
                &GraphDiff {
                    added_nodes: vec![billing.clone()],
                    ..Default::default()
                },
            )
            .expect("add billing");
        let calls: Vec<(String, String, String)> = store
            .list_edges_page("main", 0, 500)
            .expect("edges")
            .into_iter()
            .filter(|e| e.kind == EdgeKind::Calls)
            .map(|e| (e.src.as_str(), e.dst.as_str(), e.confidence.to_string()))
            .collect();
        let mut want = vec![
            (login.id.as_str(), auth.id.as_str(), "resolved".to_owned()),
            (bill.id.as_str(), billing.id.as_str(), "resolved".to_owned()),
        ];
        want.sort();
        let mut calls = calls;
        calls.sort();
        assert_eq!(calls, want);
    }

    drop(store_bulk);
    drop(store_incr);
    for repo_id in repo_ids {
        branch::wipe_repo_data(&repo_id).expect("clean test data");
    }
}

#[test]
fn go_local_call_survives_a_qualified_fact_with_the_same_leaf_name() {
    let dir_bulk = tempfile::tempdir().expect("bulk tempdir");
    let dir_incr = tempfile::tempdir().expect("incr tempdir");
    let repo_ids = [
        branch::repo_id(dir_bulk.path()),
        branch::repo_id(dir_incr.path()),
    ];
    let mut store_bulk = KuzuGraphStore::open_for_init(dir_bulk.path()).expect("open bulk");
    let mut store_incr = KuzuGraphStore::open_for_init(dir_incr.path()).expect("open incr");

    let local = make_node("Validate", NodeKind::Function, "auth/check.go", 2);
    let check = make_node("Check", NodeKind::Function, "auth/check.go", 4);
    let billing = make_node("Validate", NodeKind::Function, "billing/billing.go", 2);
    let diff = GraphDiff {
        added_nodes: vec![local.clone(), check.clone(), billing.clone()],
        // Same-file calls are parser-direct edges with no reference fact.
        added_edges: vec![Edge::call(check.id.clone(), local.id.clone(), 5)],
        deferred_calls: vec![(check.id.clone(), "//billing.Validate".into(), 6)],
        ..Default::default()
    };
    store_bulk.apply_diff("main", &diff).expect("bulk");
    let sentinel = make_node("sentinel", NodeKind::Function, "sentinel.go", 1);
    store_incr
        .apply_diff(
            "main",
            &GraphDiff {
                added_nodes: vec![sentinel.clone()],
                ..Default::default()
            },
        )
        .expect("seed sentinel");
    let mut incr_diff = diff.clone();
    incr_diff.removed_node_ids.push(sentinel.id.clone());
    store_incr.apply_diff("main", &incr_diff).expect("incr");

    let mut want = vec![
        (
            check.id.as_str(),
            local.id.as_str(),
            Some(5),
            "extracted".to_owned(),
        ),
        (
            check.id.as_str(),
            billing.id.as_str(),
            Some(6),
            "resolved".to_owned(),
        ),
    ];
    want.sort();
    for store in [&store_bulk, &store_incr] {
        let mut calls: Vec<_> = store
            .list_edges_page("main", 0, 500)
            .expect("edges")
            .into_iter()
            .filter(|e| e.kind == EdgeKind::Calls)
            .map(|e| {
                (
                    e.src.as_str(),
                    e.dst.as_str(),
                    e.line,
                    e.confidence.to_string(),
                )
            })
            .collect();
        calls.sort();
        assert_eq!(calls, want);
    }

    drop(store_bulk);
    drop(store_incr);
    for repo_id in repo_ids {
        branch::wipe_repo_data(&repo_id).expect("clean test data");
    }
}

#[test]
fn bare_fact_reconcile_keeps_qualified_sibling_edges() {
    let dir_bulk = tempfile::tempdir().expect("bulk tempdir");
    let dir_incr = tempfile::tempdir().expect("incr tempdir");
    let repo_ids = [
        branch::repo_id(dir_bulk.path()),
        branch::repo_id(dir_incr.path()),
    ];
    let mut store_bulk = KuzuGraphStore::open_for_init(dir_bulk.path()).expect("open bulk");
    let mut store_incr = KuzuGraphStore::open_for_init(dir_incr.path()).expect("open incr");

    let charge = make_node("Charge", NodeKind::Function, "billing/a.go", 2);
    let old_local = make_node("Validate", NodeKind::Function, "billing/b.go", 2);
    let new_local = make_node("Validate", NodeKind::Function, "billing/b.go", 4);
    let auth = make_node("Validate", NodeKind::Function, "auth/auth.go", 2);
    let calls = vec![
        (charge.id.clone(), "Validate".to_owned(), 3),
        (charge.id.clone(), "//auth.Validate".to_owned(), 4),
    ];
    store_incr
        .apply_diff(
            "main",
            &GraphDiff {
                added_nodes: vec![charge.clone(), old_local.clone(), auth.clone()],
                deferred_calls: calls.clone(),
                ..Default::default()
            },
        )
        .expect("initial");
    // Re-create b.go's Validate: only facts naming `Validate` reconcile.
    store_incr
        .apply_diff(
            "main",
            &GraphDiff {
                removed_files: vec![PathBuf::from("billing/b.go")],
                added_nodes: vec![new_local.clone()],
                ..Default::default()
            },
        )
        .expect("edit b.go");
    store_bulk
        .apply_diff(
            "main",
            &GraphDiff {
                added_nodes: vec![charge.clone(), new_local.clone(), auth.clone()],
                deferred_calls: calls,
                ..Default::default()
            },
        )
        .expect("bulk");

    let calls_of = |store: &KuzuGraphStore| {
        let mut calls: Vec<_> = store
            .list_edges_page("main", 0, 500)
            .expect("edges")
            .into_iter()
            .filter(|e| e.kind == EdgeKind::Calls)
            .map(|e| {
                (
                    e.src.as_str(),
                    e.dst.as_str(),
                    e.line,
                    e.confidence.to_string(),
                )
            })
            .collect();
        calls.sort();
        calls
    };
    let incremental = calls_of(&store_incr);
    assert!(
        incremental.contains(&(
            charge.id.as_str(),
            auth.id.as_str(),
            Some(4),
            "resolved".to_owned()
        )),
        "{incremental:?}"
    );
    assert!(
        incremental
            .iter()
            .any(|(_, dst, ln, _)| dst == &new_local.id.as_str() && *ln == Some(3)),
        "{incremental:?}"
    );
    assert_eq!(incremental, calls_of(&store_bulk));

    drop(store_bulk);
    drop(store_incr);
    for repo_id in repo_ids {
        branch::wipe_repo_data(&repo_id).expect("clean test data");
    }
}
type EdgeTuple = (String, String, String, Option<u32>, String);

fn sorted_graph(store: &KuzuGraphStore) -> (Vec<Node>, Vec<EdgeTuple>) {
    let mut nodes = store.list_all_nodes("main").expect("list nodes");
    nodes.sort_by_key(|n| n.id.as_str());
    let mut edges = store
        .list_all_edges("main")
        .expect("list edges")
        .into_iter()
        .map(|e| {
            (
                e.src.as_str(),
                e.dst.as_str(),
                e.kind.to_string(),
                e.line,
                e.confidence.to_string(),
            )
        })
        .collect::<Vec<_>>();
    edges.sort();
    (nodes, edges)
}

#[test]
fn incremental_rename_matches_fresh_full_index() {
    let dir_incr = tempfile::tempdir().expect("incr tempdir");
    let dir_full = tempfile::tempdir().expect("full tempdir");
    let incr_repo_id = branch::repo_id(dir_incr.path());
    let full_repo_id = branch::repo_id(dir_full.path());
    let mut store_incr = KuzuGraphStore::open(dir_incr.path()).expect("open incr");
    let mut store_full = KuzuGraphStore::open(dir_full.path()).expect("open full");

    let src = make_node("src", NodeKind::Folder, "src", 1);
    let gone = make_node("gone", NodeKind::Folder, "src/gone", 1);
    let gone_file = make_node("x.rs", NodeKind::File, "src/gone/x.rs", 1);
    let file_a = make_node("a.rs", NodeKind::File, "src/a.rs", 1);
    let file_b = make_node("b.rs", NodeKind::File, "src/b.rs", 1);
    let old_fn = make_node("old_name", NodeKind::Function, "src/a.rs", 2);
    let caller = make_node("caller", NodeKind::Function, "src/b.rs", 2);
    let widget = make_node("Widget", NodeKind::Struct, "src/b.rs", 20);
    let mut new_fn = make_node("new_name", NodeKind::Function, "src/a.rs", 2);
    new_fn.metadata.definition.signature = "fn new_name(s: &str)".into();
    new_fn.metadata.definition.body = "fn new_name(s: &str) {\n\tlet q = 'x'; // \\ \"\n}".into();
    new_fn.metadata.generic_bounds = vec!["T: Clone".into(), "U: 'static".into()];
    let contains = |p: &Node, c: &Node| Edge::new(p.id.clone(), c.id.clone(), EdgeKind::Contains);

    store_incr
        .apply_diff(
            "main",
            &GraphDiff {
                added_nodes: vec![
                    src.clone(),
                    gone.clone(),
                    gone_file.clone(),
                    file_a.clone(),
                    file_b.clone(),
                    old_fn.clone(),
                    caller.clone(),
                    widget.clone(),
                ],
                added_edges: vec![
                    contains(&src, &gone),
                    contains(&gone, &gone_file),
                    contains(&src, &file_a),
                    contains(&src, &file_b),
                    contains(&file_a, &old_fn),
                    contains(&file_b, &caller),
                    contains(&file_b, &widget),
                    Edge::new(caller.id.clone(), widget.id.clone(), EdgeKind::Uses),
                ],
                deferred_calls: vec![(caller.id.clone(), "old_name".into(), 3)],
                ..Default::default()
            },
        )
        .expect("seed");

    // Re-index src/a.rs with `old_name` renamed to `new_name`, delete
    // src/gone/x.rs, and drop one explicit edge. The re-emitted folder carries
    // a fresh ID that must remap onto the stored one.
    let src_reemitted = make_node("src", NodeKind::Folder, "src", 1);
    store_incr
        .apply_diff(
            "main",
            &GraphDiff {
                removed_files: vec![PathBuf::from("src/a.rs"), PathBuf::from("src/gone/x.rs")],
                removed_edges: vec![
                    (caller.id.clone(), widget.id.clone(), EdgeKind::Uses),
                    (file_a.id.clone(), old_fn.id.clone(), EdgeKind::Contains),
                ],
                added_nodes: vec![src_reemitted.clone(), file_a.clone(), new_fn.clone()],
                added_edges: vec![
                    contains(&src_reemitted, &file_a),
                    contains(&file_a, &new_fn),
                ],
                deferred_calls: vec![(new_fn.id.clone(), "caller".into(), 4)],
                ..Default::default()
            },
        )
        .expect("incremental rename");

    store_full
        .apply_diff(
            "main",
            &GraphDiff {
                added_nodes: vec![
                    src.clone(),
                    file_a.clone(),
                    file_b.clone(),
                    new_fn.clone(),
                    caller.clone(),
                    widget.clone(),
                ],
                added_edges: vec![
                    contains(&src, &file_a),
                    contains(&src, &file_b),
                    contains(&file_a, &new_fn),
                    contains(&file_b, &caller),
                    contains(&file_b, &widget),
                ],
                deferred_calls: vec![
                    (caller.id.clone(), "old_name".into(), 3),
                    (new_fn.id.clone(), "caller".into(), 4),
                ],
                ..Default::default()
            },
        )
        .expect("full index");

    let (incr_nodes, incr_edges) = sorted_graph(&store_incr);
    let (full_nodes, full_edges) = sorted_graph(&store_full);
    assert_eq!(incr_nodes, full_nodes);
    assert_eq!(incr_edges, full_edges);
    let stored_new = incr_nodes
        .iter()
        .find(|n| n.id == new_fn.id)
        .expect("renamed node stored");
    assert_eq!(
        stored_new.metadata.definition.body,
        new_fn.metadata.definition.body
    );
    assert!(incr_edges.iter().any(|(s, d, k, ln, _)| {
        s == &new_fn.id.as_str() && d == &caller.id.as_str() && k == "calls" && *ln == Some(4)
    }));

    drop(store_incr);
    drop(store_full);
    branch::wipe_repo_data(&incr_repo_id).expect("clean incr test data");
    branch::wipe_repo_data(&full_repo_id).expect("clean full test data");
}

#[test]
fn interrupted_mutation_after_committed_delete_requires_rebuild() {
    let (mut store, dir) = tmp_store();
    let repo_id = branch::repo_id(dir.path());
    let existing = make_node("existing", NodeKind::Function, "src/a.rs", 1);
    let anchor = make_node("anchor", NodeKind::Function, "src/b.rs", 1);
    store
        .apply_diff(
            "main",
            &GraphDiff {
                added_nodes: vec![existing.clone(), anchor.clone()],
                ..Default::default()
            },
        )
        .expect("seed");

    // Delete the anchor, then make the insert transaction fail on a duplicate
    // primary key. The first transaction has already committed.
    let orphan = make_node("orphan", NodeKind::Function, "src/c.rs", 1);
    store
        .apply_diff(
            "main",
            &GraphDiff {
                removed_files: vec![anchor.file.clone()],
                added_nodes: vec![orphan.clone(), existing.clone()],
                ..Default::default()
            },
        )
        .expect_err("duplicate primary key must fail");
    let err = store
        .lookup_symbol("main", "anchor", false)
        .expect_err("must refuse to read the partially applied graph");
    assert!(err.to_string().contains("gcx init"), "{err}");
    drop(store);

    let mut store = KuzuGraphStore::open_for_init(dir.path()).expect("reopen");
    assert!(store.lookup_symbol("main", "anchor", false).is_err());
    assert!(store.lookup_symbol("MAIN", "anchor", false).is_err());
    assert!(store.apply_diff("main", &GraphDiff::default()).is_err());
    assert!(store
        .prune_branches(&|_| false)
        .expect("branch GC")
        .dropped
        .is_empty());
    store
        .rebuild_interrupted_graph(
            "main",
            &GraphDiff {
                added_nodes: vec![existing, anchor.clone()],
                ..Default::default()
            },
        )
        .expect("explicit rebuild");
    assert!(!store
        .mutation_interrupted("main")
        .expect("read mutation marker"));
    assert!(store
        .lookup_symbol("main", "orphan", false)
        .expect("read after recovery")
        .is_empty());

    for round in 0..2 {
        let name = format!("after_failure_{round}");
        let added = make_node(&name, NodeKind::Function, "src/d.rs", round + 1);
        store
            .apply_diff(
                "main",
                &GraphDiff {
                    added_nodes: vec![added.clone()],
                    added_edges: vec![Edge::new(
                        added.id.clone(),
                        anchor.id.clone(),
                        EdgeKind::Calls,
                    )],
                    ..Default::default()
                },
            )
            .expect("apply after a failed apply");
        assert_eq!(
            store.find_callers("main", "anchor").expect("callers").len(),
            round as usize + 1
        );
    }

    drop(store);
    branch::wipe_repo_data(&repo_id).expect("clean test data");
}

#[test]
fn bare_rust_call_facts_preserve_direct_edges_on_bulk_and_incremental_paths() {
    let (mut store, dir) = tmp_store();
    let caller = make_node("mixed_audit", NodeKind::Function, "src/lib.rs", 7);
    let local = make_node("validate", NodeKind::Function, "src/lib.rs", 6);
    let external = make_node("validate", NodeKind::Function, "src/other.rs", 1);
    let wrong_language = make_node("validate", NodeKind::Function, "wrong.py", 1);

    for (name, qualified) in [("bare", false), ("mixed", true)] {
        let mut stale = vec![Edge {
            confidence: EdgeConfidence::Inferred,
            ..Edge::call(caller.id.clone(), wrong_language.id.clone(), 9)
        }];
        let mut deferred_calls = vec![(caller.id.clone(), "validate".into(), 9)];
        if qualified {
            // A qualified fact must still replace a stale extracted edge in
            // its own scope, even when a bare fact shares the leaf name.
            stale.push(Edge::call(caller.id.clone(), external.id.clone(), 11));
            deferred_calls.push((caller.id.clone(), "crate::other::validate".into(), 10));
        }
        let mut added_edges = vec![Edge::call(caller.id.clone(), local.id.clone(), 8)];
        added_edges.extend(stale.iter().cloned());
        store
            .apply_diff(
                name,
                &GraphDiff {
                    added_nodes: vec![
                        caller.clone(),
                        local.clone(),
                        external.clone(),
                        wrong_language.clone(),
                    ],
                    added_edges,
                    deferred_calls,
                    ..Default::default()
                },
            )
            .expect("bulk apply");

        let calls = |store: &KuzuGraphStore| {
            let mut calls: Vec<_> = store
                .list_edges_page(name, 0, 50)
                .expect("edges")
                .into_iter()
                .filter(|e| e.src == caller.id && e.kind == EdgeKind::Calls)
                .map(|e| (e.line, e.dst.as_str(), e.confidence.to_string()))
                .collect();
            calls.sort();
            calls
        };
        let mut want = vec![
            (Some(8), local.id.as_str(), "extracted".to_owned()),
            (Some(9), local.id.as_str(), "inferred".to_owned()),
            (Some(9), external.id.as_str(), "inferred".to_owned()),
        ];
        if qualified {
            want.push((Some(10), external.id.as_str(), "resolved".to_owned()));
        }
        want.sort();
        assert_eq!(calls(&store), want, "{name} bulk");

        // Seed stale edges independently of the reference pass, then trigger
        // reconciliation by adding a same-named declaration in another file.
        // The original caller and both Rust endpoints remain in the store.
        let expected_stale_count = stale.len();
        store
            .apply_diff(
                name,
                &GraphDiff {
                    added_edges: stale,
                    ..Default::default()
                },
            )
            .expect("seed stale edges");
        assert_eq!(calls(&store).len(), want.len() + expected_stale_count);
        store
            .apply_diff(
                name,
                &GraphDiff {
                    added_nodes: vec![make_node("validate", NodeKind::Function, "new.py", 1)],
                    ..Default::default()
                },
            )
            .expect("incremental reconciliation");
        assert_eq!(calls(&store), want, "{name} incremental");
    }

    drop(store);
    branch::wipe_repo_data(&branch::repo_id(dir.path())).expect("clean test data");
}

#[test]
fn python_module_qualified_calls_stay_in_their_module_on_every_store_path() {
    let dir_bulk = tempfile::tempdir().expect("bulk tempdir");
    let dir_incr = tempfile::tempdir().expect("incr tempdir");
    let repo_ids = [
        branch::repo_id(dir_bulk.path()),
        branch::repo_id(dir_incr.path()),
    ];
    let mut store_bulk = KuzuGraphStore::open_for_init(dir_bulk.path()).expect("open bulk");
    let mut store_incr = KuzuGraphStore::open_for_init(dir_incr.path()).expect("open incr");

    let mut auth = make_node("validate", NodeKind::Function, "app/auth.py", 2);
    auth.qualified_name = "validate".into();
    let mut billing = make_node("validate", NodeKind::Function, "app/billing.py", 2);
    billing.qualified_name = "validate".into();
    let mut login = make_node("login", NodeKind::Function, "app/login.py", 3);
    login.qualified_name = "login".into();
    let mut bill = make_node("bill", NodeKind::Function, "app/bill.py", 3);
    bill.qualified_name = "bill".into();
    let full_diff = GraphDiff {
        added_nodes: vec![auth.clone(), login.clone(), bill.clone()],
        deferred_calls: vec![
            (login.id.clone(), "app.auth.validate".into(), 3),
            (bill.id.clone(), "app.billing.validate".into(), 3),
            (bill.id.clone(), "app.missing.validate".into(), 4),
        ],
        ..Default::default()
    };
    store_bulk.apply_diff("main", &full_diff).expect("bulk");
    let sentinel = make_node("sentinel", NodeKind::Function, "sentinel.py", 1);
    store_incr
        .apply_diff(
            "main",
            &GraphDiff {
                added_nodes: vec![sentinel.clone()],
                ..Default::default()
            },
        )
        .expect("seed sentinel");
    let mut incr_diff = full_diff.clone();
    incr_diff.removed_node_ids.push(sentinel.id.clone());
    store_incr.apply_diff("main", &incr_diff).expect("incr");

    // `app/billing.py` appears later: stored `app.billing.validate` must
    // resolve precisely to it and never to `app/auth.py`.
    for store in [&mut store_bulk, &mut store_incr] {
        store
            .apply_diff(
                "main",
                &GraphDiff {
                    added_nodes: vec![billing.clone()],
                    ..Default::default()
                },
            )
            .expect("add billing");
        let mut calls: Vec<(String, String, String)> = store
            .list_edges_page("main", 0, 500)
            .expect("edges")
            .into_iter()
            .filter(|e| e.kind == EdgeKind::Calls)
            .map(|e| (e.src.as_str(), e.dst.as_str(), e.confidence.to_string()))
            .collect();
        calls.sort();
        let mut want = vec![
            (login.id.as_str(), auth.id.as_str(), "resolved".to_owned()),
            (bill.id.as_str(), billing.id.as_str(), "resolved".to_owned()),
            // `app.missing.validate` names no module: name-only fallback.
            (bill.id.as_str(), auth.id.as_str(), "inferred".to_owned()),
            (bill.id.as_str(), billing.id.as_str(), "inferred".to_owned()),
        ];
        want.sort();
        assert_eq!(calls, want);
    }

    drop(store_bulk);
    drop(store_incr);
    for repo_id in repo_ids {
        branch::wipe_repo_data(&repo_id).expect("clean test data");
    }
}

#[test]
fn rust_module_qualified_calls_and_local_siblings_agree_on_bulk_and_incremental() {
    let dir_bulk = tempfile::tempdir().expect("bulk tempdir");
    let dir_incr = tempfile::tempdir().expect("incr tempdir");
    let repo_ids = [
        branch::repo_id(dir_bulk.path()),
        branch::repo_id(dir_incr.path()),
    ];
    let mut store_bulk = KuzuGraphStore::open_for_init(dir_bulk.path()).expect("open bulk");
    let mut store_incr = KuzuGraphStore::open_for_init(dir_incr.path()).expect("open incr");

    let mut auth = make_node("validate", NodeKind::Function, "src/auth.rs", 2);
    auth.qualified_name = "crate::validate".into();
    let mut billing = make_node("validate", NodeKind::Function, "src/billing/mod.rs", 2);
    billing.qualified_name = "crate::validate".into();
    let mut check = make_node("check", NodeKind::Function, "src/billing/mod.rs", 5);
    check.qualified_name = "crate::check".into();
    let mut login = make_node("login", NodeKind::Function, "src/login.rs", 3);
    login.qualified_name = "crate::login".into();
    let mut bill = make_node("bill", NodeKind::Function, "src/bill.rs", 3);
    bill.qualified_name = "crate::bill".into();

    let initial_diff = GraphDiff {
        added_nodes: vec![auth.clone(), login.clone(), bill.clone()],
        deferred_calls: vec![
            (login.id.clone(), "crate::auth::validate".into(), 3),
            (bill.id.clone(), "crate::billing::validate".into(), 3),
            (bill.id.clone(), "crate::missing::validate".into(), 4),
        ],
        ..Default::default()
    };
    store_incr
        .apply_diff("main", &initial_diff)
        .expect("initial incr");
    // Now add `src/billing/mod.rs` with both `validate` and `check` (which
    // calls local `validate` directly + `crate::auth::validate`).
    store_incr
        .apply_diff(
            "main",
            &GraphDiff {
                added_nodes: vec![billing.clone(), check.clone()],
                added_edges: vec![Edge::call(check.id.clone(), billing.id.clone(), 6)],
                deferred_calls: vec![(check.id.clone(), "crate::auth::validate".into(), 7)],
                ..Default::default()
            },
        )
        .expect("add billing module");

    // Bulk load the exact final state in one shot.
    store_bulk
        .apply_diff(
            "main",
            &GraphDiff {
                added_nodes: vec![
                    auth.clone(),
                    billing.clone(),
                    check.clone(),
                    login.clone(),
                    bill.clone(),
                ],
                added_edges: vec![Edge::call(check.id.clone(), billing.id.clone(), 6)],
                deferred_calls: vec![
                    (login.id.clone(), "crate::auth::validate".into(), 3),
                    (bill.id.clone(), "crate::billing::validate".into(), 3),
                    (bill.id.clone(), "crate::missing::validate".into(), 4),
                    (check.id.clone(), "crate::auth::validate".into(), 7),
                ],
                ..Default::default()
            },
        )
        .expect("bulk final");

    let calls_of = |store: &KuzuGraphStore| {
        let mut calls: Vec<_> = store
            .list_edges_page("main", 0, 500)
            .expect("edges")
            .into_iter()
            .filter(|e| e.kind == EdgeKind::Calls)
            .map(|e| {
                (
                    e.src.as_str(),
                    e.dst.as_str(),
                    e.line,
                    e.confidence.to_string(),
                )
            })
            .collect();
        calls.sort();
        calls
    };
    let mut want = vec![
        (
            login.id.as_str(),
            auth.id.as_str(),
            Some(3),
            "resolved".to_owned(),
        ),
        (
            bill.id.as_str(),
            billing.id.as_str(),
            Some(3),
            "resolved".to_owned(),
        ),
        (
            check.id.as_str(),
            billing.id.as_str(),
            Some(6),
            "extracted".to_owned(),
        ),
        (
            check.id.as_str(),
            auth.id.as_str(),
            Some(7),
            "resolved".to_owned(),
        ),
        // `crate::missing::validate` names no module: it falls back to every
        // same-named definition, as `Inferred`.
        (
            bill.id.as_str(),
            auth.id.as_str(),
            Some(4),
            "inferred".to_owned(),
        ),
        (
            bill.id.as_str(),
            billing.id.as_str(),
            Some(4),
            "inferred".to_owned(),
        ),
    ];
    want.sort();
    assert_eq!(calls_of(&store_bulk), want);
    assert_eq!(calls_of(&store_incr), want);

    drop(store_bulk);
    drop(store_incr);
    for repo_id in repo_ids {
        branch::wipe_repo_data(&repo_id).expect("clean test data");
    }
}

#[test]
fn bare_fact_reconcile_keeps_qualified_python_and_rust_sibling_edges() {
    let dir_bulk = tempfile::tempdir().expect("bulk tempdir");
    let dir_incr = tempfile::tempdir().expect("incr tempdir");
    let repo_ids = [
        branch::repo_id(dir_bulk.path()),
        branch::repo_id(dir_incr.path()),
    ];
    let mut store_bulk = KuzuGraphStore::open_for_init(dir_bulk.path()).expect("open bulk");
    let mut store_incr = KuzuGraphStore::open_for_init(dir_incr.path()).expect("open incr");

    let mut py_caller = make_node("charge", NodeKind::Function, "app/billing.py", 2);
    py_caller.qualified_name = "charge".into();
    let mut py_old = make_node("validate", NodeKind::Function, "app/other.py", 2);
    py_old.qualified_name = "validate".into();
    let mut py_new = make_node("validate", NodeKind::Function, "app/other.py", 4);
    py_new.qualified_name = "validate".into();
    let mut py_auth = make_node("validate", NodeKind::Function, "app/auth.py", 2);
    py_auth.qualified_name = "validate".into();

    let mut rs_caller = make_node("charge", NodeKind::Function, "src/billing.rs", 2);
    rs_caller.qualified_name = "crate::charge".into();
    let mut rs_old = make_node("validate", NodeKind::Function, "src/other.rs", 2);
    rs_old.qualified_name = "crate::validate".into();
    let mut rs_new = make_node("validate", NodeKind::Function, "src/other.rs", 4);
    rs_new.qualified_name = "crate::validate".into();
    let mut rs_auth = make_node("validate", NodeKind::Function, "src/auth.rs", 2);
    rs_auth.qualified_name = "crate::validate".into();

    let calls = vec![
        (py_caller.id.clone(), "validate".to_owned(), 3),
        (py_caller.id.clone(), "app.auth.validate".to_owned(), 4),
        (rs_caller.id.clone(), "validate".to_owned(), 3),
        (rs_caller.id.clone(), "crate::auth::validate".to_owned(), 4),
    ];

    store_incr
        .apply_diff(
            "main",
            &GraphDiff {
                added_nodes: vec![
                    py_caller.clone(),
                    py_old.clone(),
                    py_auth.clone(),
                    rs_caller.clone(),
                    rs_old.clone(),
                    rs_auth.clone(),
                ],
                deferred_calls: calls.clone(),
                ..Default::default()
            },
        )
        .expect("initial");
    store_incr
        .apply_diff(
            "main",
            &GraphDiff {
                removed_files: vec![PathBuf::from("app/other.py"), PathBuf::from("src/other.rs")],
                added_nodes: vec![py_new.clone(), rs_new.clone()],
                ..Default::default()
            },
        )
        .expect("edit other");

    store_bulk
        .apply_diff(
            "main",
            &GraphDiff {
                added_nodes: vec![
                    py_caller.clone(),
                    py_new.clone(),
                    py_auth.clone(),
                    rs_caller.clone(),
                    rs_new.clone(),
                    rs_auth.clone(),
                ],
                deferred_calls: calls,
                ..Default::default()
            },
        )
        .expect("bulk");

    let calls_of = |store: &KuzuGraphStore| {
        let mut out: Vec<_> = store
            .list_edges_page("main", 0, 500)
            .expect("edges")
            .into_iter()
            .filter(|e| e.kind == EdgeKind::Calls)
            .map(|e| {
                (
                    e.src.as_str(),
                    e.dst.as_str(),
                    e.line,
                    e.confidence.to_string(),
                )
            })
            .collect();
        out.sort();
        out
    };
    let incremental = calls_of(&store_incr);
    assert!(incremental.contains(&(
        py_caller.id.as_str(),
        py_auth.id.as_str(),
        Some(4),
        "resolved".to_owned()
    )));
    assert!(incremental.contains(&(
        rs_caller.id.as_str(),
        rs_auth.id.as_str(),
        Some(4),
        "resolved".to_owned()
    )));
    assert_eq!(incremental, calls_of(&store_bulk));

    drop(store_bulk);
    drop(store_incr);
    for repo_id in repo_ids {
        branch::wipe_repo_data(&repo_id).expect("clean test data");
    }
}

/// Edges added to a definition already in the store are cleared by the same
/// rules as edges to definitions arriving in the same diff.
#[test]
fn added_edges_to_stored_definitions_do_not_survive_reconciliation() {
    let (mut store, dir) = tmp_store();
    let target = make_node("validate", NodeKind::Function, "src/auth.ts", 1);
    store
        .apply_diff(
            "main",
            &GraphDiff {
                added_nodes: vec![target.clone()],
                ..Default::default()
            },
        )
        .expect("target");

    let callers: Vec<Node> = (0..6)
        .map(|i| {
            make_node(
                &format!("caller{i}"),
                NodeKind::Function,
                &format!("src/caller{i}.ts"),
                1,
            )
        })
        .collect();
    store
        .apply_diff(
            "main",
            &GraphDiff {
                added_nodes: callers.clone(),
                added_edges: callers
                    .iter()
                    .map(|c| Edge::call(c.id.clone(), target.id.clone(), 2))
                    .collect(),
                deferred_calls: callers
                    .iter()
                    .map(|c| (c.id.clone(), "validate".to_owned(), 2))
                    .collect(),
                ..Default::default()
            },
        )
        .expect("callers");

    let mut got: Vec<(String, String)> = store
        .list_edges_page("main", 0, 500)
        .expect("edges")
        .into_iter()
        .filter(|e| e.kind == EdgeKind::Calls)
        .map(|e| (e.src.as_str(), e.confidence.to_string()))
        .collect();
    got.sort();
    let mut want: Vec<(String, String)> = callers
        .iter()
        .map(|c| (c.id.as_str(), "inferred".to_owned()))
        .collect();
    want.sort();
    assert_eq!(
        got, want,
        "one reconciled edge per caller, no stale direct edge"
    );

    drop(store);
    branch::wipe_repo_data(&branch::repo_id(dir.path())).expect("clean test data");
}

/// Same, when the callers also hold committed edges: the shape in which KuzuDB
/// misses same-transaction edges during `UNWIND … DELETE`.
#[test]
fn added_edges_beside_committed_ones_do_not_survive_reconciliation() {
    let (mut store, dir) = tmp_store();
    let auth = make_node("validate", NodeKind::Function, "src/auth.ts", 1);
    let other = make_node("validate", NodeKind::Function, "src/other.ts", 1);
    let callers: Vec<Node> = (0..6)
        .map(|i| {
            make_node(
                &format!("caller{i}"),
                NodeKind::Function,
                &format!("src/caller{i}.ts"),
                1,
            )
        })
        .collect();
    let mut nodes = callers.clone();
    nodes.push(auth.clone());
    store
        .apply_diff(
            "main",
            &GraphDiff {
                added_nodes: nodes,
                deferred_calls: callers
                    .iter()
                    .map(|c| (c.id.clone(), "validate".to_owned(), 2))
                    .collect(),
                ..Default::default()
            },
        )
        .expect("base");
    store
        .apply_diff(
            "main",
            &GraphDiff {
                added_nodes: vec![other.clone()],
                added_edges: callers
                    .iter()
                    .map(|c| Edge::call(c.id.clone(), auth.id.clone(), 9))
                    .collect(),
                removed_files: vec![PathBuf::from("src/other.ts")],
                ..Default::default()
            },
        )
        .expect("change");

    let stale = store
        .list_edges_page("main", 0, 500)
        .expect("edges")
        .into_iter()
        .filter(|e| e.kind == EdgeKind::Calls && e.line == Some(9))
        .count();
    assert_eq!(stale, 0, "edges reconciliation owns must not survive it");

    drop(store);
    branch::wipe_repo_data(&branch::repo_id(dir.path())).expect("clean test data");
}
