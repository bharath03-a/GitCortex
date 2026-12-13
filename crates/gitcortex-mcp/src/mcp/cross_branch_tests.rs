//! Two agents branch from a pinned base: A changes a declaration's signature,
//! B adds a caller using the old signature in another file. Neither exact
//! comparison against the base sees the break; the cross-branch join must.
use std::path::Path;

use gitcortex_core::graph::Node;
use gitcortex_store::kuzu::KuzuGraphStore;

use super::cross_branch::{cross_branch_impact, CrossBranch, Evidence, Freshness, Label, Side};
use super::test_support::{git, lock_stores, TempRepo};
use super::tree_jobs::apply_tree_index;

type Files<'a> = &'a [(&'a str, &'a str)];

struct Scenario<'a> {
    base: Files<'a>,
    a: Files<'a>,
    b: Files<'a>,
    language: &'a str,
    declaration_file: &'a str,
    caller_file: &'a str,
    caller: &'a str,
    control_caller: &'a str,
    control_file: &'a str,
}

const GO: Scenario = Scenario {
    base: &[
        ("go.mod", "module example.test/review\n\ngo 1.22\n"),
        (
            "auth/auth.go",
            "package auth\n\nfunc Validate(user, tenant string) bool {\n\treturn user != \"\" && tenant != \"\"\n}\n",
        ),
        (
            "billing/billing.go",
            "package billing\n\nfunc Validate(user, tenant string) bool {\n\treturn user == tenant\n}\n",
        ),
        (
            "api/login.go",
            "package api\n\nimport \"example.test/review/auth\"\n\nfunc Login(user, tenant string) bool {\n\treturn auth.Validate(user, tenant)\n}\n",
        ),
    ],
    a: &[
        (
            "auth/auth.go",
            "package auth\n\nfunc Validate(user string) bool {\n\treturn user != \"\"\n}\n",
        ),
        (
            "api/login.go",
            "package api\n\nimport \"example.test/review/auth\"\n\nfunc Login(user, tenant string) bool {\n\treturn auth.Validate(user)\n}\n",
        ),
    ],
    b: &[
        (
            "api/signup.go",
            "package api\n\nimport \"example.test/review/auth\"\n\nfunc Signup(user, tenant string) bool {\n\treturn auth.Validate(user, tenant)\n}\n",
        ),
        (
            "api/charge.go",
            "package api\n\nimport \"example.test/review/billing\"\n\nfunc Charge(user, tenant string) bool {\n\treturn billing.Validate(user, tenant)\n}\n",
        ),
    ],
    language: "go",
    declaration_file: "auth/auth.go",
    caller_file: "api/signup.go",
    caller: "Signup",
    control_caller: "Charge",
    control_file: "billing/billing.go",
};

const RUST: Scenario = Scenario {
    base: &[
        (
            "src/lib.rs",
            "pub mod auth;\npub mod billing;\npub mod login;\n",
        ),
        (
            "src/auth.rs",
            "pub fn validate(user: &str, tenant: &str) -> bool {\n    !user.is_empty() && !tenant.is_empty()\n}\n",
        ),
        (
            "src/billing.rs",
            "pub fn validate(user: &str, tenant: &str) -> bool {\n    user == tenant\n}\n",
        ),
        (
            "src/login.rs",
            "use crate::auth::validate;\n\npub fn login(user: &str, tenant: &str) -> bool {\n    validate(user, tenant)\n}\n",
        ),
    ],
    a: &[
        (
            "src/auth.rs",
            "pub fn validate(user: &str) -> bool {\n    !user.is_empty()\n}\n",
        ),
        (
            "src/login.rs",
            "use crate::auth::validate;\n\npub fn login(user: &str, _tenant: &str) -> bool {\n    validate(user)\n}\n",
        ),
    ],
    b: &[
        (
            "src/signup.rs",
            "use crate::auth::validate;\n\npub fn signup(user: &str, tenant: &str) -> bool {\n    validate(user, tenant)\n}\n",
        ),
        (
            "src/charge.rs",
            "use crate::billing::validate;\n\npub fn charge(user: &str, tenant: &str) -> bool {\n    validate(user, tenant)\n}\n",
        ),
    ],
    language: "rust",
    declaration_file: "src/auth.rs",
    caller_file: "src/signup.rs",
    caller: "signup",
    control_caller: "charge",
    control_file: "src/billing.rs",
};

