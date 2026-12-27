/// End-to-end pipeline tests: git repo → indexer → store → query.
/// Each test creates a real temp git repo, commits a fixture file,
/// runs the incremental indexer, applies the diff to a KuzuDB store,
/// and asserts that nodes and known symbols are present.
///
/// Tests are serialized via KUZU_LOCK because KuzuDB cannot safely open
/// multiple database instances concurrently within the same process.
use std::path::Path;
use std::process::Command;
use std::sync::Mutex;

static KUZU_LOCK: Mutex<()> = Mutex::new(());

/// Commit multiple fixture files in a single git commit.
fn commit_files(dir: &Path, fixtures: &[&str]) {
    for name in fixtures {
        let src = Path::new(FIXTURES).join(name);
        std::fs::copy(&src, dir.join(name)).expect("copy fixture");
    }
    let names: Vec<&str> = fixtures.to_vec();
    let mut add_args = vec!["add"];
    add_args.extend_from_slice(&names);
    let status = Command::new("git")
        .args(&add_args)
        .current_dir(dir)
        .status()
        .expect("git add failed");
    assert!(status.success(), "git add failed");
    let status = Command::new("git")
        .args(["commit", "-m", "add fixtures"])
        .current_dir(dir)
        .status()
        .expect("git commit failed");
    assert!(status.success(), "git commit failed");
}

/// Run the full pipeline against multiple fixture files committed together.
fn run_pipeline_multi(
    fixtures: &[&str],
) -> (
    Vec<gitcortex_core::graph::Node>,
    Vec<gitcortex_core::graph::Edge>,
    KuzuGraphStore,
) {
    run_pipeline_multi_in("", fixtures)
}

/// [`run_pipeline_multi`] with the fixtures committed under `subdir`.
fn run_pipeline_multi_in(
    subdir: &str,
    fixtures: &[&str],
) -> (
    Vec<gitcortex_core::graph::Node>,
    Vec<gitcortex_core::graph::Edge>,
    KuzuGraphStore,
) {
    let _lock = KUZU_LOCK.lock().expect("lock");
    let tmp = tempfile::tempdir().expect("tempdir");
    init_repo(tmp.path());
    let dest = tmp.path().join(subdir);
    std::fs::create_dir_all(&dest).expect("mkdir");
    commit_files(&dest, fixtures);

    let indexer = IncrementalIndexer::new(tmp.path()).expect("indexer");
    let (diff, head_sha) = indexer.run(None).expect("indexer.run");

    let mut store = KuzuGraphStore::open(tmp.path()).expect("store");
    store.apply_diff("main", &diff).expect("apply_diff");
    store
        .set_last_indexed_sha("main", &head_sha)
        .expect("set sha");

    let nodes = store.list_all_nodes("main").expect("list_all_nodes");
    let edges = store.list_all_edges("main").expect("list_all_edges");
    (nodes, edges, store)
}

use gitcortex_core::store::GraphStore;
use gitcortex_indexer::IncrementalIndexer;
use gitcortex_store::kuzu::KuzuGraphStore;

const FIXTURES: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../tests/integration/fixtures"
);

#[test]
fn growing_source_beyond_size_limit_removes_previous_definitions() {
    let _lock = KUZU_LOCK.lock().expect("lock");
    let tmp = tempfile::tempdir().expect("repo");
    init_repo(tmp.path());
    std::fs::write(tmp.path().join("a.rs"), "pub fn old_definition() {}\n").expect("small source");
    for args in [["add", "a.rs"], ["commit", "-m"]] {
        let mut command = Command::new("git");
        command.args(args).current_dir(tmp.path());
        if args[0] == "commit" {
            command.arg("small");
        }
        assert!(command.output().expect("git").status.success());
    }
    let indexer = IncrementalIndexer::new(tmp.path()).expect("indexer");
    let (diff, initial) = indexer.run(None).expect("initial index");
    let mut store = KuzuGraphStore::open(tmp.path()).expect("store");
    store.apply_diff("main", &diff).expect("initial graph");
    assert!(!store
        .lookup_symbol("main", "old_definition", false)
        .expect("lookup")
        .is_empty());
    std::fs::write(
        tmp.path().join("a.rs"),
        "// now intentionally oversized\n".repeat(25_000),
    )
    .expect("large source");
    for args in [vec!["add", "a.rs"], vec!["commit", "-m", "grow"]] {
        assert!(Command::new("git")
            .args(args)
            .current_dir(tmp.path())
            .output()
            .expect("git")
            .status
            .success());
    }
    let (diff, _) = indexer.run(Some(&initial)).expect("incremental index");
    assert!(
        !diff.is_empty(),
        "exclusion must invalidate stale graph rows"
    );
    store.apply_diff("main", &diff).expect("update graph");
    assert!(store
        .lookup_symbol("main", "old_definition", false)
        .expect("lookup")
        .is_empty());
}

fn init_repo(dir: &Path) {
    for args in [
        vec!["init"],
        vec!["config", "user.email", "test@test.com"],
        vec!["config", "user.name", "Test"],
    ] {
        let status = Command::new("git")
            .args(&args)
            .current_dir(dir)
            .status()
            .expect("git failed");
        assert!(status.success(), "git {args:?} failed");
    }
}

fn commit_file(dir: &Path, src: &Path, dest_name: &str) {
    let dest = dir.join(dest_name);
    std::fs::copy(src, &dest).expect("copy fixture");
    for args in [vec!["add", dest_name], vec!["commit", "-m", "add fixture"]] {
        let status = Command::new("git")
            .args(&args)
            .current_dir(dir)
            .status()
            .expect("git failed");
        assert!(status.success(), "git {args:?} failed");
    }
}

fn run_pipeline(
    fixture: &str,
) -> (
    Vec<gitcortex_core::graph::Node>,
    Vec<gitcortex_core::graph::Edge>,
) {
    let _lock = KUZU_LOCK.lock().expect("lock");
    let tmp = tempfile::tempdir().expect("tempdir");
    init_repo(tmp.path());
    commit_file(
        tmp.path(),
        Path::new(FIXTURES).join(fixture).as_path(),
        fixture,
    );

    let indexer = IncrementalIndexer::new(tmp.path()).expect("indexer");
    let (diff, head_sha) = indexer.run(None).expect("indexer.run");

    let mut store = KuzuGraphStore::open(tmp.path()).expect("store");
    store.apply_diff("main", &diff).expect("apply_diff");
    store
        .set_last_indexed_sha("main", &head_sha)
        .expect("set sha");

    let nodes = store.list_all_nodes("main").expect("list_all_nodes");
    let edges = store.list_all_edges("main").expect("list_all_edges");
    (nodes, edges)
}

#[cfg(unix)]
#[test]
fn indexing_skips_source_symlink_outside_repository() {
    use std::os::unix::fs::{symlink, PermissionsExt};

    let repo = tempfile::tempdir().expect("repo tempdir");
    let outside = tempfile::tempdir().expect("outside tempdir");
    init_repo(repo.path());
    let secret = "pub fn synthetic_secret_do_not_index() {}\n";
    let outside_source = outside.path().join("secret.rs");
    std::fs::write(&outside_source, secret).expect("write synthetic secret");
    std::fs::write(
        repo.path().join("kept.rs"),
        "pub fn kept_beside_link() {}\n",
    )
    .expect("write kept");
    symlink(&outside_source, repo.path().join("leak.rs")).expect("create source symlink");
    let status = Command::new("git")
        .args(["add", "leak.rs", "kept.rs"])
        .current_dir(repo.path())
        .status()
        .expect("git add failed");
    assert!(status.success());
    let status = Command::new("git")
        .args(["commit", "-m", "add source symlink"])
        .current_dir(repo.path())
        .status()
        .expect("git commit failed");
    assert!(status.success());
    // Any read through the link would now fail the index instead of skipping.
    std::fs::set_permissions(&outside_source, std::fs::Permissions::from_mode(0o000))
        .expect("make target unreadable");

    let indexer = IncrementalIndexer::new(repo.path()).expect("indexer");
    let checkout = indexer.run(None);
    let live = indexer.index_files_from_disk(&[repo.path().join("leak.rs")]);
    std::fs::set_permissions(&outside_source, std::fs::Permissions::from_mode(0o644))
        .expect("restore target");
    let (diff, _) = checkout.expect("a source symlink is skipped, not fatal");
    let live = live.expect("live update skips a source symlink");
    for diff in [&diff, &live] {
        assert!(diff
            .added_nodes
            .iter()
            .all(|node| node.name != "synthetic_secret_do_not_index"
                && node.file != Path::new("leak.rs")));
        assert!(diff
            .source_hashes
            .iter()
            .all(|(path, _)| path != Path::new("leak.rs")));
    }
    assert!(diff
        .added_nodes
        .iter()
        .any(|node| node.name == "kept_beside_link"));
    assert!(live.removed_files.iter().any(|p| p == Path::new("leak.rs")));
}

#[cfg(unix)]
#[test]
fn live_update_never_reads_through_a_symlinked_directory() {
    use std::os::unix::fs::{symlink, PermissionsExt};

    let repo = tempfile::tempdir().expect("repo tempdir");
    let outside = tempfile::tempdir().expect("outside tempdir");
    init_repo(repo.path());
    let outside_source = outside.path().join("secret.rs");
    std::fs::write(&outside_source, "pub fn outside_dir_secret() {}\n").expect("secret");
    symlink(outside.path(), repo.path().join("src")).expect("symlink dir");
    std::fs::set_permissions(&outside_source, std::fs::Permissions::from_mode(0o000))
        .expect("make target unreadable");
    let result = IncrementalIndexer::new(repo.path())
        .expect("indexer")
        .index_files_from_disk(&[repo.path().join("src/secret.rs")]);
    std::fs::set_permissions(&outside_source, std::fs::Permissions::from_mode(0o644))
        .expect("restore target");
    let diff = result.expect("skipped, not read");
    assert!(diff.added_nodes.is_empty(), "{:?}", diff.added_nodes);
    assert!(diff.source_hashes.is_empty());
}

