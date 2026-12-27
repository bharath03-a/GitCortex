//! GCX-7: ID-based trace-path / deep callers, resolved-before-inferred ranking.
use std::process::Command;
use std::sync::Mutex;

use gitcortex_core::graph::{Edge, GraphDiff};
use gitcortex_core::schema::{EdgeConfidence, EdgeKind};
use gitcortex_core::store::GraphStore;
use gitcortex_indexer::IncrementalIndexer;
use gitcortex_mcp::mcp::agent::{self, AgentQueryOptions, AgentStatus};
use gitcortex_store::kuzu::KuzuGraphStore;

static KUZU_LOCK: Mutex<()> = Mutex::new(());

const API: &str = "def get():\n    return request()\n\ndef request():\n    return send_api()\n\ndef send_api():\n    return 1\n";
const CLIENT: &str = "class BaseClient:\n    def build_request(self):\n        return self._merge_url()\n\n    def _merge_url(self):\n        return 'url'\n\nclass Client(BaseClient):\n    def get(self):\n        return self.request()\n\n    def request(self):\n        return self.build_request()\n";
const ALPHA: &str = "def alpha_start():\n    return dispatch()\n\ndef dispatch():\n    return alpha_end()\n\ndef alpha_end():\n    return 1\n";
const BETA: &str = "def beta_start():\n    return dispatch()\n\ndef dispatch():\n    return beta_end()\n\ndef beta_end():\n    return 2\n";
const REAL: &str = "def real_step_one():\n    return 1\n\ndef real_step_two():\n    return 2\n\ndef real_step_three():\n    return 3\n\ndef orchestrate(unknown_obj):\n    a = real_step_one()\n    b = real_step_two()\n    c = real_step_three()\n    d = unknown_obj.smear(a + b + c)\n    return d\n";

fn noise() -> String {
    ('A'..='H')
        .map(|c| format!("class Noise{c}:\n    def smear(self, x): return x + 1\n"))
        .collect()
}

fn build_store(files: &[(&str, String)]) -> (tempfile::TempDir, KuzuGraphStore) {
    let tmp = tempfile::tempdir().expect("tempdir");
    let dir = tmp.path();
    for args in [
        vec!["init"],
        vec!["config", "user.email", "t@t.com"],
        vec!["config", "user.name", "T"],
    ] {
        assert!(Command::new("git")
            .args(&args)
            .current_dir(dir)
            .status()
            .expect("git")
            .success());
    }
    for (name, body) in files {
        let p = dir.join(name);
        std::fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
        std::fs::write(&p, body).expect("write");
    }
    for args in [vec!["add", "-A"], vec!["commit", "-m", "fixtures"]] {
        assert!(Command::new("git")
            .args(&args)
            .current_dir(dir)
            .status()
            .expect("git")
            .success());
    }
    let (diff, sha) = IncrementalIndexer::new(dir)
        .expect("indexer")
        .run(None)
        .expect("run");
    let mut store = KuzuGraphStore::open(dir).expect("store");
    store.apply_diff("main", &diff).expect("apply");
    store.set_last_indexed_sha("main", &sha).expect("sha");
    (tmp, store)
}

fn collision_store() -> (tempfile::TempDir, KuzuGraphStore) {
    build_store(&[
        ("pkg/api.py", API.to_owned()),
        ("pkg/client.py", CLIENT.to_owned()),
        ("pkg/alpha.py", ALPHA.to_owned()),
        ("pkg/beta.py", BETA.to_owned()),
    ])
}

fn path_names(r: &agent::AgentTracePathResponse) -> Vec<&str> {
    r.path.iter().map(|s| s.qualified_name.as_str()).collect()
}

fn trace(
    store: &KuzuGraphStore,
    from: &str,
    to: &str,
    include_inferred: bool,
) -> agent::AgentTracePathResponse {
    agent::trace_path(
        store,
        "main",
        from,
        to,
        AgentQueryOptions {
            include_inferred,
            ..Default::default()
        },
    )
    .expect("trace_path")
}

#[test]
fn trace_path_qualified_direct_edge_is_found() {
    let _l = KUZU_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (_t, store) = collision_store();
    let r = trace(&store, "Client.get", "Client.request", false);
    assert_eq!(r.status, AgentStatus::Ok);
    assert!(r.found, "{}", r.answer);
    assert_eq!(path_names(&r), ["Client.get", "Client.request"]);
}

#[test]
fn trace_path_does_not_fabricate_cross_module_path() {
    let _l = KUZU_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (_t, store) = collision_store();
    let r = trace(&store, "alpha_start", "beta_end", true);
    assert_eq!(r.status, AgentStatus::Ok);
    assert!(!r.found, "fabricated path: {:?}", path_names(&r));
    let legacy = store
        .trace_path("main", "alpha_start", "beta_end")
        .expect("legacy trace");
    assert!(legacy.is_empty(), "store trace_path fabricated a path");
}

