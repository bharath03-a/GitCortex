//! Cross-branch review evidence: joins one branch's changed declarations with
//! another branch's new call sites, both measured against a pinned merge base.
//! Neither branch's own comparison can see this interaction.
use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail, Context, Result};
use git2::{Oid, Repository, Status, StatusOptions};
use gitcortex_core::{graph::Node, schema::EdgeConfidence, store::GraphStore};
use serde_json::{json, Value};

use super::impact::{self, node_to_json, Impact};
use super::readiness::inspect_commit;
use super::revision::resolve_exact_revision;
use join::Graph;

#[cfg(test)]
mod eval;
mod join;
#[cfg(test)]
mod review_tests;
#[cfg(test)]
mod scenario_tests;
pub mod surface;
#[cfg(test)]
mod tool_tests;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Caps {
    /// Caller hops each exact comparison walks.
    pub depth: u8,
    /// Interactions and unverified declarations returned; counts stay exact.
    pub max_interactions: usize,
}

impl Default for Caps {
    fn default() -> Self {
        Self {
            depth: 2,
            max_interactions: 50,
        }
    }
}

pub struct Request<'a> {
    pub base: &'a str,
    pub head_a: &'a str,
    pub head_b: &'a str,
    /// Checkouts of A and B; without them freshness is reported as unknown.
    pub worktrees: Option<(&'a Path, &'a Path)>,
    pub caps: Caps,
}

pub enum CrossBranch {
    Ready(Box<Evidence>),
    /// Snapshots not indexed at exactly the requested commit. No result is
    /// ever inferred from an absent snapshot.
    NotReady {
        missing: Vec<String>,
    },
}

pub struct Evidence {
    pub base: String,
    pub head_a: String,
    pub head_b: String,
    pub worktrees: Option<(PathBuf, PathBuf)>,
    pub caps: Caps,
    /// Exact comparison base → head_a.
    pub a: Impact,
    /// Exact comparison base → head_b.
    pub b: Impact,
    /// At most `caps.max_interactions`; `interaction_count` is exact.
    pub interactions: Vec<Interaction>,
    pub interaction_count: usize,
    /// Declarations whose captured text cannot show whether A changed them.
    pub unverified: Vec<Node>,
    pub unverified_count: usize,
    /// New call edges on B whose endpoints are missing from B's graph.
    pub unresolved_references: usize,
    /// Existing callers whose empty or capture-limited text hides B's edits.
    pub unverified_callers: usize,
}