#[test]
fn independently_indexed_branches_share_unchanged_symbol_identity() {
    let _lock = KUZU_LOCK.lock().expect("lock");
    let tmp = tempfile::tempdir().expect("tempdir");
    init_repo(tmp.path());
    std::fs::write(
        tmp.path().join("shared.rs"),
        "pub fn shared() -> i32 { 1 }\n",
    )
    .expect("write shared");
    let status = Command::new("git")
        .args(["add", "shared.rs"])
        .current_dir(tmp.path())
        .status()
        .expect("git add failed");
    assert!(status.success());
    let status = Command::new("git")
        .args(["commit", "-m", "base"])
        .current_dir(tmp.path())
        .status()
        .expect("git commit failed");
    assert!(status.success());

    let indexer = IncrementalIndexer::new(tmp.path()).expect("indexer");
    let (main_diff, _) = indexer.run(None).expect("index main");
    let mut store = KuzuGraphStore::open(tmp.path()).expect("store");
    store.apply_diff("main", &main_diff).expect("apply main");
    let main_nodes = store.list_all_nodes("main").expect("main nodes");
    let shared = main_nodes
        .iter()
        .find(|node| node.name == "shared")
        .expect("shared symbol");

    let status = Command::new("git")
        .args(["checkout", "-b", "feature"])
        .current_dir(tmp.path())
        .status()
        .expect("git checkout failed");
    assert!(status.success());
    std::fs::write(
        tmp.path().join("shared.rs"),
        "pub fn shared() -> i32 { 2 }\npub fn feature_only() -> i32 { 2 }\n",
    )
    .expect("add feature function");
    let status = Command::new("git")
        .args(["add", "shared.rs"])
        .current_dir(tmp.path())
        .status()
        .expect("git add failed");
    assert!(status.success());
    let status = Command::new("git")
        .args(["commit", "-m", "add feature function"])
        .current_dir(tmp.path())
        .status()
        .expect("git commit failed");
    assert!(status.success());

    let (feature_diff, _) = indexer.run(None).expect("index feature");
    store
        .apply_diff("feature", &feature_diff)
        .expect("apply feature");
    let branch_diff = store.branch_diff("main", "feature").expect("branch diff");
    let added_functions = branch_diff
        .added_nodes
        .iter()
        .filter(|node| node.kind == gitcortex_core::schema::NodeKind::Function)
        .map(|node| node.name.as_str())
        .collect::<Vec<_>>();
    assert_eq!(added_functions, vec!["feature_only"]);
    assert!(
        branch_diff
            .modified_nodes
            .iter()
            .any(|node| node.name == "shared"),
        "body-only changes must be reported as modified"
    );
    assert!(
        !branch_diff.removed_node_ids.contains(&shared.id),
        "unchanged shared symbol must keep its identity across branches"
    );
}

#[test]
fn rust_fixture_indexes_nodes_and_edges() {
    let (nodes, edges) = run_pipeline("sample.rs");
    assert!(!nodes.is_empty(), "expected nodes for sample.rs");
    assert!(!edges.is_empty(), "expected edges for sample.rs");
    let names: Vec<_> = nodes.iter().map(|n| n.name.as_str()).collect();
    assert!(names.contains(&"Hello"), "expected struct Hello");
    assert!(names.contains(&"Greeter"), "expected trait Greeter");
    assert!(
        names.contains(&"make_greeting"),
        "expected fn make_greeting"
    );
}

#[test]
fn python_fixture_indexes_nodes_and_edges() {
    let (nodes, edges) = run_pipeline("sample.py");
    assert!(!nodes.is_empty(), "expected nodes for sample.py");
    assert!(!edges.is_empty(), "expected edges for sample.py");
    let names: Vec<_> = nodes.iter().map(|n| n.name.as_str()).collect();
    assert!(names.contains(&"Greeter"), "expected class Greeter");
    assert!(
        names.contains(&"make_greeting"),
        "expected fn make_greeting"
    );
}

#[test]
fn typescript_fixture_indexes_nodes_and_edges() {
    let (nodes, edges) = run_pipeline("sample.ts");
    assert!(!nodes.is_empty(), "expected nodes for sample.ts");
    assert!(!edges.is_empty(), "expected edges for sample.ts");
    let names: Vec<_> = nodes.iter().map(|n| n.name.as_str()).collect();
    assert!(names.contains(&"Greeter"), "expected interface Greeter");
    assert!(names.contains(&"Hello"), "expected class Hello");
    assert!(names.contains(&"makeGreeting"), "expected fn makeGreeting");
}

#[test]
fn go_fixture_indexes_nodes_and_edges() {
    let (nodes, edges) = run_pipeline("sample.go");
    assert!(!nodes.is_empty(), "expected nodes for sample.go");
    assert!(!edges.is_empty(), "expected edges for sample.go");
    let names: Vec<_> = nodes.iter().map(|n| n.name.as_str()).collect();
    assert!(names.contains(&"Greeter"), "expected interface Greeter");
    assert!(names.contains(&"Hello"), "expected struct Hello");
    assert!(names.contains(&"MakeGreeting"), "expected fn MakeGreeting");
}

#[test]
fn java_fixture_indexes_nodes_and_edges() {
    let (nodes, edges) = run_pipeline("sample.java");
    assert!(!nodes.is_empty(), "expected nodes for sample.java");
    assert!(!edges.is_empty(), "expected edges for sample.java");
    let names: Vec<_> = nodes.iter().map(|n| n.name.as_str()).collect();
    assert!(names.contains(&"Greeter"), "expected interface Greeter");
    assert!(names.contains(&"Hello"), "expected class Hello");
    assert!(names.contains(&"makeGreeting"), "expected fn makeGreeting");
}

// ── Python comprehensive regression tests ────────────────────────────────────

use gitcortex_core::schema::{EdgeKind, NodeKind};

fn run_python_comprehensive() -> (
    Vec<gitcortex_core::graph::Node>,
    Vec<gitcortex_core::graph::Edge>,
) {
    run_pipeline("python_comprehensive.py")
}

#[test]
fn python_comprehensive_constants_are_indexed() {
    let (nodes, _) = run_python_comprehensive();
    let constants: Vec<_> = nodes
        .iter()
        .filter(|n| n.kind == NodeKind::Constant)
        .collect();
    let names: Vec<&str> = constants.iter().map(|n| n.name.as_str()).collect();
    assert!(
        names.contains(&"MAX_RETRIES"),
        "expected Constant MAX_RETRIES, got: {names:?}"
    );
    assert!(
        names.contains(&"DEFAULT_TIMEOUT"),
        "expected Constant DEFAULT_TIMEOUT, got: {names:?}"
    );
    assert!(
        names.contains(&"API_VERSION"),
        "expected Constant API_VERSION, got: {names:?}"
    );
}

#[test]
fn python_comprehensive_protocols_become_interfaces() {
    let (nodes, _) = run_python_comprehensive();
    let interfaces: Vec<_> = nodes
        .iter()
        .filter(|n| n.kind == NodeKind::Interface)
        .collect();
    let names: Vec<&str> = interfaces.iter().map(|n| n.name.as_str()).collect();
    assert!(
        names.contains(&"Serializable"),
        "expected Interface Serializable, got: {names:?}"
    );
    assert!(
        names.contains(&"Repository"),
        "expected Interface Repository, got: {names:?}"
    );
    for iface in &interfaces {
        assert!(
            iface.metadata.is_abstract,
            "Protocol node '{}' should have is_abstract=true",
            iface.name
        );
    }
}

#[test]
fn python_comprehensive_plain_classes_are_structs() {
    let (nodes, _) = run_python_comprehensive();
    let structs: Vec<_> = nodes
        .iter()
        .filter(|n| n.kind == NodeKind::Struct)
        .collect();
    let names: Vec<&str> = structs.iter().map(|n| n.name.as_str()).collect();
    for expected in &["BaseModel", "User", "AsyncService", "EventSystem"] {
        assert!(
            names.contains(expected),
            "expected Struct {expected}, got: {names:?}"
        );
    }
}

#[test]
fn python_comprehensive_property_decorator() {
    let (nodes, _) = run_python_comprehensive();
    let props: Vec<_> = nodes
        .iter()
        .filter(|n| n.kind == NodeKind::Property)
        .collect();
    assert!(
        props.iter().any(|n| n.name == "display_name"),
        "expected Property 'display_name', got: {:?}",
        props.iter().map(|n| &n.name).collect::<Vec<_>>()
    );
    let display_name = props.iter().find(|n| n.name == "display_name").unwrap();
    assert!(
        display_name.metadata.is_property,
        "display_name should have is_property=true"
    );
}

#[test]
fn python_comprehensive_staticmethod_and_classmethod() {
    let (nodes, _) = run_python_comprehensive();
    let methods: Vec<_> = nodes
        .iter()
        .filter(|n| n.kind == NodeKind::Method)
        .collect();
    let from_dict = methods.iter().find(|n| n.name == "from_dict");
    let anonymous = methods.iter().find(|n| n.name == "anonymous");
    assert!(from_dict.is_some(), "expected method 'from_dict'");
    assert!(anonymous.is_some(), "expected method 'anonymous'");
    assert!(
        from_dict.unwrap().metadata.is_static,
        "from_dict (@staticmethod) should have is_static=true"
    );
    assert!(
        anonymous.unwrap().metadata.is_static,
        "anonymous (@classmethod) should have is_static=true"
    );
}

#[test]
fn python_comprehensive_async_methods_flagged() {
    let (nodes, _) = run_python_comprehensive();
    let methods: Vec<_> = nodes
        .iter()
        .filter(|n| n.kind == NodeKind::Method)
        .collect();
    let fetch = methods.iter().find(|n| n.name == "fetch_user");
    let save = methods.iter().find(|n| n.name == "save_user");
    assert!(fetch.is_some(), "expected method 'fetch_user'");
    assert!(save.is_some(), "expected method 'save_user'");
    assert!(
        fetch.unwrap().metadata.is_async,
        "fetch_user should have is_async=true"
    );
    assert!(
        save.unwrap().metadata.is_async,
        "save_user should have is_async=true"
    );
}

#[test]
fn python_comprehensive_generator_function_flagged() {
    let (nodes, _) = run_python_comprehensive();
    let fns: Vec<_> = nodes
        .iter()
        .filter(|n| n.kind == NodeKind::Function)
        .collect();
    let user_stream = fns.iter().find(|n| n.name == "user_stream");
    assert!(user_stream.is_some(), "expected function 'user_stream'");
    assert!(
        user_stream.unwrap().metadata.is_generator,
        "user_stream should have is_generator=true"
    );
}

#[test]
fn python_comprehensive_async_generator_flagged() {
    let (nodes, _) = run_python_comprehensive();
    let fns: Vec<_> = nodes
        .iter()
        .filter(|n| n.kind == NodeKind::Function)
        .collect();
    let async_stream = fns.iter().find(|n| n.name == "async_user_stream");
    assert!(
        async_stream.is_some(),
        "expected function 'async_user_stream'"
    );
    let f = async_stream.unwrap();
    assert!(
        f.metadata.is_async,
        "async_user_stream should have is_async=true"
    );
    assert!(
        f.metadata.is_generator,
        "async_user_stream should have is_generator=true"
    );
}

