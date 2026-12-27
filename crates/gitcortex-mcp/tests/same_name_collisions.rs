//! Same-name symbols across modules, types and languages keep their own callers.
mod support;

use gitcortex_core::graph::{Edge, GraphDiff};
use gitcortex_core::schema::{EdgeConfidence, EdgeKind, NodeKind};
use gitcortex_core::{
    graph::Node,
    store::{GraphStore, SymbolView},
};
use gitcortex_mcp::mcp::agent::{self, AgentQueryOptions, AgentStatus};
use gitcortex_mcp::mcp::{readiness, wiki};
use gitcortex_store::branch::mutation_marker_path;
use gitcortex_store::kuzu::KuzuGraphStore;
use std::path::Path;
use support::{assert_matches_rebuild, index_hook_path, TestRepo};

const FILES: &[(&str, &str)] = &[
    ("py/api.py", "def get():\n    return request()\n\ndef request():\n    return 1\n"),
    ("py/other.py", "def get():\n    return 2\n\ndef use_other():\n    return get()\n"),
    (
        "py/client.py",
        "class Client:\n    def get(self):\n        return self.request()\n\n    def request(self):\n        return 3\n",
    ),
    ("py/alpha.py", "def alpha_start():\n    return dispatch()\n\ndef dispatch():\n    return 1\n"),
    ("py/beta.py", "def beta_start():\n    return dispatch()\n\ndef dispatch():\n    return 2\n"),
    ("rs/a.rs", "pub fn with() -> u8 { 1 }\npub fn call_a() -> u8 { with() }\npub struct A;\nimpl A { pub fn request(&self) -> u8 { 1 } }\n"),
    ("rs/b.rs", "pub fn with() -> u8 { 2 }\npub fn call_b() -> u8 { with() }\npub struct B;\nimpl B { pub fn request(&self) -> u8 { 2 } }\n"),
    ("ts/a.ts", "export function get(): number { return 1; }\nexport function callA(): number { return get(); }\n"),
    ("ts/b.ts", "export function get(): number { return 2; }\nexport function callB(): number { return get(); }\n"),
];

fn indexed() -> (TestRepo, KuzuGraphStore) {
    let repo = TestRepo::new();
    for (file, text) in FILES {
        repo.write(file, text);
    }
    repo.commit("fixture");
    let mut store = KuzuGraphStore::open(repo.root()).unwrap();
    index_hook_path(&repo, &mut store, "main");
    (repo, store)
}

fn describe(nodes: &[Node]) -> Vec<String> {
    let mut out: Vec<String> = nodes
        .iter()
        .map(|n| format!("{}:{}", n.file.display(), n.qualified_name))
        .collect();
    out.sort();
    out
}

/// `caller file:name -> callee file:name` for every call edge.
fn call_edges(store: &KuzuGraphStore) -> Vec<String> {
    let nodes = store.list_all_nodes("main").unwrap();
    let node = |id| nodes.iter().find(|n| n.id == id).unwrap();
    let mut out: Vec<String> = store
        .list_all_edges("main")
        .unwrap()
        .into_iter()
        .filter(|e| e.kind == EdgeKind::Calls)
        .map(|e| {
            let (s, d) = (node(e.src), node(e.dst));
            format!(
                "{}:{} -> {}:{}",
                s.file.display(),
                s.qualified_name,
                d.file.display(),
                d.qualified_name
            )
        })
        .collect();
    out.sort();
    out
}

#[test]
fn same_name_calls_never_fan_out_across_modules() {
    let (_repo, store) = indexed();
    assert_eq!(
        call_edges(&store),
        [
            "py/alpha.py:alpha_start -> py/alpha.py:dispatch",
            "py/api.py:get -> py/api.py:request",
            "py/beta.py:beta_start -> py/beta.py:dispatch",
            "py/client.py:Client.get -> py/client.py:Client.request",
            "py/other.py:use_other -> py/other.py:get",
            "rs/a.rs:crate::call_a -> rs/a.rs:crate::with",
            "rs/b.rs:crate::call_b -> rs/b.rs:crate::with",
            "ts/a.ts:callA -> ts/a.ts:get",
            "ts/b.ts:callB -> ts/b.ts:get",
        ]
    );
}

