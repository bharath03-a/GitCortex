//! Exercise initialized MCP sessions, not just internal tool functions.
use std::{path::Path, process::Command};

use gitcortex_core::store::GraphStore;
use gitcortex_mcp::mcp::tools::GitCortexServer;
use gitcortex_store::kuzu::KuzuGraphStore;
use rmcp::{model::CallToolRequestParams, ServiceExt};
use serde_json::{json, Value};

fn git(root: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .args(args)
        .current_dir(root)
        .output()
        .unwrap();
    assert!(output.status.success(), "{args:?}: {:?}", output.stderr);
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

static KUZU_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[tokio::test]
async fn protocol_reports_scope_and_rejects_missing_or_stale_impact() {
    let _kuzu_guard = KUZU_LOCK.lock().await;
    // One fixture per mode avoids simultaneous Kuzu opens in this process.
    for compact in [true, false] {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        git(root, &["init", "-b", "main"]);
        git(
            root,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=t@t",
                "commit",
                "--allow-empty",
                "-m",
                "start",
            ],
        );
        let head = git(root, &["rev-parse", "HEAD"]);
        let mut store = KuzuGraphStore::open(root).unwrap();
        store.set_last_indexed_sha("main", &head).unwrap();
        store
            .set_index_derivation_version("main", gitcortex_indexer::INDEX_DERIVATION_VERSION)
            .unwrap();
        drop(store);
        let server = GitCortexServer::new_with_mode(root, compact).unwrap();
        let (server_io, client_io) = tokio::io::duplex(65536);
        let task = tokio::spawn(async move { server.serve(server_io).await.unwrap() });
        let client = ().serve(client_io).await.unwrap();
        let service = task.await.unwrap();
        let tools = client.list_all_tools().await.unwrap();
        assert!(tools
            .iter()
            .any(|t| t.name == if compact { "gcx" } else { "lookup_symbol" }));
        let call = |action: &str, params: Value| {
            let (name, arguments) = if compact {
                (
                    "gcx".to_owned(),
                    json!({"action": action, "params": params}),
                )
            } else {
                (action.to_owned(), params)
            };
            CallToolRequestParams::new(name).with_arguments(arguments.as_object().unwrap().clone())
        };
        let result = client
            .call_tool(call("lookup_symbol", json!({"name":"absent"})))
            .await
            .unwrap();
        let data = result.structured_content.unwrap();
        assert!(
            data.is_object(),
            "MCP structuredContent must be an object: {data}"
        );
        assert_eq!(data["items"], json!([]));
        assert_eq!(data["index"]["state"], "ready");
        assert_eq!(data["index"]["branch"], "main");

        std::fs::write(root.join("edit.rs"), "pub fn in_progress() {}\n").unwrap();
        let result = client
            .call_tool(call("lookup_symbol", json!({"name":"absent"})))
            .await
            .unwrap();
        assert_eq!(
            result.structured_content.unwrap()["index"]["state"],
            "unverified"
        );
        let result = client
            .call_tool(call("pre_edit_impact", json!({"function_name":"absent"})))
            .await
            .unwrap();
        assert_eq!(result.is_error, Some(false));
        let data = result.structured_content.unwrap();
        assert_eq!(data["risk_level"], "UNKNOWN");
        assert_eq!(data["evidence_complete"], false);
        std::fs::remove_file(root.join("edit.rs")).unwrap();

        // The daemon must follow a checkout immediately, not its startup branch.
        git(root, &["checkout", "-b", "feature"]);
        let result = client
            .call_tool(call("pre_edit_impact", json!({"function_name":"absent"})))
            .await
            .unwrap();
        assert_eq!(result.is_error, Some(true));
        let data = result.structured_content.unwrap();
        assert_eq!(data["index"]["branch"], "feature");
        assert_eq!(data["index"]["state"], "missing");
        assert!(data.get("risk_level").is_none());

        // A missing feature graph must not poison the main branch's state.
        let result = client
            .call_tool(call("graph_stats", json!({"branch":"main"})))
            .await
            .unwrap();
        assert_eq!(
            result.structured_content.unwrap()["index"]["state"],
            "ready"
        );
        git(root, &["checkout", "main"]);
        git(
            root,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=t@t",
                "commit",
                "--allow-empty",
                "-m",
                "advance",
            ],
        );
        let result = client
            .call_tool(call("pre_edit_impact", json!({"function_name":"absent"})))
            .await
            .unwrap();
        assert_eq!(result.is_error, Some(true));
        assert_eq!(
            result.structured_content.unwrap()["index"]["state"],
            "stale"
        );
        // Historical main is checked against main, not the checkout's HEAD.
        git(root, &["checkout", "-b", "later"]);
        git(
            root,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=t@t",
                "commit",
                "--allow-empty",
                "-m",
                "later",
            ],
        );
        let result = client
            .call_tool(call("graph_stats", json!({"branch":"main"})))
            .await
            .unwrap();
        let data = result.structured_content.unwrap();
        assert_ne!(
            data["index"]["target_revision"],
            data["index"]["checkout_revision"]
        );
        assert_eq!(data["index"]["state"], "indexing");
        assert_eq!(data["index"]["checkout_revision"], Value::Null);
        let main_sha = git(root, &["rev-parse", "main"]);
        assert_eq!(data["index"]["target_revision"], main_sha);
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let data = client
                .call_tool(call("graph_stats", json!({"branch":"main"})))
                .await
                .unwrap()
                .structured_content
                .unwrap();
            if data["index"]["state"] == "ready" {
                assert_eq!(data["index"]["target_revision"], main_sha);
                break;
            }
            assert!(tokio::time::Instant::now() < deadline, "{data}");
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        git(root, &["checkout", "--detach", &head]);
        let result = client
            .call_tool(call("graph_stats", json!({})))
            .await
            .unwrap();
        let data = result.structured_content.unwrap();
        assert_eq!(
            data["index"]["branch"],
            git(root, &["rev-parse", "--short", "HEAD"])
        );
        assert_ne!(data["index"]["branch"], "main");
        // Planning is pure and does not need an index.
        let result = client
            .call_tool(call("plan_query", json!({"question":"Who calls absent?"})))
            .await
            .unwrap();
        assert_eq!(result.is_error, Some(false));
        client.cancel().await.unwrap();
        service.cancel().await.unwrap();
    }
}

