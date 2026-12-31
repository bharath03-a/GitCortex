//! GCX-148: hidden name-only matches are shown apart from confirmed evidence.
use std::process::Command;
use std::sync::Mutex;

use gitcortex_core::graph::{Edge, GraphDiff};
use gitcortex_core::schema::{EdgeConfidence, EdgeKind};
use gitcortex_core::store::GraphStore;
use gitcortex_indexer::IncrementalIndexer;
use gitcortex_mcp::mcp::agent::{self, AgentQueryOptions};
use gitcortex_store::kuzu::KuzuGraphStore;

static KUZU_LOCK: Mutex<()> = Mutex::new(());

fn git(dir: &std::path::Path, args: &[&str]) {
    let status = Command::new("git").args(args).current_dir(dir).status();
    assert!(status.expect("git").success(), "git {args:?}");
}

fn build_store(files: &[(&str, String)]) -> (tempfile::TempDir, KuzuGraphStore) {
    let tmp = tempfile::tempdir().expect("tempdir");
    let dir = tmp.path();
    git(dir, &["init"]);
    git(dir, &["config", "user.email", "t@t.com"]);
    git(dir, &["config", "user.name", "T"]);
    for (name, body) in files {
        let path = dir.join(name);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        std::fs::write(&path, body).expect("write");
    }
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-m", "fixtures"]);
    let (diff, sha) = IncrementalIndexer::new(dir)
        .expect("indexer")
        .run(None)
        .expect("run");
    let mut store = KuzuGraphStore::open(dir).expect("store");
    store.apply_diff("main", &diff).expect("apply");
    store.set_last_indexed_sha("main", &sha).expect("sha");
    (tmp, store)
}

/// `Target.go` has only name-only callers: many in one file, one in another,
/// one in a test.
fn hidden_only() -> (tempfile::TempDir, KuzuGraphStore) {
    let busy: String = (0..12)
        .map(|i| format!("def busy{i}(x):\n    return x.go()\n\n"))
        .collect();
    build_store(&[
        (
            "pkg/target.py",
            "class Target:\n    def go(self):\n        return 1\n".to_owned(),
        ),
        ("pkg/busy.py", busy),
        (
            "pkg/other.py",
            "def other(x):\n    return x.go()\n".to_owned(),
        ),
        (
            "tests/test_target.py",
            "def test_go(x):\n    return x.go()\n".to_owned(),
        ),
    ])
}

/// Three confirmed callees and eight same-named guesses.
fn mixed() -> (tempfile::TempDir, KuzuGraphStore) {
    let noise: String = ('A'..='H')
        .map(|c| format!("class Noise{c}:\n    def smear(self, x): return x + 1\n"))
        .collect();
    let real = "def one():\n    return 1\n\ndef two():\n    return 2\n\ndef three():\n    return 3\n\ndef orchestrate(obj):\n    one()\n    two()\n    three()\n    return obj.smear(1)\n";
    build_store(&[("pkg/real.py", real.to_owned()), ("pkg/noise.py", noise)])
}

fn options(budget_tokens: usize, include_inferred: bool) -> AgentQueryOptions {
    AgentQueryOptions {
        budget_tokens,
        include_inferred,
        ..Default::default()
    }
}

#[test]
fn callers_show_possible_matches_apart_from_confirmed_ones() {
    let _l = KUZU_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (_t, store) = hidden_only();
    let r = agent::find_callers(&store, "main", "Target.go", 1, options(2000, false)).unwrap();

    assert!(r.evidence.is_empty(), "{r:?}");
    assert_eq!(r.coverage.total, 0);
    assert_eq!(r.coverage.confidence_mix.inferred, 0);
    assert_eq!(r.coverage.confidence_mix.inferred_omitted, 14);
    assert!(!r.answer.contains("No callers found"), "{}", r.answer);
    assert!(r.answer.contains("No confirmed callers"), "{}", r.answer);
    assert!(r.answer.contains("14 possible"), "{}", r.answer);
    assert!(r.next_action.unwrap().contains("include_inferred"));

    assert_eq!(r.possible_matches.len(), 10);
    assert!(r
        .possible_matches
        .iter()
        .all(|m| m.relation == "possible_called_by" && !m.is_test));
    // One busy file does not crowd out the other.
    let files: Vec<_> = r.possible_matches[..2].iter().map(|m| &m.file).collect();
    assert_eq!(files, ["pkg/busy.py", "pkg/other.py"]);
}

#[test]
fn opting_in_keeps_its_meaning_and_adds_no_second_list() {
    let _l = KUZU_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (_t, store) = hidden_only();
    let r = agent::find_callers(&store, "main", "Target.go", 1, options(8000, true)).unwrap();
    assert_eq!(r.coverage.total, 14);
    assert!(r.possible_matches.is_empty(), "{r:?}");
    assert!(!serde_json::to_string(&r)
        .unwrap()
        .contains("possible_matches"));
}

