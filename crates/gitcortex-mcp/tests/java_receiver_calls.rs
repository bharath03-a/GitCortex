//! Java method calls are confirmed when the source states the receiver's type.
//! Everything unclear stays a name-only match (GCX-151).
mod support;

use gitcortex_core::{
    schema::{EdgeConfidence, EdgeKind},
    store::GraphStore,
};
use gitcortex_store::kuzu::KuzuGraphStore;
use support::{assert_matches_rebuild, index_hook_path, TestRepo};

const ROOT: &str = "src/main/java/com/x";

/// `caller -> Type.m` of every call to a method named `m`, with a `?` behind
/// name-only matches. Methods outside [`ROOT`] carry their file.
fn calls(store: &KuzuGraphStore) -> Vec<String> {
    let nodes = store.list_all_nodes("main").unwrap();
    let node = |id| nodes.iter().find(|n| n.id == id).unwrap();
    let mut found: Vec<String> = store
        .list_all_edges("main")
        .unwrap()
        .into_iter()
        .filter(|edge| edge.kind == EdgeKind::Calls && node(edge.dst.clone()).name == "m")
        .map(|edge| {
            let target = node(edge.dst);
            let is_possible = edge.confidence == EdgeConfidence::Inferred;
            let file = target.file.to_string_lossy();
            let place = match file.strip_prefix(ROOT) {
                Some(_) => String::new(),
                None => format!("{file}:"),
            };
            format!(
                "{} -> {place}{}{}",
                node(edge.src).name,
                target.qualified_name,
                if is_possible { "?" } else { "" }
            )
        })
        .collect();
    found.sort();
    found
}

fn indexed(files: &[(&str, &str)]) -> (TestRepo, KuzuGraphStore) {
    let repo = TestRepo::new();
    for (file, text) in files {
        repo.write(file, text);
    }
    repo.commit("fixture");
    let mut store = KuzuGraphStore::open(repo.root()).unwrap();
    index_hook_path(&repo, &mut store, "main");
    (repo, store)
}

const A: &str = "package com.x.types;\npublic class A { public void m() {} }\n";
const B: &str = "package com.x.types;\npublic class B<T> { public void m() {} public static class In { public void m() {} } }\n";
const C: &str = "package com.x.app;\nclass C { void m() {} }\n";

/// Confirmed callees named `m` of `run` in the class `App` with `body`.
fn confirmed_in(head: &str, body: &str) -> Vec<String> {
    let app = format!("package com.x.app;\n{head}\n{body}\n");
    let (_repo, store) = indexed(&[
        ("src/main/java/com/x/types/A.java", A),
        ("src/main/java/com/x/types/B.java", B),
        ("src/main/java/com/x/app/C.java", C),
        ("src/main/java/com/x/app/App.java", &app),
    ]);
    calls(&store)
        .into_iter()
        .filter(|call| !call.ends_with('?'))
        .filter_map(|call| call.strip_prefix("run -> ").map(str::to_owned))
        .collect()
}

#[track_caller]
fn assert_confirmed(bodies: &[&str], expected: &[&str]) {
    for body in bodies {
        let head = "import com.x.types.A;\nimport com.x.types.B;";
        assert_eq!(confirmed_in(head, body), expected, "{body}");
    }
}

#[test]
fn stated_types_confirm_the_call() {
    assert_confirmed(
        &[
            "class App { void run(A a) { a.m(); } }",
            "class App { void run(final A a, B b) { if (a.ok()) { a.m(); } } }",
            "class App { void run() { A a = make(); a.m(); } }",
            "class App { void run() { com.x.types.A a = make(); a.m(); } }",
            "class App { A a; void run() { a.m(); } }",
            "class App { void run() { this.a.m(); } private final A a = null; }",
            "class App { void run(B a) { this.a.m(); } A a; }",
            "class App extends Base { void run(A a) { a.m(); } }",
            "class App { void run() { for (A a : all()) { a.m(); } } }",
            "class App { void run() { for (A a = one(); ; ) { a.m(); } } }",
            "class App { void run() { try (A a = open()) { a.m(); } } }",
            "class App { void run() { try { x(); } catch (A a) { a.m(); } } }",
            "class App { void run(A a) { all().forEach(x -> a.m()); } }",
            "class App { void run() { each((A a) -> a.m()); } }",
            "class App { App(A a) {} A a; <T> void run(T t) { a.m(); } }",
            "class App { void run() { { B a = two(); } A a = one(); a.m(); } }",
            "class App { void run(@Nullable A a) { a.m(); } }",
            "class App { B a; void run() { A a = one(), b = a.m(); } }",
            "class App { static class N { A a; void run() { a.m(); } } }",
            "record App(A a) { void run() { a.m(); } }",
        ],
        &["A.m"],
    );
}

