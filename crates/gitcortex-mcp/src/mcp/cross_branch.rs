//! Cross-branch review evidence: joins one branch's changed declarations with
//! another branch's new call sites, both measured against a pinned merge base.
//! Neither branch's own comparison can see this interaction.
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::{Path, PathBuf},
};

use anyhow::{anyhow, bail, Context, Result};
use git2::{Oid, Repository};
use gitcortex_core::{
    graph::{Edge, Node, NodeId},
    schema::{EdgeConfidence, EdgeKind, NodeKind},
    store::GraphStore,
};
use serde_json::{json, Value};

use super::impact::{self, node_to_json, Impact};
use super::readiness::inspect_commit;
use super::revision::resolve_exact_revision;
use super::wiki::file_lang;

pub enum CrossBranch {
    Ready(Box<Evidence>),
    /// Snapshots that are not indexed at exactly the requested commit. No
    /// result is ever inferred from an absent snapshot.
    NotReady {
        missing: Vec<String>,
    },
}

pub struct Evidence {
    pub base: String,
    pub head_a: String,
    pub head_b: String,
    /// Exact comparison base → head_a.
    pub a: Impact,
    /// Exact comparison base → head_b.
    pub b: Impact,
    pub interactions: Vec<Interaction>,
}

/// A call site new on B that targets a declaration whose signature A changed
/// or removed. Graph evidence only: it never proves or rules out a build break.
#[derive(Debug)]
pub struct Interaction {
    /// A's version of the declaration, or the base version if A removed it.
    pub declaration: Node,
    pub caller: Node,
    pub line: Option<u32>,
    pub language: &'static str,
    pub confidence: EdgeConfidence,
    pub label: Label,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Label {
    /// Qualified identity, path and language all agree on one declaration.
    Identified,
    /// Name-only or ambiguous evidence; left unresolved for a human or build.
    Potential,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    A,
    B,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Freshness {
    Current,
    Expired {
        side: Side,
        expected: String,
        actual: Option<String>,
    },
}

pub fn cross_branch_impact(
    root: &Path,
    store: &dyn GraphStore,
    base: &str,
    head_a: &str,
    head_b: &str,
    depth: u8,
) -> Result<CrossBranch> {
    let resolve = |rev: &str| resolve_exact_revision(root, rev).map_err(|e| anyhow!("{e}"));
    let (base, head_a, head_b) = (resolve(base)?, resolve(head_a)?, resolve(head_b)?);
    ensure_merge_base(root, &base, &head_a, &head_b)?;

    let mut missing: Vec<String> = Vec::new();
    for sha in [&base, &head_a, &head_b] {
        if inspect_commit(store, sha, sha).state != "ready" && !missing.contains(sha) {
            missing.push(sha.clone());
        }
    }
    if !missing.is_empty() {
        return Ok(CrossBranch::NotReady { missing });
    }

    let a = impact::analyze(store, &base, &head_a, depth).context("base → head_a")?;
    let b = impact::analyze(store, &base, &head_b, depth).context("base → head_b")?;
    let declarations = changed_declarations(
        &store.list_all_nodes(&base).context("list base nodes")?,
        &store.list_all_nodes(&head_a).context("list head_a nodes")?,
    );
    let b_calls = store
        .branch_diff(&base, &head_b)
        .context("base → head_b diff")?
        .added_edges;
    let b_nodes = store.list_all_nodes(&head_b).context("list head_b nodes")?;
    let b_edges = store.list_all_edges(&head_b).context("list head_b edges")?;
    let interactions = join(&declarations, &b_nodes, &b_edges, &b_calls);

    Ok(CrossBranch::Ready(Box::new(Evidence {
        base,
        head_a,
        head_b,
        a,
        b,
        interactions,
    })))
}

fn ensure_merge_base(root: &Path, base: &str, head_a: &str, head_b: &str) -> Result<()> {
    let repo = Repository::open(root).context("open repository")?;
    let merge_base = repo
        .merge_base(Oid::from_str(head_a)?, Oid::from_str(head_b)?)
        .context("heads share no merge base")?
        .to_string();
    if merge_base != base {
        bail!("base {base} is not the merge base of {head_a} and {head_b} (merge base is {merge_base})");
    }
    Ok(())
}

type Identity = (String, PathBuf, NodeKind);

fn identity(node: &Node) -> Identity {
    (
        node.qualified_name.clone(),
        node.file.clone(),
        node.kind.clone(),
    )
}

/// Declarations A removed or whose signature A changed, keyed by qualified
/// identity rather than node ID so the join does not depend on ID stability.
fn changed_declarations(base_nodes: &[Node], a_nodes: &[Node]) -> Vec<Node> {
    let mut a_by_identity: HashMap<Identity, Vec<&Node>> = HashMap::new();
    for node in a_nodes {
        a_by_identity.entry(identity(node)).or_default().push(node);
    }
    let mut changed = Vec::new();
    for node in base_nodes {
        let signature = &node.metadata.definition.signature;
        match a_by_identity.get(&identity(node)) {
            None => changed.push(node.clone()),
            Some(matches)
                if matches
                    .iter()
                    .any(|m| &m.metadata.definition.signature == signature) => {}
            Some(matches) => changed.extend(matches.iter().map(|m| (*m).clone())),
        }
    }
    changed.sort_by_cached_key(|n| (n.qualified_name.clone(), n.file.clone(), n.id.as_str()));
    changed.dedup_by(|x, y| x.id == y.id);
    changed
}

fn join(
    declarations: &[Node],
    b_nodes: &[Node],
    b_edges: &[Edge],
    b_added: &[Edge],
) -> Vec<Interaction> {
    let b_by_id: HashMap<&NodeId, &Node> = b_nodes.iter().map(|n| (&n.id, n)).collect();
    // A call site bound to several targets was linked by name, whatever
    // confidence its edges carry, so none of its targets is certain.
    let mut site_targets: HashMap<(&NodeId, Option<u32>), HashSet<&NodeId>> = HashMap::new();
    for edge in b_edges.iter().filter(|e| e.kind == EdgeKind::Calls) {
        site_targets
            .entry((&edge.src, edge.line))
            .or_default()
            .insert(&edge.dst);
    }
    let mut by_identity: HashMap<Identity, Vec<&Node>> = HashMap::new();
    let mut by_name: HashMap<&str, Vec<&Node>> = HashMap::new();
    for decl in declarations {
        by_identity.entry(identity(decl)).or_default().push(decl);
        by_name.entry(decl.name.as_str()).or_default().push(decl);
    }

    // One grouped interaction per (declaration, caller), at its first call line.
    let mut grouped: BTreeMap<(String, String), Interaction> = BTreeMap::new();
    for edge in b_added.iter().filter(|e| e.kind == EdgeKind::Calls) {
        let (Some(caller), Some(callee)) = (b_by_id.get(&edge.src), b_by_id.get(&edge.dst)) else {
            continue;
        };
        let fanned_out = site_targets
            .get(&(&edge.src, edge.line))
            .is_some_and(|targets| targets.len() > 1);
        let certain = edge.confidence != EdgeConfidence::Inferred && !fanned_out;
        for (decl, label) in classify(certain, caller, callee, &by_identity, &by_name) {
            let key = (decl.id.as_str(), caller.id.as_str());
            let entry = grouped.entry(key).or_insert_with(|| Interaction {
                declaration: decl.clone(),
                caller: (*caller).clone(),
                line: edge.line,
                language: file_lang(&decl.file.to_string_lossy()),
                confidence: edge.confidence,
                label,
            });
            if let (Some(line), Some(first)) = (edge.line, entry.line) {
                entry.line = Some(line.min(first));
            } else if entry.line.is_none() {
                entry.line = edge.line;
            }
            if label == Label::Potential {
                entry.label = Label::Potential;
            }
        }
    }
    grouped.into_values().collect()
}

fn classify<'a>(
    certain: bool,
    caller: &Node,
    callee: &Node,
    by_identity: &HashMap<Identity, Vec<&'a Node>>,
    by_name: &HashMap<&str, Vec<&'a Node>>,
) -> Vec<(&'a Node, Label)> {
    let caller_lang = file_lang(&caller.file.to_string_lossy());
    if let Some(exact) = by_identity.get(&identity(callee)) {
        let unique = exact.len() == 1;
        return exact
            .iter()
            .map(|decl| {
                let same_lang = file_lang(&decl.file.to_string_lossy()) == caller_lang;
                let label = if unique && same_lang && certain {
                    Label::Identified
                } else {
                    Label::Potential
                };
                (*decl, label)
            })
            .collect();
    }
    // A name-only binding may have picked the wrong same-named symbol, so any
    // changed declaration with that name stays a potential, unresolved match.
    if !certain {
        if let Some(named) = by_name.get(callee.name.as_str()) {
            return named.iter().map(|decl| (*decl, Label::Potential)).collect();
        }
    }
    Vec::new()
}

impl Evidence {
    /// Evidence describes exact revisions; it expires as soon as either
    /// worktree's HEAD no longer matches, including when it cannot be read.
    pub fn freshness(&self, worktree_a: &Path, worktree_b: &Path) -> Freshness {
        for (side, worktree, expected) in [
            (Side::A, worktree_a, &self.head_a),
            (Side::B, worktree_b, &self.head_b),
        ] {
            let actual = resolve_exact_revision(worktree, "HEAD").ok();
            if actual.as_ref() != Some(expected) {
                return Freshness::Expired {
                    side,
                    expected: expected.clone(),
                    actual,
                };
            }
        }
        Freshness::Current
    }

