//! `review_cross_branch` through real MCP calls, in full and compact mode.
use std::sync::Arc;

use rmcp::{
    model::{CallToolRequestParams, CallToolResult},
    service::RunningService,
    RoleClient, ServiceExt,
};
use serde_json::{json, Value};

use super::scenario_tests::{branches, Revs, GO};
use crate::mcp::test_support::{git, run_async, TempRepo};
use crate::mcp::tools::GitCortexServer;
use crate::mcp::tree_jobs::apply_tree_index;

const TOOL: &str = "review_cross_branch";

struct Live {
    client: RunningService<RoleClient, ()>,
    server: GitCortexServer,
    compact: bool,
    repo: Arc<TempRepo>,
    revs: Revs,
}

impl Live {
    async fn start(repo: Arc<TempRepo>, compact: bool) -> Self {
        let revs = branches(&repo, &GO);
        let server = GitCortexServer::new_daemon(repo.path()).expect("server");
        let (near, far) = tokio::net::UnixStream::pair().expect("socket pair");
        let serving = server.clone_with_mode(compact);
        tokio::spawn(async move {
            if let Ok(service) = serving.serve(near).await {
                let _ = service.waiting().await;
            }
        });
        let client = ().serve(far).await.expect("client");
        Self {
            client,
            server,
            compact,
            repo,
            revs,
        }
    }

    fn index(&self, shas: &[&String]) {
        let context = self.server.store_context();
        let mut store = context.store.lock().expect("store");
        for sha in shas {
            apply_tree_index(self.repo.path(), &mut *store, sha, sha).expect("index snapshot");
        }
    }

    fn params(&self) -> Value {
        json!({"base": self.revs.base, "head_a": self.revs.head_a, "head_b": self.revs.head_b})
    }

    async fn call(&self, params: Value) -> CallToolResult {
        let (name, arguments) = if self.compact {
            ("gcx", json!({"action": TOOL, "params": params}))
        } else {
            (TOOL, params)
        };
        self.client
            .call_tool(
                CallToolRequestParams::new(name.to_owned())
                    .with_arguments(arguments.as_object().expect("object").clone()),
            )
            .await
            .expect("call")
    }

    async fn structured(&self, params: Value) -> Value {
        let result = self.call(params).await;
        assert_ne!(result.is_error, Some(true), "{result:?}");
        result.structured_content.expect("structured")
    }

    async fn stop(self) {
        self.client.cancel().await.expect("cancel");
    }
}

fn both_modes<F, Fut>(test: F)
where
    F: Fn(Arc<TempRepo>, bool) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    for compact in [false, true] {
        run_async(|repo| test(repo, compact));
    }
}

fn assert_rejected(result: &CallToolResult, needle: &str) {
    assert_eq!(result.is_error, Some(true), "{result:?}");
    assert!(result.structured_content.is_none(), "{result:?}");
    assert!(
        format!("{result:?}").contains(needle),
        "{needle}: {result:?}"
    );
}

#[test]
fn tool_is_listed_on_full_and_compact_surfaces() {
    both_modes(|repo, compact| async move {
        let live = Live::start(repo, compact).await;
        let tools = live.client.list_tools(None).await.expect("tools").tools;
        if compact {
            assert_eq!(tools.len(), 1);
            let description = tools[0].description.as_deref().unwrap_or_default();
            assert!(description.contains(TOOL), "{description}");
            assert!(
                description.contains("head_a, head_b, worktree_a, worktree_b"),
                "{description}"
            );
            assert!(
                description.contains("review_cross_branch (experimental)"),
                "{description}"
            );
        } else {
            let tool = tools.iter().find(|t| t.name == TOOL).expect("listed");
            let description = tool.description.as_deref().unwrap_or_default();
            assert!(description.contains("Experimental"), "{description}");
            let schema = serde_json::to_value(&tool.input_schema).expect("schema");
            for field in ["base", "head_a", "head_b", "worktree_a", "worktree_b"] {
                assert!(
                    schema["properties"].get(field).is_some(),
                    "{field}: {schema}"
                );
            }
        }
        live.stop().await;
    });
}

#[test]
fn unindexed_head_is_not_ready_and_never_empty() {
    both_modes(|repo, compact| async move {
        let live = Live::start(repo, compact).await;
        live.index(&[&live.revs.base, &live.revs.head_a]);
        let data = live.structured(live.params()).await;
        assert_eq!(data["state"], "not_ready", "{data}");
        assert_eq!(data["missing"], json!([live.revs.head_b]), "{data}");
        assert_eq!(data["index"]["head_b"]["state"], "missing", "{data}");
        assert!(data.get("interactions").is_none(), "{data}");
        assert_eq!(data["stability"], "experimental", "{data}");
        let next = data["next_action"].as_str().expect("next_action");
        let stop = next.find("Stop active GitCortex sessions");
        let index = next.find("gcx index --commit");
        assert!(stop.is_some() && stop < index, "{next}");
        let rerun = next.find("rerun `gcx review cross-branch` before reconnecting");
        let retry = next.find("reconnect and retry `review_cross_branch`");
        assert!(index < rerun && index < retry, "{next}");
        assert_eq!(
            data["index"]["head_b"]["next_action"],
            "Follow the recovery steps in this review's next_action.",
            "{data}"
        );

        let mut params = live.params();
        params["schema"] = json!("gcx.evidence.v1");
        let v1 = live.structured(params).await;
        assert_eq!(v1["state"], "not_ready", "{v1}");
        assert_eq!(v1["stability"], "experimental", "{v1}");
        assert_eq!(v1["evidence"]["missing"], data["missing"], "{v1}");
        live.stop().await;
    });
}