#[test]
fn trace_path_same_module_path_through_shared_name_stays_in_module() {
    let _l = KUZU_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (_t, store) = collision_store();
    for (module, start, end) in [
        ("alpha", "alpha_start", "alpha_end"),
        ("beta", "beta_start", "beta_end"),
    ] {
        let r = trace(&store, start, end, false);
        assert!(r.found, "{}", r.answer);
        assert_eq!(r.hops, 2);
        let file = format!("pkg/{module}.py");
        assert!(r.path.iter().all(|s| s.file == file), "{:?}", r.path);
    }
}

#[test]
fn trace_path_ambiguous_endpoint_returns_candidates() {
    let _l = KUZU_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (_t, store) = collision_store();
    let r = trace(&store, "dispatch", "alpha_end", false);
    assert_eq!(r.status, AgentStatus::Ambiguous);
    assert!(!r.found);
    let files: Vec<&str> = r.candidates.iter().map(|c| c.file.as_str()).collect();
    assert!(files.contains(&"pkg/alpha.py") && files.contains(&"pkg/beta.py"));
}

#[test]
fn trace_path_inferred_hop_needs_opt_in() {
    let _l = KUZU_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (_t, store) = collision_store();
    let strict = trace(&store, "Client.get", "BaseClient._merge_url", false);
    assert!(!strict.found);
    assert!(
        strict.next_action.is_some(),
        "should hint at include_inferred"
    );
    let loose = trace(&store, "Client.get", "BaseClient._merge_url", true);
    assert!(loose.found, "{}", loose.answer);
    assert!(loose
        .path
        .iter()
        .any(|s| s.confidence.as_deref() == Some("inferred")));
}

#[test]
fn deep_callers_do_not_merge_same_named_intermediates() {
    let _l = KUZU_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (_t, store) = collision_store();
    let deep = store
        .find_callers_deep("main", "alpha_end", 3)
        .expect("deep callers");
    let all: Vec<&str> = deep
        .hops
        .iter()
        .flatten()
        .map(|n| n.name.as_str())
        .collect();
    assert!(all.contains(&"alpha_start"), "{all:?}");
    assert!(
        !all.contains(&"beta_start"),
        "leaked across modules: {all:?}"
    );
}

fn noise_store() -> (tempfile::TempDir, KuzuGraphStore) {
    build_store(&[("pkg/real.py", REAL.to_owned()), ("pkg/noise.py", noise())])
}

#[test]
fn symbol_context_ranks_resolved_first_and_excludes_inferred_by_default() {
    let _l = KUZU_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (_t, store) = noise_store();
    let r = agent::symbol_context(&store, "main", "orchestrate", AgentQueryOptions::default())
        .expect("context");
    assert_eq!(r.callees.len(), 3, "{:?}", r.callees);
    assert!(r.callees.iter().all(|c| c.confidence != "inferred"));
    assert_eq!(r.coverage.confidence_mix.inferred, 0);
    assert!(r.coverage.confidence_mix.inferred_omitted > 0);
}

#[test]
fn symbol_context_opt_in_lists_inferred_last_with_callee_lines() {
    let _l = KUZU_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (_t, store) = noise_store();
    let r = agent::symbol_context(
        &store,
        "main",
        "orchestrate",
        AgentQueryOptions {
            include_inferred: true,
            ..Default::default()
        },
    )
    .expect("context");
    let confs: Vec<&str> = r.callees.iter().map(|c| c.confidence.as_str()).collect();
    let first_inferred = confs
        .iter()
        .position(|c| *c == "inferred")
        .expect("inferred");
    assert!(confs[..first_inferred].iter().all(|c| *c != "inferred"));
    assert!(confs[first_inferred..].iter().all(|c| *c == "inferred"));
    // Each row carries the callee's own definition line, never the call site.
    let mut noise_lines: Vec<u32> = r
        .callees
        .iter()
        .filter(|c| c.file.ends_with("noise.py"))
        .map(|c| c.line)
        .collect();
    noise_lines.sort_unstable();
    assert_eq!(noise_lines, [2, 4, 6, 8, 10, 12, 14, 16]);
    let mut real_lines: Vec<(String, u32)> = r
        .callees
        .iter()
        .filter(|c| c.file.ends_with("real.py"))
        .map(|c| (c.symbol.clone(), c.line))
        .collect();
    real_lines.sort();
    assert_eq!(
        real_lines,
        [
            ("real_step_one".to_owned(), 1),
            ("real_step_three".to_owned(), 7),
            ("real_step_two".to_owned(), 4)
        ]
    );
}

#[test]
fn find_callers_excludes_inferred_by_default() {
    let _l = KUZU_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (_t, store) = collision_store();
    let run = |include_inferred| {
        agent::find_callers(
            &store,
            "main",
            "BaseClient._merge_url",
            3,
            AgentQueryOptions {
                include_inferred,
                ..Default::default()
            },
        )
        .expect("callers")
    };
    let default = run(false);
    let opt_in = run(true);
    // build_request -> _merge_url is extracted; Client.request -> build_request
    // is inferred, and Client.get is only reachable through it.
    assert_eq!(default.coverage.total, 1, "{default:?}");
    assert_eq!(default.coverage.confidence_mix.inferred, 0);
    assert_eq!(default.coverage.confidence_mix.inferred_omitted, 1);
    assert_eq!(opt_in.coverage.total, 3, "{opt_in:?}");
    assert_eq!(opt_in.coverage.confidence_mix.inferred, 1);
    assert_eq!(opt_in.coverage.confidence_mix.inferred_omitted, 0);
}