/// A call on B that targets a declaration A changed. Graph evidence only: it
/// never proves or rules out a build break.
#[derive(Debug, Clone)]
pub struct Interaction {
    /// A's version of the declaration, or the base version if A removed it.
    pub declaration: Node,
    pub caller: Node,
    pub line: Option<u32>,
    pub language: &'static str,
    pub confidence: EdgeConfidence,
    pub label: Label,
    pub change: Change,
    pub reason: Reason,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Label {
    /// Indexed candidate: the graph links B's call to the declaration A
    /// changed by unique qualified identity, path and language. Some same-file
    /// or import links are name-only and no arity or type check is made, so it
    /// still needs source verification and is not a verified break.
    Identified,
    /// Name-only, ambiguous, moved or edit-hidden evidence; left unresolved.
    Potential,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Change {
    Removed,
    Moved,
    Signature,
    Body,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reason {
    /// The (caller, callee) pair is new on B.
    NewCall,
    /// The pair exists in the base but B edited the caller's text, which can
    /// hide an added call or changed arguments behind the one edge per pair.
    ExistingCallerModified,
    /// Potential evidence: B moved an unchanged callee declaration to another
    /// file in the same directory; matched via its unique base identity.
    TargetMovedOnB,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    A,
    B,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Freshness {
    Unknown,
    Current,
    Expired {
        side: Side,
        expected: String,
        actual: Option<String>,
    },
    /// Tracked files differ from HEAD in the index or worktree, or the
    /// status could not be read. Untracked files are ignored: the evidence is
    /// the graph of each commit, which untracked files are not part of.
    Dirty {
        side: Side,
    },
}

pub fn cross_branch_impact(
    root: &Path,
    store: &dyn GraphStore,
    req: &Request,
) -> Result<CrossBranch> {
    let resolve = |rev: &str| resolve_exact_revision(root, rev).map_err(|e| anyhow!("{e}"));
    let (base, head_a, head_b) = (
        resolve(req.base)?,
        resolve(req.head_a)?,
        resolve(req.head_b)?,
    );
    ensure_unique_merge_base(root, &base, &head_a, &head_b)?;

    let mut missing: Vec<String> = Vec::new();
    for sha in [&base, &head_a, &head_b] {
        if inspect_commit(store, sha, sha).state != "ready" && !missing.contains(sha) {
            missing.push(sha.clone());
        }
    }
    if !missing.is_empty() {
        return Ok(CrossBranch::NotReady { missing });
    }

    let depth = req.caps.depth;
    let a = impact::analyze(store, &base, &head_a, depth).context("base → head_a")?;
    let b = impact::analyze(store, &base, &head_b, depth).context("base → head_b")?;
    let nodes = |key: &str| store.list_all_nodes(key).context("list nodes");
    let edges = |key: &str| store.list_all_edges(key).context("list edges");
    let (base_nodes, a_nodes, b_nodes) = (nodes(&base)?, nodes(&head_a)?, nodes(&head_b)?);
    let (base_edges, b_edges) = (edges(&base)?, edges(&head_b)?);

    let changes = join::changed_declarations(&base_nodes, &a_nodes);
    let joined = join::join(
        &changes.changed,
        Graph {
            nodes: &base_nodes,
            edges: &base_edges,
        },
        Graph {
            nodes: &b_nodes,
            edges: &b_edges,
        },
    );
    let cap = req.caps.max_interactions;
    let (interaction_count, unverified_count) =
        (joined.interactions.len(), changes.unverified.len());
    Ok(CrossBranch::Ready(Box::new(Evidence {
        base,
        head_a,
        head_b,
        worktrees: req
            .worktrees
            .map(|(a, b)| (a.to_path_buf(), b.to_path_buf())),
        caps: req.caps,
        a,
        b,
        interactions: joined.interactions.into_iter().take(cap).collect(),
        interaction_count,
        unverified: changes.unverified.into_iter().take(cap).collect(),
        unverified_count,
        unresolved_references: joined.unresolved_references,
        unverified_callers: joined.unverified_callers,
    })))
}

/// Criss-cross histories have several merge bases; no single base makes both
/// comparisons meaningful, so the pair is refused rather than guessed.
fn ensure_unique_merge_base(root: &Path, base: &str, head_a: &str, head_b: &str) -> Result<()> {
    let repo = Repository::open(root).context("open repository")?;
    let bases: Vec<String> = repo
        .merge_bases(Oid::from_str(head_a)?, Oid::from_str(head_b)?)
        .with_context(|| format!("{head_a} and {head_b} share no merge base"))?
        .iter()
        .map(Oid::to_string)
        .collect();
    match bases.as_slice() {
        [only] if only == base => Ok(()),
        [only] => bail!(
            "base {base} is not the merge base of {head_a} and {head_b} (merge base is {only})"
        ),
        [] => bail!("{head_a} and {head_b} share no merge base"),
        several => bail!(
            "{head_a} and {head_b} have several merge bases ({}); compare revisions with a single merge base",
            several.join(", ")
        ),
    }
}

fn tracked_clean(worktree: &Path) -> bool {
    let Ok(repo) = Repository::open(worktree) else {
        return false;
    };
    let mut options = StatusOptions::new();
    options
        .include_untracked(false)
        .include_ignored(false)
        .exclude_submodules(true);
    repo.statuses(Some(&mut options))
        .is_ok_and(|statuses| statuses.iter().all(|e| e.status() == Status::CURRENT))
}

fn side_name(side: Side) -> &'static str {
    match side {
        Side::A => "a",
        Side::B => "b",
    }
}

impl Freshness {
    fn to_json(&self) -> Value {
        match self {
            Self::Unknown => json!({"state": "unknown"}),
            Self::Current => json!({"state": "current"}),
            Self::Expired {
                side,
                expected,
                actual,
            } => json!({
                "state": "expired", "side": side_name(*side),
                "expected": expected, "actual": actual,
            }),
            Self::Dirty { side } => json!({"state": "dirty", "side": side_name(*side)}),
        }
    }
}

impl Evidence {
    /// Evidence describes exact clean revisions. It expires as soon as either
    /// worktree's HEAD moves and is dirty while tracked files differ from it.
    pub fn freshness(&self) -> Freshness {
        let Some((worktree_a, worktree_b)) = &self.worktrees else {
            return Freshness::Unknown;
        };
        let sides = [
            (Side::A, worktree_a, &self.head_a),
            (Side::B, worktree_b, &self.head_b),
        ];
        for (side, worktree, expected) in sides {
            let actual = resolve_exact_revision(worktree, "HEAD").ok();
            if actual.as_ref() != Some(expected) {
                return Freshness::Expired {
                    side,
                    expected: expected.clone(),
                    actual,
                };
            }
        }
        for (side, worktree, _) in sides {
            if !tracked_clean(worktree) {
                return Freshness::Dirty { side };
            }
        }
        Freshness::Current
    }

    fn depth_limited(&self, impact: &Impact) -> bool {
        let depth = self.caps.depth;
        impact.affected.iter().any(|c| c.hop >= depth) || (depth == 0 && !impact.changed.is_empty())
    }

    pub fn to_json(&self) -> Value {
        let truncation = json!({
            "interactions": self.interaction_count > self.interactions.len(),
            "unverified": self.unverified_count > self.unverified.len(),
            "depth_a": self.depth_limited(&self.a),
            "depth_b": self.depth_limited(&self.b),
            "unverified_callers": self.unverified_callers > 0,
        });
        let truncated = truncation
            .as_object()
            .is_some_and(|t| t.values().any(|v| v == true));
        let interactions: Vec<Value> = self.interactions.iter().map(interaction_json).collect();
        json!({
            "base": self.base,
            "head_a": self.head_a,
            "head_b": self.head_b,
            "freshness": self.freshness().to_json(),
            "caps": {"depth": self.caps.depth, "max_interactions": self.caps.max_interactions},
            "truncated": truncated,
            "truncation": truncation,
            "interaction_count": self.interaction_count,
            "unresolved_references": self.unresolved_references,
            "unverified_callers": self.unverified_callers,
            "unverified_count": self.unverified_count,
            "unverified": self.unverified.iter().map(node_to_json).collect::<Vec<_>>(),
            "changed_a_count": self.a.changed.len(),
            "changed_b_count": self.b.changed.len(),
            "interactions": interactions,
            "label_meaning": {
                "identified": "Indexed candidate that still needs source verification: the graph links B's call to the declaration A changed (unique qualified identity, path and language), but some same-file or import links are name-only. No arity or type check is made: not a verified break.",
                "potential": "Name-only, ambiguous, moved or edit-hidden evidence; unresolved until a person or a build checks it.",
            },
            "note": "Experimental graph evidence for these exact revisions only. Every interaction, including identified ones, is a candidate to verify in source. Calls the indexer cannot resolve produce no edge, and ignored, oversized and unsupported files are not indexed, so an empty list is not a safety verdict and zero unresolved_references does not mean complete indexing. Nothing is compiled and production accuracy is not established; build the combined checkout. Changes to Folder, File, Module and Section nodes are not tracked.",
        })
    }
}

fn interaction_json(i: &Interaction) -> Value {
    json!({
        "label": match i.label {
            Label::Identified => "identified",
            Label::Potential => "potential",
        },
        "change": match i.change {
            Change::Removed => "removed",
            Change::Moved => "moved",
            Change::Signature => "signature",
            Change::Body => "body",
        },
        "reason": match i.reason {
            Reason::NewCall => "new_call",
            Reason::ExistingCallerModified => "existing_caller_modified",
            Reason::TargetMovedOnB => "target_moved_on_b",
        },
        "confidence": i.confidence.to_string(),
        "language": i.language,
        "line": i.line,
        "declaration": node_to_json(&i.declaration),
        "caller": node_to_json(&i.caller),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn impact() -> Impact {
        Impact {
            changed: Vec::new(),
            affected: Vec::new(),
            risk: "NONE",
        }
    }

    #[test]
    fn unverified_callers_mark_the_report_truncated_and_untracked_kinds_are_named() {
        let evidence = Evidence {
            base: "o".into(),
            head_a: "a".into(),
            head_b: "b".into(),
            worktrees: None,
            caps: Caps::default(),
            a: impact(),
            b: impact(),
            interactions: Vec::new(),
            interaction_count: 0,
            unverified: Vec::new(),
            unverified_count: 0,
            unresolved_references: 0,
            unverified_callers: 2,
        };
        let json = evidence.to_json();
        assert_eq!(json["unverified_callers"], 2);
        assert_eq!(json["truncation"]["unverified_callers"], true);
        assert_eq!(json["truncated"], true);
        let note = json["note"].as_str().unwrap_or_default();
        for kind in ["Folder", "File", "Module", "Section"] {
            assert!(note.contains(kind), "{note}");
        }
    }
}
