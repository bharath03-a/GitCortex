use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use gitcortex_core::store::GraphStore;
use gitcortex_indexer::{IncrementalIndexer, INDEX_DERIVATION_VERSION};
use gitcortex_mcp::mcp::{
    branch_gc::{prune_stale_branches, GitKeepState},
    unindexed,
};
use gitcortex_store::{branch as store_branch, kuzu::KuzuGraphStore, meta};

use crate::cmd::{auto_cleanup, auto_compact, export, init::helpers::repo_root, serve_lock};

const DAEMON_ANSWER_TIMEOUT: Duration = Duration::from_secs(3);

/// Git inventory for a due branch GC. Taken before the store is opened so a
/// stalled Git never holds the repository lock.
fn due_branch_gc_inventory(repo_root: &std::path::Path) -> Option<GitKeepState> {
    if !meta::branch_gc_due_now(&store_branch::storage_repo_id(repo_root)) {
        return None;
    }
    GitKeepState::load(repo_root)
        .inspect_err(|err| tracing::debug!("automatic daily branch GC skipped: {err:#}"))
        .ok()
}

fn maybe_run_daily_branch_gc(
    repo_root: &std::path::Path,
    store: &mut KuzuGraphStore,
    inventory: Option<&GitKeepState>,
) {
    let gc_t0 = Instant::now();
    let repo_id = store.repo_id().to_owned();
    if !meta::branch_gc_due_now(&repo_id) {
        if std::env::var_os("GCX_TIMING").is_some() {
            eprintln!(
                "[gcx-timing] hook branch_gc skipped (not due, {}ms)",
                gc_t0.elapsed().as_millis()
            );
        }
        return;
    }

    let Some(inventory) = inventory else {
        return;
    };
    match prune_stale_branches(repo_root, store, inventory) {
        Ok(report) => {
            if let Err(err) = meta::mark_branch_gc_now(&repo_id) {
                tracing::debug!("failed to record last_branch_gc: {err}");
            }
            if std::env::var_os("GCX_TIMING").is_some() {
                eprintln!(
                    "[gcx-timing] hook branch_gc ran: dropped={} kept={} ({}ms)",
                    report.dropped.len(),
                    report.kept,
                    gc_t0.elapsed().as_millis()
                );
            }
            if !report.dropped.is_empty() {
                tracing::info!(
                    dropped = report.dropped.len(),
                    kept = report.kept,
                    "automatic daily branch GC completed"
                );
            }
        }
        Err(err) => {
            tracing::debug!("automatic daily branch GC skipped: {err:#}");
        }
    }
}

pub fn run(branch_switch: bool) -> Result<()> {
    let repo_root = repo_root()?;
    let result = synchronize(&repo_root, branch_switch);
    auto_cleanup::start_if_due();
    result
}

fn synchronize(repo_root: &std::path::Path, branch_switch: bool) -> Result<()> {
    // The long-lived MCP server owns the embedded Kuzu connection. Its watcher
    // synchronizes commits and branch changes, so a hook must not contend for
    // the same process-exclusive database lock.
    if serve_lock::is_active(repo_root)? {
        // Any other owner will not index this commit.
        anyhow::ensure!(
            daemon_answers(repo_root)?,
            "the graph store is in use ({}); the next hook indexes this commit",
            store_branch::repository_lock_owner(repo_root)
        );
        tracing::debug!(
            branch_switch,
            "active MCP server will synchronize Git state"
        );
        return Ok(());
    }

    index_head(repo_root, branch_switch)?;
    auto_compact::run(repo_root);
    Ok(())
}

fn daemon_answers(repo_root: &std::path::Path) -> Result<bool> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("failed to build tokio runtime")?;
    let answers = gitcortex_mcp::mcp::server::daemon_answers(repo_root, DAEMON_ANSWER_TIMEOUT);
    Ok(runtime.block_on(answers))
}