#[test]
fn python_comprehensive_nested_classes_indexed() {
    let (nodes, edges) = run_python_comprehensive();
    let names: Vec<&str> = nodes.iter().map(|n| n.name.as_str()).collect();
    assert!(names.contains(&"Event"), "expected nested class 'Event'");
    assert!(
        names.contains(&"Handler"),
        "expected nested class 'Handler'"
    );
    // EventSystem must contain Event and Handler via Contains edges
    let event_sys = nodes.iter().find(|n| n.name == "EventSystem").unwrap();
    let event_cls = nodes.iter().find(|n| n.name == "Event").unwrap();
    let handler_cls = nodes.iter().find(|n| n.name == "Handler").unwrap();
    let contains: Vec<_> = edges
        .iter()
        .filter(|e| e.kind == EdgeKind::Contains)
        .collect();
    assert!(
        contains
            .iter()
            .any(|e| e.src == event_sys.id && e.dst == event_cls.id),
        "expected Contains edge EventSystem → Event"
    );
    assert!(
        contains
            .iter()
            .any(|e| e.src == event_sys.id && e.dst == handler_cls.id),
        "expected Contains edge EventSystem → Handler"
    );
}

#[test]
fn python_comprehensive_call_edges_recorded() {
    let (nodes, edges) = run_python_comprehensive();
    let process = nodes.iter().find(|n| n.name == "process_pipeline").unwrap();
    let user_stream = nodes.iter().find(|n| n.name == "user_stream").unwrap();
    let create_user = nodes.iter().find(|n| n.name == "create_user").unwrap();
    let calls: Vec<_> = edges.iter().filter(|e| e.kind == EdgeKind::Calls).collect();
    assert!(
        calls
            .iter()
            .any(|e| e.src == process.id && e.dst == user_stream.id),
        "expected Calls edge process_pipeline → user_stream"
    );
    assert!(
        calls
            .iter()
            .any(|e| e.src == process.id && e.dst == create_user.id),
        "expected Calls edge process_pipeline → create_user"
    );
}

#[test]
fn python_comprehensive_inheritance_edges_present() {
    let (_, edges) = run_python_comprehensive();
    let implements: Vec<_> = edges
        .iter()
        .filter(|e| e.kind == EdgeKind::Implements)
        .collect();
    assert!(
        !implements.is_empty(),
        "expected at least one Implements edge (User extends BaseModel)"
    );
}

#[test]
fn python_comprehensive_private_method_visibility() {
    use gitcortex_core::schema::Visibility;
    let (nodes, _) = run_python_comprehensive();
    let internal = nodes.iter().find(|n| n.name == "_internal_check");
    assert!(internal.is_some(), "expected method '_internal_check'");
    assert_eq!(
        internal.unwrap().metadata.visibility,
        Visibility::Private,
        "_internal_check should be Private"
    );
}

#[test]
fn python_comprehensive_dataclass_is_struct() {
    let (nodes, _) = run_python_comprehensive();
    let user = nodes.iter().find(|n| n.name == "User");
    assert!(user.is_some(), "expected class 'User'");
    assert_eq!(
        user.unwrap().kind,
        NodeKind::Struct,
        "@dataclass User should be Struct kind"
    );
}

// ── Cross-file deferred edge tests ────────────────────────────────────────────
// These tests verify that deferred edge resolution works across file boundaries:
// callers in one file resolve to callees defined in a separate file.

#[test]
fn incremental_callee_edit_preserves_incoming_caller() {
    let _lock = KUZU_LOCK.lock().expect("lock");
    let tmp = tempfile::tempdir().expect("tempdir");
    init_repo(tmp.path());

    std::fs::write(
        tmp.path().join("callee.rs"),
        "pub fn compute_value() -> i32 { 1 }\n",
    )
    .expect("write callee");
    std::fs::write(
        tmp.path().join("caller.rs"),
        "use crate::callee::compute_value;\npub fn run() -> i32 { compute_value() }\n",
    )
    .expect("write caller");
    for args in [
        vec!["add", "callee.rs", "caller.rs"],
        vec!["commit", "-m", "base"],
    ] {
        let status = Command::new("git")
            .args(&args)
            .current_dir(tmp.path())
            .status()
            .expect("git failed");
        assert!(status.success(), "git {args:?} failed");
    }

    let indexer = IncrementalIndexer::new(tmp.path()).expect("indexer");
    let (base_diff, base_sha) = indexer.run(None).expect("full index");
    let mut store = KuzuGraphStore::open(tmp.path()).expect("store");
    store
        .apply_diff("main", &base_diff)
        .expect("apply full index");
    let initial_callers = store
        .find_callers("main", "compute_value")
        .expect("initial callers");
    assert!(
        initial_callers.iter().any(|node| node.name == "run"),
        "fixture must establish the cross-file caller before the incremental edit"
    );

    std::fs::write(
        tmp.path().join("callee.rs"),
        "pub fn compute_value() -> i32 { 2 }\n",
    )
    .expect("edit callee");
    for args in [
        vec!["add", "callee.rs"],
        vec!["commit", "-m", "edit callee body"],
    ] {
        let status = Command::new("git")
            .args(&args)
            .current_dir(tmp.path())
            .status()
            .expect("git failed");
        assert!(status.success(), "git {args:?} failed");
    }

    let (incremental_diff, _) = indexer.run(Some(&base_sha)).expect("incremental index");
    store
        .apply_diff("main", &incremental_diff)
        .expect("apply incremental index");

    let callers = store
        .find_callers("main", "compute_value")
        .expect("callers after edit");
    assert!(
        callers.iter().any(|node| node.name == "run"),
        "editing only the callee must preserve the unchanged cross-file caller; got {:?}",
        callers.iter().map(|node| &node.name).collect::<Vec<_>>()
    );
}

#[test]
fn incremental_nested_file_edit_does_not_duplicate_folder_edge() {
    let _lock = KUZU_LOCK.lock().expect("lock");
    let tmp = tempfile::tempdir().expect("tempdir");
    init_repo(tmp.path());
    std::fs::create_dir(tmp.path().join("src")).expect("create src");
    std::fs::write(
        tmp.path().join("src/callee.rs"),
        "pub fn compute_value() -> i32 { 1 }\n",
    )
    .expect("write callee");
    for args in [vec!["add", "src/callee.rs"], vec!["commit", "-m", "base"]] {
        let status = Command::new("git")
            .args(&args)
            .current_dir(tmp.path())
            .status()
            .expect("git failed");
        assert!(status.success(), "git {args:?} failed");
    }

    let indexer = IncrementalIndexer::new(tmp.path()).expect("indexer");
    let (base_diff, base_sha) = indexer.run(None).expect("full index");
    let mut store = KuzuGraphStore::open(tmp.path()).expect("store");
    store
        .apply_diff("main", &base_diff)
        .expect("apply full index");

    std::fs::write(
        tmp.path().join("src/callee.rs"),
        "pub fn compute_value() -> i32 { 2 }\n",
    )
    .expect("edit callee");
    for args in [
        vec!["add", "src/callee.rs"],
        vec!["commit", "-m", "edit callee body"],
    ] {
        let status = Command::new("git")
            .args(&args)
            .current_dir(tmp.path())
            .status()
            .expect("git failed");
        assert!(status.success(), "git {args:?} failed");
    }
    let (incremental_diff, _) = indexer.run(Some(&base_sha)).expect("incremental index");
    store
        .apply_diff("main", &incremental_diff)
        .expect("apply incremental index");

    let nodes = store.list_all_nodes("main").expect("nodes");
    let folder = nodes
        .iter()
        .find(|node| {
            node.kind == gitcortex_core::schema::NodeKind::Folder && node.file == Path::new("src")
        })
        .expect("src folder");
    let file = nodes
        .iter()
        .find(|node| {
            node.kind == gitcortex_core::schema::NodeKind::File
                && node.file == Path::new("src/callee.rs")
        })
        .expect("callee file");
    let contains_count = store
        .list_all_edges("main")
        .expect("edges")
        .into_iter()
        .filter(|edge| {
            edge.kind == gitcortex_core::schema::EdgeKind::Contains
                && edge.src == folder.id
                && edge.dst == file.id
        })
        .count();
    assert_eq!(
        contains_count, 1,
        "incremental replacement must not duplicate Folder -> File containment"
    );
}

#[test]
fn incremental_deferred_calls_respect_ambiguity_cap() {
    let _lock = KUZU_LOCK.lock().expect("lock");
    let tmp = tempfile::tempdir().expect("tempdir");
    init_repo(tmp.path());

    let mut target_names = Vec::new();
    for index in 0..9 {
        let file = format!("target_{index}.rs");
        std::fs::write(tmp.path().join(&file), "pub fn get() -> i32 { 1 }\n")
            .expect("write target");
        target_names.push(file);
    }
    let mut add_args = vec!["add"];
    add_args.extend(target_names.iter().map(String::as_str));
    let status = Command::new("git")
        .args(&add_args)
        .current_dir(tmp.path())
        .status()
        .expect("git add failed");
    assert!(status.success(), "git add targets failed");
    let status = Command::new("git")
        .args(["commit", "-m", "add ambiguous targets"])
        .current_dir(tmp.path())
        .status()
        .expect("git commit failed");
    assert!(status.success(), "git commit targets failed");

    let indexer = IncrementalIndexer::new(tmp.path()).expect("indexer");
    let (base_diff, base_sha) = indexer.run(None).expect("full index");
    let mut store = KuzuGraphStore::open(tmp.path()).expect("store");
    store
        .apply_diff("main", &base_diff)
        .expect("apply full index");

    std::fs::write(
        tmp.path().join("caller.rs"),
        "pub fn run() -> i32 { get() }\n",
    )
    .expect("write caller");
    for args in [vec!["add", "caller.rs"], vec!["commit", "-m", "add caller"]] {
        let status = Command::new("git")
            .args(&args)
            .current_dir(tmp.path())
            .status()
            .expect("git failed");
        assert!(status.success(), "git {args:?} failed");
    }

    let (incremental_diff, _) = indexer.run(Some(&base_sha)).expect("incremental index");
    store
        .apply_diff("main", &incremental_diff)
        .expect("apply incremental index");

    let nodes = store.list_all_nodes("main").expect("nodes");
    let run = nodes
        .iter()
        .find(|node| node.name == "run")
        .expect("run node");
    let get_ids = nodes
        .iter()
        .filter(|node| node.name == "get")
        .map(|node| node.id.clone())
        .collect::<std::collections::HashSet<_>>();
    assert_eq!(get_ids.len(), 9, "fixture must contain nine get targets");
    let ambiguous_call_edges = store
        .list_all_edges("main")
        .expect("edges")
        .into_iter()
        .filter(|edge| {
            edge.kind == gitcortex_core::schema::EdgeKind::Calls
                && edge.src == run.id
                && get_ids.contains(&edge.dst)
        })
        .count();
    assert_eq!(
        ambiguous_call_edges, 0,
        "incremental deferred resolution must abstain above the fan-out cap"
    );
}