#[tokio::test]
async fn protocol_enforces_response_budget_including_index_envelope() {
    use gitcortex_indexer::IncrementalIndexer;

    let _kuzu_guard = KUZU_LOCK.lock().await;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    git(root, &["init", "-b", "main"]);
    let mut source = String::from(
        "pub struct HubTarget {}\nimpl HubTarget {\n    pub fn target_method(&self) -> usize { 1 }\n}\n",
    );
    for i in 0..30 {
        source.push_str(&format!(
            "pub fn hub_caller_{i:02}(hub: &HubTarget) -> usize {{ hub.target_method() + {i} }}\n"
        ));
    }
    std::fs::write(root.join("lib.rs"), source).unwrap();
    git(root, &["add", "."]);
    git(
        root,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=t@t",
            "commit",
            "-m",
            "seed hub callers",
        ],
    );

    let indexer = IncrementalIndexer::new(root).unwrap();
    let (diff, head) = indexer.run(None).unwrap();
    let mut store = KuzuGraphStore::open(root).unwrap();
    store.apply_diff("main", &diff).unwrap();
    store.set_last_indexed_sha("main", &head).unwrap();
    store
        .set_index_derivation_version("main", gitcortex_indexer::INDEX_DERIVATION_VERSION)
        .unwrap();
    drop(store);

    let server = GitCortexServer::new_with_mode(root, false).unwrap();
    let (server_io, client_io) = tokio::io::duplex(65536);
    let task = tokio::spawn(async move { server.serve(server_io).await.unwrap() });
    let client = ().serve(client_io).await.unwrap();
    let service = task.await.unwrap();

    let checks: [(&str, Value, usize); 5] = [
        (
            "find_callers",
            json!({"function_name": "crate::HubTarget::target_method", "depth": 1, "include_inferred": true}),
            600,
        ),
        (
            "pre_edit_impact",
            json!({"function_name": "crate::HubTarget::target_method", "depth": 1, "include_inferred": true}),
            600,
        ),
        (
            "get_subgraph",
            json!({"seed_name": "crate::HubTarget::target_method", "depth": 1, "direction": "both", "limit": 30}),
            800,
        ),
        (
            "symbol_context",
            json!({"name": "crate::HubTarget::target_method", "include_inferred": true}),
            800,
        ),
        (
            "search_code",
            json!({"query": "hub_caller", "limit": 30, "include_details": true}),
            600,
        ),
    ];

    for (tool_name, args, budget_tokens) in checks {
        let result = client
            .call_tool(
                CallToolRequestParams::new(tool_name.to_owned())
                    .with_arguments(args.as_object().unwrap().clone()),
            )
            .await
            .unwrap();
        assert_eq!(result.is_error, Some(false), "{tool_name} errored");
        let data = result.structured_content.expect("structured_content");
        assert_eq!(data["index"]["state"], "ready");
        let serialized = data.to_string();
        let tokens_est = serialized.len().div_ceil(4);
        assert!(
            tokens_est <= budget_tokens,
            "{tool_name} exceeded budget {budget_tokens}: {} bytes ({tokens_est} tokens)",
            serialized.len()
        );
        let returned = data["coverage"]["returned"].as_u64().unwrap_or(0);
        assert!(
            returned >= 1,
            "{tool_name} dropped all evidence under budget {budget_tokens}: {data}"
        );
    }

    client.cancel().await.unwrap();
    service.cancel().await.unwrap();
}