#[test]
fn lookup_returns_every_same_name_definition() {
    let (_repo, store) = indexed();
    let lookup = |name| describe(&store.lookup_symbol("main", name, false).unwrap());
    assert_eq!(
        lookup("get"),
        [
            "py/api.py:get",
            "py/client.py:Client.get",
            "py/other.py:get",
            "ts/a.ts:get",
            "ts/b.ts:get"
        ]
    );
    assert_eq!(
        lookup("with"),
        ["rs/a.rs:crate::with", "rs/b.rs:crate::with"]
    );
    assert_eq!(
        lookup("request"),
        [
            "py/api.py:request",
            "py/client.py:Client.request",
            "rs/a.rs:crate::A::request",
            "rs/b.rs:crate::B::request"
        ]
    );
    assert_eq!(
        lookup("dispatch"),
        ["py/alpha.py:dispatch", "py/beta.py:dispatch"]
    );
}

#[test]
fn find_callers_reports_each_callers_own_module_only() {
    let (_repo, store) = indexed();
    let callers = |name| describe(&store.find_callers("main", name).unwrap());
    assert_eq!(
        callers("with"),
        ["rs/a.rs:crate::call_a", "rs/b.rs:crate::call_b"]
    );
    assert_eq!(
        callers("dispatch"),
        ["py/alpha.py:alpha_start", "py/beta.py:beta_start"]
    );
    assert_eq!(
        callers("request"),
        ["py/api.py:get", "py/client.py:Client.get"]
    );
    assert_eq!(
        callers("get"),
        ["py/other.py:use_other", "ts/a.ts:callA", "ts/b.ts:callB"]
    );
}

#[test]
fn list_definitions_is_scoped_to_the_file() {
    let (_repo, store) = indexed();
    let defs = |file: &str| {
        let mut out: Vec<String> = store
            .list_definitions("main", Path::new(file))
            .unwrap()
            .iter()
            .filter(|n| {
                matches!(
                    n.kind,
                    NodeKind::Function | NodeKind::Method | NodeKind::Struct
                )
            })
            .map(|n| format!("{}:{}", n.file.display(), n.qualified_name))
            .collect();
        out.sort();
        out
    };
    assert_eq!(defs("py/api.py"), ["py/api.py:get", "py/api.py:request"]);
    assert_eq!(defs("ts/b.ts"), ["ts/b.ts:callB", "ts/b.ts:get"]);
    assert_eq!(
        defs("rs/a.rs"),
        [
            "rs/a.rs:crate::A",
            "rs/a.rs:crate::A::request",
            "rs/a.rs:crate::call_a",
            "rs/a.rs:crate::with"
        ]
    );
}

#[test]
fn disconnected_same_name_chains_have_no_path() {
    let (_repo, store) = indexed();
    assert!(store
        .trace_path("main", "alpha_start", "beta_start")
        .unwrap()
        .is_empty());
}

#[test]
fn incremental_edit_matches_full_rebuild_on_collisions() {
    let (repo, mut store) = indexed();
    assert_matches_rebuild(&repo, &store, "main");
    repo.write(
        "py/beta.py",
        "def beta_start():\n    return dispatch()\n\ndef dispatch():\n    return 3\n\ndef extra():\n    return get()\n",
    );
    repo.write("rs/b.rs", "pub fn with() -> u8 { 9 }\npub fn call_b() -> u8 { with() }\npub struct B;\nimpl B { pub fn request(&self) -> u8 { 9 } }\n");
    repo.commit("edit collisions");
    index_hook_path(&repo, &mut store, "main");
    assert_matches_rebuild(&repo, &store, "main");
    repo.remove("ts/a.ts");
    repo.commit("drop ts/a");
    index_hook_path(&repo, &mut store, "main");
    assert_matches_rebuild(&repo, &store, "main");
}

fn repo_with(files: &[(&str, &str)]) -> (TestRepo, KuzuGraphStore) {
    let repo = TestRepo::new();
    for (file, text) in files {
        repo.write(file, text);
    }
    repo.commit("fixture");
    let mut store = KuzuGraphStore::open(repo.root()).unwrap();
    index_hook_path(&repo, &mut store, "main");
    (repo, store)
}