#[test]
fn trace_json_keeps_legacy_path_keys() {
    let _l = KUZU_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (_t, store) = collision_store();
    let r = trace(&store, "Client.get", "Client.request", false);
    let json = serde_json::to_value(&r).expect("json");
    for step in json["path"].as_array().expect("path") {
        for key in ["kind", "name", "file", "start_line"] {
            assert!(step.get(key).is_some(), "legacy key {key} missing: {step}");
        }
    }
    assert_eq!(json["path"][0]["name"], "get");
    assert_eq!(json["found"], true);
}

#[test]
fn trace_unreachable_hints_include_inferred_without_probing() {
    let _l = KUZU_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (_t, store) = collision_store();
    let r = trace(&store, "alpha_start", "beta_end", false);
    assert!(!r.found);
    let next = r.next_action.expect("hint");
    assert!(next.contains("include_inferred"), "{next}");
}

#[test]
fn trace_accepts_candidate_id_for_identical_qualified_names() {
    let _l = KUZU_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (_t, store) = collision_store();
    let amb = trace(&store, "dispatch", "alpha_end", false);
    let beta_dispatch = amb
        .candidates
        .iter()
        .find(|c| c.file == "pkg/beta.py")
        .expect("beta candidate");
    let alpha_dispatch = amb
        .candidates
        .iter()
        .find(|c| c.file == "pkg/alpha.py")
        .expect("alpha candidate");
    let ok = trace(&store, &alpha_dispatch.id, "alpha_end", false);
    assert!(ok.found, "{}", ok.answer);
    assert_eq!(ok.hops, 1);
    let none = trace(&store, &beta_dispatch.id, "alpha_end", false);
    assert_eq!(none.status, AgentStatus::Ok);
    assert!(!none.found);
}

#[test]
fn trace_ambiguous_to_and_missing_endpoints() {
    let _l = KUZU_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (_t, store) = collision_store();
    let amb = trace(&store, "alpha_start", "dispatch", false);
    assert_eq!(amb.status, AgentStatus::Ambiguous);
    assert!(amb.answer.contains("`to`"), "{}", amb.answer);
    let missing = trace(&store, "alpha_start", "no_such_symbol", false);
    assert_eq!(missing.status, AgentStatus::NotFound);
}

#[test]
fn trace_finds_recursive_call() {
    let _l = KUZU_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (_t, store) = build_store(&[(
        "rec.py",
        "def fact(n):\n    return fact(n - 1)\n".to_owned(),
    )]);
    let r = trace(&store, "fact", "fact", false);
    assert!(r.found, "{}", r.answer);
    assert_eq!(r.hops, 1);
}

#[test]
fn trace_exact_qualified_name_beyond_search_cap() {
    let _l = KUZU_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut src = String::new();
    for i in 0..60 {
        src.push_str(&format!(
            "class Z{i:02}Widget:\n    def run(self):\n        return 1\n\n"
        ));
    }
    src.push_str("class Widget:\n    def run(self):\n        return self.go()\n\n    def go(self):\n        return 2\n");
    let (_t, store) = build_store(&[("w.py", src)]);
    let r = trace(&store, "Widget.run", "Widget.go", false);
    assert_eq!(r.status, AgentStatus::Ok, "{}", r.answer);
    assert!(r.found, "{}", r.answer);
}

fn chain_store() -> (tempfile::TempDir, KuzuGraphStore) {
    let mut src = String::new();
    for i in 0..8 {
        src.push_str(&format!("def f{i}():\n    return f{}()\n\n", i + 1));
    }
    src.push_str("def f8():\n    return 1\n");
    build_store(&[("chain.py", src)])
}

#[test]
fn trace_hop_boundary_is_exactly_six() {
    let _l = KUZU_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (_t, store) = chain_store();
    assert!(trace(&store, "f0", "f6", false).found);
    assert!(!trace(&store, "f0", "f7", false).found);
}

fn add_edge(store: &mut KuzuGraphStore, src: &str, dst: &str, conf: EdgeConfidence, line: u32) {
    let id = |name: &str| {
        store
            .lookup_symbol("main", name, false)
            .expect("lookup")
            .into_iter()
            .next()
            .expect("node")
            .id
    };
    let edge = Edge::call(id(src), id(dst), line).with_confidence(conf);
    let diff = GraphDiff {
        added_edges: vec![edge],
        ..Default::default()
    };
    store.apply_diff("main", &diff).expect("apply edge");
}

#[test]
fn trace_prefers_resolved_path_over_shorter_inferred_shortcut() {
    let _l = KUZU_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (_t, mut store) = chain_store();
    add_edge(&mut store, "f0", "f3", EdgeConfidence::Inferred, 1);
    let strict = trace(&store, "f0", "f4", false);
    assert!(strict.found);
    assert_eq!(strict.hops, 4);
    let loose = trace(&store, "f0", "f4", true);
    assert_eq!(
        loose.hops,
        4,
        "resolved path must win: {:?}",
        path_names(&loose)
    );
    assert!(loose
        .path
        .iter()
        .skip(1)
        .all(|s| s.confidence.as_deref() != Some("inferred")));
}

