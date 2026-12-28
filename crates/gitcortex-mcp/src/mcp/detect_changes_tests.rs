//! `detect_changes` through the MCP boundary, on a graph certified for the
//! edited working tree (the only state in which the tool answers).
use std::{
    collections::HashMap,
    path::Path,
    sync::{atomic::AtomicU64, Arc},
};

use rmcp::ServiceExt;
use serde_json::Value;

use super::test_support::{commit_file, git, run_async, TempRepo};
use super::{tools::GitCortexServer, watcher::reconcile_disk};

const LIB: &str = "pub fn before() -> u8 { 1 }

pub fn helper() -> u8 {
    let a = 1;
    let b = 2;
    a + b
}

pub fn after() -> u8 { 2 }
";
const APP: &str = "use crate::lib::helper;

pub fn caller() -> u8 {
    helper()
}
";

async fn detect(repo: &TempRepo) -> Value {
    let head = git(repo.path(), &["rev-parse", "HEAD"]);
    let server = GitCortexServer::new(repo.path()).expect("server");
    reconcile_disk(
        repo.path(),
        &server.store_context().store,
        "main",
        &head,
        &AtomicU64::new(0),
        &mut HashMap::new(),
    )
    .expect("reconcile");
    let (server_io, client_io) = tokio::io::duplex(256 * 1024);
    tokio::spawn(async move {
        let running = server.serve(server_io).await.expect("serve");
        running.waiting().await.ok();
    });
    let client = ().serve(client_io).await.expect("client");
    let request = rmcp::model::CallToolRequestParams::new("detect_changes");
    let data = client
        .call_tool(request)
        .await
        .expect("call")
        .structured_content
        .expect("structured");
    assert!(!data.to_string().contains("unknown action"), "{data}");
    client.cancel().await.expect("close");
    assert_ne!(data["status"], "index_not_ready", "{data}");
    data
}

/// `name`, or `name (deleted)`, with its callers, for every non-file symbol.
fn symbols(data: &Value) -> Vec<String> {
    let mut out: Vec<String> = data["changed_symbols"]
        .as_array()
        .unwrap_or(&Vec::new())
        .iter()
        .filter(|s| s["kind"] != "file")
        .map(|s| {
            let deleted = if s["deleted"] == true {
                " (deleted)"
            } else {
                ""
            };
            format!(
                "{}{deleted} {}",
                s["name"].as_str().expect("name"),
                s["callers"]
            )
        })
        .collect();
    out.sort();
    out
}

fn fixture(root: &Path) {
    commit_file(root, "src/lib.rs", LIB, "lib");
    commit_file(root, "src/app.rs", APP, "app");
}

fn write(repo: &Arc<TempRepo>, rel: &str, text: &str) {
    std::fs::write(repo.path().join(rel), text).expect("write");
}

fn without_helper() -> String {
    let start = LIB.find("pub fn helper").expect("helper");
    let end = LIB.find("pub fn after").expect("after");
    format!("{}{}", &LIB[..start], &LIB[end..])
}

#[test]
fn deleted_function_is_reported_with_remaining_callers() {
    run_async(|repo| async move {
        fixture(repo.path());
        write(&repo, "src/lib.rs", &without_helper());
        let data = detect(&repo).await;
        assert_eq!(symbols(&data), ["helper (deleted) [\"caller\"]"], "{data}");
        assert_eq!(data["total_affected"], 2, "{data}");
    });
}

#[test]
fn staged_deletion_is_reported() {
    run_async(|repo| async move {
        fixture(repo.path());
        write(&repo, "src/lib.rs", &without_helper());
        git(repo.path(), &["add", "-A"]);
        let data = detect(&repo).await;
        assert_eq!(symbols(&data), ["helper (deleted) [\"caller\"]"], "{data}");
    });
}

#[test]
fn deleted_file_reports_the_file_and_its_symbols() {
    run_async(|repo| async move {
        fixture(repo.path());
        std::fs::remove_file(repo.path().join("src/lib.rs")).expect("remove");
        let data = detect(&repo).await;
        assert_eq!(
            symbols(&data),
            [
                "after (deleted) []",
                "before (deleted) []",
                "helper (deleted) [\"caller\"]",
                "lib (deleted) []"
            ],
            "{data}"
        );
        assert!(
            data["changed_symbols"]
                .as_array()
                .expect("symbols")
                .iter()
                .any(|s| s["kind"] == "file" && s["file"] == "src/lib.rs" && s["deleted"] == true),
            "{data}"
        );
    });
}

#[test]
fn removed_lines_mark_the_surviving_function() {
    run_async(|repo| async move {
        fixture(repo.path());
        write(&repo, "src/lib.rs", &LIB.replace("    let b = 2;\n", ""));
        let data = detect(&repo).await;
        assert_eq!(symbols(&data), ["helper [\"caller\"]"], "{data}");
    });
}

#[test]
fn deleting_one_overload_reports_it() {
    run_async(|repo| async move {
        let keep = "    int size(int a) { return a; }\n";
        let drop = "    int size(String b) { return 1; }\n";
        commit_file(
            repo.path(),
            "Box.java",
            &format!("class Box {{\n{keep}{drop}}}\n"),
            "box",
        );
        write(&repo, "Box.java", &format!("class Box {{\n{keep}}}\n"));
        let data = detect(&repo).await;
        assert_eq!(symbols(&data), ["Box []", "size (deleted) []"], "{data}");
    });
}