fn opts(include_inferred: bool) -> AgentQueryOptions {
    AgentQueryOptions {
        include_inferred,
        ..Default::default()
    }
}

fn trace_names(
    store: &KuzuGraphStore,
    from: &str,
    to: &str,
    inferred: bool,
) -> Option<Vec<String>> {
    let r = agent::trace_path(store, "main", from, to, opts(inferred)).unwrap();
    assert_eq!(r.status, AgentStatus::Ok, "{}", r.answer);
    r.found.then(|| {
        r.path
            .iter()
            .map(|s| format!("{}:{}", s.file, s.qualified_name))
            .collect()
    })
}

fn edge_triples(store: &KuzuGraphStore, kind: EdgeKind) -> Vec<String> {
    let nodes = store.list_all_nodes("main").unwrap();
    let mut out: Vec<String> = store
        .list_all_edges("main")
        .unwrap()
        .into_iter()
        .filter(|e| e.kind == kind)
        .map(|e| {
            let at = |id: gitcortex_core::graph::NodeId| {
                let n = nodes.iter().find(|n| n.id == id).unwrap();
                format!("{}:{}", n.file.display(), n.qualified_name)
            };
            format!("{} -> {} ({})", at(e.src), at(e.dst), e.confidence)
        })
        .collect();
    out.sort();
    out
}

const CROSS: &[(&str, &str)] = &[
    ("pkg/__init__.py", ""),
    (
        "pkg/alpha.py",
        "def dispatch():\n    return alpha_end()\n\ndef alpha_end():\n    return 1\n",
    ),
    (
        "pkg/beta.py",
        "def dispatch():\n    return beta_end()\n\ndef beta_end():\n    return 2\n",
    ),
    (
        "pkg/entry_a.py",
        "from pkg.alpha import dispatch\n\ndef alpha_start():\n    return dispatch()\n",
    ),
    (
        "pkg/entry_b.py",
        "from pkg.beta import dispatch\n\ndef beta_start():\n    return dispatch()\n",
    ),
];

#[test]
fn cross_file_calls_bind_to_the_imported_module_only() {
    let (_repo, store) = repo_with(CROSS);
    assert_eq!(
        edge_triples(&store, EdgeKind::Calls),
        [
            "pkg/alpha.py:dispatch -> pkg/alpha.py:alpha_end (extracted)",
            "pkg/beta.py:dispatch -> pkg/beta.py:beta_end (extracted)",
            "pkg/entry_a.py:alpha_start -> pkg/alpha.py:dispatch (resolved)",
            "pkg/entry_b.py:beta_start -> pkg/beta.py:dispatch (resolved)",
        ]
    );
    let by_id = |file: &str| {
        let node = store
            .lookup_symbol("main", "dispatch", false)
            .unwrap()
            .into_iter()
            .find(|n| n.file == Path::new(file))
            .unwrap();
        let callers = store
            .find_callers_by_id_with_confidence("main", &node.id.as_str())
            .unwrap();
        callers
            .into_iter()
            .map(|(n, c)| format!("{}:{} ({c})", n.file.display(), n.qualified_name))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        by_id("pkg/alpha.py"),
        ["pkg/entry_a.py:alpha_start (resolved)"]
    );
    assert_eq!(
        by_id("pkg/beta.py"),
        ["pkg/entry_b.py:beta_start (resolved)"]
    );
}

#[test]
fn agent_find_callers_refuses_to_union_same_name_callees() {
    let (_repo, store) = repo_with(CROSS);
    let r = agent::find_callers(&store, "main", "dispatch", 1, opts(true)).unwrap();
    assert_eq!(r.status, AgentStatus::Ambiguous, "{}", r.answer);
    assert!(r.evidence.is_empty(), "{:?}", r.evidence);
    let mut files: Vec<&str> = r.candidates.iter().map(|c| c.file.as_str()).collect();
    files.sort_unstable();
    assert_eq!(files, ["pkg/alpha.py", "pkg/beta.py"]);
}

