//! Go calls through an import resolve by `go.mod`, never by a shared name.
mod support;

use gitcortex_core::{schema::EdgeKind, store::GraphStore};
use gitcortex_indexer::IncrementalIndexer;
use gitcortex_store::kuzu::KuzuGraphStore;
use support::{assert_matches_rebuild, index_hook_path, TestRepo};

const MODULE: &str = "module example.com/fx\n\ngo 1.21\n";

fn caller(import: &str, call: &str) -> String {
    format!("package app\nimport \"{import}\"\nfunc Run() {{ {call}() }}\n")
}

fn function(package: &str, name: &str) -> String {
    format!("package {package}\nfunc {name}() {{}}\n")
}

/// `caller -> target file (confidence)` for every call edge.
fn calls(store: &KuzuGraphStore) -> Vec<String> {
    let nodes = store.list_all_nodes("main").unwrap();
    let node = |id| nodes.iter().find(|n| n.id == id).unwrap();
    let mut found: Vec<String> = store
        .list_all_edges("main")
        .unwrap()
        .into_iter()
        .filter(|edge| edge.kind == EdgeKind::Calls)
        .map(|edge| {
            format!(
                "{} -> {} ({})",
                node(edge.src).name,
                node(edge.dst).file.display(),
                edge.confidence
            )
        })
        .collect();
    found.sort();
    found
}

fn indexed_calls(files: &[(&str, &str)]) -> Vec<String> {
    let repo = TestRepo::new();
    for (file, text) in files {
        repo.write(file, text);
    }
    repo.commit("fixture");
    let mut store = KuzuGraphStore::open(repo.root()).unwrap();
    index_hook_path(&repo, &mut store, "main");
    calls(&store)
}

#[test]
fn calls_into_the_root_package_keep_their_callers() {
    let run = caller("example.com/fx", "fx.Open");
    let files = [
        ("go.mod", MODULE),
        ("fx.go", &function("fx", "Open")),
        ("cmd/a/main.go", &run),
    ];
    assert_eq!(indexed_calls(&files), ["Run -> fx.go (resolved)"]);
}

#[test]
fn external_imports_never_bind_to_a_local_namesake() {
    let cases = [
        ("errors", "errors.New", "internal/errors/e.go", "New"),
        ("github.com/okta/auth", "auth.Check", "auth/a.go", "Check"),
    ];
    for (import, call, file, name) in cases {
        let local = function(import.rsplit('/').next().unwrap(), name);
        let run = caller(import, call);
        let files = [("app/a.go", run.as_str()), (file, &local)];
        let with_module = [&files[..], &[("go.mod", MODULE)]].concat();
        assert_eq!(indexed_calls(&with_module), [""; 0], "{import}");
        // Nothing settles the import without a go.mod.
        assert_eq!(
            indexed_calls(&files),
            [format!("Run -> {file} (inferred)")],
            "{import}"
        );
    }
}

#[test]
fn vendored_and_nested_module_imports_reach_their_own_copy() {
    let vendored = "vendor/github.com/okta/auth/a.go";
    let check = function("auth", "Check");
    let files = [
        ("go.mod", MODULE),
        ("auth/a.go", &check),
        (vendored, &check),
        ("app/a.go", &caller("github.com/okta/auth", "auth.Check")),
    ];
    assert_eq!(
        indexed_calls(&files),
        [format!("Run -> {vendored} (resolved)")]
    );
    let files = [
        ("go.mod", MODULE),
        ("auth/a.go", &check),
        ("libs/auth/go.mod", "module example.com/libs/auth\n"),
        ("libs/auth/a.go", &check),
        ("app/a.go", &caller("example.com/libs/auth", "auth.Check")),
    ];
    assert_eq!(indexed_calls(&files), ["Run -> libs/auth/a.go (resolved)"]);
}

#[test]
fn colliding_implicit_imports_are_never_resolved() {
    let indexed = |imports: &str| {
        let run = format!("package app\nimport (\n{imports}\n)\nfunc Run() {{ util.Do() }}\n");
        indexed_calls(&[
            ("go.mod", MODULE),
            // Valid Go: `util` is only b/util, because a/util declares `autil`.
            ("a/util/u.go", &function("autil", "Do")),
            ("b/util/u.go", &function("util", "Do")),
            ("app/a.go", &run),
        ])
    };
    let (a, b) = ("\"example.com/fx/a/util\"", "\"example.com/fx/b/util\"");
    for imports in [format!("{a}\n{b}"), format!("{b}\n{a}")] {
        assert_eq!(
            indexed(&imports),
            [
                "Run -> a/util/u.go (inferred)",
                "Run -> b/util/u.go (inferred)"
            ]
        );
    }
    for imports in [format!("{a}\nutil {b}"), format!("util {b}\n{a}")] {
        assert_eq!(indexed(&imports), ["Run -> b/util/u.go (resolved)"]);
    }
}