#[test]
fn deleting_a_same_named_definition_does_not_blame_callers_of_the_other() {
    run_async(|repo| async move {
        fixture(repo.path());
        commit_file(
            repo.path(),
            "src/other.rs",
            "pub fn helper() -> u8 { 9 }\n\npub fn local() -> u8 {\n    crate::other::helper()\n}\n",
            "other",
        );
        write(&repo, "src/lib.rs", &without_helper());
        let data = detect(&repo).await;
        assert_eq!(symbols(&data), ["helper (deleted) [\"caller\"]"], "{data}");
    });
}

#[test]
fn user_git_config_does_not_change_the_answer() {
    for (key, value) in [
        ("diff.noprefix", "true"),
        ("diff.mnemonicPrefix", "true"),
        ("color.ui", "always"),
        ("diff.external", "true"),
        ("diff.context", "0"),
    ] {
        run_async(|repo| async move {
            fixture(repo.path());
            git(repo.path(), &["config", key, value]);
            write(&repo, "src/lib.rs", &LIB.replace("a + b", "a - b"));
            let data = detect(&repo).await;
            assert_eq!(symbols(&data), ["helper [\"caller\"]"], "{key}: {data}");
        });
    }
}

#[test]
fn unusual_paths_are_reported() {
    for rel in ["src/naïve.rs", "src/two words.rs"] {
        run_async(|repo| async move {
            commit_file(repo.path(), rel, LIB, "lib");
            write(&repo, rel, &LIB.replace("a + b", "a - b"));
            let data = detect(&repo).await;
            assert_eq!(symbols(&data), ["helper []"], "{rel}: {data}");
        });
    }
}

#[test]
fn unreadable_repository_is_an_error_not_no_changes() {
    run_async(|repo| async move {
        fixture(repo.path());
        let server = GitCortexServer::new_with_mode(repo.path(), true).expect("server");
        std::fs::rename(repo.path().join(".git"), repo.path().join("git.bak")).expect("hide");
        let result = server.detect_changes_for("main");
        std::fs::rename(repo.path().join("git.bak"), repo.path().join(".git")).expect("restore");
        assert_eq!(result.is_error, Some(true), "{result:?}");
    });
}

#[test]
fn intent_to_add_does_not_hide_unstaged_edits() {
    run_async(|repo| async move {
        fixture(repo.path());
        write(&repo, "src/new.rs", "pub fn fresh() {}\n");
        git(repo.path(), &["add", "-N", "src/new.rs"]);
        write(&repo, "src/untracked.rs", "pub fn unknown() {}\n");
        write(&repo, "src/lib.rs", &without_helper());
        let data = detect(&repo).await;
        assert_eq!(
            symbols(&data),
            ["fresh []", "helper (deleted) [\"caller\"]", "new []"],
            "{data}"
        );
    });
}

#[test]
fn a_merge_conflict_does_not_hide_other_changes() {
    run_async(|repo| async move {
        fixture(repo.path());
        git(repo.path(), &["checkout", "-b", "side"]);
        commit_file(
            repo.path(),
            "src/app.rs",
            &APP.replace("caller", "side"),
            "side",
        );
        commit_file(repo.path(), "src/clean.rs", "pub fn clean() {}\n", "clean");
        git(repo.path(), &["checkout", "main"]);
        commit_file(
            repo.path(),
            "src/app.rs",
            &APP.replace("caller", "ours"),
            "ours",
        );
        let merge = std::process::Command::new("git")
            .args(["merge", "side"])
            .current_dir(repo.path())
            .output()
            .expect("merge");
        assert!(!merge.status.success(), "expected a conflict");
        write(&repo, "src/app.rs", &APP.replace("caller", "both"));
        write(&repo, "src/lib.rs", &without_helper());
        let data = detect(&repo).await;
        let found = symbols(&data);
        assert!(
            found.contains(&"helper (deleted) [\"both\"]".to_owned()),
            "{data}"
        );
        assert!(found.iter().any(|s| s.starts_with("both ")), "{data}");
        assert!(
            found.iter().any(|s| s.starts_with("ours (deleted)")),
            "{data}"
        );
    });
}

#[test]
fn a_change_outside_the_index_is_not_reported_as_no_change() {
    run_async(|repo| async move {
        fixture(repo.path());
        commit_file(repo.path(), "notes.txt", "a\n", "notes");
        write(&repo, "notes.txt", "b\n");
        let data = detect(&repo).await;
        assert!(data.to_string().contains("do not overlap"), "{data}");
    });
}

#[test]
fn replacing_one_overload_does_not_blame_the_other() {
    run_async(|repo| async move {
        let text = "class Box {\n    int size(int a) { return a; }\n    int size(String s) { return 1; }\n}\n";
        commit_file(repo.path(), "Box.java", text, "box");
        write(&repo, "Box.java", &text.replace("String s", "double d"));
        let data = detect(&repo).await;
        let sizes: Vec<_> = data["changed_symbols"]
            .as_array()
            .expect("symbols")
            .iter()
            .filter(|s| s["name"] == "size")
            .map(|s| s["start_line"].as_u64())
            .collect();
        assert_eq!(sizes, [Some(3)], "{data}");
    });
}