#[test]
fn deep_callers_report_the_hop_a_possible_match_hangs_off() {
    let _l = KUZU_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (_t, store) = build_store(&[
        (
            "a.py",
            "class A:\n    def leaf(self):\n        return 1\n\n    def mid(self):\n        return self.leaf()\n"
                .to_owned(),
        ),
        ("b.py", "def guess(x):\n    return x.mid()\n".to_owned()),
    ]);
    let r = agent::find_callers(&store, "main", "A.leaf", 2, options(2000, false)).unwrap();
    assert_eq!(r.evidence.len(), 1, "{r:?}");
    assert_eq!(r.possible_matches.len(), 1, "{r:?}");
    assert_eq!(r.possible_matches[0].qualified_name, "guess");
    assert_eq!(r.possible_matches[0].hop, 2);
}

#[test]
fn a_full_first_hop_leaves_room_for_the_second_but_not_for_chains_of_guesses() {
    let _l = KUZU_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let guesses: Vec<(String, String)> = (0..7)
        .map(|i| {
            let body = format!(
                "pub fn guess{i}(x: &X) {{ x.leaf(); }}\npub fn beyond{i}() {{ guess{i}(todo!()); }}\n"
            );
            (format!("src/guess{i}.rs"), body)
        })
        .collect();
    let mut files = vec![
        (
            "src/lib.rs",
            "pub struct S;\nimpl S {\n    pub fn entry(&mut self) { self.leaf(); }\n    pub fn leaf(&self) {}\n}\n"
                .to_owned(),
        ),
        (
            "src/user.rs",
            "pub fn user(x: &mut S) { x.entry(); }\n".to_owned(),
        ),
    ];
    files.extend(
        guesses
            .iter()
            .map(|(name, body)| (name.as_str(), body.clone())),
    );
    let (_t, store) = build_store(&files);
    let r = agent::find_callers(&store, "main", "crate::S::leaf", 2, options(4000, false)).unwrap();

    let confirmed: Vec<_> = r.evidence.iter().map(|e| &e.qualified_name).collect();
    assert_eq!(confirmed, ["crate::S::entry"]);
    let possible: Vec<_> = r
        .possible_matches
        .iter()
        .map(|m| (m.qualified_name.as_str(), m.hop, m.via.as_deref()))
        .collect();
    assert_eq!(possible[0], ("crate::guess0", 1, None));
    assert_eq!(possible[1], ("crate::user", 2, Some("crate::S::entry")));
    assert_eq!(possible.len(), 8, "{possible:?}");
    assert!(possible.iter().all(|row| !row.0.contains("beyond")));
}

#[test]
fn deep_callees_name_the_confirmed_symbol_a_possible_match_hangs_off() {
    let _l = KUZU_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (_t, store) = build_store(&[
        (
            "src/lib.rs",
            "pub struct S;\nimpl S {\n    pub fn entry(&self, o: &O) { self.mid(o); }\n    fn mid(&self, o: &O) { o.far(); }\n}\n"
                .to_owned(),
        ),
        (
            "src/other.rs",
            "pub struct O;\nimpl O {\n    pub fn far(&self) { x.farther(); }\n    pub fn farther(&self) {}\n}\n"
                .to_owned(),
        ),
    ]);
    let r =
        agent::find_callees(&store, "main", "crate::S::entry", 3, options(4000, false)).unwrap();
    let possible: Vec<_> = r
        .possible_matches
        .iter()
        .map(|m| (m.qualified_name.as_str(), m.hop, m.via.as_deref()))
        .collect();
    assert_eq!(possible, [("crate::O::far", 2, Some("crate::S::mid"))]);
}

#[test]
fn every_surface_separates_confirmed_from_possible() {
    let _l = KUZU_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (_t, store) = mixed();
    let q = "orchestrate";

    let ctx = agent::symbol_context(&store, "main", q, options(4000, false)).unwrap();
    assert_eq!(ctx.callees.len(), 3);
    assert!(
        ctx.answer.contains("3 confirmed callee(s)"),
        "{}",
        ctx.answer
    );

    let sub = agent::get_subgraph(&store, "main", q, 1, "out", options(4000, false)).unwrap();
    assert!(sub.evidence.iter().all(|e| e.confidence != "inferred"));

    let callees = agent::find_callees(&store, "main", q, 1, options(4000, false)).unwrap();
    assert_eq!(callees.coverage.total, 3);
    assert!(callees.answer.contains("3 confirmed callee(s)"));

    for rows in [
        &ctx.possible_matches,
        &sub.possible_matches,
        &callees.possible_matches,
    ] {
        // Three confirmed rows leave seven places.
        assert_eq!(rows.len(), 7, "{rows:?}");
        assert!(rows
            .iter()
            .all(|m| m.relation == "possible_calls" && m.file == "pkg/noise.py"));
    }

    let upstream = agent::get_subgraph(&store, "main", q, 1, "in", options(4000, false)).unwrap();
    assert!(upstream.possible_matches.is_empty(), "{upstream:?}");
}

