use std::path::Path;

use anyhow::{Context, Result};
use gitcortex_core::store::GraphStore;
use gitcortex_mcp::mcp::{agent, readiness};
use gitcortex_store::kuzu::KuzuGraphStore;
use gitcortex_viz::{GraphReadiness, VizFormat};

use crate::{cmd::init::helpers::repo_root, exit::CliExit};

pub fn run(branch: String, port: u16, format: VizFormat, allow_stale: bool) -> Result<()> {
    let repo_root = repo_root()?;
    let store = KuzuGraphStore::open_for_viz(&repo_root).context("failed to open graph store")?;
    let GraphReadiness {
        state,
        next_action,
        only_uncommitted_edits,
        includes_uncommitted_edits,
    } = inspect(&repo_root, &store, &branch);
    if state != "ready" {
        // Static files outlive the session, so they get no exception.
        let viewable = matches!(format, VizFormat::Web)
            && (only_uncommitted_edits || includes_uncommitted_edits);
        if !allow_stale && !viewable {
            return Err(anyhow::Error::new(CliExit::NotReady).context(format!(
                "index is {state} on branch '{branch}': {next_action} (pass --allow-stale to visualise anyway)"
            )));
        }
        eprintln!(
            "warning: visualising with index state '{state}' on branch '{branch}' ({next_action})"
        );
    }
    gitcortex_viz::run(
        repo_root,
        store,
        branch,
        port,
        format,
        inspect,
        |store, branch, selector, include_inferred, view| {
            agent::select_symbol(store, branch, selector, include_inferred, view)
        },
    )
}

fn inspect(repo_root: &Path, store: &dyn GraphStore, branch: &str) -> GraphReadiness {
    let index = readiness::inspect(repo_root, store, branch);
    // `ready` also covers edits `gcx serve` indexed and verified. Queries want
    // those; a picture labelled with a commit must say it shows more than that.
    let includes_uncommitted_edits =
        index.state == "ready" && !matches!(store.working_tree_dirty(branch), Ok(false));
    let next_action = match index.state {
        _ if includes_uncommitted_edits => "The graph includes uncommitted edits, so it does not match HEAD. Commit or revert them, then run gcx init to clear this.".to_owned(),
        _ if index.only_uncommitted_edits => "Uncommitted edits are not included; the graph matches HEAD. Commit or revert them to clear this.".to_owned(),
        _ if gitcortex_mcp::mcp::unindexed::is_incomplete(&index) => index.next_action,
        // The shared text assumes working-tree edits; a failed apply leaves a clean tree.
        "unverified" => "Commit or revert source edits; if the working tree is already clean, run gcx init to repair the graph.".to_owned(),
        _ => index.next_action,
    };
    GraphReadiness {
        state: if includes_uncommitted_edits {
            "unverified"
        } else {
            index.state
        },
        next_action,
        only_uncommitted_edits: index.only_uncommitted_edits,
        includes_uncommitted_edits,
    }
}