#[test]
fn incremental_diff_defers_calls_when_global_candidate_count_is_unknown() {
    let tmp = tempfile::tempdir().expect("tempdir");
    init_repo(tmp.path());
    for index in 0..8 {
        let file = format!("target_{index}.rs");
        std::fs::write(tmp.path().join(file), "pub fn get() -> i32 { 1 }\n").expect("write target");
    }
    let status = Command::new("git")
        .args(["add", "."])
        .current_dir(tmp.path())
        .status()
        .expect("git add failed");
    assert!(status.success());
    let status = Command::new("git")
        .args(["commit", "-m", "base targets"])
        .current_dir(tmp.path())
        .status()
        .expect("git commit failed");
    assert!(status.success());

    let indexer = IncrementalIndexer::new(tmp.path()).expect("indexer");
    let (_, base_sha) = indexer.run(None).expect("base index");

    std::fs::write(
        tmp.path().join("target_8.rs"),
        "pub fn get() -> i32 { 1 }\n",
    )
    .expect("write ninth target");
    std::fs::write(
        tmp.path().join("caller.rs"),
        "pub fn run() -> i32 { get() }\n",
    )
    .expect("write caller");
    let status = Command::new("git")
        .args(["add", "."])
        .current_dir(tmp.path())
        .status()
        .expect("git add failed");
    assert!(status.success());
    let status = Command::new("git")
        .args(["commit", "-m", "add target and caller"])
        .current_dir(tmp.path())
        .status()
        .expect("git commit failed");
    assert!(status.success());

    let (diff, _) = indexer.run(Some(&base_sha)).expect("incremental index");
    let run = diff
        .added_nodes
        .iter()
        .find(|node| node.name == "run")
        .expect("run node");
    assert!(
        !diff.added_edges.iter().any(|edge| {
            edge.kind == gitcortex_core::schema::EdgeKind::Calls && edge.src == run.id
        }),
        "partial diffs must not resolve calls against an incomplete candidate set"
    );
    assert!(
        diff.deferred_calls
            .iter()
            .any(|(src, name, _)| src == &run.id && name == "get"),
        "the store must receive the unresolved call for repository-wide counting"
    );
}

#[test]
fn unchanged_caller_is_reconciled_when_candidate_count_crosses_cap() {
    let _lock = KUZU_LOCK.lock().expect("lock");
    let tmp = tempfile::tempdir().expect("tempdir");
    init_repo(tmp.path());
    for index in 0..8 {
        let file = format!("target_{index}.rs");
        std::fs::write(tmp.path().join(file), "pub fn get() -> i32 { 1 }\n").expect("write target");
    }
    std::fs::write(
        tmp.path().join("caller.rs"),
        "pub fn run() -> i32 { get() }\n",
    )
    .expect("write caller");
    let status = Command::new("git")
        .args(["add", "."])
        .current_dir(tmp.path())
        .status()
        .expect("git add failed");
    assert!(status.success());
    let status = Command::new("git")
        .args(["commit", "-m", "eight targets and caller"])
        .current_dir(tmp.path())
        .status()
        .expect("git commit failed");
    assert!(status.success());

    let indexer = IncrementalIndexer::new(tmp.path()).expect("indexer");
    let (base_diff, base_sha) = indexer.run(None).expect("base index");
    let mut store = KuzuGraphStore::open(tmp.path()).expect("store");
    store.apply_diff("main", &base_diff).expect("apply base");
    let call_edge_count = |store: &KuzuGraphStore| {
        let nodes = store.list_all_nodes("main").expect("nodes");
        let run = nodes
            .iter()
            .find(|node| node.name == "run")
            .expect("run node");
        let get_ids = nodes
            .iter()
            .filter(|node| node.name == "get")
            .map(|node| node.id.clone())
            .collect::<std::collections::HashSet<_>>();
        store
            .list_all_edges("main")
            .expect("edges")
            .into_iter()
            .filter(|edge| {
                edge.kind == gitcortex_core::schema::EdgeKind::Calls
                    && edge.src == run.id
                    && get_ids.contains(&edge.dst)
            })
            .count()
    };
    assert_eq!(call_edge_count(&store), 8);

    std::fs::write(
        tmp.path().join("target_8.rs"),
        "pub fn get() -> i32 { 1 }\n",
    )
    .expect("write ninth target");
    let status = Command::new("git")
        .args(["add", "target_8.rs"])
        .current_dir(tmp.path())
        .status()
        .expect("git add failed");
    assert!(status.success());
    let status = Command::new("git")
        .args(["commit", "-m", "add ninth target"])
        .current_dir(tmp.path())
        .status()
        .expect("git commit failed");
    assert!(status.success());
    let (add_diff, nine_sha) = indexer.run(Some(&base_sha)).expect("index ninth target");
    store
        .apply_diff("main", &add_diff)
        .expect("apply ninth target");
    assert_eq!(
        call_edge_count(&store),
        0,
        "adding only the ninth target must invalidate unchanged caller edges"
    );

    std::fs::remove_file(tmp.path().join("target_8.rs")).expect("remove ninth target");
    let status = Command::new("git")
        .args(["add", "target_8.rs"])
        .current_dir(tmp.path())
        .status()
        .expect("git add failed");
    assert!(status.success());
    let status = Command::new("git")
        .args(["commit", "-m", "remove ninth target"])
        .current_dir(tmp.path())
        .status()
        .expect("git commit failed");
    assert!(status.success());
    let (remove_diff, _) = indexer.run(Some(&nine_sha)).expect("index target removal");
    store
        .apply_diff("main", &remove_diff)
        .expect("apply target removal");
    assert_eq!(
        call_edge_count(&store),
        8,
        "removing the ninth target must restore unchanged caller edges"
    );
}

#[test]
fn full_and_incremental_calls_use_the_same_target_kinds() {
    let _lock = KUZU_LOCK.lock().expect("lock");
    let tmp = tempfile::tempdir().expect("tempdir");
    init_repo(tmp.path());

    let mut target_names = Vec::new();
    for index in 0..8 {
        let file = format!("function_{index}.rs");
        std::fs::write(tmp.path().join(&file), "pub fn get() -> i32 { 1 }\n")
            .expect("write function target");
        target_names.push(file);
    }
    std::fs::write(tmp.path().join("type.rs"), "pub struct get;\n").expect("write type target");
    target_names.push("type.rs".to_owned());
    let mut add_args = vec!["add"];
    add_args.extend(target_names.iter().map(String::as_str));
    let status = Command::new("git")
        .args(&add_args)
        .current_dir(tmp.path())
        .status()
        .expect("git add failed");
    assert!(status.success(), "git add targets failed");
    let status = Command::new("git")
        .args(["commit", "-m", "add mixed-kind targets"])
        .current_dir(tmp.path())
        .status()
        .expect("git commit failed");
    assert!(status.success(), "git commit targets failed");

    let indexer = IncrementalIndexer::new(tmp.path()).expect("indexer");
    let (base_diff, base_sha) = indexer.run(None).expect("base full index");
    let mut store = KuzuGraphStore::open(tmp.path()).expect("store");
    store
        .apply_diff("incremental", &base_diff)
        .expect("apply base graph");

    std::fs::write(
        tmp.path().join("caller.rs"),
        "pub fn run() -> i32 { get() }\n",
    )
    .expect("write caller");
    for args in [vec!["add", "caller.rs"], vec!["commit", "-m", "add caller"]] {
        let status = Command::new("git")
            .args(&args)
            .current_dir(tmp.path())
            .status()
            .expect("git failed");
        assert!(status.success(), "git {args:?} failed");
    }
    let (incremental_diff, _) = indexer.run(Some(&base_sha)).expect("incremental index");
    store
        .apply_diff("incremental", &incremental_diff)
        .expect("apply incremental graph");

    let (full_diff, _) = indexer.run(None).expect("fresh full index");
    store
        .apply_diff("full", &full_diff)
        .expect("apply fresh full graph");

    let call_count = |branch: &str| {
        let nodes = store.list_all_nodes(branch).expect("nodes");
        let run = nodes
            .iter()
            .find(|node| node.name == "run")
            .expect("run node");
        let function_ids = nodes
            .iter()
            .filter(|node| {
                node.name == "get"
                    && (node.kind == gitcortex_core::schema::NodeKind::Function
                        || node.kind == gitcortex_core::schema::NodeKind::Method)
            })
            .map(|node| node.id.clone())
            .collect::<std::collections::HashSet<_>>();
        assert_eq!(
            function_ids.len(),
            8,
            "fixture must contain eight functions"
        );
        store
            .list_all_edges(branch)
            .expect("edges")
            .into_iter()
            .filter(|edge| {
                edge.kind == gitcortex_core::schema::EdgeKind::Calls
                    && edge.src == run.id
                    && function_ids.contains(&edge.dst)
            })
            .count()
    };

    let incremental_count = call_count("incremental");
    let full_count = call_count("full");
    assert_eq!(
        full_count, incremental_count,
        "full and incremental call resolution must count the same target kinds"
    );
    assert_eq!(
        full_count, 8,
        "the unrelated struct must not consume call fan-out"
    );
}

#[test]
fn cross_file_calls_edge_resolved() {
    let (nodes, _edges, store) = run_pipeline_multi(&["xfile_callee.rs", "xfile_caller.rs"]);

    // Both files' nodes should be indexed.
    assert!(
        nodes.iter().any(|n| n.name == "compute_value"),
        "expected 'compute_value' node from xfile_callee.rs"
    );
    assert!(
        nodes.iter().any(|n| n.name == "run"),
        "expected 'run' node from xfile_caller.rs"
    );

    // Deferred call from `run` in xfile_caller.rs → `compute_value` in xfile_callee.rs
    // should have been resolved as a Calls edge.
    let callers = store
        .find_callers("main", "compute_value")
        .expect("find_callers");
    assert!(
        callers.iter().any(|n| n.name == "run"),
        "expected 'run' as a caller of 'compute_value' across files; got: {:?}",
        callers.iter().map(|n| &n.name).collect::<Vec<_>>()
    );
}

#[test]
fn cross_file_calls_edge_multiple_callers() {
    let (_nodes, _, store) = run_pipeline_multi(&["xfile_callee.rs", "xfile_caller.rs"]);

    // Both `run` and `run_with_branch` call `compute_value`.
    let callers = store
        .find_callers("main", "compute_value")
        .expect("find_callers");
    let caller_names: Vec<&str> = callers.iter().map(|n| n.name.as_str()).collect();
    assert!(
        caller_names.contains(&"run"),
        "expected 'run' in callers; got {caller_names:?}"
    );
    assert!(
        caller_names.contains(&"run_with_branch"),
        "expected 'run_with_branch' in callers; got {caller_names:?}"
    );
}

#[test]
fn agent_callers_returns_ranked_exact_evidence() {
    use gitcortex_mcp::mcp::agent::{self, AgentQueryOptions, AgentStatus};

    let (_nodes, _, store) = run_pipeline_multi_in("src", &["xfile_callee.rs", "xfile_caller.rs"]);
    let response = agent::find_callers(
        &store,
        "main",
        "compute_value",
        1,
        AgentQueryOptions {
            limit: 10,
            budget_tokens: 400,
            ..Default::default()
        },
    )
    .expect("agent find_callers");

    assert_eq!(response.status, AgentStatus::Ok);
    assert_eq!(response.coverage.total, 2);
    assert_eq!(response.coverage.returned, 2);
    assert!(response.evidence.iter().all(|item| item.hop == 1));
    assert!(response
        .evidence
        .iter()
        .all(|item| item.confidence == "resolved"));
}

