//! Per-session memo that drops the repeated readiness block from ready responses.

use std::sync::Mutex;

use serde_json::{json, Value};

/// Remembers the last full `index` block sent on a ready response in one MCP session.
#[derive(Default)]
pub(crate) struct ReadyIndexMemo {
    last: Mutex<Option<Value>>,
}

impl ReadyIndexMemo {
    /// Returns the `index` value to send. A ready block identical to the last
    /// one sent becomes `{"state":"ready","unchanged":true}` (plus `branch` and
    /// `working_tree_verified`, which clients gate on);
    /// anything ineligible is sent in full and resets the memo, so the next
    /// ready response carries the full block again.
    pub(crate) fn apply(&self, index: Value, eligible: bool) -> Value {
        let mut last = self
            .last
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !eligible {
            *last = None;
            return index;
        }
        if last.as_ref() == Some(&index) {
            return compact(&index);
        }
        *last = Some(index.clone());
        index
    }

    /// Forgets the last block, so the next ready response is sent in full.
    pub(crate) fn reset(&self) {
        *self
            .last
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }
}

fn compact(index: &Value) -> Value {
    let mut out = json!({"state": "ready", "unchanged": true});
    for key in ["branch", "working_tree_verified"] {
        if let Some(value) = index.get(key) {
            out[key] = value.clone();
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ready(branch: &str, rev: &str) -> Value {
        json!({
            "state": "ready",
            "branch": branch,
            "checkout_branch": branch,
            "checkout_revision": rev,
            "target_revision": rev,
            "indexed_revision": rev,
            "working_tree_verified": true,
            "next_action": "Graph matches the checkout.",
        })
    }

    #[test]
    fn first_ready_block_is_sent_in_full() {
        let memo = ReadyIndexMemo::default();
        assert_eq!(memo.apply(ready("main", "a"), true), ready("main", "a"));
    }

    #[test]
    fn repeated_ready_block_is_compacted_with_branch_and_verification() {
        let memo = ReadyIndexMemo::default();
        memo.apply(ready("main", "a"), true);
        assert_eq!(
            memo.apply(ready("main", "a"), true),
            json!({"state": "ready", "unchanged": true, "branch": "main", "working_tree_verified": true})
        );
    }

    #[test]
    fn compact_block_keeps_unverified_flag() {
        let memo = ReadyIndexMemo::default();
        let mut block = ready("dev", "a");
        block["working_tree_verified"] = json!(false);
        memo.apply(block.clone(), true);
        assert_eq!(
            memo.apply(block, true)["working_tree_verified"],
            json!(false)
        );
    }

    #[test]
    fn changed_revision_or_branch_resends_full_block() {
        let memo = ReadyIndexMemo::default();
        memo.apply(ready("main", "a"), true);
        assert_eq!(memo.apply(ready("main", "b"), true), ready("main", "b"));
        assert_eq!(memo.apply(ready("dev", "b"), true), ready("dev", "b"));
    }

    #[test]
    fn ineligible_response_is_full_and_resets_memo() {
        let memo = ReadyIndexMemo::default();
        memo.apply(ready("main", "a"), true);
        assert_eq!(memo.apply(ready("main", "a"), false), ready("main", "a"));
        assert_eq!(memo.apply(ready("main", "a"), true), ready("main", "a"));
    }

    #[test]
    fn session_sends_full_ready_block_once_and_always_for_diagnostics() {
        use crate::mcp::test_support::{commit_file, run_async};
        use crate::mcp::tools::GitCortexServer;
        use rmcp::ServiceExt;

        run_async(|repo| async move {
            let head = commit_file(repo.path(), "src/lib.rs", "pub fn present() {}\n", "init");
            let server = GitCortexServer::new_with_mode(repo.path(), true).expect("server");
            {
                let ctx = server.store_context();
                let mut store = ctx.store.lock().expect("store");
                crate::mcp::tree_jobs::apply_tree_index(repo.path(), &mut *store, "main", &head)
                    .expect("index main");
            }
            let connect = |handler: GitCortexServer| async move {
                let (server_io, client_io) = tokio::io::duplex(256 * 1024);
                tokio::spawn(async move {
                    let running = handler.serve(server_io).await.expect("serve");
                    running.waiting().await.ok();
                });
                ().serve(client_io).await.expect("client")
            };
            let call = |client: &rmcp::service::RunningService<rmcp::RoleClient, ()>,
                        action: &'static str| {
                let request = rmcp::model::CallToolRequestParams::new("gcx").with_arguments(
                    json!({"action": action, "params": {"name": "present"}})
                        .as_object()
                        .cloned()
                        .unwrap_or_default(),
                );
                let peer = client.peer().clone();
                async move {
                    peer.call_tool(request)
                        .await
                        .expect("call")
                        .structured_content
                        .expect("structured")["index"]
                        .clone()
                }
            };

            let client = connect(server.clone_with_mode(true)).await;
            let first = call(&client, "lookup_symbol").await;
            assert_eq!(first["state"], "ready", "{first}");
            assert_eq!(first["checkout_revision"], head.as_str(), "{first}");
            let second = call(&client, "lookup_symbol").await;
            assert_eq!(
                second,
                json!({
                    "state": "ready",
                    "unchanged": true,
                    "branch": "main",
                    "working_tree_verified": first["working_tree_verified"],
                })
            );
            assert_eq!(second["working_tree_verified"], true, "{first}");
            let stats = call(&client, "graph_stats").await;
            assert_eq!(stats["checkout_revision"], head.as_str(), "{stats}");

            let other_session = connect(server.clone_with_mode(true)).await;
            let fresh = call(&other_session, "lookup_symbol").await;
            assert_eq!(fresh["checkout_revision"], head.as_str(), "{fresh}");
        });
    }

    #[test]
    fn reset_forces_next_ready_block_in_full() {
        let memo = ReadyIndexMemo::default();
        memo.apply(ready("main", "a"), true);
        memo.reset();
        assert_eq!(memo.apply(ready("main", "a"), true), ready("main", "a"));
    }

    #[test]
    fn multi_scope_block_compacts_without_branch() {
        let memo = ReadyIndexMemo::default();
        let scopes = json!({"scopes": [ready("main", "a"), ready("dev", "b")]});
        memo.apply(scopes.clone(), true);
        assert_eq!(
            memo.apply(scopes, true),
            json!({"state": "ready", "unchanged": true})
        );
    }
}