#[tokio::test]
async fn protocol_refuses_interrupted_mutation_in_both_tool_modes() {
    let _kuzu_guard = KUZU_LOCK.lock().await;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    git(root, &["init", "-b", "main"]);
    std::fs::write(
        root.join("lib.rs"),
        "pub fn callee() {}\npub fn caller() { callee(); }\n",
    )
    .unwrap();
    git(root, &["add", "lib.rs"]);
    git(
        root,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=t@t",
            "commit",
            "-m",
            "seed",
        ],
    );
    let head = git(root, &["rev-parse", "HEAD"]);
    let mut store = KuzuGraphStore::open(root).unwrap();
    gitcortex_mcp::mcp::tree_jobs::apply_tree_index(root, &mut store, "main", &head).unwrap();
    assert_eq!(store.find_callers("main", "callee").unwrap().len(), 1);
    store
        .apply_diff(
            "main",
            &gitcortex_core::graph::GraphDiff {
                removed_files: vec!["lib.rs".into()],
                ..Default::default()
            },
        )
        .unwrap();
    let marker = gitcortex_store::branch::mutation_marker_path(store.repo_id(), "main");
    std::fs::File::create(marker).unwrap().sync_all().unwrap();
    drop(store);

    for compact in [true, false] {
        let server = GitCortexServer::new_with_mode(root, compact).unwrap();
        let (server_io, client_io) = tokio::io::duplex(65536);
        let task = tokio::spawn(async move { server.serve(server_io).await.unwrap() });
        let client = ().serve(client_io).await.unwrap();
        let service = task.await.unwrap();
        let call = |action: &str, params: Value| {
            let (name, args) = if compact {
                (
                    "gcx".to_owned(),
                    json!({"action": action, "params": params}),
                )
            } else {
                (action.to_owned(), params)
            };
            CallToolRequestParams::new(name).with_arguments(args.as_object().unwrap().clone())
        };
        let result = client
            .call_tool(call("find_callers", json!({"function_name": "callee"})))
            .await
            .unwrap();
        let data = result.structured_content.unwrap();
        assert_eq!(result.is_error, Some(true), "{data}");
        assert_eq!(data["status"], "index_not_ready");
        assert_eq!(data["index"]["state"], "unavailable");
        assert!(data["index"]["next_action"]
            .as_str()
            .unwrap()
            .contains("gcx init"));
        assert_eq!(data["message"], data["index"]["next_action"]);
        assert!(data.get("evidence").is_none(), "{data}");

        let result = client
            .call_tool(call("graph_stats", json!({})))
            .await
            .unwrap();
        let data = result.structured_content.unwrap();
        assert_eq!(data["status"], "index_not_ready");
        assert_eq!(data["index"]["state"], "unavailable");
        assert!(data["index"]["next_action"]
            .as_str()
            .unwrap()
            .contains("gcx init"));
        assert!(data.get("total_edges").is_none(), "{data}");
        client.cancel().await.unwrap();
        service.cancel().await.unwrap();
    }
}