#[test]
fn agent_callers_rejects_ambiguous_short_name_without_traversal() {
    use gitcortex_mcp::mcp::agent::{self, AgentQueryOptions, AgentStatus};

    let (_nodes, _, store) = run_pipeline_multi(&["ambiguous_symbols.rs"]);
    let response = agent::find_callers(&store, "main", "validate", 1, AgentQueryOptions::default())
        .expect("agent find_callers");

    assert_eq!(response.status, AgentStatus::Ambiguous);
    assert!(response.candidates.len() > 1);
    assert!(response.evidence.is_empty());
    assert_eq!(response.coverage.total, 0);
}

#[test]
fn agent_subgraph_returns_compact_relation_digest() {
    use gitcortex_mcp::mcp::agent::{self, AgentQueryOptions, AgentStatus};

    let (_nodes, _, store) = run_pipeline_multi(&["xfile_callee.rs", "xfile_caller.rs"]);
    let response = agent::get_subgraph(
        &store,
        "main",
        "compute_value",
        1,
        "both",
        AgentQueryOptions {
            limit: 10,
            budget_tokens: 400,
            include_inferred: true,
        },
    )
    .expect("agent get_subgraph");

    assert_eq!(response.status, AgentStatus::Ok);
    assert_eq!(response.relation_counts.get("called_by"), Some(&2));
    assert!(response.coverage.graph_nodes >= 3);
    assert!(response
        .evidence
        .iter()
        .any(|item| { item.relation == "called_by" && item.qualified_name.ends_with("run") }));
}

#[test]
fn agent_subgraph_rejects_ambiguous_short_name() {
    use gitcortex_mcp::mcp::agent::{self, AgentQueryOptions, AgentStatus};

    let (_nodes, _, store) = run_pipeline_multi(&["ambiguous_symbols.rs"]);
    let response = agent::get_subgraph(
        &store,
        "main",
        "validate",
        1,
        "both",
        AgentQueryOptions::default(),
    )
    .expect("agent get_subgraph");

    assert_eq!(response.status, AgentStatus::Ambiguous);
    assert!(response.candidates.len() > 1);
    assert!(response.evidence.is_empty());
}

#[test]
fn agent_symbol_context_rejects_ambiguous_short_name() {
    use gitcortex_mcp::mcp::agent::{self, AgentQueryOptions, AgentStatus};

    let (_nodes, _, store) = run_pipeline_multi(&["ambiguous_symbols.rs"]);
    let response = agent::symbol_context(&store, "main", "validate", AgentQueryOptions::default())
        .expect("agent symbol_context");

    assert_eq!(response.status, AgentStatus::Ambiguous);
    assert!(response.candidates.len() > 1);
    assert!(response.callers.is_empty());
    assert!(response.callees.is_empty());
    assert!(response.used_by.is_empty());
    assert_eq!(response.coverage.total, 0);
}

#[test]
fn agent_symbol_context_returns_relations_for_exact_match() {
    use gitcortex_mcp::mcp::agent::{self, AgentQueryOptions, AgentStatus};

    let (_nodes, _, store) = run_pipeline_multi(&["xfile_callee.rs", "xfile_caller.rs"]);
    let response = agent::symbol_context(
        &store,
        "main",
        "compute_value",
        AgentQueryOptions {
            limit: 10,
            budget_tokens: 400,
            include_inferred: true,
        },
    )
    .expect("agent symbol_context");

    assert_eq!(response.status, AgentStatus::Ok);
    assert!(response.symbol.is_some());
    assert_eq!(response.coverage.total, response.callers.len());
    assert_eq!(response.coverage.returned, response.coverage.total);
    assert!(!response.coverage.truncated);
    assert!(
        response
            .callers
            .iter()
            .any(|item| item.qualified_name.ends_with("run")),
        "{response:?}"
    );
}

#[test]
fn cross_file_implements_edge_resolved() {
    let (nodes, edges, _store) = run_pipeline_multi(&["xfile_trait.rs", "xfile_impl.rs"]);

    assert!(
        nodes.iter().any(|n| n.name == "Processor"),
        "expected 'Processor' trait from xfile_trait.rs"
    );
    assert!(
        nodes.iter().any(|n| n.name == "Worker"),
        "expected 'Worker' struct from xfile_impl.rs"
    );

    // Worker implements Processor — deferred Implements edge should be present.
    let impl_edges: Vec<_> = edges
        .iter()
        .filter(|e| e.kind == EdgeKind::Implements)
        .collect();
    assert!(
        !impl_edges.is_empty(),
        "expected at least one Implements edge (Worker → Processor)"
    );
}

#[test]
fn module_dependencies_resolves_cross_file() {
    // xfile_caller imports compute_value (defined in xfile_callee.rs) →
    // module xfile_caller depends on module xfile_callee.
    let (_, _, store) = run_pipeline_multi(&["xfile_callee.rs", "xfile_caller.rs"]);
    let deps = store
        .module_dependencies("main", "xfile_caller")
        .expect("module_dependencies");
    let names: Vec<&str> = deps.iter().map(|n| n.name.as_str()).collect();
    assert!(
        names.contains(&"xfile_callee"),
        "xfile_caller should depend on xfile_callee, got: {names:?}"
    );
    // A module never lists itself as a dependency.
    assert!(!names.contains(&"xfile_caller"), "self-dependency leaked");
}

#[test]
fn module_dependencies_unknown_module_is_empty() {
    let (_, _, store) = run_pipeline_multi(&["sample.rs"]);
    let deps = store
        .module_dependencies("main", "no_such_module")
        .expect("module_dependencies");
    assert!(deps.is_empty());
}

#[test]
fn find_type_usages_finds_signature_references() {
    // python_comprehensive: create_user(...) -> User; find_users(repository: Repository) -> List[User]
    // User is used as a return type by multiple functions → Uses edges point to it.
    let (_, _, store) = run_pipeline_multi(&["python_comprehensive.py"]);
    let users = store
        .find_type_usages("main", "User")
        .expect("find_type_usages");
    let names: Vec<&str> = users.iter().map(|n| n.name.as_str()).collect();
    assert!(
        !users.is_empty(),
        "User is referenced in several signatures; expected non-empty usages"
    );
    assert!(
        names.contains(&"create_user") || names.contains(&"find_users"),
        "expected create_user or find_users among User's users, got: {names:?}"
    );
}

#[test]
fn find_type_usages_unknown_type_is_empty() {
    let (_, _, store) = run_pipeline_multi(&["sample.rs"]);
    let users = store
        .find_type_usages("main", "NoSuchTypeXyz")
        .expect("find_type_usages");
    assert!(users.is_empty());
}

#[test]
fn tour_no_seed_produces_component_summary() {
    // A no-seed tour must emit a component-grouped architecture summary, and
    // the markdown must lead with the Architecture/Components section.
    let (_, _, store) = run_pipeline_multi(&[
        "xfile_callee.rs",
        "xfile_caller.rs",
        "xfile_trait.rs",
        "xfile_impl.rs",
    ]);
    let tour = gitcortex_mcp::mcp::tour::generate(&store, "main", None, Some(12)).expect("tour");
    assert!(
        !tour.components.is_empty(),
        "no-seed tour should produce components"
    );
    let md = gitcortex_mcp::mcp::tour::render_markdown(&tour);
    assert!(
        md.contains("# Architecture") && md.contains("## Components"),
        "markdown should lead with architecture summary:\n{md}"
    );
}

#[test]
fn tour_seeded_has_no_components() {
    let (_, _, store) = run_pipeline_multi(&["xfile_callee.rs", "xfile_caller.rs"]);
    let tour =
        gitcortex_mcp::mcp::tour::generate(&store, "main", Some("run"), Some(12)).expect("tour");
    assert!(
        tour.components.is_empty(),
        "seeded tour should not compute components"
    );
}

#[test]
fn edge_confidence_cross_file_resolved_extracted_structural() {
    use gitcortex_core::schema::EdgeConfidence;
    // xfile_caller.rs has `use crate::xfile_callee::compute_value` — an
    // explicit import — so cross-file Calls edges for compute_value() are
    // promoted to Resolved (import-verified). Structural Contains edges are
    // always directly observed in-file => Extracted.
    let (_, edges, _store) =
        run_pipeline_multi_in("src", &["xfile_callee.rs", "xfile_caller.rs", "sample.rs"]);
    let calls: Vec<_> = edges.iter().filter(|e| e.kind == EdgeKind::Calls).collect();
    assert!(
        calls
            .iter()
            .any(|e| e.confidence == EdgeConfidence::Resolved),
        "expected at least one Resolved (import-verified cross-file) calls edge"
    );
    let contains: Vec<_> = edges
        .iter()
        .filter(|e| e.kind == EdgeKind::Contains)
        .collect();
    assert!(!contains.is_empty(), "expected Contains edges");
    assert!(
        contains
            .iter()
            .all(|e| e.confidence == EdgeConfidence::Extracted),
        "structural Contains edges must all be Extracted"
    );
}

#[test]
fn crate_paths_outside_a_known_crate_root_stay_inferred() {
    use gitcortex_core::schema::EdgeConfidence;
    let (nodes, _, store) = run_pipeline_multi(&["xfile_callee.rs", "xfile_caller.rs"]);
    let callee = nodes
        .iter()
        .find(|n| n.name == "compute_value")
        .expect("compute_value");
    let confidences: Vec<_> = store
        .list_all_edges("main")
        .expect("edges")
        .into_iter()
        .filter(|e| e.kind == EdgeKind::Calls && e.dst == callee.id)
        .map(|e| e.confidence)
        .collect();
    assert!(!confidences.is_empty());
    assert!(confidences.iter().all(|c| *c == EdgeConfidence::Inferred));
}

#[test]
fn get_call_sites_preserves_two_calls_on_the_same_line() {
    let _lock = KUZU_LOCK.lock().expect("lock");
    let tmp = tempfile::tempdir().expect("tempdir");
    init_repo(tmp.path());
    std::fs::write(
        tmp.path().join("calls.rs"),
        "pub fn target() {}\npub fn run() { target(); target(); }\n",
    )
    .expect("write calls");
    let status = Command::new("git")
        .args(["add", "calls.rs"])
        .current_dir(tmp.path())
        .status()
        .expect("git add failed");
    assert!(status.success());
    let status = Command::new("git")
        .args(["commit", "-m", "add repeated calls"])
        .current_dir(tmp.path())
        .status()
        .expect("git commit failed");
    assert!(status.success());

    let indexer = IncrementalIndexer::new(tmp.path()).expect("indexer");
    let (diff, _) = indexer.run(None).expect("index");
    let mut store = KuzuGraphStore::open(tmp.path()).expect("store");
    store.apply_diff("main", &diff).expect("apply graph");

    let sites = store
        .find_call_sites("main", "target")
        .expect("find call sites");
    assert_eq!(
        sites.len(),
        2,
        "each call expression is a distinct call site"
    );
    assert!(sites.iter().all(|site| site.caller.name == "run"));
    assert!(sites.iter().all(|site| site.line == Some(2)));
}