fn parallel_edge_store(inferred_first: bool) -> (tempfile::TempDir, KuzuGraphStore) {
    let (t, mut store) = noise_store();
    let drop = GraphDiff {
        removed_edges: vec![{
            let id = |n: &str| {
                store.lookup_symbol("main", n, false).expect("l")[0]
                    .id
                    .clone()
            };
            (id("orchestrate"), id("real_step_one"), EdgeKind::Calls)
        }],
        ..Default::default()
    };
    store.apply_diff("main", &drop).expect("drop");
    let order = if inferred_first {
        [EdgeConfidence::Inferred, EdgeConfidence::Extracted]
    } else {
        [EdgeConfidence::Extracted, EdgeConfidence::Inferred]
    };
    for conf in order {
        add_edge(&mut store, "orchestrate", "real_step_one", conf, 10);
    }
    (t, store)
}

#[test]
fn symbol_context_keeps_strongest_parallel_edge_in_either_order() {
    let _l = KUZU_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    for inferred_first in [true, false] {
        let (_t, store) = parallel_edge_store(inferred_first);
        for include_inferred in [false, true] {
            let r = agent::symbol_context(
                &store,
                "main",
                "orchestrate",
                AgentQueryOptions {
                    include_inferred,
                    ..Default::default()
                },
            )
            .expect("context");
            let one: Vec<_> = r
                .callees
                .iter()
                .filter(|c| c.symbol == "real_step_one")
                .collect();
            assert_eq!(one.len(), 1, "inferred_first={inferred_first} {one:?}");
            assert_eq!(
                one[0].confidence, "extracted",
                "inferred_first={inferred_first} include={include_inferred}"
            );
            if !include_inferred {
                let loose = subgraph(&store, "orchestrate", 1, true);
                assert_eq!(
                    r.coverage.confidence_mix.inferred_omitted,
                    loose.coverage.confidence_mix.inferred,
                    "a parallel verified edge is not an omission"
                );
            }
        }
    }
}

#[test]
fn find_callers_keeps_strongest_parallel_edge_and_exact_omitted_count() {
    let _l = KUZU_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    for inferred_first in [true, false] {
        let (_t, store) = parallel_edge_store(inferred_first);
        for include_inferred in [false, true] {
            let r = agent::find_callers(
                &store,
                "main",
                "real_step_one",
                1,
                AgentQueryOptions {
                    include_inferred,
                    ..Default::default()
                },
            )
            .expect("callers");
            assert_eq!(r.evidence.len(), 1, "{r:?}");
            assert_eq!(r.evidence[0].confidence, "extracted", "{r:?}");
            assert_eq!(r.coverage.confidence_mix.inferred_omitted, 0, "{r:?}");
        }
    }
}

#[test]
fn get_subgraph_ranks_inferred_last() {
    let _l = KUZU_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (_t, store) = noise_store();
    let r = agent::get_subgraph(
        &store,
        "main",
        "orchestrate",
        1,
        "out",
        AgentQueryOptions {
            limit: 3,
            include_inferred: true,
            ..Default::default()
        },
    )
    .expect("subgraph");
    assert_eq!(r.evidence.len(), 3);
    assert!(
        r.evidence.iter().all(|e| e.confidence != "inferred"),
        "{:?}",
        r.evidence
    );
}

#[test]
fn hidden_inferred_callers_raise_risk_and_hint_next_action() {
    let _l = KUZU_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut src = String::from("class Target:\n    def go(self):\n        return 1\n\n");
    for i in 0..12 {
        src.push_str(&format!("def c{i}(x):\n    return x.go()\n\n"));
    }
    let (_t, store) = build_store(&[("t.py", src)]);
    let r = agent::find_callers(&store, "main", "Target.go", 1, AgentQueryOptions::default())
        .expect("callers");
    assert_eq!(r.coverage.total, 0, "{r:?}");
    assert_eq!(r.coverage.confidence_mix.inferred_omitted, 12);
    assert_ne!(r.risk_level, "LOW", "hidden callers must not read as LOW");
    let next = r.next_action.expect("next_action");
    assert!(next.contains("include_inferred"), "{next}");
}

#[test]
fn get_subgraph_keeps_strongest_parallel_edge_in_either_order() {
    let _l = KUZU_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    for inferred_first in [true, false] {
        let (_t, store) = parallel_edge_store(inferred_first);
        for include_inferred in [false, true] {
            let r = subgraph(&store, "orchestrate", 1, include_inferred);
            let one: Vec<_> = r
                .evidence
                .iter()
                .filter(|e| e.symbol == "real_step_one")
                .collect();
            assert_eq!(one.len(), 1, "inferred_first={inferred_first} {one:?}");
            assert_eq!(
                one[0].confidence, "extracted",
                "inferred_first={inferred_first} include={include_inferred}"
            );
        }
    }
}

