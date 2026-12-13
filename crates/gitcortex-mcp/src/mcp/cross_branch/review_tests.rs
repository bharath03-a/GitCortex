//! Review hazards around the core scenario: ambiguous history, worktree state,
//! overlapping edits, moved declarations and limited analysis.
use std::path::Path;

use gitcortex_store::kuzu::KuzuGraphStore;

use super::scenario_tests::{
    branches, commit_files, index, ready, request, scenario_evidence, Scenario, GO,
};
use super::{cross_branch_impact, Caps, Change, Freshness, Label, Reason, Request, Side};
use crate::mcp::test_support::{git, lock_stores, TempRepo};

#[test]
fn criss_cross_history_with_several_merge_bases_is_rejected() {
    let _stores = lock_stores();
    let repo = TempRepo::init();
    let root = repo.path();
    let origin = commit_files(root, &[("o.go", "package o\n")], "o");
    git(root, &["switch", "-c", "x"]);
    let x1 = commit_files(root, &[("x.go", "package o\n")], "x1");
    git(root, &["switch", "-c", "y", &origin]);
    let y1 = commit_files(root, &[("y.go", "package o\n")], "y1");
    git(root, &["merge", "--no-ff", "-m", "y2", &x1]);
    let y2 = git(root, &["rev-parse", "HEAD"]);
    git(root, &["switch", "x"]);
    git(root, &["merge", "--no-ff", "-m", "x2", &y1]);
    let x2 = git(root, &["rev-parse", "HEAD"]);
    let store = KuzuGraphStore::open(root).expect("store");

    for base in [&x1, &y1, &origin] {
        let req = Request {
            base,
            head_a: &x2,
            head_b: &y2,
            worktrees: None,
            caps: Caps::default(),
        };
        let err = cross_branch_impact(root, &store, &req)
            .err()
            .expect("criss-cross rejected");
        assert!(err.to_string().contains("several merge bases"), "{err}");
    }
}

struct Worktrees {
    _parent: TempRepo,
    a: std::path::PathBuf,
    b: std::path::PathBuf,
}

fn worktrees(repo: &TempRepo) -> Worktrees {
    let parent = TempRepo::bare_tempdir();
    let (a, b) = (parent.path().join("a"), parent.path().join("b"));
    for (wt, branch) in [(&a, "agent-a"), (&b, "agent-b")] {
        git(
            repo.path(),
            &["worktree", "add", wt.to_str().expect("utf8"), branch],
        );
    }
    Worktrees {
        _parent: parent,
        a,
        b,
    }
}

#[test]
fn moved_or_dirty_worktrees_expire_the_reported_evidence() {
    let _stores = lock_stores();
    let repo = TempRepo::init();
    let revs = branches(&repo, &GO);
    let mut store = KuzuGraphStore::open(repo.path()).expect("store");
    index(&repo, &mut store, &[&revs.base, &revs.head_a, &revs.head_b]);
    let wt = worktrees(&repo);
    let req = Request {
        worktrees: Some((&wt.a, &wt.b)),
        ..request(&revs)
    };
    let evidence = ready(cross_branch_impact(repo.path(), &store, &req).expect("impact"));
    let state = |evidence: &super::Evidence| evidence.to_json()["freshness"].clone();
    assert_eq!(evidence.freshness(), Freshness::Current);
    assert_eq!(state(&evidence)["state"], "current");

    // Untracked files are not part of either revision's tracked state.
    std::fs::write(wt.a.join("notes.txt"), "scratch").expect("write");
    assert_eq!(evidence.freshness(), Freshness::Current);

    std::fs::write(wt.b.join("api/signup.go"), "package api\n").expect("edit");
    assert_eq!(evidence.freshness(), Freshness::Dirty { side: Side::B });
    assert_eq!(state(&evidence)["state"], "dirty");
    assert_eq!(state(&evidence)["side"], "b");
    git(&wt.b, &["checkout", "--", "."]);

    std::fs::write(wt.a.join("auth/auth.go"), "package auth\n").expect("edit");
    git(&wt.a, &["add", "auth/auth.go"]);
    assert_eq!(evidence.freshness(), Freshness::Dirty { side: Side::A });
    git(&wt.a, &["reset", "--hard", &revs.head_a]);
    assert_eq!(evidence.freshness(), Freshness::Current);

    commit_files(&wt.a, &[("auth/extra.go", "package auth\n")], "A moves");
    match evidence.freshness() {
        Freshness::Expired { side, expected, .. } => {
            assert_eq!((side, expected), (Side::A, revs.head_a.clone()));
        }
        other => panic!("A moved but evidence is {other:?}"),
    }
    assert_eq!(state(&evidence)["state"], "expired");
    git(&wt.a, &["reset", "--hard", &revs.head_a]);

    commit_files(&wt.b, &[("api/extra.go", "package api\n")], "B moves");
    match evidence.freshness() {
        Freshness::Expired { side, expected, .. } => {
            assert_eq!((side, expected), (Side::B, revs.head_b.clone()));
        }
        other => panic!("B moved but evidence is {other:?}"),
    }
    assert_eq!(state(&evidence)["side"], "b");
    for path in [&wt.a, &wt.b] {
        git(
            repo.path(),
            &[
                "worktree",
                "remove",
                "--force",
                path.to_str().expect("utf8"),
            ],
        );
    }
}

