//! Regression tests for #215: same-name methods on different owner types must
//! get distinct IDs, so Contains and Calls edges land on the right owner.

use std::{collections::BTreeSet, fs};

use gitcortex_core::{
    graph::{GraphDiff, Node, NodeId},
    schema::{EdgeConfidence, EdgeKind},
};

use crate::IncrementalIndexer;

pub(super) fn index(file: &str, source: &str) -> GraphDiff {
    let repo = tempfile::tempdir().expect("repo");
    let path = repo.path().join(file);
    fs::write(&path, source).expect("fixture");
    IncrementalIndexer::new(repo.path())
        .expect("indexer")
        .index_files_from_disk(&[path])
        .expect("index")
}

fn nodes_named<'a>(diff: &'a GraphDiff, qualified: &str) -> Vec<&'a Node> {
    diff.added_nodes
        .iter()
        .filter(|node| node.qualified_name == qualified)
        .collect()
}

fn id_of(diff: &GraphDiff, qualified: &str) -> NodeId {
    let found = nodes_named(diff, qualified);
    assert_eq!(found.len(), 1, "expected one node `{qualified}`: {found:?}");
    found[0].id.clone()
}

fn qualified_of(diff: &GraphDiff, id: &NodeId) -> String {
    diff.added_nodes
        .iter()
        .find(|node| &node.id == id)
        .map(|node| node.qualified_name.clone())
        .unwrap_or_else(|| format!("<dangling {id:?}>"))
}

fn targets(diff: &GraphDiff, src: &str, kind: EdgeKind) -> BTreeSet<String> {
    let src = id_of(diff, src);
    diff.added_edges
        .iter()
        .filter(|edge| edge.src == src && edge.kind == kind)
        .map(|edge| qualified_of(diff, &edge.dst))
        .collect()
}

fn sources(diff: &GraphDiff, dst: &NodeId, kind: EdgeKind) -> BTreeSet<String> {
    diff.added_edges
        .iter()
        .filter(|edge| &edge.dst == dst && edge.kind == kind)
        .map(|edge| qualified_of(diff, &edge.src))
        .collect()
}

fn set(items: &[&str]) -> BTreeSet<String> {
    items.iter().map(|item| (*item).to_owned()).collect()
}

fn assert_contained_by(diff: &GraphDiff, member: &str, owner: &str) {
    let found = nodes_named(diff, member);
    assert!(!found.is_empty(), "missing node `{member}`");
    for node in found {
        assert_eq!(
            sources(diff, &node.id, EdgeKind::Contains),
            set(&[owner]),
            "`{member}` must be contained only by `{owner}`"
        );
    }
}

fn assert_extracted_call(diff: &GraphDiff, caller: &str, callee: &str) {
    let (src, dst) = (id_of(diff, caller), id_of(diff, callee));
    let edge = diff
        .added_edges
        .iter()
        .find(|edge| edge.src == src && edge.dst == dst && edge.kind == EdgeKind::Calls)
        .unwrap_or_else(|| panic!("missing call `{caller}` -> `{callee}`"));
    assert_eq!(edge.confidence, EdgeConfidence::Extracted);
}

#[test]
fn python_same_name_methods_keep_their_owner() {
    let diff = index(
        "models.py",
        "def save():\n    pass\n\n\
         def main():\n    save()\n\n\
         class A:\n    def __init__(self):\n        self.save()\n\n    def save(self):\n        pass\n\n\
         class B:\n    def __init__(self):\n        pass\n\n    def save(self):\n        pass\n",
    );
    for member in ["A.__init__", "A.save"] {
        assert_contained_by(&diff, member, "A");
    }
    for member in ["B.__init__", "B.save"] {
        assert_contained_by(&diff, member, "B");
    }
    assert_eq!(
        targets(&diff, "A", EdgeKind::Contains),
        set(&["A.__init__", "A.save"])
    );
    assert_eq!(
        targets(&diff, "A.__init__", EdgeKind::Calls),
        set(&["A.save"])
    );
    assert_extracted_call(&diff, "A.__init__", "A.save");
    assert_eq!(targets(&diff, "main", EdgeKind::Calls), set(&["save"]));
}