#[test]
fn get_call_sites_records_caller_and_line() {
    // xfile_caller.rs: run() and run_with_branch() both call compute_value().
    // Each call site must report the caller and a concrete line number.
    let (_, _, store) = run_pipeline_multi(&["xfile_callee.rs", "xfile_caller.rs"]);
    let sites = store
        .find_call_sites("main", "compute_value")
        .expect("find_call_sites");
    let callers: Vec<&str> = sites.iter().map(|s| s.caller.name.as_str()).collect();
    assert!(
        callers.contains(&"run") && callers.contains(&"run_with_branch"),
        "expected run and run_with_branch as callers, got: {callers:?}"
    );
    // Every call site must carry a concrete line number.
    for s in &sites {
        assert!(
            s.line.is_some(),
            "call site from {} missing a line number",
            s.caller.name
        );
    }
}

#[test]
fn get_call_sites_unknown_function_is_empty() {
    let (_, _, store) = run_pipeline_multi(&["sample.rs"]);
    let sites = store
        .find_call_sites("main", "no_such_fn")
        .expect("find_call_sites");
    assert!(sites.is_empty());
}

#[test]
fn find_importers_resolves_cross_file_rust_import() {
    // xfile_caller.rs: `use crate::xfile_callee::compute_value;`
    // The importer's file-level module node must be found for compute_value.
    let (_, _, store) = run_pipeline_multi(&["xfile_callee.rs", "xfile_caller.rs"]);
    let importers = store
        .find_importers("main", "compute_value")
        .expect("find_importers");
    assert!(
        !importers.is_empty(),
        "compute_value should have at least one importer (xfile_caller module)"
    );
    // Importer is the caller file's module node.
    assert!(
        importers
            .iter()
            .any(|n| n.file.to_string_lossy().contains("xfile_caller")),
        "expected an importer in xfile_caller.rs, got: {:?}",
        importers
            .iter()
            .map(|n| n.file.display().to_string())
            .collect::<Vec<_>>()
    );
}

#[test]
fn find_importers_unknown_symbol_is_empty() {
    let (_, _, store) = run_pipeline_multi(&["xfile_callee.rs", "xfile_caller.rs"]);
    let importers = store
        .find_importers("main", "NoSuchSymbolXyz")
        .expect("find_importers");
    assert!(importers.is_empty());
}

#[test]
fn rust_file_gets_module_node() {
    // The file-level module node (added for import attachment) must exist.
    let (nodes, _) = run_pipeline("sample.rs");
    assert!(
        nodes
            .iter()
            .any(|n| n.kind == NodeKind::Module && n.name == "sample"),
        "expected a file-level module node named 'sample'"
    );
}

#[test]
fn type_hierarchy_subtypes_from_trait() {
    // xfile_trait.rs: trait Processor; xfile_impl.rs: impl Processor for Worker.
    // Querying the trait should list Worker as a subtype.
    let (_, _, store) = run_pipeline_multi(&["xfile_trait.rs", "xfile_impl.rs"]);
    let h = store
        .type_hierarchy("main", "Processor")
        .expect("type_hierarchy");
    let sub_names: Vec<&str> = h.subtypes.iter().map(|n| n.name.as_str()).collect();
    assert!(
        sub_names.contains(&"Worker"),
        "Processor subtypes should include Worker, got: {sub_names:?}"
    );
}

#[test]
fn type_hierarchy_supertypes_from_impl() {
    // From the concrete type's side: Worker implements Processor (supertype).
    let (_, _, store) = run_pipeline_multi(&["xfile_trait.rs", "xfile_impl.rs"]);
    let h = store
        .type_hierarchy("main", "Worker")
        .expect("type_hierarchy");
    let super_names: Vec<&str> = h.supertypes.iter().map(|n| n.name.as_str()).collect();
    assert!(
        super_names.contains(&"Processor"),
        "Worker supertypes should include Processor, got: {super_names:?}"
    );
}

#[test]
fn type_hierarchy_unknown_type_is_empty() {
    let (_, _, store) = run_pipeline_multi(&["sample.rs"]);
    let h = store
        .type_hierarchy("main", "NoSuchTypeXyz")
        .expect("type_hierarchy");
    assert!(h.supertypes.is_empty() && h.subtypes.is_empty());
}

#[test]
fn annotations_captured_as_metadata_for_external_decorators() {
    // @dataclass is external (stdlib) — its Annotated edge is dropped, but the
    // name must still be captured on the decorated node's metadata.
    let (nodes, _) = run_pipeline("python_comprehensive.py");
    let user = nodes
        .iter()
        .find(|n| n.name == "User")
        .expect("User class node");
    assert!(
        user.metadata.annotations.iter().any(|a| a == "dataclass"),
        "User should carry the dataclass annotation, got: {:?}",
        user.metadata.annotations
    );
}

#[test]
fn ast_search_by_annotation_finds_decorated() {
    use gitcortex_core::store::AttributeFilter;
    let (_, _, store) = run_pipeline_multi(&["python_comprehensive.py"]);
    let hits = store
        .search_by_attributes(
            "main",
            &AttributeFilter {
                annotation: Some("staticmethod".into()),
                ..Default::default()
            },
            50,
        )
        .expect("search_by_attributes");
    let names: Vec<&str> = hits.iter().map(|n| n.name.as_str()).collect();
    assert!(
        names.contains(&"from_dict"),
        "@staticmethod search should find from_dict, got: {names:?}"
    );
    // Every hit must actually carry the annotation.
    for n in &hits {
        assert!(
            n.metadata
                .annotations
                .iter()
                .any(|a| a.contains("staticmethod")),
            "{} lacks staticmethod annotation",
            n.name
        );
    }
}

#[test]
fn ast_search_async_methods_only() {
    use gitcortex_core::store::AttributeFilter;
    let (_, _, store) = run_pipeline_multi(&["python_comprehensive.py"]);
    let filter = AttributeFilter {
        kind: Some(NodeKind::Method),
        is_async: Some(true),
        ..Default::default()
    };
    let hits = store
        .search_by_attributes("main", &filter, 50)
        .expect("search_by_attributes");
    let names: Vec<&str> = hits.iter().map(|n| n.name.as_str()).collect();
    // AsyncService.fetch_user / save_user are async methods.
    assert!(
        names.contains(&"fetch_user"),
        "expected async method fetch_user, got: {names:?}"
    );
    // Every result must actually be an async method.
    for n in &hits {
        assert_eq!(n.kind, NodeKind::Method);
        assert!(n.metadata.is_async, "{} not async", n.name);
    }
}

#[test]
fn ast_search_kind_filter_excludes_others() {
    use gitcortex_core::store::AttributeFilter;
    let (_, _, store) = run_pipeline_multi(&["sample.rs"]);
    let filter = AttributeFilter {
        kind: Some(NodeKind::Trait),
        ..Default::default()
    };
    let hits = store
        .search_by_attributes("main", &filter, 50)
        .expect("search_by_attributes");
    assert!(!hits.is_empty(), "expected at least the Greeter trait");
    for n in &hits {
        assert_eq!(n.kind, NodeKind::Trait, "{} is not a trait", n.name);
    }
}

#[test]
fn ast_search_complexity_lower_bound() {
    use gitcortex_core::store::AttributeFilter;
    // run_with_branch has complexity 2; a min of 2 must include it, min of 3 must not.
    let (_, _, store) = run_pipeline_multi(&["xfile_callee.rs", "xfile_caller.rs"]);

    let at_least_2 = store
        .search_by_attributes(
            "main",
            &AttributeFilter {
                min_complexity: Some(2),
                ..Default::default()
            },
            50,
        )
        .expect("search");
    assert!(
        at_least_2.iter().any(|n| n.name == "run_with_branch"),
        "complexity≥2 should include run_with_branch"
    );

    let at_least_3 = store
        .search_by_attributes(
            "main",
            &AttributeFilter {
                min_complexity: Some(3),
                ..Default::default()
            },
            50,
        )
        .expect("search");
    assert!(
        !at_least_3.iter().any(|n| n.name == "run_with_branch"),
        "complexity≥3 should exclude run_with_branch (complexity 2)"
    );
}

#[test]
fn graph_stats_totals_match_kind_sums() {
    let (nodes, edges, store) = run_pipeline_multi(&["xfile_callee.rs", "xfile_caller.rs"]);
    let stats = store.graph_stats("main").expect("graph_stats");

    // Totals must equal the raw node/edge counts.
    assert_eq!(stats.total_nodes as usize, nodes.len());
    assert_eq!(stats.total_edges as usize, edges.len());

    // Per-kind tallies must sum to the totals.
    let node_sum: u64 = stats.nodes_by_kind.iter().map(|(_, c)| c).sum();
    let edge_sum: u64 = stats.edges_by_kind.iter().map(|(_, c)| c).sum();
    assert_eq!(node_sum, stats.total_nodes);
    assert_eq!(edge_sum, stats.total_edges);

    // Known fixtures: function nodes and at least one calls edge exist.
    assert!(
        stats
            .nodes_by_kind
            .iter()
            .any(|(k, c)| k == "function" && *c >= 2),
        "expected ≥2 function nodes, got: {:?}",
        stats.nodes_by_kind
    );
    assert!(
        stats
            .edges_by_kind
            .iter()
            .any(|(k, c)| k == "calls" && *c >= 1),
        "expected ≥1 calls edge, got: {:?}",
        stats.edges_by_kind
    );
}

#[test]
fn graph_stats_kind_counts_sorted_descending() {
    let (_, _, store) = run_pipeline_multi(&["sample.py", "python_comprehensive.py"]);
    let stats = store.graph_stats("main").expect("graph_stats");
    // Output must be sorted by count descending for deterministic display.
    for w in stats.nodes_by_kind.windows(2) {
        assert!(
            w[0].1 >= w[1].1,
            "nodes_by_kind not sorted desc: {:?}",
            stats.nodes_by_kind
        );
    }
}

#[test]
fn find_unused_symbols_returns_uncalled_nodes() {
    // compute_value is CALLED by run() and run_with_branch(), so it should NOT
    // appear as unused. DataStore is defined but never called or used as a type.
    let (_, _, store) = run_pipeline_multi(&["xfile_callee.rs", "xfile_caller.rs"]);
    let unused = store
        .find_unused_symbols("main", None)
        .expect("find_unused_symbols");
    let unused_names: Vec<&str> = unused.iter().map(|n| n.name.as_str()).collect();

    assert!(
        !unused_names.contains(&"compute_value"),
        "compute_value is called by run() — must not appear in unused: {unused_names:?}"
    );
    assert!(
        unused_names.contains(&"DataStore"),
        "DataStore has no callers or uses — must appear in unused: {unused_names:?}"
    );
}