#[test]
fn trace_path_does_not_fabricate_a_two_hop_cross_module_path() {
    let (_repo, store) = repo_with(CROSS);
    for inferred in [false, true] {
        assert_eq!(
            trace_names(&store, "alpha_start", "beta_end", inferred),
            None
        );
        assert_eq!(
            trace_names(&store, "beta_start", "alpha_end", inferred),
            None
        );
    }
    assert!(store
        .trace_path("main", "alpha_start", "beta_end")
        .unwrap()
        .is_empty());
    assert_eq!(
        trace_names(&store, "alpha_start", "alpha_end", false).unwrap(),
        [
            "pkg/entry_a.py:alpha_start",
            "pkg/alpha.py:dispatch",
            "pkg/alpha.py:alpha_end"
        ]
    );
    assert_eq!(
        trace_names(&store, "beta_start", "beta_end", false).unwrap(),
        [
            "pkg/entry_b.py:beta_start",
            "pkg/beta.py:dispatch",
            "pkg/beta.py:beta_end"
        ]
    );
}

#[test]
fn qualified_names_resolve_through_the_agent_surface() {
    let (_repo, store) = indexed();
    let r = agent::find_callers(&store, "main", "Client.request", 1, opts(false)).unwrap();
    assert_eq!(r.status, AgentStatus::Ok, "{}", r.answer);
    let callers: Vec<&str> = r
        .evidence
        .iter()
        .map(|e| e.qualified_name.as_str())
        .collect();
    assert_eq!(callers, ["Client.get"]);
    assert_eq!(
        trace_names(&store, "Client.get", "Client.request", false).unwrap(),
        ["py/client.py:Client.get", "py/client.py:Client.request"]
    );
    let r = agent::symbol_context(&store, "main", "crate::A::request", opts(false)).unwrap();
    assert_eq!(r.status, AgentStatus::Ok, "{}", r.answer);
    assert_eq!(r.symbol.unwrap().file, "rs/a.rs");
    let short = agent::symbol_context(&store, "main", "request", opts(false)).unwrap();
    assert_eq!(short.status, AgentStatus::Ambiguous);
}

const LOSS6_REAL: &str = "def real_step_one():\n    return 1\n\ndef real_step_two():\n    return 2\n\ndef real_step_three():\n    return 3\n\ndef orchestrate(unknown_obj):\n    a = real_step_one()\n    b = real_step_two()\n    c = real_step_three()\n    return unknown_obj.smear(a + b + c)\n";

fn loss6_noise() -> String {
    ('A'..='H')
        .map(|c| format!("class Noise{c}:\n    def smear(self, x): return x\n"))
        .collect()
}

fn loss6_store() -> (TestRepo, KuzuGraphStore) {
    let noise = loss6_noise();
    repo_with(&[("pkg/real.py", LOSS6_REAL), ("pkg/noise.py", &noise)])
}

fn confidences(callees: &[agent::RelationEvidence]) -> Vec<&str> {
    callees.iter().map(|c| c.confidence.as_str()).collect()
}

#[test]
fn inferred_callees_never_outrank_resolved_ones() {
    let (_repo, store) = loss6_store();
    let calls = edge_triples(&store, EdgeKind::Calls);
    assert_eq!(
        calls.iter().filter(|c| c.ends_with("(inferred)")).count(),
        8
    );
    assert_eq!(
        calls.iter().filter(|c| c.ends_with("(extracted)")).count(),
        3
    );

    let by_default = agent::symbol_context(&store, "main", "orchestrate", opts(false)).unwrap();
    assert_eq!(confidences(&by_default.callees), ["extracted"; 3]);
    assert_eq!(by_default.coverage.confidence_mix.inferred, 0);
    assert_eq!(by_default.coverage.confidence_mix.inferred_omitted, 8);

    let opted = agent::symbol_context(&store, "main", "orchestrate", opts(true)).unwrap();
    let confs = confidences(&opted.callees);
    assert_eq!(confs.len(), 11);
    assert_eq!(&confs[..3], ["extracted"; 3]);
    assert!(confs[3..].iter().all(|c| *c == "inferred"), "{confs:?}");

    let tight = AgentQueryOptions {
        limit: 3,
        include_inferred: true,
        ..Default::default()
    };
    let limited = agent::symbol_context(&store, "main", "orchestrate", tight).unwrap();
    assert_eq!(
        confidences(&limited.callees),
        ["extracted"; 3],
        "{:?}",
        limited.callees
    );
}

