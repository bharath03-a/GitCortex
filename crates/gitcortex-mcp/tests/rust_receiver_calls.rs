//! Rust method calls are confirmed when the source states the receiver's type.
//! Everything unclear stays a name-only match (GCX-151).
mod support;

use gitcortex_core::{
    schema::{EdgeConfidence, EdgeKind},
    store::GraphStore,
};
use gitcortex_store::kuzu::KuzuGraphStore;
use support::{assert_matches_rebuild, index_hook_path, TestRepo};

/// `caller -> file:Type::method` of every call to a method named `m`, with a
/// `?` behind name-only matches.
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
            format!(
                "{} -> {}:{}{}",
                node(edge.src).name,
                target.file.display(),
                target.qualified_name.trim_start_matches("crate::"),
                if edge.confidence == EdgeConfidence::Inferred {
                    "?"
                } else {
                    ""
                }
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

/// Types in another file, each with a method `m`.
const TYPES: &str = "\
pub struct A;
impl A { pub fn m(&self) {} }
pub struct B;
impl B { pub fn m(&self) {} }
pub struct G<T>(T);
impl G<u8> { pub fn m(&self) {} }
pub trait Tr { fn m(&self) {} }
";

/// Confirmed callees of `run` in `src/app.rs`.
fn confirmed(app: &str) -> Vec<String> {
    let app = format!("use crate::types::{{A, B, G, Tr}};\n{app}");
    let (_repo, store) = indexed(&[
        ("src/lib.rs", "mod app;\nmod types;\n"),
        ("src/types.rs", TYPES),
        ("src/app.rs", &app),
    ]);
    calls(&store)
        .into_iter()
        .filter(|call| !call.ends_with('?'))
        .filter_map(|call| call.strip_prefix("run -> ").map(str::to_owned))
        .collect()
}

#[track_caller]
fn assert_confirmed(sources: &[&str], expected: &[&str]) {
    for source in sources {
        assert_eq!(confirmed(source), expected, "{source}");
    }
}

#[test]
fn stated_types_confirm_the_call() {
    assert_confirmed(
        &[
            "fn run(a: A) { a.m(); }",
            "fn run(a: &A) { a.m(); }",
            "fn run(mut a: &mut A) { a.m(); }",
            "fn run<'x>(a: &'x &'x A) { let f = || a.m(); f(); }",
            "fn run(a: &crate::types::A) { a.m(); }",
            "fn run(a: &super::types::A, b: &B) { a.m(); }",
            "fn run(b: &B) { let a: &A = make(); if true { a.m(); } }",
            "struct S { a: A } impl S { fn run(&self) { self.a.m(); } }",
            "struct S<'x, T> { a: &'x A, t: T } impl<'x, T> S<'x, T> { fn run(&mut self) { self.a.m(); } }",
            "impl S { fn run(self) { self.i.a.m(); } } struct S { i: I } struct I { a: A }",
            "struct S<T> { a: A, t: T } fn run<T>(s: &S<T>) { s.a.m(); }",
            "struct S { a: A } fn run(a: A) { let s = S { a }; s.a.m(); }",
            "fn run(a: &A) { println!(\"{}\", a); a.m(); }",
            "fn run(a: &A, b: &B) { match b { x if a.ok() => {} _ => {} } a.m(); }",
        ],
        &["src/types.rs:A::m"],
    );
}

#[test]
fn types_declared_in_the_same_file_are_known() {
    assert_confirmed(
        &[
            "struct L; impl L { fn m(&self) {} } fn run(l: &L) { l.m(); }",
            "struct L; impl L { fn m(&self) {} fn run(&self, other: &Self) { other.m(); } }",
            "struct L; impl L { fn m(&self) {} } fn run() { let l = L {}; l.m(); }",
        ],
        &["src/app.rs:L::m"],
    );
}

#[test]
fn a_name_with_a_second_binding_stays_possible() {
    assert_confirmed(
        &[
            "fn run(a: &A, b: B) { let a = b; a.m(); }",
            "fn run(a: &A) { { let a = make(); a.m(); } }",
            "fn run(a: &A) { for a in all() { a.m(); } }",
            "fn run(a: &A) { if let Some(a) = get() { a.m(); } }",
            "fn run(a: &A) { while let Some(a) = get() { a.m(); } }",
            "fn run(a: &A) { match get() { Some(a) => a.m(), None => {} } }",
            "fn run(a: &A) { match get() { P { a, .. } => a.m(), _ => {} } }",
            "fn run(a: &A) { match get() { a @ Some(_) => a.m(), _ => {} } }",
            "fn run(a: &A) { all().for_each(|a| a.m()); }",
            "fn run(a: &A) { all().for_each(|(a, _): (B, u8)| a.m()); }",
            "fn run(a: &A) { fn inner(a: &B) { a.m(); } }",
            "fn run(a: &A) { let (a, b) = pair(); a.m(); }",
            "fn run() { let a: A = one(); let a: B = two(); a.m(); }",
            "fn run(a: &A) { rebind!(a, two()); a.m(); }",
            "fn run(a: &A, b: B) { let r#a = b; a.m(); }",
        ],
        &[],
    );
}

/// `a` is a static where the variable does not reach.
#[test]
fn a_variable_is_only_known_where_it_is_in_scope() {
    assert_confirmed(
        &[
            "fn run(a: &A) { fn inner() { a.m(); } }",
            "fn run() { if c() { let a: A = one(); } else { a.m(); } }",
            "fn run() { a.m(); let a: A = one(); }",
        ],
        &[],
    );
}

#[test]
fn types_that_do_not_settle_the_method_stay_possible() {
    assert_confirmed(
        &[
            "fn run<T: Tr>(a: T) { a.m(); }",
            "fn run<A: Tr>(a: A) { a.m(); }",
            "struct S<A> { a: A } impl<A: Tr> S<A> { fn run(&self) { self.a.m(); } }",
            "struct S<T>(T); impl<A: Tr> S<A> { fn run(&self, a: &A) { a.m(); } }",
            "trait Q<A: Tr> { fn run(&self, a: A) { a.m(); } }",
            "fn run(a: impl Tr) { a.m(); }",
            "fn run(a: &dyn Tr) { a.m(); }",
            "trait L { fn m(&self) {} } fn run(a: &L) { a.m(); }",
            "fn run(a: Box<A>) { a.m(); }",
            "fn run(a: std::rc::Rc<A>) { a.m(); }",
            "fn run(a: &std::cell::RefCell<A>) { a.borrow().m(); }",
            "fn run(a: G<u16>) { a.m(); }",
            "struct S { a: Box<A> } impl S { fn run(&self) { self.a.m(); } }",
            "fn run(a: [A; 2]) { a.m(); }",
            "fn run(a: *const A) { a.m(); }",
            "fn run() { let a = A::new(); a.m(); }",
            "fn run() { let a = A {}; a.m(); }",
            "type R = std::rc::Rc<A>; fn run(a: R) { a.m(); }",
            "struct D(A); impl std::ops::Deref for D { type Target = A; } fn run(d: &D) { d.m(); }",
            "impl Tr for A { fn m(&self) {} } fn run(a: &T) { a.m(); }",
            "use other::*; fn run(a: &Unknown) { a.m(); }",
            "fn run(a: &other::A) { a.m(); }",
            "mod other { pub struct A; impl A { pub fn m(&self) {} } } fn run(a: &::other::A) { a.m(); }",
            "mod other { pub struct Z; impl Z { pub fn m(&self) {} } } use ::other::Z; fn run(a: &Z) { a.m(); }",
            "enum E<T = u8> { V(T) } impl E<u16> { fn m(&self) {} } fn run(a: &E) { a.m(); }",
            "struct S { a: A } impl S { fn run(self: std::rc::Rc<Self>) { self.a.m(); } }",
            "struct S { #[cfg(x)] a: A, #[cfg(not(x))] a: B } fn run(s: S) { s.a.m(); }",
            "#[cfg(x)] struct S { a: A } #[cfg(not(x))] struct S { a: B } fn run(s: S) { s.a.m(); }",
            "fn run(a: &A) { debug_assert!(a.m()); }",
            "trait Q { fn m(&self) {} } struct L; impl Q for L {} impl L { fn m(&mut self) {} } fn run(l: &L) { l.m(); }",
            "struct L; impl L { fn m(&self) {} } impl Tr for L { fn m(&self) {} } fn run(l: &L) { l.m(); }",
        ],
        &[],
    );
}

#[test]
fn types_declared_or_imported_in_the_body_do_not_mix_with_outer_ones() {
    assert_confirmed(
        &[
            "fn run() { struct A; let a: A = make(); a.m(); }",
            "fn run() { use other::A; let a: A = make(); a.m(); }",
            "fn run() { use other::*; let a: A = make(); a.m(); }",
            "fn run() { fn inner<A: Tr>() { let a: A = make(); a.m(); } }",
        ],
        &[],
    );
    assert_confirmed(
        &["fn run(a: A) { use other::A; a.m(); }"],
        &["src/types.rs:A::m"],
    );
}

#[test]
fn two_imports_of_one_name_stay_possible() {
    let app = "#[cfg(x)]\nuse crate::a::A;\n#[cfg(not(x))]\nuse crate::b::A;\nfn run(a: &A) { a.m(); }\nmod inner { use super::*; fn run(a: &A) { a.m(); } }";
    let with_m = "pub struct A; impl A { pub fn m(&self) {} }";
    let (_repo, store) = indexed(&[
        ("src/lib.rs", "mod a; mod b; mod app;"),
        ("src/a.rs", with_m),
        ("src/b.rs", "pub struct A;"),
        ("src/app.rs", app),
    ]);
    assert_eq!(calls(&store), ["run -> src/a.rs:A::m?"; 2]);
}

#[test]
fn a_cfg_import_next_to_a_glob_stays_possible() {
    let with_m = "pub struct A; impl A { pub fn m(&self) {} }";
    for app in [
        "#[cfg(x)]\nuse crate::a::A;\nuse crate::b::*;\nfn run(a: &A) { a.m(); }",
        "use crate::b::*;\n#[cfg(x)]\nstruct A;\n#[cfg(x)]\nimpl A { fn m(&self) {} }\nfn run(a: &A) { a.m(); }",
    ] {
        let (_repo, store) = indexed(&[
            ("src/lib.rs", "mod a; mod b; mod app;"),
            ("src/a.rs", with_m),
            ("src/b.rs", "pub struct A;"),
            ("src/app.rs", app),
        ]);
        let found = calls(&store);
        assert!(!found.is_empty() && found.iter().all(|c| c.ends_with('?')), "{found:?}");
    }
}

/// The impl of the type's own file may be of a trait that is not in scope.
#[test]
fn an_impl_in_another_file_leaves_the_method_open() {
    let types = "pub struct A; pub trait T { fn m(&self); } impl T for A { fn m(&self) {} }";
    let (repo, mut store) = indexed(&[
        ("src/lib.rs", "mod app; mod ops; mod types;"),
        ("src/types.rs", types),
        ("src/ops.rs", ""),
        (
            "src/app.rs",
            "use crate::types::A;\nfn run(a: &A) { a.m(); }",
        ),
    ]);
    let (own, other) = ("run -> src/types.rs:A::m", "run -> src/ops.rs:A::m");
    assert_eq!(calls(&store), [own]);
    let both = [format!("{other}?"), format!("{own}?")];
    let steps = [
        (
            "src/ops.rs",
            "use crate::types::A; impl A { pub fn m(&self) {} }",
            &both[..],
        ),
        ("src/types.rs", &format!("{types} pub struct N;"), &both[..]),
        (
            "src/app.rs",
            "use crate::types::A;\n\nfn run(a: &A) { a.m(); }",
            &both[..],
        ),
        ("src/ops.rs", "", &[own.to_owned()][..]),
    ];
    for (file, text, expected) in steps {
        repo.write(file, text);
        if file == "src/app.rs" {
            repo.write("src/types.rs", types);
        }
        repo.commit("not all files");
        index_hook_path(&repo, &mut store, "main");
        assert_eq!(calls(&store), expected, "{file}: {text}");
        assert_matches_rebuild(&repo, &store, "main");
    }
}

/// A constant, or a method of another language, cannot be the callee.
#[test]
fn only_rust_functions_leave_the_method_open() {
    let app = "pub struct A; impl A { pub fn m(&self) {} }\npub fn run(a: &A) { a.m(); }";
    let (repo, mut store) = indexed(&[
        ("src/lib.rs", "mod app; mod b;"),
        ("src/app.rs", app),
        ("src/b.rs", "trait A { const m: usize = 0; }"),
        ("web/a.ts", "export class A { m() {} }"),
    ]);
    let expected = ["run -> src/app.rs:A::m"];
    assert_eq!(calls(&store), expected);
    repo.write("src/app.rs", &format!("{app}\nstruct N;"));
    repo.commit("one file");
    index_hook_path(&repo, &mut store, "main");
    assert_eq!(calls(&store), expected);
    assert_matches_rebuild(&repo, &store, "main");
}

#[test]
fn a_call_on_self_stays_confirmed_next_to_one_on_a_value() {
    let source = "trait Tr { fn m(&self); } struct L; impl Tr for L { fn m(&self) {} }\n\
        impl L { fn m(&self) {}\nfn run(&self, o: &Self) {\nself.m();\no.m(); } }";
    let (repo, mut store) = indexed(&[("src/lib.rs", source)]);
    let own = "run -> src/lib.rs:L::m";
    assert!(
        calls(&store).iter().any(|call| call == own),
        "{:?}",
        calls(&store)
    );
    repo.write("src/lib.rs", &format!("{source}\nstruct N;"));
    repo.commit("one file");
    index_hook_path(&repo, &mut store, "main");
    assert!(calls(&store).iter().any(|call| call == own));
    assert_matches_rebuild(&repo, &store, "main");
}

#[test]
fn std_trait_method_names_stay_possible() {
    let source = "struct L; impl L { fn next(&self) {} } fn run(l: &mut L) { l.next(); }";
    let (_repo, store) = indexed(&[("src/lib.rs", source)]);
    let edges = store.list_all_edges("main").unwrap();
    let call = edges.iter().find(|e| e.kind == EdgeKind::Calls).unwrap();
    assert_eq!(call.confidence, EdgeConfidence::Inferred);
}

const SEARCHER: [(&str, &str); 3] = [
    (
        "crates/searcher/Cargo.toml",
        "[package]\nname = \"grep-searcher\"\n",
    ),
    (
        "crates/searcher/src/lib.rs",
        "mod searcher;\npub use crate::searcher::Searcher;\n",
    ),
    (
        "crates/searcher/src/searcher.rs",
        "pub struct Searcher;\nimpl Searcher { pub fn m(&self) {} }\n",
    ),
];
const PRINTER: &str = "use grep_searcher::Searcher;\nfn run(s: &Searcher) { s.m(); }\n";
const LOCAL: &str =
    "[package]\nname = \"p\"\n[dependencies]\ngrep-searcher = { path = \"../searcher\" }\n";
const REGISTRY: &str = "[package]\nname = \"p\"\n[dependencies]\ngrep-searcher = \"1\"\n";

const CONFIRMED: &str = "run -> crates/searcher/src/searcher.rs:Searcher::m";
const POSSIBLE: &str = "run -> crates/searcher/src/searcher.rs:Searcher::m?";

#[test]
fn types_of_a_workspace_crate_need_a_path_dependency() {
    for (manifest, expected) in [(LOCAL, CONFIRMED), (REGISTRY, POSSIBLE)] {
        let mut files = SEARCHER.to_vec();
        files.push(("crates/printer/Cargo.toml", manifest));
        files.push(("crates/printer/src/lib.rs", PRINTER));
        let (_repo, store) = indexed(&files);
        assert_eq!(calls(&store), [expected]);
    }
}

#[test]
fn manifest_and_reexport_changes_re_resolve_unchanged_files() {
    let mut files = SEARCHER.to_vec();
    files.push(("crates/printer/Cargo.toml", REGISTRY));
    files.push(("crates/printer/src/lib.rs", PRINTER));
    let (repo, mut store) = indexed(&files);
    let steps = [
        ("crates/printer/Cargo.toml", LOCAL, CONFIRMED),
        ("crates/searcher/src/lib.rs", "mod searcher;\n", POSSIBLE),
        ("crates/searcher/src/lib.rs", SEARCHER[1].1, CONFIRMED),
        ("crates/printer/Cargo.toml", REGISTRY, POSSIBLE),
    ];
    for (file, text, expected) in steps {
        repo.write(file, text);
        repo.commit("one file");
        index_hook_path(&repo, &mut store, "main");
        assert_eq!(calls(&store), [expected], "{file}: {text}");
        assert_matches_rebuild(&repo, &store, "main");
    }
}

#[test]
fn a_confirmed_call_follows_changes_of_the_other_file() {
    let (repo, mut store) = indexed(&[
        ("src/lib.rs", "mod app; mod types;"),
        ("src/types.rs", "pub struct A;"),
        (
            "src/app.rs",
            "use crate::types::A;\nfn run(a: &A) { a.m(); }",
        ),
    ]);
    let one = "pub struct A; impl A { pub fn m(&self) {} }";
    let two = "pub struct A; impl A { pub fn m(&self) {} } impl Tr for A { fn m(&self) {} }";
    let moved = "pub struct A; impl Tr for B { fn m(&self) {} }";
    let steps: [(&str, &[&str]); 4] = [
        (one, &["run -> src/types.rs:A::m"]),
        (two, &["run -> src/types.rs:A::m?"; 2]),
        (moved, &["run -> src/types.rs:B::m?"]),
        (one, &["run -> src/types.rs:A::m"]),
    ];
    for (types, expected) in steps {
        repo.write("src/types.rs", types);
        repo.commit("types only");
        index_hook_path(&repo, &mut store, "main");
        assert_eq!(calls(&store), expected, "{types}");
        assert_matches_rebuild(&repo, &store, "main");
    }
}

#[test]
fn a_removed_method_reached_through_deref_still_names_its_callers() {
    let (_repo, store) = indexed(&[
        ("src/lib.rs", "mod app; mod types;"),
        (
            "src/types.rs",
            "pub struct A; impl A { pub fn m(&self) {} }\npub struct D(A);\nimpl std::ops::Deref for D { type Target = A; }",
        ),
        ("src/app.rs", "use crate::types::D;\nfn run(d: &D) { d.m(); }"),
    ]);
    assert_eq!(calls(&store), ["run -> src/types.rs:A::m?"]);
    let nodes = store.list_all_nodes("main").unwrap();
    let removed = nodes.iter().find(|node| node.name == "m").unwrap();
    let callers = store.find_callers_of_removed("main", removed).unwrap();
    assert_eq!(callers.len(), 1);
    assert_eq!(callers[0].name, "run");
}

/// Every call repeats the type of its receiver.
#[test]
fn long_type_paths_are_not_repeated_at_each_call() {
    let name = "T".repeat(300);
    let calls = "t.m();".repeat(50);
    let source = format!(
        "struct {name}; impl {name} {{ fn m(&self) {{}} }} fn run(t: &{name}) {{ {calls} }}"
    );
    let (_repo, store) = indexed(&[("src/lib.rs", &source)]);
    let facts = store.list_reference_facts("main").unwrap();
    assert_eq!(
        facts
            .iter()
            .filter(|(_, _, target, ..)| target == "m")
            .count(),
        50
    );
}

/// `src/lib.rs` and `src/main.rs` are two crates: `crate::` in one never names
/// an item of the other, and a third file may belong to either.
#[test]
fn a_type_of_the_other_crate_root_is_never_the_receiver() {
    const LIB: &str = "pub struct Config; impl Config { pub fn m(&self) {} }";
    const TR: &str = "pub trait Tr { fn m(&self) {} }";
    const INNER: &str = "pub struct I; impl I { pub fn m(&self) {} }";
    let cases: [&[(&str, &str)]; 6] = [
        &[
            ("src/lib.rs", LIB),
            ("src/tr.rs", TR),
            (
                "src/main.rs",
                "mod tr; use tr::Tr; struct Config; impl Tr for Config {}\nfn run(c: &Config) { c.m(); }",
            ),
        ],
        &[
            ("src/main.rs", LIB),
            ("src/tr.rs", TR),
            (
                "src/lib.rs",
                "mod tr; use tr::Tr; struct Config; impl Tr for Config {}\nfn run(c: &Config) { c.m(); }",
            ),
        ],
        &[
            ("src/lib.rs", LIB),
            ("src/inner.rs", INNER),
            (
                "src/main.rs",
                "mod inner; use inner::I; struct Config(I);\n\
                 impl std::ops::Deref for Config { type Target = I; fn deref(&self) -> &I { &self.0 } }\n\
                 fn run(c: &Config) { c.m(); }",
            ),
        ],
        &[
            ("src/lib.rs", "pub mod cfg;"),
            ("src/cfg.rs", LIB),
            (
                "src/main.rs",
                "mod cfg { pub struct Config(u8); }\nfn run(c: &cfg::Config) { c.m(); }",
            ),
        ],
        &[
            ("src/lib.rs", LIB),
            ("src/main.rs", "mod app; pub struct Config;"),
            (
                "src/app.rs",
                "use crate::Config;\nfn run(c: &Config) { c.m(); }",
            ),
        ],
        &[
            ("d/Cargo.toml", "[package]\nname = \"d\"\n"),
            ("d/src/lib.rs", "pub mod inner; pub use inner::*;"),
            ("d/src/inner.rs", "pub struct Config(u8);"),
            ("d/src/main.rs", LIB),
            (
                "p/Cargo.toml",
                "[package]\nname = \"p\"\n[dependencies]\nd = { path = \"../d\" }\n",
            ),
            (
                "p/src/lib.rs",
                "use d::Config;\nfn run(c: &Config) { c.m(); }",
            ),
        ],
    ];
    for files in cases {
        let (repo, store) = indexed(files);
        let found = calls(&store);
        assert!(!found.is_empty(), "{files:?}");
        assert!(
            found.iter().all(|call| call.ends_with('?')),
            "{found:?}\n{files:?}"
        );
        assert_matches_rebuild(&repo, &store, "main");
    }
}

#[test]
fn a_new_binary_root_makes_types_of_the_library_root_unclear() {
    let (repo, mut store) = indexed(&[
        (
            "src/lib.rs",
            "mod app; pub struct A; impl A { pub fn m(&self) {} }",
        ),
        ("src/app.rs", "use crate::A;\nfn run(a: &A) { a.m(); }"),
    ]);
    assert_eq!(calls(&store), ["run -> src/lib.rs:A::m"]);
    repo.write("src/main.rs", "mod app; struct A;");
    repo.commit("binary");
    index_hook_path(&repo, &mut store, "main");
    assert_eq!(calls(&store), ["run -> src/lib.rs:A::m?"]);
    assert_matches_rebuild(&repo, &store, "main");
}

#[test]
fn a_project_macro_named_like_a_known_one_may_bind_its_argument() {
    assert_confirmed(
        &[
            "macro_rules! debug { ($a:ident) => { let $a = b(); } }\nfn run(a: &A) { debug!(a); a.m(); }",
            "use crate::debug;\nfn run(a: &A) { debug!(a); a.m(); }",
            "fn run(a: &A) { crate::debug!(a); a.m(); }",
        ],
        &[],
    );
    assert_confirmed(
        &["use log::debug;\nfn run(a: &A) { debug!(a); log::info!(a); a.m(); }"],
        &["src/types.rs:A::m"],
    );
}