#[tokio::test]
async fn protocol_get_subgraph_include_inferred_reaches_both_tool_modes() {
    let _kuzu_guard = KUZU_LOCK.lock().await;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    git(root, &["init", "-b", "main"]);
    std::fs::write(
        root.join("app.py"),
        "class A:\n    def smear(self): return 1\n\nclass B:\n    def smear(self): return 2\n\ndef helper():\n    return 1\n\ndef orchestrate(obj):\n    return obj.smear() + helper()\n",
    )
    .unwrap();
    git(root, &["add", "app.py"]);
    git(
        root,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=t@t",
            "commit",
            "-m",
            "seed",
        ],
    );
    let head = git(root, &["rev-parse", "HEAD"]);
    let mut store = KuzuGraphStore::open(root).unwrap();
    gitcortex_mcp::mcp::tree_jobs::apply_tree_index(root, &mut store, "main", &head).unwrap();
    drop(store);

    for compact in [false, true] {
        let server = GitCortexServer::new_with_mode(root, compact).unwrap();
        let (server_io, client_io) = tokio::io::duplex(65536);
        let task = tokio::spawn(async move { server.serve(server_io).await.unwrap() });
        let client = ().serve(client_io).await.unwrap();
        let service = task.await.unwrap();

        for include_inferred in [None, Some(true)] {
            let mut params = json!({"seed_name": "orchestrate", "direction": "out"});
            if let Some(flag) = include_inferred {
                params["include_inferred"] = json!(flag);
            }
            let (name, arguments) = if compact {
                ("gcx", json!({"action": "get_subgraph", "params": params}))
            } else {
                ("get_subgraph", params)
            };
            let result = client
                .call_tool(
                    CallToolRequestParams::new(name)
                        .with_arguments(arguments.as_object().unwrap().clone()),
                )
                .await
                .unwrap();
            let data = result.structured_content.expect("structured_content");
            let inferred = data["evidence"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|row| row["confidence"] == "inferred")
                .count();
            let omitted = data["coverage"]["confidence_mix"]["inferred_omitted"]
                .as_u64()
                .unwrap_or(0);
            if include_inferred.is_some() {
                assert!(inferred > 0, "compact={compact}: {data}");
                assert_eq!(omitted, 0, "compact={compact}: {data}");
                assert!(data.get("possible_matches").is_none(), "{data}");
            } else {
                assert_eq!(inferred, 0, "compact={compact}: {data}");
                assert!(omitted > 0, "compact={compact}: {data}");
                let next = data["next_action"].as_str().unwrap_or_default();
                assert!(next.contains("include_inferred"), "{data}");
                assert_eq!(data["evidence_complete"], false, "{data}");
                let possible = data["possible_matches"].as_array().unwrap();
                assert!(!possible.is_empty(), "{data}");
                assert!(possible
                    .iter()
                    .all(|row| row["relation"] == "possible_calls"));
            }
        }

        for (action, params) in [
            ("find_callees", json!({"function_name": "orchestrate"})),
            ("symbol_context", json!({"name": "orchestrate"})),
            (
                "answer_query",
                json!({"question": "What does orchestrate call?"}),
            ),
        ] {
            for include_inferred in [false, true] {
                let mut params = params.clone();
                params["include_inferred"] = json!(include_inferred);
                let (name, arguments) = if compact {
                    ("gcx", json!({"action": action, "params": params}))
                } else {
                    (action, params)
                };
                let request = CallToolRequestParams::new(name)
                    .with_arguments(arguments.as_object().unwrap().clone());
                let data = client.call_tool(request).await.unwrap();
                let data = data.structured_content.expect("structured_content");
                let hidden = data.get("possible_matches").is_some();
                assert_eq!(hidden, !include_inferred, "{action}: {data}");
                assert_eq!(
                    data["evidence_complete"] == false,
                    hidden,
                    "{action}: {data}"
                );
            }
        }
        client.cancel().await.unwrap();
        service.cancel().await.unwrap();
    }
}