#[test]
fn standard_library_calls_resolve_only_inside_a_go_source_tree() {
    let errors = function("errors", "New");
    let run = caller("errors", "errors.New");
    let indexed = |cmd: &str| {
        let (module, file) = (format!("{cmd}/go.mod"), format!("{cmd}/x/m.go"));
        indexed_calls(&[
            ("src/go.mod", "module std\n"),
            (&module, "module cmd\n"),
            ("src/errors/errors.go", &errors),
            ("src/fmt/p.go", &run),
            (&file, &run),
        ])
    };
    assert_eq!(
        indexed("src/cmd"),
        ["Run -> src/errors/errors.go (resolved)"; 2]
    );
    assert_eq!(indexed("tools/cmd"), [""; 0]);
}

#[test]
fn remote_replacement_does_not_bind_to_a_local_namesake() {
    let files = [
        (
            "go.mod",
            "module example.com/fx\nreplace example.com/libs/auth => example.com/fork v1.0.0\n",
        ),
        ("libs/auth/go.mod", "module example.com/libs/auth\n"),
        ("libs/auth/a.go", &function("auth", "Check")),
        ("app/a.go", &caller("example.com/libs/auth", "auth.Check")),
    ];
    assert_eq!(indexed_calls(&files), [""; 0]);
}

#[test]
fn package_calls_skip_methods_and_other_packages() {
    let method = "package auth\ntype S struct{}\nfunc (s S) Check() {}\nvar Check = func() {}\n";
    let files = [
        ("go.mod", MODULE),
        ("a/auth/a.go", method),
        ("b/auth/a.go", &function("auth", "Check")),
        ("app/a.go", &caller("example.com/fx/a/auth", "auth.Check")),
    ];
    assert_eq!(indexed_calls(&files), [""; 0]);
}

#[test]
fn incremental_index_finds_callers_of_versioned_and_root_packages() {
    let repo = TestRepo::new();
    repo.write("go.mod", MODULE);
    repo.write("billing/v2/b.go", &function("billing", "Other"));
    repo.write("fx.go", &function("fx", "Other"));
    repo.write(
        "app/a.go",
        &caller("example.com/fx/billing/v2", "billing.Validate"),
    );
    repo.write("cmd/m.go", &caller("example.com/fx", "fx.Open"));
    repo.commit("callers first");
    let mut store = KuzuGraphStore::open(repo.root()).unwrap();
    index_hook_path(&repo, &mut store, "main");
    assert_eq!(calls(&store), [""; 0]);

    repo.write("billing/v2/b.go", &function("billing", "Validate"));
    repo.write("fx.go", &function("fx", "Open"));
    repo.commit("targets");
    index_hook_path(&repo, &mut store, "main");
    assert_eq!(
        calls(&store),
        [
            "Run -> billing/v2/b.go (resolved)",
            "Run -> fx.go (resolved)"
        ]
    );
    assert_matches_rebuild(&repo, &store, "main");
}

#[test]
fn go_mod_changes_re_resolve_unchanged_files() {
    let repo = TestRepo::new();
    repo.write("auth/a.go", &function("auth", "Check"));
    repo.write("app/a.go", &caller("example.com/fx/auth", "auth.Check"));
    repo.commit("no module");
    let mut store = KuzuGraphStore::open(repo.root()).unwrap();
    index_hook_path(&repo, &mut store, "main");
    let mut from = repo.git(&["rev-parse", "HEAD"]);
    let steps = [
        (Some("module example.com/other\n"), None),
        (Some(MODULE), Some("resolved")),
        (None, Some("inferred")),
    ];
    for (module, confidence) in steps {
        match module {
            Some(text) => repo.write("go.mod", text),
            None => repo.remove("go.mod"),
        }
        let sha = repo.commit("go.mod only");
        index_hook_path(&repo, &mut store, "main");
        let want: Vec<String> = confidence
            .map(|c| format!("Run -> auth/a.go ({c})"))
            .into_iter()
            .collect();
        assert_eq!(calls(&store), want);
        assert_matches_rebuild(&repo, &store, "main");

        // The commit-only path re-evaluates the same files.
        let indexer = IncrementalIndexer::new(repo.root()).unwrap();
        let (tree, _) = indexer.run_tree(&sha, Some(&from)).unwrap();
        let mut targets: Vec<_> = tree.removed_files.clone();
        targets.sort();
        assert_eq!(
            targets,
            ["app/a.go", "auth/a.go"].map(std::path::PathBuf::from)
        );
        from = sha;
    }
}

#[test]
fn live_edits_use_the_committed_module() {
    let repo = TestRepo::new();
    repo.write("go.mod", MODULE);
    repo.write("internal/errors/e.go", &function("errors", "New"));
    repo.write("app/a.go", "package app\n");
    repo.commit("base");
    let mut store = KuzuGraphStore::open(repo.root()).unwrap();
    index_hook_path(&repo, &mut store, "main");
    let path = repo.root().join("app/a.go");
    for (import, want) in [
        ("errors", vec![]),
        (
            "example.com/fx/internal/errors",
            vec!["Run -> internal/errors/e.go (resolved)"],
        ),
    ] {
        repo.write("app/a.go", &caller(import, "errors.New"));
        let diff = IncrementalIndexer::new(repo.root())
            .unwrap()
            .index_files_from_disk(std::slice::from_ref(&path))
            .unwrap();
        store.apply_diff("main", &diff).unwrap();
        assert_eq!(calls(&store), want);
    }
}
