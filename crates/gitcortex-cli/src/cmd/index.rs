use anyhow::{Context, Result};
use gitcortex_core::store::GraphStore;
use gitcortex_mcp::mcp::revision::{resolve_exact_revision, RevisionError};
use gitcortex_mcp::mcp::tree_jobs::{
    apply_tree_index, missing_branch_message, resolve_local_branch,
};
use gitcortex_store::kuzu::KuzuGraphStore;

use crate::exit::CliExit;

#[derive(clap::Args)]
#[command(group(clap::ArgGroup::new("revision").required(true).args(["branch", "commit"])))]
pub struct IndexArgs {
    /// Index a local branch without checking it out.
    #[arg(long)]
    pub branch: Option<String>,
    /// Index one commit under its full SHA, as exact-revision reviews require.
    #[arg(long)]
    pub commit: Option<String>,
}
pub fn run(args: IndexArgs) -> Result<()> {
    let repo = git2::Repository::discover(".")?;
    // git2 returns a trailing slash; store identity is path-based and must
    // match the physical root used by the other CLI commands.
    let root = repo.workdir().unwrap_or(repo.path()).canonicalize()?;
    if let Some(rev) = args.commit {
        index_commit(&root, &rev)?;
    } else {
        index_branch(&root, &args.branch.context("a local branch is required")?)?;
    }
    super::auto_compact::run(&root);
    Ok(())
}

fn index_branch(root: &std::path::Path, branch: &str) -> Result<()> {
    let sha = resolve_local_branch(root, branch)?
        .with_context(|| missing_branch_message(root, branch))?;
    let mut store = KuzuGraphStore::open(root).with_context(|| {
        format!(
            "could not open the graph to index branch {branch} (a running MCP session can index it: call any tool with branch \"{branch}\"; to try missing files again, close MCP sessions first)"
        )
    })?;
    let outcome = apply_tree_index(root, &mut store, branch, &sha)?;
    let nodes = store.list_all_nodes(branch)?.len();
    let edges = store.list_all_edges(branch)?.len();
    if outcome.unchanged {
        println!(
            "{branch} already indexed at {}: {nodes} nodes, {edges} edges (unchanged)",
            outcome.sha
        );
    } else {
        println!(
            "Indexed {branch} at {}: {nodes} nodes, {edges} edges",
            outcome.sha
        );
    }
    print_missing(&store, branch)
}

fn print_missing(store: &KuzuGraphStore, key: &str) -> Result<()> {
    if let Some(missing) = gitcortex_mcp::mcp::unindexed::summary(store, key)? {
        eprintln!("{missing}");
    }
    Ok(())
}

fn index_commit(root: &std::path::Path, rev: &str) -> Result<()> {
    let sha = resolve_exact_revision(root, rev).map_err(|err| match err {
        RevisionError::Repository(_) => anyhow::Error::new(err),
        RevisionError::Invalid(_) | RevisionError::Ambiguous(_) | RevisionError::Unsupported(_) => {
            anyhow::Error::new(CliExit::InvalidInput).context(err.to_string())
        }
    })?;
    let mut store = KuzuGraphStore::open(root)
        .context("could not open the graph to index the commit; close MCP sessions and retry")?;
    let outcome = apply_tree_index(root, &mut store, &sha, &sha)?;
    let state = if outcome.unchanged {
        " (unchanged)"
    } else {
        ""
    };
    println!("Indexed commit {sha}{state}");
    print_missing(&store, &sha)
}