fn subgraph(
    store: &KuzuGraphStore,
    seed: &str,
    depth: u8,
    include_inferred: bool,
) -> agent::AgentSubgraphResponse {
    agent::get_subgraph(
        store,
        "main",
        seed,
        depth,
        "out",
        AgentQueryOptions {
            limit: 100,
            budget_tokens: 4000,
            include_inferred,
        },
    )
    .expect("subgraph")
}

#[test]
fn get_subgraph_excludes_inferred_by_default_and_reports_it() {
    let _l = KUZU_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (_t, store) = noise_store();
    let strict = subgraph(&store, "orchestrate", 1, false);
    let loose = subgraph(&store, "orchestrate", 1, true);

    assert!(strict.evidence.iter().all(|e| e.confidence != "inferred"));
    assert!(loose.evidence.iter().any(|e| e.confidence == "inferred"));
    let hidden = strict.coverage.confidence_mix.inferred_omitted;
    assert_eq!(hidden, loose.coverage.confidence_mix.inferred);
    assert!(hidden > 0);
    assert!(
        strict.answer.contains("include_inferred"),
        "{}",
        strict.answer
    );
    let next = strict.next_action.clone().expect("next_action");
    assert!(next.contains("include_inferred"), "{next}");
    assert_eq!(loose.coverage.confidence_mix.inferred_omitted, 0);
    assert!(loose.next_action.is_none(), "{:?}", loose.next_action);

    for row in &strict.evidence {
        assert!(
            loose.evidence.iter().any(|l| l.relation == row.relation
                && l.qualified_name == row.qualified_name
                && l.confidence == row.confidence),
            "flag-on result is missing {row:?}"
        );
    }
}

#[test]
fn get_subgraph_does_not_traverse_inferred_edges() {
    let _l = KUZU_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (_t, mut store) = chain_store();
    add_edge(&mut store, "f0", "f3", EdgeConfidence::Inferred, 1);
    let strict = subgraph(&store, "f0", 2, false);
    let loose = subgraph(&store, "f0", 2, true);
    // f0, f1, f2 are verified; f3 and f4 hang off the inferred shortcut.
    assert_eq!(strict.coverage.graph_nodes, 3, "{strict:?}");
    assert_eq!(strict.coverage.graph_edges, 2, "{strict:?}");
    assert_eq!(strict.coverage.confidence_mix.inferred_omitted, 1);
    assert_eq!(loose.coverage.graph_nodes, 5, "{loose:?}");
}

#[test]
fn get_subgraph_counts_inferred_edges_between_returned_nodes() {
    let _l = KUZU_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (_t, mut store) = build_store(&[(
        "tri.py",
        "def a():\n    return 1\n\ndef b():\n    return 2\n\ndef s():\n    return a() + b()\n"
            .to_owned(),
    )]);
    add_edge(&mut store, "a", "b", EdgeConfidence::Inferred, 1);
    let strict = subgraph(&store, "s", 1, false);
    assert_eq!(strict.coverage.graph_nodes, 3, "{strict:?}");
    assert_eq!(strict.coverage.graph_edges, 2, "{strict:?}");
    assert_eq!(strict.coverage.confidence_mix.inferred_omitted, 1);
    assert!(strict.next_action.is_some());
}

#[test]
fn get_subgraph_does_not_report_doc_mentions_as_omitted() {
    let _l = KUZU_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (_t, store) = build_store(&[
        ("lib.py", "def documented():\n    return 1\n".to_owned()),
        (
            "guide.md",
            "# Guide\n\nCall `documented` first.\n".to_owned(),
        ),
    ]);
    let edges = store.list_all_edges("main").expect("edges");
    assert!(
        edges
            .iter()
            .any(|e| e.confidence == EdgeConfidence::Inferred),
        "fixture needs an inferred doc reference: {edges:?}"
    );
    let r = agent::get_subgraph(
        &store,
        "main",
        "documented",
        1,
        "both",
        AgentQueryOptions::default(),
    )
    .expect("subgraph");
    assert_eq!(r.coverage.confidence_mix.inferred_omitted, 0, "{r:?}");
    assert!(r.next_action.is_none(), "{:?}", r.next_action);
}

#[test]
fn ambiguity_next_action_points_at_candidate_ids() {
    let _l = KUZU_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (_t, store) = collision_store();
    let trace = trace(&store, "dispatch", "alpha_end", false);
    let callers = agent::find_callers(&store, "main", "dispatch", 1, AgentQueryOptions::default())
        .expect("callers");
    let ctx = agent::symbol_context(&store, "main", "dispatch", AgentQueryOptions::default())
        .expect("ctx");
    let sub = agent::get_subgraph(
        &store,
        "main",
        "dispatch",
        1,
        "both",
        AgentQueryOptions::default(),
    )
    .expect("sub");
    for (what, next) in [
        ("trace", trace.next_action),
        ("callers", callers.next_action),
        ("context", ctx.next_action),
        ("subgraph", sub.next_action),
    ] {
        let next = next.unwrap_or_default();
        assert!(next.contains("node id"), "{what}: {next}");
    }
}