fn index_head(repo_root: &std::path::Path, branch_switch: bool) -> Result<()> {
    let t0 = Instant::now();
    let branch = current_branch(repo_root)?;
    let gc_inventory = branch_switch
        .then(|| due_branch_gc_inventory(repo_root))
        .flatten();
    let mut store = KuzuGraphStore::open(repo_root).context("failed to open graph store")?;
    let interrupted = store.claim_repair(&branch)?;
    if interrupted {
        eprintln!(
            "gcx  [{branch}]  the last index run was interrupted, rebuilding the whole graph"
        );
    }

    if branch_switch {
        maybe_run_daily_branch_gc(repo_root, &mut store, gc_inventory.as_ref());
    }

    let last_sha = store.last_indexed_sha(&branch)?;
    let dirty_overlay = store.working_tree_dirty(&branch)?;
    let rules_before = gitcortex_mcp::mcp::ignore_rules::rules_hash(repo_root)
        .inspect_err(|error| {
            eprintln!(
                "gcx  cannot read the ignore rules, so every commit re-indexes all files: {error}"
            );
        })
        .ok();
    let rules_mismatch = rules_before.as_ref().is_none_or(|rules| {
        !gitcortex_mcp::mcp::ignore_rules::indexed_rules_match(repo_root, &branch, rules)
            .unwrap_or(false)
    });
    let retries = unindexed::retries(&store, &branch).ok();
    let list_damaged = retries.is_none();
    let indexer = IncrementalIndexer::new(repo_root)
        .context("failed to create indexer")?
        .with_retries(retries.unwrap_or_default());
    // The overlay may have replaced files outside the commit diff.
    let from_scratch =
        interrupted || dirty_overlay || rules_mismatch || last_sha.is_none() || list_damaged;

    let (mut diff, head_sha) = indexer
        .run_committed(if from_scratch {
            None
        } else {
            last_sha.as_deref()
        })
        .context("incremental index failed")?;
    if from_scratch && !interrupted {
        diff.removed_files.extend(
            store
                .list_all_nodes(&branch)?
                .into_iter()
                .filter(|node| node.kind != gitcortex_core::schema::NodeKind::Folder)
                .map(|node| node.file),
        );
    }

    gitcortex_mcp::mcp::readiness::remove_overlay_checkpoint(repo_root, &branch)?;
    store.bump_mutation_epoch(&branch)?;
    if interrupted {
        store.set_working_tree_dirty(&branch, true)?;
        store
            .rebuild_interrupted_graph(&branch, &diff)
            .context("rebuild interrupted index")?;
    } else if !diff.is_empty() {
        store.set_working_tree_dirty(&branch, true)?;
        store
            .apply_diff(&branch, &diff)
            .context("failed to apply diff")?;
    }
    if from_scratch {
        store.set_index_derivation_version(&branch, INDEX_DERIVATION_VERSION)?;
    }
    let rules_settled = gitcortex_mcp::mcp::ignore_rules::record_run_rules(
        repo_root,
        &branch,
        rules_before.as_ref(),
    )?;
    unindexed::record(&mut store, &branch, &diff, from_scratch)?;
    store
        .set_last_indexed_sha(&branch, &head_sha)
        .context("failed to persist sha")?;
    if !rules_settled || dirty_overlay || interrupted || !diff.is_empty() {
        store.set_working_tree_dirty(&branch, !rules_settled)?;
    }

    let elapsed = t0.elapsed().as_millis();
    if diff.is_empty() {
        eprintln!("gcx  [{branch}]  (no changes)  ({elapsed}ms)");
        if let Some(missing) = unindexed::summary(&store, &branch)? {
            eprintln!("gcx  {missing}");
        }
        tracing::debug!(elapsed_ms = elapsed, "no changes");
        return Ok(());
    }
    let added_n = diff.added_nodes.len();
    let added_e = diff.added_edges.len();
    let removed = diff.removed_files.len();

    // Brief summary visible to the user after every commit.
    eprintln!(
        "gcx  [{branch}]  +{added_n} nodes  +{added_e} edges  -{removed} files  ({elapsed}ms)"
    );

    if let Some(missing) = unindexed::summary(&store, &branch)? {
        eprintln!("gcx  {missing}");
    }

    tracing::info!(
        branch,
        added_nodes = added_n,
        added_edges = added_e,
        removed_files = removed,
        elapsed_ms = elapsed,
        "indexed"
    );
    if elapsed > 500 {
        tracing::warn!(elapsed_ms = elapsed, "hook exceeded 500ms budget");
    }

    // Regenerate context.md if it was previously exported (opt-in).
    export::refresh_if_exists(repo_root, &store, &branch);

    Ok(())
}

fn current_branch(repo_root: &std::path::Path) -> Result<String> {
    let output = std::process::Command::new("git")
        .args(["symbolic-ref", "--short", "HEAD"])
        .current_dir(repo_root)
        .output()
        .context("git symbolic-ref failed")?;
    if output.status.success() {
        Ok(String::from_utf8(output.stdout)?.trim().to_owned())
    } else {
        let sha = std::process::Command::new("git")
            .args(["rev-parse", "--short", "HEAD"])
            .current_dir(repo_root)
            .output()?;
        Ok(String::from_utf8(sha.stdout)?.trim().to_owned())
    }
}