const PYTHON: Scenario = Scenario {
    base: &[
        ("app/__init__.py", ""),
        (
            "app/auth.py",
            "def validate(user, tenant):\n    return bool(user) and bool(tenant)\n",
        ),
        (
            "app/billing.py",
            "def validate(user, tenant):\n    return user == tenant\n",
        ),
        (
            "app/login.py",
            "from app.auth import validate\n\n\ndef login(user, tenant):\n    return validate(user, tenant)\n",
        ),
    ],
    a: &[
        ("app/auth.py", "def validate(user):\n    return bool(user)\n"),
        (
            "app/login.py",
            "from app.auth import validate\n\n\ndef login(user, tenant):\n    return validate(user)\n",
        ),
    ],
    b: &[
        (
            "app/signup.py",
            "from app.auth import validate\n\n\ndef signup(user, tenant):\n    return validate(user, tenant)\n",
        ),
        (
            "app/charge.py",
            "from app.billing import validate\n\n\ndef charge(user, tenant):\n    return validate(user, tenant)\n",
        ),
    ],
    language: "python",
    declaration_file: "app/auth.py",
    caller_file: "app/signup.py",
    caller: "signup",
    control_caller: "charge",
    control_file: "app/billing.py",
};

/// Module-attribute calls bind by name only, so both calls are ambiguous.
const PYTHON_ATTR: Scenario = Scenario {
    base: &[
        ("app/__init__.py", ""),
        (
            "app/auth.py",
            "def validate(user, tenant):\n    return bool(user) and bool(tenant)\n",
        ),
        (
            "app/billing.py",
            "def validate(user, tenant):\n    return user == tenant\n",
        ),
        (
            "app/login.py",
            "from app import auth\n\n\ndef login(user, tenant):\n    return auth.validate(user, tenant)\n",
        ),
    ],
    a: &[
        ("app/auth.py", "def validate(user):\n    return bool(user)\n"),
        (
            "app/login.py",
            "from app import auth\n\n\ndef login(user, tenant):\n    return auth.validate(user)\n",
        ),
    ],
    b: &[
        (
            "app/signup.py",
            "from app import auth\n\n\ndef signup(user, tenant):\n    return auth.validate(user, tenant)\n",
        ),
        (
            "app/charge.py",
            "from app import billing\n\n\ndef charge(user, tenant):\n    return billing.validate(user, tenant)\n",
        ),
    ],
    language: "python",
    declaration_file: "app/auth.py",
    caller_file: "app/signup.py",
    caller: "signup",
    control_caller: "charge",
    control_file: "app/billing.py",
};

struct Revs {
    base: String,
    head_a: String,
    head_b: String,
}

fn commit_files(root: &Path, files: Files, msg: &str) -> String {
    for (rel, contents) in files {
        let path = root.join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("mkdir");
        }
        std::fs::write(path, contents).expect("write");
    }
    git(root, &["add", "-A"]);
    git(root, &["commit", "-m", msg]);
    git(root, &["rev-parse", "HEAD"])
}

fn branches(repo: &TempRepo, s: &Scenario) -> Revs {
    let root = repo.path();
    let base = commit_files(root, s.base, "base");
    git(root, &["switch", "-c", "agent-a"]);
    let head_a = commit_files(root, s.a, "A drops a parameter");
    git(root, &["switch", "-c", "agent-b", &base]);
    let head_b = commit_files(root, s.b, "B adds callers");
    git(root, &["switch", "main"]);
    Revs {
        base,
        head_a,
        head_b,
    }
}

fn index(repo: &TempRepo, store: &mut KuzuGraphStore, shas: &[&String]) {
    for sha in shas {
        apply_tree_index(repo.path(), store, sha, sha).expect("index snapshot");
    }
}

fn names(nodes: impl IntoIterator<Item = Node>) -> Vec<String> {
    nodes.into_iter().map(|n| n.name).collect()
}

fn ready(outcome: CrossBranch) -> Evidence {
    match outcome {
        CrossBranch::Ready(evidence) => *evidence,
        CrossBranch::NotReady { missing } => panic!("not ready: {missing:?}"),
    }
}