fn add_resolved_callees(store: &mut KuzuGraphStore) {
    let id = |store: &KuzuGraphStore, name: &str| {
        store.lookup_symbol("main", name, false).unwrap()[0]
            .id
            .clone()
    };
    let src = id(store, "orchestrate");
    let edges = ["resolved_one", "resolved_two"]
        .iter()
        .map(|name| {
            Edge::call(src.clone(), id(store, name), 1).with_confidence(EdgeConfidence::Resolved)
        })
        .collect();
    let diff = GraphDiff {
        added_edges: edges,
        ..Default::default()
    };
    store.apply_diff("main", &diff).unwrap();
}

#[test]
fn resolved_callees_rank_between_extracted_and_inferred() {
    let noise = loss6_noise();
    // Same file as `orchestrate`: relation evidence interleaves files within a
    // confidence tier, so a different file would reorder resolved vs extracted.
    let real = format!(
        "{LOSS6_REAL}\ndef resolved_one():\n    return 1\n\ndef resolved_two():\n    return 2\n"
    );
    let (_repo, mut store) = repo_with(&[("pkg/real.py", &real), ("pkg/noise.py", &noise)]);
    add_resolved_callees(&mut store);
    let expected: Vec<&str> = [("extracted", 3), ("resolved", 2), ("inferred", 8)]
        .iter()
        .flat_map(|(c, n)| std::iter::repeat_n(*c, *n))
        .collect();

    let ctx = agent::symbol_context(&store, "main", "orchestrate", opts(true)).unwrap();
    assert_eq!(confidences(&ctx.callees), expected);
    let strict = agent::symbol_context(&store, "main", "orchestrate", opts(false)).unwrap();
    assert_eq!(confidences(&strict.callees), &expected[..5]);

    let tight = |limit| AgentQueryOptions {
        limit,
        include_inferred: true,
        ..Default::default()
    };
    let four = agent::symbol_context(&store, "main", "orchestrate", tight(4)).unwrap();
    assert_eq!(confidences(&four.callees), &expected[..4]);
    let five = agent::symbol_context(&store, "main", "orchestrate", tight(5)).unwrap();
    assert_eq!(confidences(&five.callees), &expected[..5]);

    let hops = agent::find_callees(&store, "main", "orchestrate", 1, tight(6)).unwrap();
    let got: Vec<&str> = hops
        .hops
        .iter()
        .flat_map(|h| h.callees.iter().map(|c| c.confidence.as_str()))
        .collect();
    assert_eq!(got, &expected[..6]);
}

#[test]
fn find_callees_lists_resolved_first_and_hides_inferred_by_default() {
    let (_repo, store) = loss6_store();
    let hop_confs = |inferred| {
        let r = agent::find_callees(&store, "main", "orchestrate", 1, opts(inferred)).unwrap();
        assert_eq!(r.status, AgentStatus::Ok, "{}", r.answer);
        r.hops
            .iter()
            .flat_map(|h| h.callees.iter().map(|c| c.confidence.clone()))
            .collect::<Vec<_>>()
    };
    assert_eq!(hop_confs(false), ["extracted"; 3]);
    let all = hop_confs(true);
    assert_eq!(all.len(), 11);
    assert_eq!(&all[..3], ["extracted"; 3]);
    assert!(all[3..].iter().all(|c| c == "inferred"), "{all:?}");
}

#[test]
fn find_callers_hides_inferred_callers_until_opted_in() {
    let (_repo, store) = loss6_store();
    let hidden = agent::find_callers(&store, "main", "NoiseA.smear", 1, opts(false)).unwrap();
    assert_eq!(hidden.status, AgentStatus::Ok, "{}", hidden.answer);
    assert!(hidden.evidence.is_empty(), "{:?}", hidden.evidence);
    assert_eq!(hidden.coverage.confidence_mix.inferred_omitted, 1);
    let shown = agent::find_callers(&store, "main", "NoiseA.smear", 1, opts(true)).unwrap();
    let callers: Vec<(&str, &str)> = shown
        .evidence
        .iter()
        .map(|e| (e.qualified_name.as_str(), e.confidence.as_str()))
        .collect();
    assert_eq!(callers, [("orchestrate", "inferred")]);
}