/// A target with a long body, two confirmed relations and callers known by
/// name only, one per file, in paths long enough to fill the answer.
fn many_hidden_callers(root: &Path) {
    let lines: String = (0..30)
        .map(|i| format!("        value_{i} = state + {i}\n"))
        .collect();
    let target = format!(
        "class Reader:\n    def fill(self):\n        return 1\n\n    def peek(self):\n        state = self.fill()\n{lines}        return state\n"
    );
    std::fs::write(root.join("reader.py"), target).unwrap();
    let dir = root.join("library/internal/adapters/collections");
    std::fs::create_dir_all(&dir).unwrap();
    for i in 0..14 {
        std::fs::write(
            dir.join(format!("adapter_{i:02}.py")),
            format!("def read_collection_{i:02}(source):\n    return source.peek()\n"),
        )
        .unwrap();
    }
}

#[tokio::test]
async fn protocol_gives_optional_content_room_to_possible_matches() {
    let _kuzu_guard = KUZU_LOCK.lock().await;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    git(root, &["init", "-b", "main"]);
    git(root, &["config", "user.name", "Test"]);
    git(root, &["config", "user.email", "t@t"]);
    many_hidden_callers(root);
    git(root, &["add", "-A"]);
    git(root, &["commit", "-m", "start"]);
    let (diff, sha) = gitcortex_indexer::IncrementalIndexer::new(root)
        .unwrap()
        .run(None)
        .unwrap();
    let mut store = KuzuGraphStore::open(root).unwrap();
    store.apply_diff("main", &diff).unwrap();
    store.set_last_indexed_sha("main", &sha).unwrap();
    store
        .set_index_derivation_version("main", gitcortex_indexer::INDEX_DERIVATION_VERSION)
        .unwrap();
    drop(store);

    let server = GitCortexServer::new_with_mode(root, true).unwrap();
    let (server_io, client_io) = tokio::io::duplex(65536);
    let task = tokio::spawn(async move { server.serve(server_io).await.unwrap() });
    let client = ().serve(client_io).await.unwrap();
    let service = task.await.unwrap();

    for (action, params, confirmed_keys, budget_bytes, at_least) in [
        (
            "get_subgraph",
            json!({"seed_name": "Reader.peek"}),
            ["evidence"].as_slice(),
            3200,
            6,
        ),
        (
            "symbol_context",
            json!({"name": "Reader.peek"}),
            ["callers", "callees", "used_by"].as_slice(),
            3200,
            6,
        ),
        (
            "find_callers",
            json!({"function_name": "Reader.peek"}),
            ["evidence"].as_slice(),
            2400,
            5,
        ),
        (
            "pre_edit_impact",
            json!({"function_name": "Reader.peek", "depth": 2}),
            ["evidence"].as_slice(),
            2400,
            5,
        ),
    ] {
        let arguments = json!({"action": action, "params": params});
        let request = CallToolRequestParams::new("gcx")
            .with_arguments(arguments.as_object().unwrap().clone());
        let data = client.call_tool(request).await.unwrap();
        let data = data.structured_content.expect("structured_content");

        let len = |key: &str| data[key].as_array().map_or(0, Vec::len);
        let shown = len("possible_matches");
        assert!(shown >= at_least, "{action} shows {shown}: {data}");
        let rows = data["possible_matches"].as_array().unwrap();
        assert!(rows
            .iter()
            .all(|row| row["relation"] == "possible_called_by"));
        let files: std::collections::HashSet<_> =
            rows.iter().map(|row| row["file"].to_string()).collect();
        assert_eq!(files.len(), shown, "{action}: one row per file first");

        let coverage = &data["coverage"];
        let confirmed: usize = confirmed_keys.iter().map(|key| len(key)).sum();
        assert_eq!(coverage["returned"], confirmed, "{action}: {data}");
        assert_eq!(coverage["truncated"], false, "{action}: {data}");
        assert_eq!(data["evidence_complete"], false, "{action}: {data}");
        assert!(data.to_string().len() <= budget_bytes, "{action}: {data}");
    }
    client.cancel().await.unwrap();
    service.cancel().await.unwrap();
}