#[test]
fn uppercase_node_id_selector_resolves() {
    let _l = KUZU_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (_t, store) = collision_store();
    let amb = trace(&store, "dispatch", "alpha_end", false);
    let alpha = amb
        .candidates
        .iter()
        .find(|c| c.file == "pkg/alpha.py")
        .expect("alpha");
    let r = trace(&store, &alpha.id.to_uppercase(), "alpha_end", false);
    assert!(r.found, "{}", r.answer);
}

#[test]
fn trace_truncation_is_reported_not_plain_no_path() {
    let _l = KUZU_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (_t, store) = chain_store();
    let store = store.with_trace_limits(3, 25);
    let r = trace(&store, "f0", "f6", false);
    assert!(!r.found);
    assert!(r.truncated, "{r:?}");
    assert!(r.answer.contains("incomplete"), "{}", r.answer);
    assert!(r.next_action.is_some());
    assert_eq!(serde_json::to_value(&r).expect("json")["truncated"], true);
    let ok = trace(&store, "f0", "f2", false);
    assert!(ok.found && !ok.truncated, "{ok:?}");
}

#[test]
fn legacy_trace_path_errors_instead_of_dropping_endpoints() {
    let _l = KUZU_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (_t, store) = collision_store();
    let store = store.with_trace_limits(20_000, 1);
    let err = store
        .trace_path("main", "dispatch", "alpha_end")
        .expect_err("two dispatch definitions exceed the endpoint cap of 1");
    assert!(err.to_string().contains("endpoint"), "{err}");
}

fn callee_symbols(r: &agent::AgentCalleesResponse) -> Vec<(String, String)> {
    r.hops
        .iter()
        .flat_map(|h| h.callees.iter())
        .map(|c| (c.name.clone(), c.confidence.clone()))
        .collect()
}

#[test]
fn find_callees_excludes_inferred_by_default_loss6() {
    let _l = KUZU_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (_t, store) = noise_store();
    let r = agent::find_callees(
        &store,
        "main",
        "orchestrate",
        1,
        AgentQueryOptions::default(),
    )
    .expect("callees");
    let got = callee_symbols(&r);
    assert_eq!(got.len(), 3, "{got:?}");
    assert!(got.iter().all(|(_, c)| c != "inferred"));
    assert_eq!(r.coverage.confidence_mix.inferred_omitted, 8);
    assert!(r
        .next_action
        .clone()
        .expect("hint")
        .contains("include_inferred"));
    let json = serde_json::to_value(&r).expect("json");
    assert_eq!(json["hops"][0]["hop"], 1);
    assert!(json["hops"][0]["callees"][0].get("start_line").is_some());
    assert_eq!(json["function"], "orchestrate");
}

#[test]
fn find_callees_opt_in_lists_inferred_last() {
    let _l = KUZU_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (_t, store) = noise_store();
    let r = agent::find_callees(
        &store,
        "main",
        "orchestrate",
        1,
        AgentQueryOptions {
            include_inferred: true,
            ..Default::default()
        },
    )
    .expect("callees");
    let got = callee_symbols(&r);
    assert_eq!(got.len(), 11, "{got:?}");
    let first_inferred = got
        .iter()
        .position(|(_, c)| c == "inferred")
        .expect("inferred");
    assert_eq!(first_inferred, 3);
    assert!(got[first_inferred..].iter().all(|(_, c)| c == "inferred"));
}

#[test]
fn find_callees_ambiguous_name_returns_candidates_and_stays_in_module() {
    let _l = KUZU_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (_t, store) = collision_store();
    let amb = agent::find_callees(&store, "main", "dispatch", 1, AgentQueryOptions::default())
        .expect("callees");
    assert_eq!(amb.status, AgentStatus::Ambiguous);
    assert!(amb.candidates.len() >= 2);
    let alpha = amb
        .candidates
        .iter()
        .find(|c| c.file == "pkg/alpha.py")
        .expect("alpha");
    let r = agent::find_callees(&store, "main", &alpha.id, 2, AgentQueryOptions::default())
        .expect("callees");
    let names: Vec<_> = callee_symbols(&r).into_iter().map(|(n, _)| n).collect();
    assert_eq!(names, ["alpha_end"]);
}

fn same_name_store() -> (tempfile::TempDir, KuzuGraphStore) {
    let files: Vec<(&str, String)> = ["a", "b", "c"]
        .iter()
        .map(|m| {
            (
                *m,
                format!(
                    "def go():\n    return 1\n\ndef call_{m}():\n    return go()\n\ndef top_{m}():\n    return call_{m}()\n"
                ),
            )
        })
        .map(|(m, body)| {
            (
                Box::leak(format!("pkg/{m}.py").into_boxed_str()) as &str,
                body,
            )
        })
        .collect();
    build_store(&files)
}

#[test]
fn deep_callers_report_truncation_when_seeds_exceed_cap() {
    let _l = KUZU_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (_t, store) = same_name_store();
    let full = store.find_callers_deep("main", "go", 1).expect("deep");
    assert!(!full.truncated);
    let mut names: Vec<_> = full.hops[0].iter().map(|n| n.name.as_str()).collect();
    names.sort_unstable();
    assert_eq!(names, ["call_a", "call_b", "call_c"]);

    let store = store.with_deep_limits(2, 10_000);
    let cut = store.find_callers_deep("main", "go", 1).expect("deep");
    assert!(cut.truncated, "dropping seeds must be signaled");
    assert_eq!(cut.hops[0].len(), 2);
}