#[test]
fn find_unused_symbols_kind_filter() {
    // With kind=function, only functions/methods should be returned.
    let (_, _, store) = run_pipeline_multi(&["xfile_callee.rs", "xfile_caller.rs"]);
    let unused = store
        .find_unused_symbols("main", Some(NodeKind::Function))
        .expect("find_unused_symbols kind=function");
    for node in &unused {
        assert!(
            matches!(node.kind, NodeKind::Function | NodeKind::Method),
            "kind filter returned non-function: {node:?}"
        );
    }
}

#[test]
fn cyclomatic_complexity_simple_function() {
    let (nodes, _) = run_pipeline("sample.rs");
    // make_greeting calls h.greet() — linear function, complexity should be 1.
    let f = nodes.iter().find(|n| n.name == "make_greeting");
    assert!(f.is_some(), "expected 'make_greeting'");
    let complexity = f.unwrap().metadata.lld.complexity;
    assert_eq!(
        complexity,
        Some(1),
        "linear function should have complexity 1, got {complexity:?}"
    );
}

#[test]
fn cyclomatic_complexity_branching_function() {
    let (nodes, _, _store) = run_pipeline_multi(&["xfile_callee.rs", "xfile_caller.rs"]);
    // run_with_branch has one `if` → complexity 2.
    let f = nodes.iter().find(|n| n.name == "run_with_branch");
    assert!(f.is_some(), "expected 'run_with_branch'");
    let complexity = f.unwrap().metadata.lld.complexity;
    assert_eq!(
        complexity,
        Some(2),
        "function with one `if` should have complexity 2, got {complexity:?}"
    );
}

#[test]
fn markdown_fixture_indexes_section_nodes() {
    let (nodes, edges) = run_pipeline("sample.md");
    let sections: Vec<_> = nodes
        .iter()
        .filter(|n| n.kind == NodeKind::Section)
        .collect();
    assert_eq!(sections.len(), 2, "expected Title + Usage sections");
    let names: Vec<_> = sections.iter().map(|n| n.name.as_str()).collect();
    assert!(names.contains(&"Sample Docs"));
    assert!(names.contains(&"Usage"));
    assert!(
        edges.iter().any(|e| e.kind == EdgeKind::Contains
            && nodes
                .iter()
                .any(|n| n.id == e.src && n.name == "Sample Docs")
            && nodes.iter().any(|n| n.id == e.dst && n.name == "Usage")),
        "expected Sample Docs --Contains--> Usage"
    );
}

#[test]
fn markdown_doc_ref_resolves_cross_file_on_full_index() {
    // sample.rs and sample.md committed together: the doc-ref to
    // `make_greeting` resolves entirely within the indexer's diff-local pass
    // (both files are in the same diff), exercising the bulk/full-index path.
    let (nodes, edges, _store) = run_pipeline_multi(&["sample.rs", "sample.md"]);
    let make_greeting = nodes
        .iter()
        .find(|n| n.name == "make_greeting")
        .expect("expected make_greeting node");
    let usage_section = nodes
        .iter()
        .find(|n| n.kind == NodeKind::Section && n.name == "Usage")
        .expect("expected Usage section node");
    assert!(
        edges.iter().any(|e| e.kind == EdgeKind::References
            && e.src == usage_section.id
            && e.dst == make_greeting.id),
        "expected References edge from Usage section to make_greeting"
    );
}

#[test]
fn markdown_doc_ref_resolves_cross_file_incrementally() {
    // sample.rs indexed first (full index), sample.md added in a second,
    // incremental commit. The doc-ref to make_greeting can't resolve
    // diff-locally (make_greeting isn't in the second diff) — this exercises
    // the store-side resolve_deferred_batch path for `deferred_doc_refs`.
    let _lock = KUZU_LOCK.lock().expect("lock");
    let tmp = tempfile::tempdir().expect("tempdir");
    init_repo(tmp.path());
    commit_file(
        tmp.path(),
        Path::new(FIXTURES).join("sample.rs").as_path(),
        "sample.rs",
    );

    let indexer = IncrementalIndexer::new(tmp.path()).expect("indexer");
    let (diff1, sha1) = indexer.run(None).expect("first index");
    let mut store = KuzuGraphStore::open(tmp.path()).expect("store");
    store.apply_diff("main", &diff1).expect("apply diff1");
    store.set_last_indexed_sha("main", &sha1).expect("set sha1");

    commit_file(
        tmp.path(),
        Path::new(FIXTURES).join("sample.md").as_path(),
        "sample.md",
    );
    let (diff2, sha2) = indexer.run(Some(&sha1)).expect("second index");
    assert!(
        !diff2.deferred_doc_refs.is_empty(),
        "doc-ref to make_greeting should be unresolved diff-locally"
    );
    store.apply_diff("main", &diff2).expect("apply diff2");
    store.set_last_indexed_sha("main", &sha2).expect("set sha2");

    let nodes = store.list_all_nodes("main").expect("list_all_nodes");
    let edges = store.list_all_edges("main").expect("list_all_edges");
    let make_greeting = nodes
        .iter()
        .find(|n| n.name == "make_greeting")
        .expect("expected make_greeting node");
    let usage_section = nodes
        .iter()
        .find(|n| n.kind == NodeKind::Section && n.name == "Usage")
        .expect("expected Usage section node");
    assert!(
        edges.iter().any(|e| e.kind == EdgeKind::References
            && e.src == usage_section.id
            && e.dst == make_greeting.id),
        "expected store-resolved References edge from Usage section to make_greeting"
    );
}

#[test]
fn python_and_rust_import_resolution_round_trip_bulk_equals_incremental() {
    let _lock = KUZU_LOCK.lock().expect("lock");
    let repo_incr = tempfile::tempdir().expect("incr repo");
    let repo_bulk = tempfile::tempdir().expect("bulk repo");
    init_repo(repo_incr.path());
    init_repo(repo_bulk.path());

    let write_and_commit = |root: &Path, files: &[(&str, &str)], msg: &str| {
        for (rel, body) in files {
            let path = root.join(rel);
            std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
            std::fs::write(path, body).expect("write");
        }
        for args in [&["add", "-A"][..], &["commit", "-m", msg]] {
            let status = Command::new("git")
                .args(args)
                .current_dir(root)
                .status()
                .expect("git");
            assert!(status.success(), "git {args:?}");
        }
    };

    let commit1 = [
        ("app/__init__.py", ""),
        (
            "app/auth.py",
            "def validate(user):\n    return bool(user)\n",
        ),
        (
            "app/from_fn.py",
            "from app.auth import validate\n\ndef login_direct(user):\n    return validate(user)\n",
        ),
        (
            "app/alias_mod.py",
            "import app.auth as a\n\ndef login_alias(user):\n    return a.validate(user)\n",
        ),
        (
            "app/from_mod.py",
            "from app import auth\n\ndef login_mod(user):\n    return auth.validate(user)\n",
        ),
        (
            "app/bill_caller.py",
            "from app.billing import validate\n\ndef charge(amount):\n    return validate(amount)\n",
        ),
        ("app/pkg/__init__.py", "from app.pkg.impl import helper\n"),
        ("app/pkg/impl.py", "def helper():\n    return 1\n"),
        (
            "app/use_pkg.py",
            "from app.pkg import helper\n\ndef run():\n    return helper()\n",
        ),
        (
            "src/reexport.rs",
            "use crate::validate;\n\npub fn via_root(user: &str) -> bool { validate(user) }\n",
        ),
        (
            "app/ambiguous.py",
            "from app.auth import validate\n\ndef unknown(svc):\n    return svc.validate()\n",
        ),
        (
            "src/lib.rs",
            "pub mod auth;\npub mod billing;\npub mod from_fn;\npub mod from_mod;\npub mod bill_caller;\npub mod reexport;\npub use auth::validate;\n\npub fn lib_call(user: &str) -> bool { auth::validate(user) }\n",
        ),
        (
            "src/auth.rs",
            "pub fn validate(user: &str) -> bool { !user.is_empty() }\n",
        ),
        (
            "src/from_fn.rs",
            "use crate::auth::validate;\n\npub fn login_direct(user: &str) -> bool { validate(user) }\n",
        ),
        (
            "src/from_mod.rs",
            "use crate::auth;\n\npub fn login_mod(user: &str) -> bool { auth::validate(user) }\n",
        ),
        (
            "src/bill_caller.rs",
            "use crate::billing::validate;\n\npub fn charge(amount: i32) -> bool { validate(amount) }\n",
        ),
    ];
    let commit2 = [
        (
            "app/billing.py",
            "from app import auth\n\ndef validate(amount):\n    return amount > 0\n\ndef audit(user):\n    return validate(1) and auth.validate(user)\n",
        ),
        (
            "src/billing/mod.rs",
            "use crate::auth;\n\npub fn validate(amount: i32) -> bool { amount > 0 }\n\npub fn audit(user: &str) -> bool { validate(1) && auth::validate(user) }\n",
        ),
    ];

    write_and_commit(repo_incr.path(), &commit1, "base");
    let indexer_incr = IncrementalIndexer::new(repo_incr.path()).expect("indexer incr");
    let (diff1, sha1) = indexer_incr.run(None).expect("full 1");
    let mut store_incr = KuzuGraphStore::open_for_init(repo_incr.path()).expect("store incr");
    store_incr.apply_diff("main", &diff1).expect("apply 1");

    write_and_commit(repo_incr.path(), &commit2, "add billing");
    let (diff2, _) = indexer_incr.run(Some(&sha1)).expect("incr 2");
    store_incr.apply_diff("main", &diff2).expect("apply 2");

    let mut all_files = Vec::new();
    all_files.extend_from_slice(&commit1);
    all_files.extend_from_slice(&commit2);
    write_and_commit(repo_bulk.path(), &all_files, "full");
    let indexer_bulk = IncrementalIndexer::new(repo_bulk.path()).expect("indexer bulk");
    let (diff_bulk, _) = indexer_bulk.run(None).expect("full bulk");
    let mut store_bulk = KuzuGraphStore::open_for_init(repo_bulk.path()).expect("store bulk");
    store_bulk
        .apply_diff("main", &diff_bulk)
        .expect("apply bulk");

    let summarize_calls = |store: &KuzuGraphStore| {
        let nodes: std::collections::HashMap<_, _> = store
            .list_all_nodes("main")
            .expect("nodes")
            .into_iter()
            .map(|n| {
                (
                    n.id.as_str(),
                    (n.file.to_string_lossy().into_owned(), n.qualified_name),
                )
            })
            .collect();
        let mut calls: Vec<_> = store
            .list_all_edges("main")
            .expect("edges")
            .into_iter()
            .filter(|e| e.kind == EdgeKind::Calls)
            .map(|e| {
                (
                    nodes[&e.src.as_str()].clone(),
                    nodes[&e.dst.as_str()].clone(),
                    e.line,
                    e.confidence.to_string(),
                )
            })
            .collect();
        calls.sort();
        calls
    };

    let bulk_calls = summarize_calls(&store_bulk);
    let incr_calls = summarize_calls(&store_incr);
    assert_eq!(bulk_calls, incr_calls, "bulk and incremental must agree");

    let targets_of = |file: &str, qname: &str| -> Vec<(String, String, String)> {
        bulk_calls
            .iter()
            .filter(|((sf, sq), _, _, _)| sf == file && sq == qname)
            .map(|(_, (df, dq), _, cf)| (df.clone(), dq.clone(), cf.clone()))
            .collect()
    };

    // Python callers resolve only to their imported module.
    assert_eq!(
        targets_of("app/from_fn.py", "login_direct"),
        [("app/auth.py".into(), "validate".into(), "resolved".into())]
    );
    assert_eq!(
        targets_of("app/alias_mod.py", "login_alias"),
        [("app/auth.py".into(), "validate".into(), "resolved".into())]
    );
    assert_eq!(
        targets_of("app/from_mod.py", "login_mod"),
        [("app/auth.py".into(), "validate".into(), "resolved".into())]
    );
    assert_eq!(
        targets_of("app/bill_caller.py", "charge"),
        [(
            "app/billing.py".into(),
            "validate".into(),
            "resolved".into()
        )]
    );
    let py_amb = targets_of("app/ambiguous.py", "unknown");
    assert_eq!(py_amb.len(), 2);
    assert!(py_amb.iter().all(|(_, _, cf)| cf == "inferred"));

    // `__init__` re-export: the qualifier names no defining module, so the
    // call falls back to name resolution as `Inferred`.
    assert_eq!(
        targets_of("app/use_pkg.py", "run"),
        [("app/pkg/impl.py".into(), "helper".into(), "inferred".into())]
    );

    // Rust callers resolve only to their imported module; node identity stays
    // file-independent (`crate::validate`).
    assert_eq!(
        targets_of("src/lib.rs", "crate::lib_call"),
        [(
            "src/auth.rs".into(),
            "crate::validate".into(),
            "resolved".into()
        )]
    );
    assert_eq!(
        targets_of("src/from_fn.rs", "crate::login_direct"),
        [(
            "src/auth.rs".into(),
            "crate::validate".into(),
            "resolved".into()
        )]
    );
    assert_eq!(
        targets_of("src/from_mod.rs", "crate::login_mod"),
        [(
            "src/auth.rs".into(),
            "crate::validate".into(),
            "resolved".into()
        )]
    );
    assert_eq!(
        targets_of("src/bill_caller.rs", "crate::charge"),
        [(
            "src/billing/mod.rs".into(),
            "crate::validate".into(),
            "resolved".into()
        )]
    );
    // `pub use` re-export at the crate root: falls back to every `validate`.
    assert_eq!(
        targets_of("src/reexport.rs", "crate::via_root"),
        [
            (
                "src/auth.rs".into(),
                "crate::validate".into(),
                "inferred".into()
            ),
            (
                "src/billing/mod.rs".into(),
                "crate::validate".into(),
                "inferred".into()
            ),
        ]
    );
}

