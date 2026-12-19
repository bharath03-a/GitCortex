use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use gitcortex_mcp::mcp::cross_branch::surface::{
    review_cross_branch, ReviewCrossBranchParams, ReviewError, STABILITY,
};
use gitcortex_store::kuzu::KuzuGraphStore;
use serde_json::Value;

use crate::exit::CliExit;

#[derive(clap::ValueEnum, Clone, Copy, Debug)]
pub enum ReviewFormat {
    Text,
    Json,
}

#[derive(clap::Subcommand)]
pub enum ReviewCmd {
    /// Experimental: join branch A's changed declarations with branch B's new
    /// call sites, both measured against their pinned merge base.
    ///
    /// Covers indexed call edges only: unresolved calls and ignored, oversized
    /// or unsupported files are missing, and some matches are name-only. Even
    /// `identified` is an indexed candidate that needs source verification.
    /// Nothing is compiled, and accuracy on production repositories is not
    /// established. An empty result is not a safety verdict.
    CrossBranch(CrossBranchArgs),
}

#[derive(clap::Args)]
pub struct CrossBranchArgs {
    /// Merge base of the two heads (full commit ID or unambiguous ref).
    #[arg(long)]
    pub base: String,
    /// Head of branch A, whose changed declarations are joined.
    #[arg(long)]
    pub head_a: String,
    /// Head of branch B, whose new call sites are joined.
    #[arg(long)]
    pub head_b: String,
    /// Worktree of this repository checked out at head A (enables freshness).
    #[arg(long, requires = "worktree_b")]
    pub worktree_a: Option<PathBuf>,
    /// Worktree of this repository checked out at head B (enables freshness).
    #[arg(long, requires = "worktree_a")]
    pub worktree_b: Option<PathBuf>,
    /// Caller hops per comparison (max 5).
    #[arg(long)]
    pub depth: Option<u8>,
    /// Interactions listed (1-200); counts stay exact.
    #[arg(long)]
    pub max_interactions: Option<usize>,
    /// Opt-in envelope; only gcx.evidence.v1 is supported.
    #[arg(long)]
    pub schema: Option<String>,
    #[arg(long, default_value = "text", value_enum)]
    pub format: ReviewFormat,
}

pub fn run(cmd: ReviewCmd) -> Result<()> {
    match cmd {
        ReviewCmd::CrossBranch(args) => cross_branch(args),
    }
}

fn cross_branch(args: CrossBranchArgs) -> Result<()> {
    let repo = git2::Repository::discover(".")?;
    let root = repo.workdir().unwrap_or(repo.path()).canonicalize()?;
    let params = ReviewCrossBranchParams {
        base: args.base,
        head_a: args.head_a,
        head_b: args.head_b,
        worktree_a: args.worktree_a.as_deref().map(absolute).transpose()?,
        worktree_b: args.worktree_b.as_deref().map(absolute).transpose()?,
        depth: args.depth,
        max_interactions: args.max_interactions,
        schema: args.schema,
    };
    let store = KuzuGraphStore::open(&root).context("failed to open graph store")?;
    let payload = review_cross_branch(&root, &store, &params).map_err(|err| match err {
        ReviewError::InvalidInput(m) => anyhow::Error::new(CliExit::InvalidInput).context(m),
        ReviewError::Failed(m) => anyhow::anyhow!(m),
    })?;
    match args.format {
        ReviewFormat::Json => println!("{}", serde_json::to_string_pretty(&payload)?),
        ReviewFormat::Text => print_text(&payload),
    }
    if payload["state"] != "ready" {
        return Err(anyhow::Error::new(CliExit::NotReady).context(format!(
            "snapshots not indexed: {}",
            evidence(&payload)["missing"]
        )));
    }
    Ok(())
}

fn absolute(path: &Path) -> Result<String> {
    Ok(std::path::absolute(path)?.display().to_string())
}

/// The evidence body, inside the v1 envelope or at the top level.
fn evidence(payload: &Value) -> &Value {
    payload.get("evidence").unwrap_or(payload)
}

fn print_text(payload: &Value) {
    let e = evidence(payload);
    let s = |v: &Value| v.as_str().unwrap_or_default().to_owned();
    println!("Cross-branch review ({STABILITY})");
    println!(
        "  base {}  head_a {}  head_b {}",
        s(&e["base"]),
        s(&e["head_a"]),
        s(&e["head_b"])
    );
    if payload["state"] != "ready" {
        println!("  state: not_ready; missing snapshots: {}", e["missing"]);
        println!("  {}", s(&e["next_action"]));
        return;
    }
    println!(
        "  freshness: {}  interactions: {}  truncated: {}  stored edges with a missing endpoint: {} (not an index-completeness measure)  unverified callers: {}",
        s(&e["freshness"]["state"]),
        e["interaction_count"],
        e["truncated"],
        e["unresolved_references"],
        e["unverified_callers"],
    );
    for i in e["interactions"].as_array().into_iter().flatten() {
        println!(
            "  [{}] {} {}:{} calls {} {} ({}, {})",
            s(&i["label"]),
            s(&i["caller"]["name"]),
            s(&i["caller"]["file"]),
            i["line"],
            s(&i["declaration"]["name"]),
            s(&i["declaration"]["file"]),
            s(&i["change"]),
            s(&i["reason"]),
        );
    }
    println!("  {}", s(&e["note"]));
}