const WITH_FILES: &[(&str, &str)] = &[
    ("ts/a.ts", "export class A { with(x: number) { return x; } }\n"),
    ("ts/b.ts", "export class B { with(x: number) { return x + 1; } }\n"),
    (
        "ts/use.ts",
        "import { A } from './a';\nimport { B } from './b';\nexport function useA(a: A) { return a.with(1); }\nexport function useB(b: B) { return b.with(2); }\n",
    ),
    ("py/w.py", "def run(lock):\n    with lock:\n        return helper()\n\ndef helper():\n    return 1\n"),
];

#[test]
fn with_methods_and_with_statements_stay_separate() {
    let (_repo, store) = repo_with(WITH_FILES);
    let lookup = store.lookup_symbol("main", "with", false).unwrap();
    assert_eq!(describe(&lookup), ["ts/a.ts:A.with", "ts/b.ts:B.with"]);
    assert!(lookup.iter().all(|n| n.kind == NodeKind::Method));
    let py = edge_triples(&store, EdgeKind::Calls)
        .into_iter()
        .filter(|e| e.starts_with("py/"))
        .collect::<Vec<_>>();
    assert_eq!(py, ["py/w.py:run -> py/w.py:helper (extracted)"]);

    let ambiguous = agent::find_callers(&store, "main", "with", 1, opts(true)).unwrap();
    assert_eq!(
        ambiguous.status,
        AgentStatus::Ambiguous,
        "{}",
        ambiguous.answer
    );
    let hidden = agent::find_callers(&store, "main", "A.with", 1, opts(false)).unwrap();
    assert!(hidden.evidence.is_empty(), "{:?}", hidden.evidence);
    assert_eq!(hidden.coverage.confidence_mix.inferred_omitted, 2);
}

#[test]
fn interrupted_mutation_fails_closed_until_rebuilt() {
    let (repo, mut store) = indexed();
    let root = repo.root().canonicalize().unwrap();
    assert_eq!(readiness::inspect(&root, &store, "main").state, "ready");
    assert!(
        !agent::find_callers(&store, "main", "Client.request", 1, opts(false))
            .unwrap()
            .evidence
            .is_empty()
    );

    store
        .apply_diff(
            "main",
            &GraphDiff {
                removed_files: vec!["rs/a.rs".into()],
                ..GraphDiff::default()
            },
        )
        .unwrap();
    let marker = mutation_marker_path(store.repo_id(), "main");
    std::fs::File::create(&marker).unwrap().sync_all().unwrap();

    let state = readiness::inspect(&root, &store, "main");
    assert_eq!(state.state, "unavailable");
    assert!(state.mutation_unavailable());
    assert!(
        state.next_action.contains("gcx init"),
        "{}",
        state.next_action
    );
    assert!(agent::find_callers(&store, "main", "Client.request", 1, opts(false)).is_err());
    assert!(store
        .lookup_symbol("main", "Client.request", false)
        .is_err());
    assert!(wiki::render_symbol(&store, "main", "Client.request", false).is_err());
    assert!(
        agent::select_symbol(&store, "main", "Client.request", false, SymbolView::Page).is_err()
    );

    let (full, _) = gitcortex_indexer::IncrementalIndexer::new(&root)
        .unwrap()
        .run(None)
        .unwrap();
    store.rebuild_interrupted_graph("main", &full).unwrap();
    assert!(!marker.exists());
    let after = agent::find_callers(&store, "main", "Client.request", 1, opts(false)).unwrap();
    assert_eq!(after.evidence.len(), 1, "{:?}", after.evidence);
}

#[test]
fn wiki_returns_candidates_for_an_ambiguous_name() {
    let (_repo, store) = repo_with(CROSS);
    let page = wiki::render_symbol(&store, "main", "dispatch", false).unwrap();
    assert_eq!(page.status, AgentStatus::Ambiguous, "{}", page.markdown);
    let mut files: Vec<&str> = page.candidates.iter().map(|c| c.file.as_str()).collect();
    files.sort_unstable();
    assert_eq!(files, ["pkg/alpha.py", "pkg/beta.py"]);
    for candidate in &page.candidates {
        assert!(page.markdown.contains(&candidate.id), "{}", page.markdown);
    }
    assert!(!page.markdown.contains("## "), "{}", page.markdown);
}

