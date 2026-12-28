//! `find_unused_symbols` when a name has more definitions than call resolution
//! links (`MAX_RESOLVE_FANOUT`), so its calls leave no edges.
mod support;

use gitcortex_core::{resolution::MAX_RESOLVE_FANOUT, schema::NodeKind, store::GraphStore};
use gitcortex_store::kuzu::KuzuGraphStore;
use support::{index_hook_path, TestRepo};

const COPIES: usize = MAX_RESOLVE_FANOUT + 1;

fn unused(store: &KuzuGraphStore, kind: Option<NodeKind>) -> Vec<String> {
    let mut names: Vec<String> = store
        .find_unused_symbols("main", kind)
        .unwrap()
        .iter()
        .map(|n| format!("{}:{}", n.file.display(), n.name))
        .collect();
    names.sort();
    names
}

fn copies(dir: &str, ext: &str, name: &str) -> Vec<String> {
    (0..COPIES)
        .map(|i| format!("{dir}/m{i}.{ext}:{name}"))
        .collect()
}

fn index(repo: &TestRepo) -> KuzuGraphStore {
    let mut store = KuzuGraphStore::open(repo.root()).unwrap();
    index_hook_path(repo, &mut store, "main");
    store
}

fn write_python(repo: &TestRepo) {
    for i in 0..COPIES {
        repo.write(
            &format!("py/m{i}.py"),
            &format!("class C{i}:\n    def handle(self):\n        return {i}\n\n    def orphan(self):\n        return {i}\n"),
        );
    }
}

const PY_CALLER: &str =
    "def main(items):\n    for item in items:\n        item.handle()\n\nmain([])\n";

#[test]
fn called_names_above_the_fanout_cap_are_not_unused() {
    let repo = TestRepo::new();
    write_python(&repo);
    repo.write("py/app.py", PY_CALLER);
    repo.commit("fixture");
    let store = index(&repo);
    let methods = unused(&store, Some(NodeKind::Method));
    assert_eq!(methods, copies("py", "py", "orphan"));
}

#[test]
fn incremental_updates_keep_the_answer_of_a_full_index() {
    let repo = TestRepo::new();
    write_python(&repo);
    repo.commit("definitions");
    let mut store = index(&repo);
    let mut all = copies("py", "py", "handle");
    all.extend(copies("py", "py", "orphan"));
    all.sort();
    assert_eq!(unused(&store, Some(NodeKind::Method)), all);

    repo.write("py/app.py", PY_CALLER);
    repo.commit("caller");
    index_hook_path(&repo, &mut store, "main");
    let methods = Some(NodeKind::Method);
    assert_eq!(
        unused(&store, methods.clone()),
        copies("py", "py", "orphan")
    );

    repo.remove("py/app.py");
    repo.commit("no caller");
    index_hook_path(&repo, &mut store, "main");
    assert_eq!(unused(&store, methods), all);
}

#[test]
fn used_types_above_the_fanout_cap_are_not_unused() {
    let repo = TestRepo::new();
    for i in 0..COPIES {
        repo.write(
            &format!("ts/m{i}.ts"),
            "export interface Options { a: number }\nexport interface Spare { a: number }\n",
        );
    }
    repo.write(
        "ts/app.ts",
        "export function start(o: Options): void {}\nstart({ a: 1 });\n",
    );
    repo.commit("fixture");
    let store = index(&repo);
    assert_eq!(
        unused(&store, Some(NodeKind::Interface)),
        copies("ts", "ts", "Spare")
    );
}

#[test]
fn a_qualified_call_counts_only_for_the_definition_it_names() {
    let repo = TestRepo::new();
    for i in 0..COPIES {
        repo.write(&format!("src/m{i}.rs"), "pub fn run() -> u8 { 1 }\n");
    }
    repo.write("src/app.rs", "pub fn go() -> u8 { crate::m0::run() }\n");
    repo.commit("fixture");
    let store = index(&repo);
    let mut expected = copies("src", "rs", "run");
    expected.remove(0);
    expected.insert(0, "src/app.rs:go".to_owned());
    assert_eq!(unused(&store, Some(NodeKind::Function)), expected);
}

#[test]
fn a_same_named_call_in_another_language_does_not_count() {
    let repo = TestRepo::new();
    write_python(&repo);
    repo.write("ts/app.ts", "export function f(x: any) { x.handle(); }\n");
    repo.commit("fixture");
    let store = index(&repo);
    let mut all = copies("py", "py", "handle");
    all.extend(copies("py", "py", "orphan"));
    all.sort();
    assert_eq!(unused(&store, Some(NodeKind::Method)), all);
}