#[test]
fn type_arguments_do_not_matter() {
    assert_confirmed(
        &[
            "class App { void run(B<A> b) { b.m(); } }",
            "class App { void run(B<?> b) { b.m(); } }",
            "class App { B<A> b; void run() { b.m(); } }",
        ],
        &["B.m"],
    );
}

#[test]
fn nested_and_same_package_types_are_found() {
    assert_confirmed(&["class App { void run(C c) { c.m(); } }"], &["C.m"]);
    assert_confirmed(&["class App { void run(B.In b) { b.m(); } }"], &["B.In.m"]);
    assert_confirmed(
        &[
            "class App { static class N { void m() {} } void run(N n) { n.m(); } }",
            "class App { static class N { void m() {} } void run(App.N n) { n.m(); } }",
            "class App { static class N { void m() {} void run(N n) { n.m(); } } }",
        ],
        &["App.N.m"],
    );
    let nested = confirmed_in(
        "import com.x.types.B.In;",
        "class App { void run(In b) { b.m(); } }",
    );
    assert_eq!(nested, ["B.In.m"]);
}

#[test]
fn receivers_without_one_stated_type_stay_possible() {
    assert_confirmed(
        &[
            "class App { void run() { var a = make(); a.m(); } }",
            "class App { void run(A[] a) { a.m(); } }",
            "class App { void run(A a[]) { a.m(); } }",
            "class App { void run(A... a) { a.m(); } }",
            "class App { <A> void run(A a) { a.m(); } }",
            "class App<A> { void run(A a) { a.m(); } }",
            "class App { void run() { class A { } A a = make(); a.m(); } }",
            "class App { void run() { try { x(); } catch (A | B a) { a.m(); } } }",
            "class App { void run() { make().m(); } }",
            "class App { void run(D a) { a.m(); } }",
            "class App { void run() { missing.m(); } }",
            "class App { void run(App o) { o.a.m(); } A a; }",
        ],
        &[],
    );
}

#[test]
fn a_hidden_variable_is_not_used() {
    assert_confirmed(
        &[
            "class App { A a; void run(Object a) { a.m(); } }",
            "class App { A a; void run() { var a = make(); a.m(); } }",
            "class App { A a; void run() { each(a -> a.m()); } }",
            "class App { A a; void run() { each((a, b) -> a.m()); } }",
            "class App { A a; void run(Object o) { if (!(o instanceof D a)) { return; } a.m(); } }",
            "class App { A a; void run(Object o) { switch (o) { case D a -> a.m(); } } }",
            "class App { A a; void run(Object o) { if (o instanceof R(D a, var b)) { a.m(); } } }",
            "class App { void run(A a) { class L { void x(Object o) { if (!(o instanceof D a)) { return; } a.m(); } } } }",
            "class App { A a; static class N extends Base { void run() { a.m(); } } }",
            "class App { A a; void run() { class L implements I { void x() { a.m(); } } } }",
        ],
        &[],
    );
}

#[test]
fn a_variable_ends_with_its_block() {
    assert_confirmed(
        &[
            "class App { B a; void run() { { A a = one(); } a.m(); } }",
            "class App { B a; void run() { a.m(); A a = one(); } }",
            "class App { B a; void run() { for (A a : all()) { } a.m(); } }",
            "class App { B a; void run() { for (A a : a.m()) { } } }",
            "class App { B a; void run() { try (A a = open()) { } finally { a.m(); } } }",
            "class App { B a; void run() { each((A a) -> 1); a.m(); } void other(A a) { } }",
        ],
        &["B.m"],
    );
}