#[test]
fn deep_callers_report_truncation_when_node_budget_exceeded() {
    let _l = KUZU_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (_t, store) = same_name_store();
    let store = store.with_deep_limits(100, 1);
    let cut = store.find_callers_deep("main", "go", 2).expect("deep");
    assert!(cut.truncated);
    assert!(cut.hops.iter().map(Vec::len).sum::<usize>() <= 1);
}

#[test]
fn truncated_deep_callers_never_report_low_risk() {
    let _l = KUZU_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (_t, store) = same_name_store();
    let store = store.with_deep_limits(1, 10_000);
    let cut = store.find_callers_deep("main", "go", 1).expect("deep");
    assert!(cut.truncated);
    assert_eq!(cut.risk_level, "UNKNOWN");
}

#[test]
fn seed_truncation_still_expands_every_hop() {
    let _l = KUZU_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (_t, store) = same_name_store();
    let store = store.with_deep_limits(2, 10_000);
    let cut = store.find_callers_deep("main", "go", 2).expect("deep");
    assert!(cut.truncated);
    assert_eq!(
        cut.hops.len(),
        2,
        "hop 2 must still run: {:?}",
        cut.hops.len()
    );
    assert_eq!(cut.hops[0].len(), 2);
    assert_eq!(cut.hops[1].len(), 2);
}

#[test]
fn node_budget_keeps_extracted_over_resolved() {
    let _l = KUZU_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (_t, mut store) = noise_store();
    let id = |store: &KuzuGraphStore, n: &str| {
        store.lookup_symbol("main", n, false).expect("l")[0]
            .id
            .clone()
    };
    let drop = GraphDiff {
        removed_edges: vec![(
            id(&store, "orchestrate"),
            id(&store, "real_step_one"),
            EdgeKind::Calls,
        )],
        ..Default::default()
    };
    store.apply_diff("main", &drop).expect("drop");
    add_edge(
        &mut store,
        "orchestrate",
        "real_step_one",
        EdgeConfidence::Resolved,
        10,
    );
    add_edge(
        &mut store,
        "real_step_two",
        "real_step_one",
        EdgeConfidence::Extracted,
        5,
    );
    let store = store.with_deep_limits(100, 1);
    let cut = store
        .find_callers_deep("main", "real_step_one", 1)
        .expect("deep");
    assert!(cut.truncated);
    assert_eq!(cut.hops[0].len(), 1);
    assert_eq!(
        cut.hops[0][0].name, "real_step_two",
        "extracted must outrank resolved"
    );
}

fn plain_defs(names: &[&str]) -> String {
    names
        .iter()
        .map(|n| format!("def {n}():\n    return 0\n\n"))
        .collect()
}

fn opts(include_inferred: bool, limit: usize) -> AgentQueryOptions {
    AgentQueryOptions {
        include_inferred,
        limit,
        ..Default::default()
    }
}

fn risk_order(level: &str) -> u8 {
    ["LOW", "MEDIUM", "HIGH", "CRITICAL"]
        .iter()
        .position(|l| *l == level)
        .expect("known risk level") as u8
}

#[test]
fn inferred_direct_edge_never_shadows_verified_two_hop_caller() {
    let _l = KUZU_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (_t, mut store) = build_store(&[(
        "pkg/m.py",
        plain_defs(&["target_fn", "via_b", "caller_a", "caller_c", "caller_d"]),
    )]);
    add_edge(
        &mut store,
        "via_b",
        "target_fn",
        EdgeConfidence::Extracted,
        1,
    );
    for caller in ["caller_a", "caller_c", "caller_d"] {
        add_edge(&mut store, caller, "target_fn", EdgeConfidence::Inferred, 1);
        add_edge(&mut store, caller, "via_b", EdgeConfidence::Extracted, 2);
    }
    let run = |include_inferred| {
        agent::find_callers(&store, "main", "target_fn", 2, opts(include_inferred, 50))
            .expect("callers")
    };
    let strict = run(false);
    let loose = run(true);
    assert_eq!(strict.risk_level, "MEDIUM", "{strict:?}");
    assert!(
        risk_order(&loose.risk_level) >= risk_order(&strict.risk_level),
        "inferred lowered risk: {} -> {}",
        strict.risk_level,
        loose.risk_level
    );
    let verified = |r: &agent::AgentCallersResponse| -> Vec<String> {
        let mut v: Vec<String> = r
            .evidence
            .iter()
            .filter(|e| e.confidence != "inferred")
            .map(|e| e.qualified_name.clone())
            .collect();
        v.sort();
        v
    };
    assert_eq!(verified(&loose), verified(&strict));
    assert_eq!(loose.evidence.len(), strict.evidence.len(), "no duplicates");
}

