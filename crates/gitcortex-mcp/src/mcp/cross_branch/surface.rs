//! The one request path the `review_cross_branch` MCP tool and
//! `gcx review cross-branch` share, so both return identical JSON.
use std::path::{Path, PathBuf};

use git2::Repository;
use gitcortex_core::store::GraphStore;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{json, Value};

use super::{cross_branch_impact, ensure_unique_merge_base, Caps, CrossBranch, Request};
use crate::mcp::readiness::{inspect_commit, IndexReadiness};
use crate::mcp::revision::{resolve_exact_revision, RevisionError};

pub const SCHEMA_V1: &str = "gcx.evidence.v1";
/// Carried by every reply, raw or enveloped, ready or not.
pub const STABILITY: &str = "experimental";
pub const MAX_DEPTH: u8 = 5;
pub const MAX_INTERACTIONS: usize = 200;
/// Printed by the CLI and returned over MCP, so it must serve both callers.
const RECOVERY: &str = "Stop active GitCortex sessions first (editor MCP sessions, `gcx viz`) and wait for any busy owner, such as a hook, to exit: CLI indexing and CLI review each need exclusive ownership of the graph store. Then run `gcx index --commit <sha>` for each missing commit. From the CLI, rerun `gcx review cross-branch` before reconnecting any session; from MCP, reconnect and retry `review_cross_branch`. No evidence is inferred from an absent snapshot; this is not an empty result.";
const NESTED_RECOVERY: &str = "Follow the recovery steps in this review's next_action.";

#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ReviewCrossBranchParams {
    /// Merge base of head_a and head_b; a full 40-hex commit ID or an unambiguous ref.
    pub base: String,
    /// Head of branch A (the side whose changed declarations are joined).
    pub head_a: String,
    /// Head of branch B (the side whose new call sites are joined).
    pub head_b: String,
    /// Absolute path of a worktree of this repository checked out at head_a; enables freshness.
    pub worktree_a: Option<String>,
    /// Absolute path of a worktree of this repository checked out at head_b; enables freshness.
    pub worktree_b: Option<String>,
    /// Caller hops per comparison (default 2, max 5).
    pub depth: Option<u8>,
    /// Interactions and unverified declarations listed (default 50, 1–200); counts stay exact.
    pub max_interactions: Option<usize>,
    /// Opt-in envelope; only "gcx.evidence.v1" is supported.
    pub schema: Option<String>,
}

#[derive(Debug)]
pub enum ReviewError {
    /// Bad, ambiguous or unauthorized input; nothing was analyzed.
    InvalidInput(String),
    Failed(String),
}