fn scenario_evidence(s: &Scenario) -> (Evidence, Revs) {
    let _stores = lock_stores();
    let repo = TempRepo::init();
    let revs = branches(&repo, s);
    let mut store = KuzuGraphStore::open(repo.path()).expect("store");
    index(&repo, &mut store, &[&revs.base, &revs.head_a, &revs.head_b]);
    let evidence = ready(
        cross_branch_impact(
            repo.path(),
            &store,
            &revs.base,
            &revs.head_a,
            &revs.head_b,
            2,
        )
        .expect("cross-branch impact"),
    );
    assert_eq!(
        (&evidence.base, &evidence.head_a, &evidence.head_b),
        (&revs.base, &revs.head_a, &revs.head_b)
    );
    (evidence, revs)
}

fn assert_exact_comparisons_miss_the_interaction(s: &Scenario, evidence: &Evidence) {
    // O → L: changed declaration, no billing references.
    let changed_a = &evidence.a.changed;
    assert!(
        changed_a
            .iter()
            .any(|n| n.file == Path::new(s.declaration_file)),
        "{:?}",
        names(changed_a.clone())
    );
    assert!(changed_a
        .iter()
        .all(|n| n.file != Path::new(s.control_file)));
    // O → R: the new callers exist, and A's change is not visible on B.
    let changed_b = &evidence.b.changed;
    assert!(changed_b.iter().any(|n| n.name == s.caller));
    assert!(changed_b
        .iter()
        .all(|n| n.file != Path::new(s.declaration_file)));

    // A plain union of the two comparisons' affected callers misses B's caller.
    let union: Vec<String> = names(
        evidence
            .a
            .affected
            .iter()
            .chain(&evidence.b.affected)
            .map(|c| c.node.clone()),
    );
    assert!(!union.iter().any(|n| n == s.caller), "{union:?}");
}

fn join_surfaces_new_caller_of_changed_declaration(s: &Scenario) {
    let (evidence, revs) = scenario_evidence(s);
    assert_exact_comparisons_miss_the_interaction(s, &evidence);

    // The join finds it by qualified identity, with path and language.
    assert_eq!(
        evidence.interactions.len(),
        1,
        "{:?}",
        evidence.interactions
    );
    let hit = &evidence.interactions[0];
    assert_eq!(hit.caller.name, s.caller);
    assert_eq!(hit.caller.file, Path::new(s.caller_file));
    assert_eq!(hit.declaration.file, Path::new(s.declaration_file));
    assert_eq!(hit.language, s.language);
    assert_eq!(hit.label, Label::Identified, "{hit:?}");
    assert!(hit.line.is_some_and(|l| l > 0), "{hit:?}");

    // The same-named unrelated control is excluded.
    assert!(evidence
        .interactions
        .iter()
        .all(|i| i.caller.name != s.control_caller
            && i.declaration.file != Path::new(s.control_file)));

    let json = evidence.to_json();
    assert_eq!(json["interactions"][0]["label"], "identified");
    assert_eq!(json["interactions"][0]["caller"]["file"], s.caller_file);
    assert_eq!(json["head_b"], revs.head_b);
    assert!(json.get("safe").is_none());
}

#[test]
fn go_join_surfaces_new_caller_and_excludes_control() {
    join_surfaces_new_caller_of_changed_declaration(&GO);
}

#[test]
#[ignore = "indexer gap: Rust calls link to every same-named fn; qualified names omit file modules"]
fn rust_join_surfaces_new_caller_and_excludes_control() {
    join_surfaces_new_caller_of_changed_declaration(&RUST);
}

#[test]
#[ignore = "indexer gap: imported Python calls link to every same-named def"]
fn python_join_surfaces_new_caller_and_excludes_control() {
    join_surfaces_new_caller_of_changed_declaration(&PYTHON);
}

/// Calls the engine binds by name alone stay potential: B's caller surfaces,
/// and the same-named control is never reported as identified.
fn ambiguous_calls_stay_potential(s: &Scenario) {
    let (evidence, _) = scenario_evidence(s);
    assert_exact_comparisons_miss_the_interaction(s, &evidence);
    assert!(
        evidence
            .interactions
            .iter()
            .any(|i| i.caller.name == s.caller && i.label == Label::Potential),
        "{:?}",
        evidence.interactions
    );
    assert!(
        evidence
            .interactions
            .iter()
            .all(|i| i.label == Label::Potential && i.declaration.file != Path::new(s.control_file)),
        "{:?}",
        evidence.interactions
    );
    let json = evidence.to_json();
    assert!(json["interactions"]
        .as_array()
        .expect("interactions")
        .iter()
        .all(|i| i["label"] == "potential"));
}