#[test]
fn go_same_name_methods_keep_their_receiver() {
    let diff = index(
        "store.go",
        "package store\n\n\
         type A struct{}\n\ntype B struct{}\n\n\
         func Save() {}\n\n\
         func (a A) Run() { a.Save() }\n\n\
         func (a A) Save() {}\n\n\
         func (b *B) Save() {}\n\n\
         func Main() { Save() }\n",
    );
    assert_contained_by(&diff, "A.Run", "A");
    assert_contained_by(&diff, "A.Save", "A");
    assert_contained_by(&diff, "B.Save", "B");
    assert_eq!(targets(&diff, "A.Run", EdgeKind::Calls), set(&["A.Save"]));
    assert_extracted_call(&diff, "A.Run", "A.Save");
    assert_eq!(targets(&diff, "Main", EdgeKind::Calls), set(&["Save"]));
}

#[test]
fn java_same_name_methods_and_overloads_keep_their_class() {
    let diff = index(
        "Store.java",
        "class A {\n    void run() { save(); this.save(); }\n    void save() {}\n}\n\n\
         class B {\n    B() {}\n    B(int size) {}\n    void save() {}\n}\n",
    );
    assert_contained_by(&diff, "A.run", "A");
    assert_contained_by(&diff, "A.save", "A");
    assert_contained_by(&diff, "B.save", "B");
    assert_eq!(nodes_named(&diff, "B.B").len(), 2, "both constructors");
    assert_contained_by(&diff, "B.B", "B");
    assert_eq!(targets(&diff, "A.run", EdgeKind::Calls), set(&["A.save"]));
    assert_extracted_call(&diff, "A.run", "A.save");
}

#[test]
fn typescript_this_calls_bind_to_the_class_not_a_free_function() {
    let diff = index(
        "store.ts",
        "function save() {}\n\n\
         function main() { save(); }\n\n\
         class A {\n  run() { this.save(); }\n  save() {}\n}\n\n\
         class B {\n  save() {}\n}\n",
    );
    assert_contained_by(&diff, "A.run", "A");
    assert_contained_by(&diff, "A.save", "A");
    assert_contained_by(&diff, "B.save", "B");
    assert!(
        sources(&diff, &id_of(&diff, "save"), EdgeKind::Contains)
            .iter()
            .all(|src| !matches!(src.as_str(), "A" | "B")),
        "free `save` must not be contained by a class"
    );
    assert_eq!(targets(&diff, "A.run", EdgeKind::Calls), set(&["A.save"]));
    assert_extracted_call(&diff, "A.run", "A.save");
    assert_eq!(targets(&diff, "main", EdgeKind::Calls), set(&["save"]));
}

/// `(callee qualified name, callee start line, call line)` of every Extracted
/// call out of `caller`.
pub(super) fn extracted_calls(diff: &GraphDiff, caller: &str) -> BTreeSet<(String, u32, u32)> {
    let src = id_of(diff, caller);
    diff.added_edges
        .iter()
        .filter(|edge| {
            edge.src == src
                && edge.kind == EdgeKind::Calls
                && edge.confidence == EdgeConfidence::Extracted
        })
        .map(|edge| {
            let dst = diff.added_nodes.iter().find(|node| node.id == edge.dst);
            (
                dst.map(|node| node.qualified_name.clone())
                    .unwrap_or_else(|| format!("<dangling {:?}>", edge.dst)),
                dst.map(|node| node.span.start_line).unwrap_or_default(),
                edge.line.unwrap_or_default(),
            )
        })
        .collect()
}

pub(super) fn lines(source: &[&str]) -> String {
    source.join("\n") + "\n"
}

#[test]
fn java_overloads_bind_by_unambiguous_arity_only() {
    let diff = index(
        "B.java",
        &lines(&[
            "class B {",                                // 1
            "    B() {}",                               // 2
            "    B(int size) {}",                       // 3
            "    void save() {}",                       // 4
            "    void save(int n) {}",                  // 5
            "    void log(String... xs) {}",            // 6
            "    void log(int n) {}",                   // 7
            "    void run() {",                         // 8
            "        save(1);",                         // 9
            "        save();",                          // 10
            "        log(1);",                          // 11
            "    }",                                    // 12
            "    static B make() { return new B(5); }", // 13
            "}",
        ]),
    );
    let expected: BTreeSet<_> = [("B.save".to_owned(), 5, 9), ("B.save".to_owned(), 4, 10)]
        .into_iter()
        .collect();
    assert_eq!(extracted_calls(&diff, "B.run"), expected);
    let expected: BTreeSet<_> = [("B.B".to_owned(), 3, 13)].into_iter().collect();
    assert_eq!(extracted_calls(&diff, "B.make"), expected);
}