impl std::fmt::Display for ReviewError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidInput(m) | Self::Failed(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for ReviewError {}

/// `state` is `ready` or `not_ready`; a missing snapshot is never reported as
/// empty evidence.
pub fn review_cross_branch(
    root: &Path,
    store: &dyn GraphStore,
    p: &ReviewCrossBranchParams,
) -> Result<Value, ReviewError> {
    let envelope = match p.schema.as_deref() {
        None => false,
        Some(SCHEMA_V1) => true,
        Some(other) => {
            return Err(ReviewError::InvalidInput(format!(
                "unsupported schema '{other}'; supported: {SCHEMA_V1}"
            )))
        }
    };
    let caps = caps(p)?;
    let worktrees = match (&p.worktree_a, &p.worktree_b) {
        (None, None) => None,
        (Some(a), Some(b)) => Some((authorized_worktree(root, a)?, authorized_worktree(root, b)?)),
        _ => {
            return Err(ReviewError::InvalidInput(
                "worktree_a and worktree_b must be given together".into(),
            ))
        }
    };
    let (base, head_a, head_b) = (
        resolve(root, &p.base)?,
        resolve(root, &p.head_a)?,
        resolve(root, &p.head_b)?,
    );
    ensure_unique_merge_base(root, &base, &head_a, &head_b)
        .map_err(|e| ReviewError::InvalidInput(e.to_string()))?;
    let req = Request {
        base: &base,
        head_a: &head_a,
        head_b: &head_b,
        worktrees: worktrees.as_ref().map(|(a, b)| (a.as_path(), b.as_path())),
        caps,
    };
    let outcome = cross_branch_impact(root, store, &req)
        .map_err(|e| ReviewError::Failed(format!("{e:#}")))?;
    let (state, body) = match outcome {
        CrossBranch::Ready(evidence) => ("ready", evidence.to_json()),
        CrossBranch::NotReady { missing } => (
            "not_ready",
            json!({
                "base": base, "head_a": head_a, "head_b": head_b,
                "missing": missing,
                "index": {
                    "base": snapshot_readiness(store, &base),
                    "head_a": snapshot_readiness(store, &head_a),
                    "head_b": snapshot_readiness(store, &head_b),
                },
                "next_action": RECOVERY,
            }),
        ),
    };
    Ok(if envelope {
        wrap_v1(state, &base, &head_a, &head_b, body)
    } else {
        let mut body = body;
        body["state"] = json!(state);
        body["stability"] = json!(STABILITY);
        body
    })
}

/// The generic readiness hint omits that indexing fails while a session owns
/// the store, so snapshots that are not ready defer to `RECOVERY`.
fn snapshot_readiness(store: &dyn GraphStore, sha: &str) -> IndexReadiness {
    let readiness = inspect_commit(store, sha, sha);
    if readiness.state == "ready" || readiness.mutation_unavailable() {
        return readiness;
    }
    IndexReadiness {
        next_action: NESTED_RECOVERY.to_owned(),
        ..readiness
    }
}

fn caps(p: &ReviewCrossBranchParams) -> Result<Caps, ReviewError> {
    let default = Caps::default();
    let depth = p.depth.unwrap_or(default.depth);
    if depth > MAX_DEPTH {
        return Err(ReviewError::InvalidInput(format!(
            "depth {depth} exceeds the maximum of {MAX_DEPTH}"
        )));
    }
    let max_interactions = p.max_interactions.unwrap_or(default.max_interactions);
    if !(1..=MAX_INTERACTIONS).contains(&max_interactions) {
        return Err(ReviewError::InvalidInput(format!(
            "max_interactions must be between 1 and {MAX_INTERACTIONS}"
        )));
    }
    Ok(Caps {
        depth,
        max_interactions,
    })
}

fn resolve(root: &Path, rev: &str) -> Result<String, ReviewError> {
    resolve_exact_revision(root, rev).map_err(|err| match err {
        RevisionError::Repository(_) => ReviewError::Failed(err.to_string()),
        RevisionError::Invalid(_) | RevisionError::Ambiguous(_) | RevisionError::Unsupported(_) => {
            ReviewError::InvalidInput(err.to_string())
        }
    })
}

/// Only worktree roots of the served repository are read: the main worktree
/// and its linked worktrees. Any other path is refused without detail.
fn authorized_worktree(root: &Path, selector: &str) -> Result<PathBuf, ReviewError> {
    let refused = || {
        ReviewError::InvalidInput(format!(
            "worktree '{selector}' is not an absolute path to a worktree of this repository"
        ))
    };
    let path = Path::new(selector);
    if !path.is_absolute() {
        return Err(refused());
    }
    let candidate = path.canonicalize().map_err(|_| refused())?;
    let roots = worktree_roots(root).map_err(|e| ReviewError::Failed(e.to_string()))?;
    if roots.contains(&candidate) {
        Ok(candidate)
    } else {
        Err(refused())
    }
}

fn worktree_roots(root: &Path) -> Result<Vec<PathBuf>, git2::Error> {
    let repo = Repository::open(root)?;
    let common = Repository::open(repo.commondir())?;
    let mut roots: Vec<PathBuf> = common
        .workdir()
        .map(Path::to_path_buf)
        .into_iter()
        .collect();
    for name in common.worktrees()?.iter().flatten() {
        roots.push(common.find_worktree(name)?.path().to_path_buf());
    }
    Ok(roots.iter().filter_map(|r| r.canonicalize().ok()).collect())
}

const LIMITATIONS: &[&str] = &[
    "only indexed call edges are joined; calls the indexer cannot resolve produce no edge",
    "indexing is partial: ignored, oversized and unsupported files contribute no definitions or calls",
    "unresolved_references does not count calls that never became edges; zero does not mean complete indexing",
    "potential matches are weak: name-only, ambiguous, moved or edit-hidden",
    "identified means an indexed candidate that still needs source verification, not a verified break: some same-file or import matches are name-only, with no arity or type check and no compiler proof",
    "accuracy on production repositories has not been established",
    "changes to Folder, File, Module and Section nodes are not tracked",
];

fn wrap_v1(state: &str, base: &str, head_a: &str, head_b: &str, body: Value) -> Value {
    let truncated = body["truncated"].as_bool().unwrap_or(false);
    json!({
        "schema": SCHEMA_V1,
        "kind": "cross_branch_review",
        "stability": STABILITY,
        "state": state,
        "base_oid": base,
        "head_a_oid": head_a,
        "head_b_oid": head_b,
        "overlay_generation": null,
        "coverage": if state == "ready" { "partial" } else { "none" },
        "limitations": LIMITATIONS,
        "truncated": truncated,
        "verification": "not_run",
        "evidence": body,
    })
}