const LOGIN_BASE: &str = "package api\n\nimport (\n\t\"example.test/review/auth\"\n\t\"example.test/review/billing\"\n)\n\nfunc Login(user, tenant string) bool {\n\treturn auth.Validate(user, tenant)\n}\n\nfunc Audit(user, tenant string) bool {\n\treturn billing.Validate(user, tenant)\n}\n";

/// A and B both edit api/login.go: A updates Login for the new signature, B
/// re-binds Audit's existing call from billing.Validate to auth.Validate.
const GO_OVERLAP: Scenario = Scenario {
    base: &[
        GO.base[0],
        GO.base[1],
        GO.base[2],
        ("api/login.go", LOGIN_BASE),
    ],
    a: &[
        GO.a[0],
        (
            "api/login.go",
            "package api\n\nimport (\n\t\"example.test/review/auth\"\n\t\"example.test/review/billing\"\n)\n\nfunc Login(user, tenant string) bool {\n\treturn auth.Validate(user)\n}\n\nfunc Audit(user, tenant string) bool {\n\treturn billing.Validate(user, tenant)\n}\n",
        ),
    ],
    b: &[(
        "api/login.go",
        "package api\n\nimport (\n\t\"example.test/review/auth\"\n)\n\nfunc Login(user, tenant string) bool {\n\treturn auth.Validate(user, tenant)\n}\n\nfunc Audit(user, tenant string) bool {\n\treturn auth.Validate(user, tenant)\n}\n",
    )],
    language: "go",
    declaration_file: "auth/auth.go",
    caller_file: "api/login.go",
    caller: "Audit",
    control_caller: "Login",
    control_file: "billing/billing.go",
};

#[test]
fn overlapping_caller_file_surfaces_only_bs_rebound_call() {
    let _stores = lock_stores();
    let repo = TempRepo::init();
    let revs = branches(&repo, &GO_OVERLAP);
    // Precondition from the acceptance fixture: the sides merge textually.
    git(
        repo.path(),
        &["merge-tree", "--write-tree", &revs.head_a, &revs.head_b],
    );
    let mut store = KuzuGraphStore::open(repo.path()).expect("store");
    index(&repo, &mut store, &[&revs.base, &revs.head_a, &revs.head_b]);
    let evidence =
        ready(cross_branch_impact(repo.path(), &store, &request(&revs)).expect("impact"));

    // Audit's re-bound call is a new (caller, callee) pair on B. Login's call
    // exists in the base and only shifted lines on B, which is not B's change;
    // A's update of it is invisible to B and needs no report.
    let got: Vec<_> = evidence
        .interactions
        .iter()
        .map(|i| (i.caller.name.as_str(), i.label, i.reason, i.change))
        .collect();
    assert_eq!(
        got,
        vec![(
            "Audit",
            Label::Identified,
            Reason::NewCall,
            Change::Signature
        )],
        "{:?}",
        evidence.interactions
    );
    assert_eq!(evidence.unresolved_references, 0);
}

/// A moves auth.Validate, unchanged, into another file of the same package.
const GO_MOVED: Scenario = Scenario {
    a: &[
        ("auth/auth.go", "package auth\n"),
        (
            "auth/validate.go",
            "package auth\n\nfunc Validate(user, tenant string) bool {\n\treturn user != \"\" && tenant != \"\"\n}\n",
        ),
    ],
    ..GO
};

#[test]
fn moved_declaration_is_reported_as_potential_move_not_removal() {
    let (evidence, _) = scenario_evidence(&GO_MOVED);
    let hits: Vec<_> = evidence
        .interactions
        .iter()
        .map(|i| {
            (
                i.caller.name.as_str(),
                i.label,
                i.change,
                i.declaration.file.clone(),
            )
        })
        .collect();
    assert_eq!(
        hits,
        vec![(
            "Signup",
            Label::Potential,
            Change::Moved,
            Path::new("auth/validate.go").to_path_buf()
        )],
        "{:?}",
        evidence.interactions
    );
    assert_eq!(evidence.to_json()["interactions"][0]["change"], "moved");
}

#[test]
fn caps_and_truncation_are_reported() {
    let _stores = lock_stores();
    let repo = TempRepo::init();
    let revs = branches(&repo, &GO);
    let mut store = KuzuGraphStore::open(repo.path()).expect("store");
    index(&repo, &mut store, &[&revs.base, &revs.head_a, &revs.head_b]);
    let req = Request {
        caps: Caps {
            depth: 0,
            max_interactions: 0,
        },
        ..request(&revs)
    };
    let evidence = ready(cross_branch_impact(repo.path(), &store, &req).expect("impact"));
    assert!(evidence.interactions.is_empty());
    assert_eq!(evidence.interaction_count, 1);
    let json = evidence.to_json();
    assert_eq!(json["caps"]["depth"], 0);
    assert_eq!(json["caps"]["max_interactions"], 0);
    assert_eq!(json["truncated"], true);
    assert_eq!(json["truncation"]["interactions"], true);
    // Depth 0 walks no callers of either side's changes.
    assert_eq!(json["truncation"]["depth_a"], true);
    assert_eq!(json["truncation"]["depth_b"], true);
    assert_eq!(json["interaction_count"], 1);
    assert_eq!(json["unresolved_references"], 0);
}