#[test]
fn python_overloaded_or_redefined_methods_are_never_extracted_targets() {
    let diff = index(
        "over.py",
        &lines(&[
            "from typing import overload",
            "class A:",
            "    @overload",
            "    def m(self, x: int) -> int: ...",
            "    @overload",
            "    def m(self, x: str) -> str: ...",
            "    def m(self, x):",
            "        return x",
            "    def run(self):",
            "        self.m(1)",
        ]),
    );
    assert_eq!(extracted_calls(&diff, "A.run"), BTreeSet::new());
}

#[test]
fn typescript_nested_function_does_not_share_the_top_level_id() {
    let diff = index(
        "nested.ts",
        &lines(&[
            "function save() {}",
            "function outer() {",
            "  function save() {}",
            "}",
            "function main() { save(); }",
        ]),
    );
    assert_contained_by(&diff, "outer.save", "outer");
    assert!(
        !sources(&diff, &id_of(&diff, "save"), EdgeKind::Contains).contains("outer"),
        "top-level `save` must not be contained by `outer`"
    );
    assert_eq!(targets(&diff, "main", EdgeKind::Calls), set(&["save"]));
    assert_extracted_call(&diff, "main", "save");
}

#[test]
fn python_rebound_self_in_nested_scopes_does_not_bind_to_outer_class() {
    let diff = index(
        "nested.py",
        &lines(&[
            "class A:",
            "    def g(self):",
            "        pass",
            "    def run(self):",
            "        class Inner:",
            "            def h(self):",
            "                self.g()",
            "        return Inner",
        ]),
    );
    assert_eq!(extracted_calls(&diff, "A.run"), BTreeSet::new());
}

#[test]
fn typescript_function_expression_rebinds_this_but_arrow_keeps_it() {
    let diff = index(
        "rebind.ts",
        &lines(&[
            "class A {",                                   // 1
            "  save() {}",                                 // 2
            "  run() {",                                   // 3
            "    const f = function () { this.save(); };", // 4
            "    const g = () => this.save();",            // 5
            "  }",
            "}",
        ]),
    );
    let expected: BTreeSet<_> = [("A.save".to_owned(), 2, 5)].into_iter().collect();
    assert_eq!(extracted_calls(&diff, "A.run"), expected);
}

#[test]
fn java_anonymous_and_local_classes_do_not_bind_to_outer_class() {
    let diff = index(
        "A.java",
        &lines(&[
            "class A {",
            "    void run() {}",
            "    void go() {",
            "        Runnable r = new Runnable() { public void run() { this.run(); } };",
            "        class Local { void f() { run(); } }",
            "    }",
            "}",
        ]),
    );
    assert_eq!(extracted_calls(&diff, "A.go"), BTreeSet::new());
}

#[test]
fn non_self_receiver_calls_do_not_bind_to_a_free_function() {
    let py = index(
        "recv.py",
        "def save():\n    pass\n\nclass A:\n    def run(self, obj):\n        obj.save()\n",
    );
    assert_eq!(extracted_calls(&py, "A.run"), BTreeSet::new());
    let ts = index(
        "recv.ts",
        "function save() {}\nclass A {\n  run(obj: any) { obj.save(); }\n}\n",
    );
    assert_eq!(extracted_calls(&ts, "A.run"), BTreeSet::new());
}

#[test]
fn go_pointer_receiver_calls_bind_to_their_own_type() {
    let diff = index(
        "ptr.go",
        "package p\n\ntype A struct{}\n\ntype B struct{}\n\n\
         func (a A) Save() {}\n\nfunc (b *B) Save() {}\n\nfunc (b *B) Run() { b.Save() }\n",
    );
    assert_eq!(targets(&diff, "B.Run", EdgeKind::Calls), set(&["B.Save"]));
    assert_extracted_call(&diff, "B.Run", "B.Save");
}
