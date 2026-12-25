//! Two agents branch from a pinned base: A changes a declaration's signature,
//! B adds a caller using the old signature in another file. Neither exact
//! comparison against the base sees the break; the cross-branch join must.
use std::path::Path;

use gitcortex_core::graph::Node;
use gitcortex_store::kuzu::KuzuGraphStore;

use super::{cross_branch_impact, Caps, Change, CrossBranch, Evidence, Label, Reason, Request};
use crate::mcp::test_support::{git, lock_stores, TempRepo};
use crate::mcp::tree_jobs::apply_tree_index;

pub(super) type Files<'a> = &'a [(&'a str, &'a str)];

pub(super) struct Scenario<'a> {
    pub(super) base: Files<'a>,
    pub(super) a: Files<'a>,
    pub(super) b: Files<'a>,
    pub(super) language: &'a str,
    pub(super) declaration_file: &'a str,
    pub(super) caller_file: &'a str,
    pub(super) caller: &'a str,
    pub(super) control_caller: &'a str,
    pub(super) control_file: &'a str,
}

pub(super) const GO: Scenario = Scenario {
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
            "src/lib.rs",
            "pub mod auth;\npub mod billing;\npub mod login;\npub mod signup;\npub mod charge;\n",
        ),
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

/// Explicit module imports identify the receiver of each attribute call.
const PYTHON_MODULE: Scenario = Scenario {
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

/// The caller receives a module at runtime, so either provider can supply
/// `validate` at the same call site.
const PYTHON_DYNAMIC: Scenario = Scenario {
    b: &[
        (
            "app/signup.py",
            "def signup(provider, user, tenant):\n    return provider.validate(user, tenant)\n",
        ),
        (
            "app/charge.py",
            "from app.billing import validate\n\n\ndef charge(user, tenant):\n    return validate(user, tenant)\n",
        ),
    ],
    ..PYTHON
};

pub(super) struct Revs {
    pub(super) base: String,
    pub(super) head_a: String,
    pub(super) head_b: String,
}

pub(super) fn commit_files(root: &Path, files: Files, msg: &str) -> String {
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

pub(super) fn branches(repo: &TempRepo, s: &Scenario) -> Revs {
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

pub(super) fn index(repo: &TempRepo, store: &mut KuzuGraphStore, shas: &[&String]) {
    for sha in shas {
        apply_tree_index(repo.path(), store, sha, sha).expect("index snapshot");
    }
}

fn names(nodes: impl IntoIterator<Item = Node>) -> Vec<String> {
    nodes.into_iter().map(|n| n.name).collect()
}

pub(super) fn request(revs: &Revs) -> Request<'_> {
    Request {
        base: &revs.base,
        head_a: &revs.head_a,
        head_b: &revs.head_b,
        worktrees: None,
        caps: Caps::default(),
    }
}

pub(super) fn ready(outcome: CrossBranch) -> Evidence {
    match outcome {
        CrossBranch::Ready(evidence) => *evidence,
        CrossBranch::NotReady { missing } => panic!("not ready: {missing:?}"),
    }
}

pub(super) fn scenario_evidence(s: &Scenario) -> (Evidence, Revs) {
    let _stores = lock_stores();
    let repo = TempRepo::init();
    let revs = branches(&repo, s);
    let mut store = KuzuGraphStore::open(repo.path()).expect("store");
    index(&repo, &mut store, &[&revs.base, &revs.head_a, &revs.head_b]);
    let evidence = ready(
        cross_branch_impact(repo.path(), &store, &request(&revs)).expect("cross-branch impact"),
    );
    assert_eq!(
        (&evidence.base, &evidence.head_a, &evidence.head_b),
        (&revs.base, &revs.head_a, &revs.head_b)
    );
    (evidence, revs)
}

pub(super) fn assert_exact_comparisons_miss_the_interaction(s: &Scenario, evidence: &Evidence) {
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
    assert_eq!(
        (hit.change, hit.reason),
        (Change::Signature, Reason::NewCall)
    );

    // The same-named unrelated control is excluded.
    assert!(evidence
        .interactions
        .iter()
        .all(|i| i.caller.name != s.control_caller
            && i.declaration.file != Path::new(s.control_file)));

    let json = evidence.to_json();
    assert_eq!(json["interactions"][0]["label"], "identified");
    assert_eq!(json["interactions"][0]["change"], "signature");
    assert_eq!(json["interactions"][0]["reason"], "new_call");
    assert_eq!(json["freshness"]["state"], "unknown");
    assert_eq!(json["truncated"], false);
    assert!(json["label_meaning"]["identified"]
        .as_str()
        .is_some_and(|m| m.contains("not a verified break")));
    assert_eq!(json["interactions"][0]["caller"]["file"], s.caller_file);
    assert_eq!(json["head_b"], revs.head_b);
    assert!(json.get("safe").is_none());
}

#[test]
fn go_join_surfaces_new_caller_and_excludes_control() {
    join_surfaces_new_caller_of_changed_declaration(&GO);
}

#[test]
#[ignore = "requires #178's Rust import resolution on the combined review stack"]
fn rust_join_surfaces_new_caller_and_excludes_control() {
    join_surfaces_new_caller_of_changed_declaration(&RUST);
}

#[test]
#[ignore = "requires #178's Python import resolution on the combined review stack"]
fn python_join_surfaces_new_caller_and_excludes_control() {
    join_surfaces_new_caller_of_changed_declaration(&PYTHON);
}

#[test]
#[ignore = "requires #178's Python module import resolution on the combined review stack"]
fn python_module_import_join_surfaces_new_caller_and_excludes_control() {
    join_surfaces_new_caller_of_changed_declaration(&PYTHON_MODULE);
}

#[test]
fn python_runtime_receiver_calls_stay_potential() {
    let scenario = &PYTHON_DYNAMIC;
    let (evidence, _) = scenario_evidence(scenario);
    assert_exact_comparisons_miss_the_interaction(scenario, &evidence);
    assert!(
        evidence.interactions.iter().any(|i| {
            i.caller.name == scenario.caller
                && i.caller.file == Path::new(scenario.caller_file)
                && i.declaration.file == Path::new(scenario.declaration_file)
                && i.label == Label::Potential
                && i.change == Change::Signature
                && i.reason == Reason::NewCall
        }),
        "{:?}",
        evidence.interactions
    );
    assert!(
        evidence
            .interactions
            .iter()
            .all(|i| i.label == Label::Potential
                && i.declaration.file != Path::new(scenario.control_file)),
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
fn missing_snapshot_is_not_ready_rather_than_empty() {
    let _stores = lock_stores();
    let repo = TempRepo::init();
    let revs = branches(&repo, &GO);
    let mut store = KuzuGraphStore::open(repo.path()).expect("store");
    index(&repo, &mut store, &[&revs.base, &revs.head_a]);
    let outcome = cross_branch_impact(repo.path(), &store, &request(&revs)).expect("outcome");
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
    let wrong = Request {
        base: &revs.head_a,
        ..request(&revs)
    };
    let err = cross_branch_impact(repo.path(), &store, &wrong)
        .err()
        .expect("non-merge-base rejected");
    assert!(err.to_string().contains("merge base"), "{err}");
}