#[test]
fn wiki_by_node_id_shows_only_that_definitions_neighbors() {
    let (_repo, store) = repo_with(CROSS);
    let candidates = wiki::render_symbol(&store, "main", "dispatch", false)
        .unwrap()
        .candidates;
    for (file, own, other) in [
        ("pkg/alpha.py", "alpha", "beta"),
        ("pkg/beta.py", "beta", "alpha"),
    ] {
        let id = &candidates.iter().find(|c| c.file == file).unwrap().id;
        let page = wiki::render_symbol(&store, "main", id, false).unwrap();
        assert_eq!(page.status, AgentStatus::Ok, "{}", page.markdown);
        for expected in [format!("`{own}_start`"), format!("`{own}_end`")] {
            assert!(page.markdown.contains(&expected), "{}", page.markdown);
        }
        assert!(!page.markdown.contains(other), "{}", page.markdown);
    }
}

#[test]
fn wiki_hides_inferred_neighbors_until_opted_in_and_ranks_them_last() {
    let (_repo, store) = loss6_store();
    let strict = wiki::render_symbol(&store, "main", "orchestrate", false).unwrap();
    assert!(
        strict.markdown.contains("## Calls (3)"),
        "{}",
        strict.markdown
    );
    assert!(!strict.markdown.contains("smear` ("), "{}", strict.markdown);
    assert_eq!(strict.inferred_omitted, 8);
    let all = wiki::render_symbol(&store, "main", "orchestrate", true).unwrap();
    assert!(all.markdown.contains("## Calls (11)"), "{}", all.markdown);
    assert_eq!(all.inferred_omitted, 0);
    let first_inferred = all.markdown.find("`smear`").unwrap();
    for name in ["real_step_one", "real_step_two", "real_step_three"] {
        assert!(all.markdown.find(name).unwrap() < first_inferred);
    }
}

#[test]
fn wiki_reports_an_unknown_name_as_not_found() {
    let (_repo, store) = repo_with(CROSS);
    let page = wiki::render_symbol(&store, "main", "no_such_symbol", false).unwrap();
    assert_eq!(page.status, AgentStatus::NotFound, "{}", page.markdown);
}

const GSON: &str =
    "public class Gson {\n    public Gson() {}\n    public String toJson() { return \"\"; }\n}\n";

#[test]
fn wiki_shows_a_type_over_its_own_same_named_member() {
    let (_repo, store) = repo_with(&[("java/Gson.java", GSON)]);
    assert_eq!(
        store
            .lookup_symbol("main", "Gson", false)
            .unwrap()
            .iter()
            .filter(|n| matches!(n.kind, NodeKind::Struct | NodeKind::Function))
            .count(),
        2
    );
    let page = wiki::render_symbol(&store, "main", "Gson", false).unwrap();
    assert_eq!(page.status, AgentStatus::Ok, "{}", page.markdown);
    assert!(
        page.markdown.starts_with("# Gson (struct)"),
        "{}",
        page.markdown
    );
    let strict = agent::find_callers(&store, "main", "Gson", 1, opts(false)).unwrap();
    assert_eq!(strict.status, AgentStatus::Ambiguous, "{}", strict.answer);
}

#[test]
fn wiki_stays_ambiguous_when_a_same_named_method_is_unrelated() {
    for files in [
        &[
            ("go/echo.go", "package web\n\ntype Echo struct{}\n"),
            ("go/context.go", "package web\n\ntype Context struct{}\n\nfunc (c *Context) Echo() int { return 1 }\n"),
        ][..],
        &[(
            "rs/lib.rs",
            "pub struct Echo;\npub struct Context;\nimpl Context { pub fn Echo(&self) {} }\n",
        )][..],
        &[
            ("java/Gson.java", GSON),
            ("java/Other.java", "public class Other {\n    public void Gson() {}\n}\n"),
        ][..],
    ] {
        let (_repo, store) = repo_with(files);
        let name = if files[0].0.starts_with("java") { "Gson" } else { "Echo" };
        let page = wiki::render_symbol(&store, "main", name, false).unwrap();
        assert_eq!(page.status, AgentStatus::Ambiguous, "{}", page.markdown);
        assert!(page.candidates.len() >= 2, "{}", page.markdown);
    }
}