#[test]
fn an_import_decides_between_types_of_one_name() {
    let files = |import: &str| {
        let app =
            format!("package com.x.app;\n{import}\nclass App {{ void run(T t) {{ t.m(); }} }}\n");
        let (_repo, store) = indexed(&[
            (
                "src/main/java/com/x/one/T.java",
                "package com.x.one;\npublic class T { public void m() {} }\n",
            ),
            (
                "lib/src/main/java/com/x/two/T.java",
                "package com.x.two;\npublic class T { public void m() {} }\n",
            ),
            ("src/main/java/com/x/app/App.java", &app),
        ]);
        calls(&store)
    };
    let (one, two) = (
        "run -> T.m",
        "run -> lib/src/main/java/com/x/two/T.java:T.m",
    );
    assert_eq!(
        files("import com.x.one.T;"),
        [one.to_owned(), format!("{two}?")]
    );
    assert_eq!(
        files("import com.x.two.T;"),
        [format!("{one}?"), two.to_owned()]
    );
    // Only the end of the directory agrees, so the package is another one.
    for import in [
        "import x.two.T;",
        "import static com.x.one.H.T;",
        "import com.x.one.*;",
    ] {
        assert_eq!(files(import), [format!("{one}?"), format!("{two}?")]);
    }
}

#[test]
fn an_inherited_member_type_leaves_the_call_open() {
    let (_repo, store) = indexed(&[
        (
            "src/main/java/com/x/app/T.java",
            "package com.x.app;\nclass T { void m() {} }\n",
        ),
        (
            "src/main/java/com/x/app/Base.java",
            "package com.x.app;\nclass Base { static class T { void m() {} } }\n",
        ),
        (
            "src/main/java/com/x/app/App.java",
            "package com.x.app;\nclass App extends Base { void run(T t) { t.m(); } }\n",
        ),
    ]);
    assert_eq!(calls(&store), ["run -> Base.T.m?", "run -> T.m?"]);
}

#[test]
fn overloads_stay_possible() {
    let (_repo, store) = indexed(&[
        (
            "src/main/java/com/x/app/T.java",
            "package com.x.app;\nclass T { void m() {} void m(int i) {} }\n",
        ),
        (
            "src/main/java/com/x/app/App.java",
            "package com.x.app;\nclass App { void run(T t) { t.m(); } }\n",
        ),
    ]);
    assert_eq!(calls(&store), ["run -> T.m?", "run -> T.m?"]);
}

/// The call means an overload of a base class that may not be indexed.
#[test]
fn another_argument_count_stays_possible() {
    assert_confirmed(
        &[
            "class N extends Base { void m(int i) {} } class App { void run(N n) { n.m(); } }",
            "class N extends Base { void m() {} } class App { void run(N n) { n.m(1, 2); } }",
            "class N extends Base { void m(int... i) {} } class App { void run(N n) { n.m(1); } }",
        ],
        &[],
    );
    assert_confirmed(
        &["class N { void m(Map<A, B> a, int b) {} } class App { void run(N n) { n.m(x(1, 2), /* c */ 3); } }"],
        &["N.m"],
    );
}

#[test]
fn two_copies_of_a_type_stay_possible() {
    let source = "package com.x.app;\nclass T { void m() {} }\n";
    let (_repo, store) = indexed(&[
        ("src/main/java/com/x/app/T.java", source),
        ("android/src/com/x/app/T.java", source),
        (
            "src/main/java/com/x/app/App.java",
            "package com.x.app;\nclass App { void run(T t) { t.m(); } }\n",
        ),
    ]);
    assert!(calls(&store).iter().all(|call| call.ends_with('?')));
}

