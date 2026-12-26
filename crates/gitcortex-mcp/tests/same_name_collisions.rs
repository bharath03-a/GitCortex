//! Same-name symbols across modules, types and languages keep their own callers.
mod support;

use gitcortex_core::schema::{EdgeKind, NodeKind};
use gitcortex_core::{graph::Node, store::GraphStore};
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

#[test]
#[ignore = "GCX-7: qualified names (Client.get, A::request) do not resolve in lookup/find-callers"]
fn qualified_query_resolves_to_one_definition() {
    let (_repo, store) = indexed();
    assert_eq!(
        describe(&store.lookup_symbol("main", "Client.get", false).unwrap()),
        ["py/client.py:Client.get"]
    );
}

#[test]
fn trace_path_short_name_stays_in_one_module() {
    let (_repo, store) = indexed();
    let path = describe(&store.trace_path("main", "alpha_start", "dispatch").unwrap());
    assert_eq!(path, ["py/alpha.py:alpha_start", "py/alpha.py:dispatch"]);
}

#[test]
#[ignore = "GCX-2: crash-boundary fixture (fail-closed marker on interrupted mutations) lands with GCX-2"]
fn interrupted_mutation_fails_closed() {}