#[test]
fn python_module_attribute_calls_stay_potential() {
    ambiguous_calls_stay_potential(&PYTHON_ATTR);
}

#[test]
fn python_imported_calls_fanned_out_by_name_stay_potential() {
    ambiguous_calls_stay_potential(&PYTHON);
}

#[test]
fn rust_imported_calls_fanned_out_by_name_stay_potential() {
    ambiguous_calls_stay_potential(&RUST);
}

#[test]
fn missing_snapshot_is_not_ready_rather_than_empty() {
    let _stores = lock_stores();
    let repo = TempRepo::init();
    let revs = branches(&repo, &GO);
    let mut store = KuzuGraphStore::open(repo.path()).expect("store");
    index(&repo, &mut store, &[&revs.base, &revs.head_a]);
    let outcome = cross_branch_impact(
        repo.path(),
        &store,
        &revs.base,
        &revs.head_a,
        &revs.head_b,
        2,
    )
    .expect("outcome");
    match outcome {
        CrossBranch::NotReady { missing } => assert_eq!(missing, vec![revs.head_b]),
        CrossBranch::Ready(e) => panic!("missing snapshot reported ready: {:?}", e.interactions),
    }
}

#[test]
fn base_must_be_the_pinned_merge_base() {
    let _stores = lock_stores();
    let repo = TempRepo::init();
    let revs = branches(&repo, &GO);
    let mut store = KuzuGraphStore::open(repo.path()).expect("store");
    index(&repo, &mut store, &[&revs.base, &revs.head_a, &revs.head_b]);
    let err = cross_branch_impact(
        repo.path(),
        &store,
        &revs.head_a,
        &revs.head_a,
        &revs.head_b,
        2,
    )
    .err()
    .expect("non-merge-base rejected");
    assert!(err.to_string().contains("merge base"), "{err}");
}

#[test]
fn moving_either_worktree_head_expires_the_evidence() {
    let _stores = lock_stores();
    let repo = TempRepo::init();
    let revs = branches(&repo, &GO);
    let mut store = KuzuGraphStore::open(repo.path()).expect("store");
    index(&repo, &mut store, &[&revs.base, &revs.head_a, &revs.head_b]);
    let evidence = ready(
        cross_branch_impact(
            repo.path(),
            &store,
            &revs.base,
            &revs.head_a,
            &revs.head_b,
            2,
        )
        .expect("impact"),
    );

    let parent = TempRepo::bare_tempdir();
    let (wt_a, wt_b) = (parent.path().join("a"), parent.path().join("b"));
    for (wt, branch) in [(&wt_a, "agent-a"), (&wt_b, "agent-b")] {
        git(
            repo.path(),
            &["worktree", "add", wt.to_str().expect("utf8"), branch],
        );
    }
    assert_eq!(evidence.freshness(&wt_a, &wt_b), Freshness::Current);

    commit_files(&wt_a, &[("auth/extra.go", "package auth\n")], "A moves");
    match evidence.freshness(&wt_a, &wt_b) {
        Freshness::Expired { side, expected, .. } => {
            assert_eq!((side, expected), (Side::A, revs.head_a.clone()));
        }
        other => panic!("A moved but evidence is {other:?}"),
    }
    git(&wt_a, &["reset", "--hard", &revs.head_a]);
    assert_eq!(evidence.freshness(&wt_a, &wt_b), Freshness::Current);

    commit_files(&wt_b, &[("api/extra.go", "package api\n")], "B moves");
    match evidence.freshness(&wt_a, &wt_b) {
        Freshness::Expired { side, expected, .. } => {
            assert_eq!((side, expected), (Side::B, revs.head_b.clone()));
        }
        other => panic!("B moved but evidence is {other:?}"),
    }
    for wt in [&wt_a, &wt_b] {
        git(
            repo.path(),
            &["worktree", "remove", "--force", wt.to_str().expect("utf8")],
        );
    }
}