#[test]
fn subgraph_without_confirmed_relations_does_not_claim_there_are_none() {
    let _l = KUZU_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (_t, store) = hidden_only();
    let r = agent::get_subgraph(&store, "main", "other", 1, "out", options(2000, false)).unwrap();
    assert!(r.evidence.is_empty(), "{r:?}");
    assert!(
        r.answer.contains("no confirmed direct relationships"),
        "{}",
        r.answer
    );
    assert_eq!(r.possible_matches.len(), 1);
}

#[test]
fn a_tight_budget_keeps_confirmed_rows_and_some_possible_ones() {
    let _l = KUZU_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (_t, store) = mixed();
    for budget in [400, 450, 500, 600] {
        let opts = options(budget, false);
        let context = agent::symbol_context(&store, "main", "orchestrate", opts).unwrap();
        assert_eq!(context.callees.len(), 3, "{context:?}");
        assert!(!context.possible_matches.is_empty(), "{context:?}");
        let graph = agent::get_subgraph(&store, "main", "orchestrate", 1, "out", opts).unwrap();
        assert!(!graph.possible_matches.is_empty(), "{graph:?}");

        for (response, omitted) in [
            (serde_json::to_value(&context).unwrap(), 8),
            (serde_json::to_value(&graph).unwrap(), 8),
        ] {
            let mut data = response.as_object().unwrap().clone();
            agent::enforce_envelope_budget(&mut data, budget, 0);
            assert!(serde_json::to_vec(&data).unwrap().len() <= budget * 4);
            assert!(!data["possible_matches"].as_array().unwrap().is_empty());
            assert_eq!(
                data["coverage"]["confidence_mix"]["inferred_omitted"],
                omitted
            );
        }
    }
}

#[test]
fn an_unfound_path_says_that_name_only_edges_were_left_out() {
    let _l = KUZU_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (_t, store) = hidden_only();
    let trace = |include_inferred| {
        agent::trace_path(
            &store,
            "main",
            "other",
            "Target.go",
            options(2000, include_inferred),
        )
        .unwrap()
    };
    let hidden = trace(false);
    assert!(!hidden.found && hidden.inferred_excluded, "{hidden:?}");
    let shown = trace(true);
    assert!(shown.found && !shown.inferred_excluded, "{shown:?}");
}

#[test]
fn parallel_and_self_edges_keep_rows_and_counts_in_step() {
    let _l = KUZU_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (_t, mut store) = build_store(&[(
        "m.py",
        "def leaf():\n    return 1\n\ndef top():\n    return leaf()\n".to_owned(),
    )]);
    let id = |store: &KuzuGraphStore, name| {
        let nodes = store.lookup_symbol("main", name, false).unwrap();
        nodes[0].id.clone()
    };
    let (top, leaf) = (id(&store, "top"), id(&store, "leaf"));
    let guess = |dst, kind| Edge {
        src: top.clone(),
        dst,
        kind,
        line: Some(5),
        confidence: EdgeConfidence::Inferred,
    };
    let diff = GraphDiff {
        added_edges: vec![
            guess(leaf, EdgeKind::Calls),
            guess(top.clone(), EdgeKind::Calls),
        ],
        ..Default::default()
    };
    store.apply_diff("main", &diff).unwrap();

    // `leaf` has a confirmed edge too, so only the self-call stays a guess.
    let ctx = agent::symbol_context(&store, "main", "top", options(4000, false)).unwrap();
    let sub = agent::get_subgraph(&store, "main", "top", 1, "out", options(4000, false)).unwrap();
    for (rows, hidden) in [
        (
            &ctx.possible_matches,
            ctx.coverage.confidence_mix.inferred_omitted,
        ),
        (
            &sub.possible_matches,
            sub.coverage.confidence_mix.inferred_omitted,
        ),
    ] {
        assert_eq!(hidden, 1, "{rows:?}");
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0].qualified_name, "top");
    }

    // symbol_context never reports a type's use of itself.
    let diff = GraphDiff {
        added_edges: vec![guess(top.clone(), EdgeKind::Uses)],
        ..Default::default()
    };
    store.apply_diff("main", &diff).unwrap();
    let ctx = agent::symbol_context(&store, "main", "top", options(4000, false)).unwrap();
    assert_eq!(ctx.coverage.confidence_mix.inferred_omitted, 1, "{ctx:?}");
    assert_eq!(ctx.possible_matches.len(), 1, "{ctx:?}");
}

#[test]
fn subgraph_lists_direct_matches_only_but_counts_deeper_ones() {
    let _l = KUZU_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (_t, store) = build_store(&[(
        "a.py",
        "class A:\n    def smear(self): return 1\n\nclass B:\n    def smear(self): return 2\n\ndef mid(x):\n    return x.smear()\n\ndef top(x):\n    return mid(x)\n"
            .to_owned(),
    )]);
    let r = agent::get_subgraph(&store, "main", "top", 2, "out", options(4000, false)).unwrap();
    assert!(r.coverage.confidence_mix.inferred_omitted > 0, "{r:?}");
    assert!(r.possible_matches.is_empty(), "{r:?}");
    assert!(r.answer.contains("possible match(es)"), "{}", r.answer);
}