const NON_CODE: &[(&str, &str)] = &[
    (
        "src/lib.rs",
        "pub mod widgets {\n    pub fn helper() {}\n}\n",
    ),
    (
        "docs/guide.md",
        "# Guide\n\n## Install Steps\n\ntext\n\n## Shared Title\n\ntext\n\n## helper\n\ntext\n",
    ),
    ("docs/other.md", "# Other\n\n## Shared Title\n\ntext\n"),
];

#[test]
fn wiki_renders_module_file_folder_and_section_pages() {
    let (_repo, store) = repo_with(NON_CODE);
    let nodes = store.list_all_nodes("main").unwrap();
    for (kind, name) in [
        (NodeKind::Module, "widgets"),
        (NodeKind::File, "guide.md"),
        (NodeKind::Folder, "docs"),
        (NodeKind::Section, "Install Steps"),
    ] {
        let node = nodes
            .iter()
            .find(|n| n.kind == kind && n.name == name)
            .unwrap_or_else(|| {
                let all: Vec<_> = nodes
                    .iter()
                    .map(|n| (&n.kind, &n.name, &n.qualified_name))
                    .collect();
                panic!("no {kind} {name}: {all:?}")
            });
        for selector in [
            name.to_owned(),
            node.qualified_name.clone(),
            node.id.as_str(),
        ] {
            let page = wiki::render_symbol(&store, "main", &selector, false).unwrap();
            assert_eq!(
                page.status,
                AgentStatus::Ok,
                "{selector}: {}",
                page.markdown
            );
            let heading = format!("# {name} ({kind})");
            assert!(
                page.markdown.starts_with(&heading),
                "{selector}: {}",
                page.markdown
            );
        }
    }
}

#[test]
fn wiki_lists_same_named_pages_and_code_symbols_still_win() {
    let (_repo, store) = repo_with(NON_CODE);
    let shared = wiki::render_symbol(&store, "main", "Shared Title", false).unwrap();
    assert_eq!(shared.status, AgentStatus::Ambiguous, "{}", shared.markdown);
    let mut files: Vec<&str> = shared.candidates.iter().map(|c| c.file.as_str()).collect();
    files.sort_unstable();
    assert_eq!(files, ["docs/guide.md", "docs/other.md"]);
    let code = wiki::render_symbol(&store, "main", "helper", false).unwrap();
    assert!(
        code.markdown.starts_with("# helper (function)"),
        "{}",
        code.markdown
    );
}

#[test]
fn qualified_names_differing_only_in_case_resolve_by_exact_spelling() {
    let (_repo, store) = repo_with(&[(
        "go/client.go",
        "package web\n\ntype Client struct{}\n\nfunc (c *Client) Run() int { return 1 }\nfunc (c *Client) run() int { return 2 }\n",
    )]);
    for name in ["Run", "run"] {
        let node = store.lookup_symbol("main", name, false).unwrap().remove(0);
        assert_eq!(node.name, name);
        let r = agent::symbol_context(&store, "main", &node.qualified_name, opts(false)).unwrap();
        assert_eq!(r.status, AgentStatus::Ok, "{}", r.answer);
        assert_eq!(r.symbol.unwrap().name, name);
    }
}

#[test]
fn wiki_shows_a_go_type_over_its_method_in_another_package_file() {
    let (_repo, store) = repo_with(&[
        ("go/echo.go", "package web\n\ntype Echo struct{}\n"),
        (
            "go/methods.go",
            "package web\n\nfunc (e *Echo) Echo() int { return 1 }\n",
        ),
    ]);
    let page = wiki::render_symbol(&store, "main", "Echo", false).unwrap();
    assert_eq!(page.status, AgentStatus::Ok, "{}", page.markdown);
    assert!(
        page.markdown.starts_with("# Echo (struct)"),
        "{}",
        page.markdown
    );
}
