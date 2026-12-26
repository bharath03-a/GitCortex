//! GCX-7: ID-based trace-path / deep callers, resolved-before-inferred ranking.
use std::process::Command;
use std::sync::Mutex;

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
    let _l = KUZU_LOCK.lock().expect("lock");
    let (_t, store) = collision_store();
    let r = trace(&store, "Client.get", "Client.request", false);
    assert_eq!(r.status, AgentStatus::Ok);
    assert!(r.found, "{}", r.answer);
    assert_eq!(path_names(&r), ["Client.get", "Client.request"]);
}

#[test]
fn trace_path_does_not_fabricate_cross_module_path() {
    let _l = KUZU_LOCK.lock().expect("lock");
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
    let _l = KUZU_LOCK.lock().expect("lock");
    let (_t, store) = collision_store();
    let r = trace(&store, "alpha_start", "alpha_end", false);
    assert!(r.found, "{}", r.answer);
    assert_eq!(r.hops, 2);
    assert!(r.path.iter().all(|s| s.file == "pkg/alpha.py"));
}

#[test]
fn trace_path_ambiguous_endpoint_returns_candidates() {
    let _l = KUZU_LOCK.lock().expect("lock");
    let (_t, store) = collision_store();
    let r = trace(&store, "dispatch", "alpha_end", false);
    assert_eq!(r.status, AgentStatus::Ambiguous);
    assert!(!r.found);
    let files: Vec<&str> = r.candidates.iter().map(|c| c.file.as_str()).collect();
    assert!(files.contains(&"pkg/alpha.py") && files.contains(&"pkg/beta.py"));
}

#[test]
fn trace_path_inferred_hop_needs_opt_in() {
    let _l = KUZU_LOCK.lock().expect("lock");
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
    let _l = KUZU_LOCK.lock().expect("lock");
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
    let _l = KUZU_LOCK.lock().expect("lock");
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
    let _l = KUZU_LOCK.lock().expect("lock");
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
    // Callee rows must carry a line inside the callee's own file: noise.py has
    // 2 lines per class, real.py's orchestrate call sites are lines 10-13.
    for c in r.callees.iter().filter(|c| c.file.ends_with("noise.py")) {
        assert!(c.line <= 16, "caller line leaked into callee row: {c:?}");
        assert!(c.line % 2 == 0, "not a smear definition line: {c:?}");
    }
}

#[test]
fn find_callers_excludes_inferred_by_default() {
    let _l = KUZU_LOCK.lock().expect("lock");
    let (_t, store) = collision_store();
    let default = agent::find_callers(
        &store,
        "main",
        "BaseClient._merge_url",
        3,
        AgentQueryOptions::default(),
    )
    .expect("callers");
    assert!(default.coverage.confidence_mix.inferred == 0);
    let opt_in = agent::find_callers(
        &store,
        "main",
        "BaseClient._merge_url",
        3,
        AgentQueryOptions {
            include_inferred: true,
            ..Default::default()
        },
    )
    .expect("callers");
    assert!(opt_in.coverage.total >= default.coverage.total);
}