#[test]
fn go_scenario_identifies_b_new_caller_and_excludes_control() {
    both_modes(|repo, compact| async move {
        let live = Live::start(repo, compact).await;
        let revs = &live.revs;
        live.index(&[&revs.base, &revs.head_a, &revs.head_b]);
        // Branch names resolve to the same full IDs as the commit IDs.
        let data = live
            .structured(json!({"base": revs.base, "head_a": "agent-a", "head_b": "agent-b"}))
            .await;
        assert_eq!(data["state"], "ready", "{data}");
        assert_eq!(data["stability"], "experimental", "{data}");
        assert_eq!(
            (&data["base"], &data["head_a"], &data["head_b"]),
            (&json!(revs.base), &json!(revs.head_a), &json!(revs.head_b))
        );
        let interactions = data["interactions"].as_array().expect("interactions");
        assert_eq!(interactions.len(), 1, "{data}");
        let hit = &interactions[0];
        assert_eq!(hit["label"], "identified", "{hit}");
        assert_eq!(hit["caller"]["name"], "Signup", "{hit}");
        assert_eq!(hit["declaration"]["file"], "auth/auth.go", "{hit}");
        assert!(
            interactions.iter().all(|i| i["caller"]["name"] != "Charge"
                && i["declaration"]["file"] != "billing/billing.go"),
            "{data}"
        );
        assert_eq!(data["freshness"]["state"], "unknown", "{data}");
        assert!(data["note"]
            .as_str()
            .is_some_and(|n| n.contains("not a safety verdict")));
        assert!(data.get("truncation").is_some(), "{data}");

        let v1 = live
            .structured(json!({
                "base": revs.base, "head_a": revs.head_a, "head_b": revs.head_b,
                "schema": "gcx.evidence.v1",
            }))
            .await;
        assert_eq!(v1["schema"], "gcx.evidence.v1", "{v1}");
        assert_eq!(v1["state"], "ready", "{v1}");
        assert_eq!(v1["stability"], "experimental", "{v1}");
        assert_eq!(v1["head_b_oid"], json!(revs.head_b), "{v1}");
        assert_eq!(v1["verification"], "not_run", "{v1}");
        assert_eq!(v1["evidence"]["interactions"], data["interactions"], "{v1}");

        // Freshness reads only worktrees of this repository.
        let linked = tempfile::tempdir().expect("linked worktrees");
        let path = |side: &str| linked.path().join(side).display().to_string();
        for (side, sha) in [("a", &revs.head_a), ("b", &revs.head_b)] {
            git(
                live.repo.path(),
                &["worktree", "add", "--detach", &path(side), sha],
            );
        }
        let fresh = |a: String, b: String| {
            json!({
                "base": revs.base, "head_a": revs.head_a, "head_b": revs.head_b,
                "worktree_a": a, "worktree_b": b,
            })
        };
        let current = live.structured(fresh(path("a"), path("b"))).await;
        assert_eq!(current["freshness"]["state"], "current", "{current}");
        let root = live.repo.path().display().to_string();
        let moved = live.structured(fresh(root.clone(), path("b"))).await;
        assert_eq!(moved["freshness"]["state"], "expired", "{moved}");
        let outside = tempfile::tempdir().expect("outside");
        let refused = live
            .call(json!({
                "base": revs.base, "head_a": revs.head_a, "head_b": revs.head_b,
                "worktree_a": outside.path().display().to_string(), "worktree_b": root,
            }))
            .await;
        assert_rejected(
            &refused,
            "not an absolute path to a worktree of this repository",
        );
        live.stop().await;
    });
}

#[test]
fn invalid_revisions_and_unbounded_limits_are_rejected() {
    both_modes(|repo, compact| async move {
        let live = Live::start(repo, compact).await;
        let revs = &live.revs;
        live.index(&[&revs.base, &revs.head_a, &revs.head_b]);
        let short = &revs.base[..7];
        git(live.repo.path(), &["branch", short, &revs.head_a]);
        let ambiguous = live
            .call(json!({"base": short, "head_a": revs.head_a, "head_b": revs.head_b}))
            .await;
        assert_rejected(&ambiguous, "ambiguous");
        let mut params = live.params();
        params["base"] = json!("HEAD:auth/auth.go");
        let unsupported = live.call(params).await;
        assert_rejected(&unsupported, "unsupported git revision");

        for (field, value) in [("depth", json!(6)), ("max_interactions", json!(0))] {
            let mut params = live.params();
            params[field] = value;
            assert_rejected(&live.call(params).await, field);
        }
        let mut params = live.params();
        params["schema"] = json!("gcx.evidence.v2");
        assert_rejected(&live.call(params).await, "unsupported schema");
        live.stop().await;
    });
}