    pub fn to_json(&self) -> Value {
        let interactions: Vec<Value> = self
            .interactions
            .iter()
            .map(|i| {
                json!({
                    "label": match i.label {
                        Label::Identified => "identified",
                        Label::Potential => "potential",
                    },
                    "confidence": i.confidence.to_string(),
                    "language": i.language,
                    "line": i.line,
                    "declaration": node_to_json(&i.declaration),
                    "caller": node_to_json(&i.caller),
                })
            })
            .collect();
        json!({
            "base": self.base,
            "head_a": self.head_a,
            "head_b": self.head_b,
            "changed_a_count": self.a.changed.len(),
            "changed_b_count": self.b.changed.len(),
            "interactions": interactions,
            "note": "Graph evidence for these exact revisions only. An empty list is not a safety verdict; build the combined checkout.",
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gitcortex_core::graph::{NodeMetadata, Span};

    fn node(name: &str, qualified: &str, file: &str, signature: &str) -> Node {
        let mut metadata = NodeMetadata::default();
        metadata.definition.signature = signature.to_owned();
        Node {
            id: NodeId::stable(&format!("{qualified}\0{file}\0{signature}")),
            kind: NodeKind::Function,
            name: name.to_owned(),
            qualified_name: qualified.to_owned(),
            file: PathBuf::from(file),
            span: Span {
                start_line: 1,
                end_line: 1,
            },
            metadata,
        }
    }

    fn call(src: &Node, dst: &Node, confidence: EdgeConfidence) -> Edge {
        Edge::call(src.id.clone(), dst.id.clone(), 7).with_confidence(confidence)
    }

    struct World {
        auth: Node,
        billing: Node,
        caller: Node,
    }

    fn world() -> World {
        World {
            auth: node(
                "Validate",
                "auth.Validate",
                "auth/auth.go",
                "func Validate(u string) bool",
            ),
            billing: node(
                "Validate",
                "billing.Validate",
                "billing/billing.go",
                "func Validate(u, t string) bool",
            ),
            caller: node("Signup", "api.Signup", "api/signup.go", "func Signup()"),
        }
    }

    fn labels(decls: &[Node], b_nodes: &[Node], edges: &[Edge]) -> Vec<(String, Label)> {
        join(decls, b_nodes, edges, edges)
            .into_iter()
            .map(|i| (i.declaration.qualified_name, i.label))
            .collect()
    }

    #[test]
    fn signature_change_and_removal_are_changed_declarations_body_edits_are_not() {
        let kept = node("Keep", "a.Keep", "a.go", "func Keep()");
        let mut body_only = kept.clone();
        body_only.metadata.definition.body = "changed".into();
        let old = node("V", "a.V", "a.go", "func V(u, t string)");
        let new = node("V", "a.V", "a.go", "func V(u string)");
        let gone = node("Gone", "a.Gone", "a.go", "func Gone()");
        let changed = changed_declarations(&[kept, old, gone], &[body_only, new]);
        let names: Vec<_> = changed
            .iter()
            .map(|n| n.metadata.definition.signature.as_str())
            .collect();
        assert_eq!(names, vec!["func Gone()", "func V(u string)"]);
    }

    #[test]
    fn resolved_edge_to_changed_identity_is_identified() {
        let w = world();
        let base_auth = node(
            "Validate",
            "auth.Validate",
            "auth/auth.go",
            "func Validate(u, t string) bool",
        );
        let b_nodes = [base_auth.clone(), w.billing.clone(), w.caller.clone()];
        let edge = call(&w.caller, &base_auth, EdgeConfidence::Resolved);
        assert_eq!(
            labels(&[w.auth], &b_nodes, &[edge]),
            vec![("auth.Validate".to_owned(), Label::Identified)]
        );
    }

    #[test]
    fn resolved_edge_to_same_named_unrelated_symbol_is_excluded() {
        let w = world();
        let b_nodes = [w.billing.clone(), w.caller.clone()];
        let edge = call(&w.caller, &w.billing, EdgeConfidence::Resolved);
        assert!(labels(&[w.auth], &b_nodes, &[edge]).is_empty());
    }

    #[test]
    fn name_only_edge_stays_potential_even_when_bound_elsewhere() {
        let w = world();
        let b_nodes = [w.billing.clone(), w.caller.clone()];
        let edge = call(&w.caller, &w.billing, EdgeConfidence::Inferred);
        assert_eq!(
            labels(&[w.auth], &b_nodes, &[edge]),
            vec![("auth.Validate".to_owned(), Label::Potential)]
        );
    }

    #[test]
    fn call_site_fanned_out_to_same_named_targets_is_potential() {
        let w = world();
        let b_nodes = [w.auth.clone(), w.billing.clone(), w.caller.clone()];
        let to_auth = call(&w.caller, &w.auth, EdgeConfidence::Resolved);
        let to_billing = call(&w.caller, &w.billing, EdgeConfidence::Resolved);
        assert_eq!(
            labels(&[w.auth], &b_nodes, &[to_auth, to_billing]),
            vec![("auth.Validate".to_owned(), Label::Potential)]
        );
    }

    #[test]
    fn duplicate_identities_and_cross_language_matches_are_potential() {
        let w = world();
        let twin = node(
            "Validate",
            "auth.Validate",
            "auth/auth.go",
            "func Validate(x int) bool",
        );
        let b_nodes = [w.auth.clone(), w.caller.clone()];
        let edge = call(&w.caller, &w.auth, EdgeConfidence::Extracted);
        let got = labels(
            &[w.auth.clone(), twin],
            &b_nodes,
            std::slice::from_ref(&edge),
        );
        assert_eq!(got.len(), 2);
        assert!(got.iter().all(|(_, l)| *l == Label::Potential), "{got:?}");

        let py_caller = node("signup", "app.signup", "app/signup.py", "def signup()");
        let b_nodes = [w.auth.clone(), py_caller.clone()];
        let edge = call(&py_caller, &w.auth, EdgeConfidence::Resolved);
        assert_eq!(
            labels(&[w.auth], &b_nodes, &[edge]),
            vec![("auth.Validate".to_owned(), Label::Potential)]
        );
    }

    #[test]
    fn repeated_calls_group_into_one_interaction_at_the_first_line() {
        let w = world();
        let b_nodes = [w.auth.clone(), w.caller.clone()];
        let later = call(&w.caller, &w.auth, EdgeConfidence::Resolved);
        let mut earlier = later.clone();
        earlier.line = Some(3);
        let edges = [later, earlier];
        let got = join(&[w.auth], &b_nodes, &edges, &edges);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].line, Some(3));
    }
}