/// The caller may mean the copy that inherits the method.
#[test]
fn a_copy_without_the_method_leaves_the_call_open() {
    let (own, copy) = ("src/main/java/p/T.java", "android/src/p/T.java");
    let with_method = "package p;\nclass T { void m() {} }\n";
    let (repo, mut store) = indexed(&[
        (copy, with_method),
        (
            "src/main/java/p/Z.java",
            "package p;\nclass Z { void m() {} }\n",
        ),
        (
            "src/main/java/p/App.java",
            "package p;\nclass App { void run(T t) { t.m(); } }\n",
        ),
    ]);
    let found = |method: &str| {
        let z = "run -> src/main/java/p/Z.java:Z.m?".to_owned();
        [format!("run -> {copy}:T.m{method}"), z]
    };
    assert_eq!(calls(&store), found(""));
    for (text, expected) in [
        (Some("package p;\nclass T extends Z { }\n"), found("?")),
        (None, found("")),
    ] {
        match text {
            Some(text) => repo.write(own, text),
            None => repo.remove(own),
        }
        repo.commit("other copy");
        index_hook_path(&repo, &mut store, "main");
        assert_eq!(calls(&store), expected);
        assert_matches_rebuild(&repo, &store, "main");
    }
}

#[test]
fn a_package_named_like_one_of_the_jdk_is_not_mixed_up() {
    let (_repo, store) = indexed(&[
        (
            "src/main/java/util/Stack.java",
            "package util;\npublic class Stack { public void m() {} }\n",
        ),
        (
            "src/main/java/com/x/app/App.java",
            "package com.x.app;\nimport java.util.Stack;\nclass App { void run(Stack s) { s.m(); } }\n",
        ),
    ]);
    assert_eq!(
        calls(&store),
        ["run -> src/main/java/util/Stack.java:Stack.m?"]
    );
}

const SUB: &str =
    "package com.x.types;\npublic class Sub extends A { @Override public void m() {} }\n";
const APP: &str =
    "package com.x.app;\nimport com.x.types.A;\nclass App { void run(A a) { a.m(); } }\n";

/// The override may be what runs, so it must not vanish from the answers.
#[test]
fn an_override_stays_a_possible_callee() {
    let (_repo, store) = indexed(&[
        ("src/main/java/com/x/types/A.java", A),
        ("src/main/java/com/x/types/Sub.java", SUB),
        ("src/main/java/com/x/app/App.java", APP),
    ]);
    assert_eq!(calls(&store), ["run -> A.m", "run -> Sub.m?"]);
}

#[test]
fn a_call_on_this_stays_confirmed_next_to_one_on_a_value() {
    assert_confirmed(
        &["class App { void m() {} void run(A a) { m(); a.m(); } }"],
        &["A.m", "App.m"],
    );
}

#[test]
fn a_confirmed_call_follows_changes_of_other_files() {
    let (repo, mut store) = indexed(&[
        ("src/main/java/com/x/types/A.java", A),
        ("src/main/java/com/x/app/App.java", APP),
    ]);
    assert_eq!(calls(&store), ["run -> A.m"]);

    let mut step = |files: &[(&str, Option<&str>)], expected: &[&str]| {
        for (file, text) in files {
            match text {
                Some(text) => repo.write(file, text),
                None => std::fs::remove_file(repo.root().join(file)).unwrap(),
            }
        }
        repo.commit("step");
        index_hook_path(&repo, &mut store, "main");
        assert_eq!(calls(&store), expected);
        assert_matches_rebuild(&repo, &store, "main");
    };
    let (a, sub) = (
        "src/main/java/com/x/types/A.java",
        "src/main/java/com/x/types/Sub.java",
    );
    step(&[(sub, Some(SUB))], &["run -> A.m", "run -> Sub.m?"]);
    step(
        &[(a, Some("package com.x.types;\npublic class A { }\n"))],
        &["run -> Sub.m?"],
    );
    step(&[(a, Some(A))], &["run -> A.m", "run -> Sub.m?"]);
    step(&[(sub, None)], &["run -> A.m"]);
    // Callers are re-read only through the changed parameter list.
    let other = "package com.x.types;\npublic class A { public void m(int i) {} }\n";
    step(&[(a, Some(other))], &["run -> A.m?"]);
    step(&[(a, Some(A))], &["run -> A.m"]);
    step(&[(a, None)], &[]);
    step(
        &[(a, Some(A)), (sub, Some(SUB))],
        &["run -> A.m", "run -> Sub.m?"],
    );
}
