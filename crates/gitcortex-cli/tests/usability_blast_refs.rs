mod common;
use common::*;

#[test]
fn documented_blast_head_on_clean_fixture() {
    let f = Fixture::new();
    f.init();
    assert!(f.git(&["status", "--porcelain"]).is_empty());
    for head in ["HEAD", "refs/heads/main", "alias"] {
        if head == "alias" {
            f.git(&["symbolic-ref", "refs/heads/alias", "refs/heads/main"]);
        }
        let o = f.run(&[
            "blast-radius",
            "--base",
            "main",
            "--head",
            head,
            "--format",
            "text",
        ]);
        assert!(o.status.success(), "{}", message(&o));
    }
}

#[test]
fn distinct_same_commit_branch_keeps_its_index() {
    let f = Fixture::new();
    f.init();
    f.git(&["branch", "other"]);
    let o = f.run(&["blast-radius", "--base", "main", "--head", "other"]);
    assert_eq!(o.status.code(), Some(3), "{}", message(&o));
    assert!(message(&o).contains("missing on branch 'other'"));
}

#[test]
fn detached_full_sha_normalization() {
    let f = Fixture::new();
    f.git(&["checkout", "--detach"]);
    f.init();
    let sha = f.git(&["rev-parse", "HEAD"]);
    let o = f.run(&["blast-radius", "--base", &sha, "--head", "HEAD"]);
    assert!(o.status.success(), "{}", message(&o));
}

#[test]
fn unindexed_sha_is_never_certified() {
    let f = Fixture::new();
    f.init();
    let sha = f.git(&["rev-parse", "HEAD"]);
    let o = f.run(&["blast-radius", "--base", "main", "--head", &sha]);
    assert_eq!(o.status.code(), Some(3), "{}", message(&o));
    assert!(
        message(&o).contains(&format!("missing on branch '{sha}'")),
        "{}",
        message(&o)
    );
}

#[test]
fn invalid_blast_ref_exits_2_without_opening_store() {
    let f = Fixture::new();
    let o = f.run(&["blast-radius", "--base", "main", "--head", "no-such-ref"]);
    assert_eq!(o.status.code(), Some(2), "{}", message(&o));
    assert!(message(&o).contains("invalid"), "{}", message(&o));
    assert_eq!(std::fs::read_dir(f.data.path()).unwrap().count(), 0);
}

fn commit(f: &Fixture, file: &str, contents: &str) -> String {
    std::fs::write(f.repo.path().join(file), contents).unwrap();
    f.git(&["add", "."]);
    f.git(&[
        "-c",
        "user.name=Test",
        "-c",
        "user.email=t@t",
        "commit",
        "-m",
        file,
    ]);
    f.git(&["rev-parse", "HEAD"])
}

#[test]
fn ref_colliding_with_short_sha_is_rejected_as_ambiguous() {
    let f = Fixture::new();
    f.git(&["config", "core.hooksPath", "/dev/null"]);
    let base = f.git(&["rev-parse", "HEAD"]);
    let head = commit(&f, "other.rs", "pub fn other() {}\n");
    f.git(&["branch", &base[..7], &head]);
    let o = f.run(&[
        "blast-radius",
        "--base",
        &base[..7],
        "--head",
        &head,
        "--format",
        "json",
    ]);
    assert_eq!(o.status.code(), Some(2), "{}", message(&o));
    assert!(message(&o).contains("ambiguous"), "{}", message(&o));
    assert!(!message(&o).contains("NONE"), "{}", message(&o));
    assert_eq!(std::fs::read_dir(f.data.path()).unwrap().count(), 0);
}

#[test]
fn json_echoes_resolved_full_ids_and_labels_potential_callers() {
    let f = Fixture::new();
    let base = commit(&f, "caller.rs", "pub fn caller() { greet(); }\n");
    f.init();
    f.git(&["config", "core.hooksPath", "/dev/null"]);
    let same = f.run(&[
        "blast-radius",
        "--base",
        "main",
        "--head",
        "HEAD",
        "--format",
        "json",
    ]);
    assert!(same.status.success(), "{}", message(&same));
    let same: serde_json::Value = serde_json::from_slice(&same.stdout).unwrap();
    assert_eq!(same["base"], base.as_str());
    assert_eq!(same["head"], base.as_str());

    f.git(&["switch", "-c", "feat"]);
    let head = commit(&f, "sample.rs", "pub fn greet() { let _ = 1; }\n");
    f.git(&["switch", "main"]);
    let o = f.run(&["index", "--branch", "feat"]);
    assert!(o.status.success(), "{}", message(&o));
    let o = f.run(&[
        "blast-radius",
        "--base",
        "main",
        "--head",
        "feat",
        "--format",
        "json",
    ]);
    assert!(o.status.success(), "{}", message(&o));
    let report: serde_json::Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(report["base"], base.as_str());
    assert_eq!(report["head"], head.as_str());
    let callers = report["affected_callers"].as_array().unwrap();
    let caller = callers.iter().find(|c| c["name"] == "caller").unwrap();
    assert_eq!(caller["confidence"], "inferred", "{report}");
    assert_eq!(caller["potential"], true, "{report}");
}