#[test]
fn verified_callees_across_hops_claim_budget_before_inferred() {
    let _l = KUZU_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (_t, mut store) = build_store(&[(
        "pkg/m.py",
        plain_defs(&[
            "root_fn", "hop_one", "hop_two", "guess_a", "guess_b", "guess_c",
        ]),
    )]);
    add_edge(
        &mut store,
        "root_fn",
        "hop_one",
        EdgeConfidence::Extracted,
        1,
    );
    add_edge(
        &mut store,
        "hop_one",
        "hop_two",
        EdgeConfidence::Extracted,
        1,
    );
    for guess in ["guess_a", "guess_b", "guess_c"] {
        add_edge(&mut store, "root_fn", guess, EdgeConfidence::Inferred, 2);
    }
    let names = |r: &agent::AgentCalleesResponse| -> Vec<(usize, String, String)> {
        r.hops
            .iter()
            .flat_map(|h| {
                h.callees
                    .iter()
                    .map(move |c| (h.hop, c.name.clone(), c.confidence.clone()))
            })
            .collect()
    };
    let strict = agent::find_callees(&store, "main", "root_fn", 2, opts(false, 2)).expect("strict");
    let loose = agent::find_callees(&store, "main", "root_fn", 2, opts(true, 2)).expect("loose");
    let verified_strict: Vec<_> = names(&strict).into_iter().map(|(_, n, _)| n).collect();
    assert_eq!(verified_strict, ["hop_one", "hop_two"]);
    let verified_loose: Vec<_> = names(&loose)
        .into_iter()
        .filter(|(_, _, c)| c != "inferred")
        .map(|(_, n, _)| n)
        .collect();
    assert_eq!(verified_loose, verified_strict, "{loose:?}");
    assert_eq!(names(&loose).len(), 2, "limit respected: {loose:?}");

    let roomy = agent::find_callees(&store, "main", "root_fn", 2, opts(true, 4)).expect("roomy");
    let got = names(&roomy);
    assert_eq!(got.len(), 4);
    assert_eq!(got.iter().filter(|(_, _, c)| c == "inferred").count(), 2);
}

fn cycle_store() -> (tempfile::TempDir, KuzuGraphStore) {
    let (t, mut store) = build_store(&[(
        "pkg/m.py",
        plain_defs(&["rec_fn", "cyc_a", "cyc_b", "cyc_ghost"]),
    )]);
    add_edge(&mut store, "rec_fn", "rec_fn", EdgeConfidence::Extracted, 1);
    add_edge(&mut store, "cyc_a", "cyc_b", EdgeConfidence::Extracted, 1);
    add_edge(&mut store, "cyc_b", "cyc_a", EdgeConfidence::Extracted, 2);
    add_edge(
        &mut store,
        "cyc_a",
        "cyc_ghost",
        EdgeConfidence::Inferred,
        3,
    );
    add_edge(
        &mut store,
        "cyc_ghost",
        "cyc_a",
        EdgeConfidence::Inferred,
        4,
    );
    (t, store)
}

#[test]
fn callers_never_include_the_query_target() {
    let _l = KUZU_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (_t, store) = cycle_store();
    for include_inferred in [false, true] {
        let rec = agent::find_callers(&store, "main", "rec_fn", 2, opts(include_inferred, 50))
            .expect("rec");
        assert!(rec.evidence.is_empty(), "{rec:?}");
        assert_eq!(rec.coverage.total, 0);
        assert_eq!(rec.risk_level, "LOW");
        let cyc = agent::find_callers(&store, "main", "cyc_a", 3, opts(include_inferred, 50))
            .expect("cyc");
        let names: Vec<_> = cyc.evidence.iter().map(|e| e.symbol.as_str()).collect();
        assert!(!names.contains(&"cyc_a"), "{names:?}");
        assert!(names.contains(&"cyc_b"), "{names:?}");
        assert_eq!(cyc.coverage.confidence_mix.extracted, 1, "{cyc:?}");
        let omitted = if include_inferred { 0 } else { 1 };
        assert_eq!(
            cyc.coverage.confidence_mix.inferred_omitted, omitted,
            "{cyc:?}"
        );
    }
}

#[test]
fn callees_never_include_the_query_target() {
    let _l = KUZU_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (_t, store) = cycle_store();
    let all = |r: &agent::AgentCalleesResponse| -> Vec<String> {
        r.hops
            .iter()
            .flat_map(|h| h.callees.iter().map(|c| c.name.clone()))
            .collect()
    };
    for include_inferred in [false, true] {
        let rec =
            agent::find_callees(&store, "main", "rec_fn", 2, opts(include_inferred, 50)).unwrap();
        assert!(all(&rec).is_empty(), "{rec:?}");
        assert_eq!(rec.coverage.total, 0);
        let cyc =
            agent::find_callees(&store, "main", "cyc_a", 3, opts(include_inferred, 50)).unwrap();
        let names = all(&cyc);
        assert!(!names.iter().any(|n| n == "cyc_a"), "{names:?}");
        assert!(names.iter().any(|n| n == "cyc_b"), "{names:?}");
        let omitted = if include_inferred { 0 } else { 1 };
        assert_eq!(
            cyc.coverage.confidence_mix.inferred_omitted, omitted,
            "{cyc:?}"
        );
    }
}