/// `(caller file, caller name) → [(callee file, confidence)]`.
type CallConfidences = std::collections::BTreeMap<(String, String), Vec<(String, String)>>;

/// Calls after indexing `files`, once as a single full index and once with `late` files added by a
/// second, incremental commit.
fn call_confidences(files: &[(&str, &str)], late: &[&str]) -> Vec<CallConfidences> {
    let _lock = KUZU_LOCK.lock().expect("lock");
    let commit = |root: &Path, files: &[(&str, &str)]| {
        for (rel, body) in files {
            let path = root.join(rel);
            std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
            std::fs::write(path, body).expect("write");
        }
        for args in [&["add", "-A"][..], &["commit", "-qm", "files"]] {
            let status = Command::new("git")
                .args(args)
                .current_dir(root)
                .status()
                .expect("git");
            assert!(status.success(), "git {args:?}");
        }
    };
    let (second, first): (Vec<_>, Vec<_>) = files
        .iter()
        .copied()
        .partition(|(rel, _)| late.contains(rel));
    let summarize = |steps: &[&[(&str, &str)]]| {
        let repo = tempfile::tempdir().expect("repo");
        init_repo(repo.path());
        let indexer = IncrementalIndexer::new(repo.path()).expect("indexer");
        let mut store = KuzuGraphStore::open_for_init(repo.path()).expect("store");
        let mut sha = None;
        for step in steps {
            commit(repo.path(), step);
            let (diff, head) = indexer.run(sha.as_deref()).expect("index");
            store.apply_diff("main", &diff).expect("apply");
            sha = Some(head);
        }
        let nodes: std::collections::HashMap<_, _> = store
            .list_all_nodes("main")
            .expect("nodes")
            .into_iter()
            .map(|n| {
                (
                    n.id.as_str(),
                    (n.file.to_string_lossy().into_owned(), n.name),
                )
            })
            .collect();
        let mut out = std::collections::BTreeMap::new();
        for e in store.list_all_edges("main").expect("edges") {
            if e.kind == EdgeKind::Calls {
                out.entry(nodes[&e.src.as_str()].clone())
                    .or_insert_with(Vec::new)
                    .push((nodes[&e.dst.as_str()].0.clone(), e.confidence.to_string()));
            }
        }
        out.values_mut().for_each(|targets| targets.sort());
        out
    };
    let full = summarize(&[files]);
    let incremental = summarize(&[&first, &second]);
    assert_eq!(full, incremental, "bulk and incremental must agree");
    vec![full, incremental]
}

#[test]
fn rust_external_paths_resolve_only_to_provable_crates() {
    let load = "pub fn load() -> u8 { 1 }\n";
    let files = [
        // Extern crate `config` versus an unrelated module of the same name.
        ("crates/app/src/lib.rs", "mod ext;\nmod ext_use;\nmod sibling;\nmod own;\nmod typed;\n"),
        ("crates/app/src/ext.rs", "pub fn path_call() -> u8 { config::load() }\n"),
        ("crates/app/src/ext_use.rs", "use config::load;\npub fn use_call() -> u8 { load() }\n"),
        ("crates/other/src/lib.rs", "pub mod config;\n"),
        ("crates/other/src/config.rs", load),
        // Workspace sibling, named by its crate directory.
        ("crates/app/src/sibling.rs", "use core_lib::settings;\npub fn sibling_call() -> u8 { settings::fetch() }\n"),
        ("crates/core-lib/src/lib.rs", "pub mod settings;\n"),
        ("crates/core-lib/src/settings.rs", "pub fn fetch() -> u8 { 1 }\n"),
        // A declared local module stays precise.
        ("crates/app/src/own.rs", "mod local;\npub fn own_call() -> u8 { local::read() }\n"),
        ("crates/app/src/own/local.rs", "pub fn read() -> u8 { 1 }\n"),
        // So does a type declared in the calling module.
        (
            "crates/app/src/typed.rs",
            "pub struct Foo;\nimpl Foo { pub fn make() -> Foo { Foo } }\npub fn typed_call() -> Foo { Foo::make() }\nmod tests {\n    use super::*;\n    fn nested_call() -> Foo { Foo::make() }\n}\n",
        ),
    ];
    let late = [
        "crates/other/src/config.rs",
        "crates/core-lib/src/settings.rs",
    ];
    for calls in call_confidences(&files, &late) {
        let of = |file: &str, name: &str| calls[&(file.to_owned(), name.to_owned())].clone();
        let one = |file: &str, conf: &str| vec![(file.to_owned(), conf.to_owned())];
        let wrong = one("crates/other/src/config.rs", "inferred");
        assert_eq!(of("crates/app/src/ext.rs", "path_call"), wrong);
        assert_eq!(of("crates/app/src/ext_use.rs", "use_call"), wrong);
        assert_eq!(
            of("crates/app/src/sibling.rs", "sibling_call"),
            one("crates/core-lib/src/settings.rs", "resolved")
        );
        assert_eq!(
            of("crates/app/src/own.rs", "own_call"),
            one("crates/app/src/own/local.rs", "resolved")
        );
        for caller in ["typed_call", "nested_call"] {
            assert_eq!(
                of("crates/app/src/typed.rs", caller),
                one("crates/app/src/typed.rs", "resolved"),
                "{caller}"
            );
        }
    }
}

#[test]
fn python_third_party_imports_resolve_only_to_provable_modules() {
    let files = [
        // Site-packages `config` versus an unrelated nested module.
        (
            "app/main.py",
            "import config\n\ndef path_call():\n    return config.load()\n",
        ),
        (
            "app/direct.py",
            "from config import load\n\ndef from_call():\n    return load()\n",
        ),
        ("tools/config.py", "def load():\n    return 1\n"),
        // Two nested modules of one name: both, inferred.
        (
            "app/short.py",
            "import auth\n\ndef short_call():\n    return auth.check()\n",
        ),
        ("one/auth.py", "def check():\n    return 1\n"),
        ("two/auth.py", "def check():\n    return 2\n"),
        // Importable from the repository root, a `src` root, or relatively.
        (
            "app/rooted.py",
            "from settings import fetch\n\ndef rooted_call():\n    return fetch()\n",
        ),
        ("settings.py", "def fetch():\n    return 1\n"),
        (
            "src/pkg/a.py",
            "from pkg.b import read\n\ndef src_call():\n    return read()\n",
        ),
        ("src/pkg/b.py", "def read():\n    return 1\n"),
        (
            "svc/rel/a.py",
            "from .b import write\n\ndef relative_call():\n    return write()\n",
        ),
        ("svc/rel/b.py", "def write():\n    return 1\n"),
    ];
    for calls in call_confidences(&files, &["tools/config.py", "settings.py"]) {
        let of = |file: &str, name: &str| calls[&(file.to_owned(), name.to_owned())].clone();
        let one = |file: &str, conf: &str| vec![(file.to_owned(), conf.to_owned())];
        let wrong = one("tools/config.py", "inferred");
        assert_eq!(of("app/main.py", "path_call"), wrong);
        assert_eq!(of("app/direct.py", "from_call"), wrong);
        assert_eq!(
            of("app/short.py", "short_call"),
            [
                one("one/auth.py", "inferred"),
                one("two/auth.py", "inferred")
            ]
            .concat()
        );
        assert_eq!(
            of("app/rooted.py", "rooted_call"),
            one("settings.py", "resolved")
        );
        assert_eq!(
            of("src/pkg/a.py", "src_call"),
            one("src/pkg/b.py", "resolved")
        );
        assert_eq!(
            of("svc/rel/a.py", "relative_call"),
            one("svc/rel/b.py", "resolved")
        );
    }
}