#[test]
fn unindexed_file_changes_are_reported_instead_of_no_changes() {
    let f = Fixture::new();
    f.init();
    f.git(&["switch", "-c", "feat"]);
    commit(&f, "schema.sql", "create table t (id int);\n");
    f.init();
    for format in ["text", "github-comment"] {
        let blast = |head: &str| {
            let args = ["blast-radius", "--base", "main", "--head", head];
            let o = f.run(&[&args[..], &["--format", format]].concat());
            assert!(o.status.success(), "{}", message(&o));
            message(&o)
        };
        let text = blast("feat");
        assert!(text.contains("No changes to indexed symbols"), "{text}");
        assert!(text.contains("schema.sql"), "{text}");
        let same = blast("main");
        assert!(!same.contains("indexed symbols"), "{same}");
    }
}

#[test]
fn unassessed_files_are_never_an_all_clear_in_json() {
    let f = Fixture::new();
    f.init();
    f.git(&["switch", "-c", "feat"]);
    commit(&f, "schema.sql", "create table t (id int);\n");
    f.init();
    let blast = |head: &str, format: &str| {
        let args = ["blast-radius", "--base", "main", "--head", head];
        let o = f.run(&[&args[..], &["--format", format]].concat());
        assert!(o.status.success(), "{}", message(&o));
        String::from_utf8(o.stdout).unwrap()
    };
    let report =
        |head: &str| -> serde_json::Value { serde_json::from_str(&blast(head, "json")).unwrap() };
    let partial = serde_json::json!({
        "state": "partial", "unassessed_file_count": 1,
        "unassessed_files": ["schema.sql"], "truncated": false,
    });

    let unsupported_only = report("feat");
    assert_eq!(unsupported_only["risk"], "UNKNOWN", "{unsupported_only}");
    assert_eq!(unsupported_only["changed_count"], 0);
    assert_eq!(unsupported_only["affected_callers"], serde_json::json!([]));
    assert_eq!(unsupported_only["coverage"], partial);

    let same = report("main");
    assert_eq!(same["risk"], "NONE", "{same}");
    assert_eq!(same["coverage"]["state"], "complete", "{same}");

    commit(&f, "added.rs", "pub fn added() {}\n");
    f.init();
    let mixed = report("feat");
    assert_ne!(mixed["changed_count"], 0, "{mixed}");
    assert_eq!(mixed["risk"], "LOW", "{mixed}");
    assert_eq!(mixed["coverage"], partial);
    for format in ["text", "github-comment"] {
        let shown = blast("feat", format);
        assert!(shown.contains("Changed files not assessed"), "{shown}");
        assert!(shown.contains("schema.sql"), "{shown}");
    }
}

#[test]
fn repository_controlled_names_are_inert_in_reports() {
    let f = Fixture::new();
    f.init();
    f.git(&["switch", "-c", "feat"]);
    let hostile = "n\n\n# pwn `` [l](x) <img src=x> @someone \u{1b}[31m|";
    commit(&f, &format!("{hostile}.sql"), "select 1;\n");
    f.init();
    let report = |format: &str| {
        let args = ["blast-radius", "--base", "main", "--head", "feat"];
        let o = f.run(&[&args[..], &["--format", format]].concat());
        assert!(o.status.success(), "{}", message(&o));
        String::from_utf8(o.stdout).unwrap()
    };
    let shown = "n\\n\\n# pwn `` [l](x) <img src=x> @someone \\u{1b}[31m|.sql";
    let comment = report("github-comment");
    assert!(comment.contains(&format!("```{shown}```")), "{comment}");
    let text = report("text");
    assert!(text.contains(shown) && !text.contains('\u{1b}'), "{text}");

    // The same names in the changed-symbol and caller tables.
    commit(
        &f,
        &format!("{hostile}.rs"),
        "pub fn added() {}\npub fn c() { added(); }\n",
    );
    f.init();
    let comment = report("github-comment");
    let cell = format!("```{}.rs:1```", shown.replace("|.sql", "\\u{7c}"));
    assert!(comment.contains(&cell), "{comment}");
    let text = report("text");
    assert!(text.contains("\\u{1b}[31m|.rs:1"), "{text}");
    assert!(!text.contains('\u{1b}'), "{text}");
}
