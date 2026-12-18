//! Pure join of A's changed declarations with B's call sites. No store access.
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::{Path, PathBuf},
};

use gitcortex_core::{
    graph::{Edge, Node, NodeId},
    schema::{EdgeConfidence, EdgeKind, NodeKind},
};

use super::{Change, Interaction, Label, Reason};
use crate::mcp::wiki::file_lang;

pub(super) type Identity = (String, PathBuf, NodeKind);

/// The indexer caps captured definition text at 2 KiB, cut back to a char
/// boundary; equal text this long may differ past the cut.
const CAPTURE_LIMIT: usize = 2 * 1024 - 3;

pub(super) fn identity(node: &Node) -> Identity {
    (
        node.qualified_name.clone(),
        node.file.clone(),
        node.kind.clone(),
    )
}

fn lang(node: &Node) -> &'static str {
    file_lang(&node.file.to_string_lossy())
}

fn text_verifiable(node: &Node) -> bool {
    let body = &node.metadata.definition.body;
    !body.is_empty() && body.len() < CAPTURE_LIMIT
}

/// Containers carry no comparable declaration text of their own; changes to
/// them are not tracked (the evidence note says so).
fn has_text(kind: &NodeKind) -> bool {
    !matches!(
        kind,
        NodeKind::Folder | NodeKind::File | NodeKind::Module | NodeKind::Section
    )
}

/// A declaration A changed, plus the base identity B's graph still uses for it.
#[derive(Debug, Clone)]
pub(super) struct ChangedDecl {
    pub declaration: Node,
    pub matched_on: Identity,
    pub change: Change,
}

#[derive(Debug, Default)]
pub(super) struct Changes {
    pub changed: Vec<ChangedDecl>,
    /// Declarations whose captured text cannot show whether they changed.
    pub unverified: Vec<Node>,
}

/// Declarations A removed, moved, or whose signature or captured text A
/// changed. Keyed by qualified identity, not node ID.
pub(super) fn changed_declarations(base_nodes: &[Node], a_nodes: &[Node]) -> Changes {
    let mut a_by_identity: HashMap<Identity, Vec<&Node>> = HashMap::new();
    for node in a_nodes {
        a_by_identity.entry(identity(node)).or_default().push(node);
    }
    let base_identities: HashSet<Identity> = base_nodes.iter().map(identity).collect();
    let mut out = Changes::default();
    for node in base_nodes.iter().filter(|n| has_text(&n.kind)) {
        let key = identity(node);
        let Some(matches) = a_by_identity.get(&key) else {
            out.changed
                .push(removed_or_moved(node, key, a_nodes, &base_identities));
            continue;
        };
        let def = &node.metadata.definition;
        let Some(same_signature) = matches
            .iter()
            .find(|m| m.metadata.definition.signature == def.signature)
        else {
            out.changed
                .extend(matches.iter().map(|m| changed(m, &key, Change::Signature)));
            continue;
        };
        if same_signature.metadata.definition.body != def.body {
            out.changed
                .push(changed(same_signature, &key, Change::Body));
        } else if !text_verifiable(node) {
            out.unverified.push(node.clone());
        }
    }
    out.changed.sort_by_cached_key(|c| {
        let d = &c.declaration;
        (
            d.qualified_name.clone(),
            d.file.clone(),
            d.id.as_str(),
            c.matched_on.0.clone(),
            c.matched_on.1.clone(),
            c.matched_on.2.to_string(),
        )
    });
    out.changed
        .dedup_by(|x, y| x.declaration.id == y.declaration.id && x.matched_on == y.matched_on);
    out.unverified
        .sort_by_cached_key(|n| (n.qualified_name.clone(), n.file.clone()));
    out
}

fn changed(node: &Node, key: &Identity, change: Change) -> ChangedDecl {
    ChangedDecl {
        declaration: node.clone(),
        matched_on: key.clone(),
        change,
    }
}

/// A declaration absent at its base identity moved if exactly one new
/// same-named, same-kind, same-language declaration appeared in another file.
fn removed_or_moved(
    node: &Node,
    key: Identity,
    a_nodes: &[Node],
    base_identities: &HashSet<Identity>,
) -> ChangedDecl {
    let candidates: Vec<&Node> = a_nodes
        .iter()
        .filter(|m| {
            m.kind == node.kind
                && m.qualified_name == node.qualified_name
                && m.file != node.file
                && lang(m) == lang(node)
                && !base_identities.contains(&identity(m))
        })
        .collect();
    match candidates.as_slice() {
        [moved] => changed(moved, &key, Change::Moved),
        _ => changed(node, &key, Change::Removed),
    }
}

/// The two snapshots of B's side of the join.
pub(super) struct Graph<'a> {
    pub nodes: &'a [Node],
    pub edges: &'a [Edge],
}

#[derive(Debug, Default)]
pub(super) struct Joined {
    pub interactions: Vec<Interaction>,
    /// New call edges whose endpoints are absent from B's node set.
    pub unresolved_references: usize,
    /// Existing callers of a changed declaration whose text could not be
    /// compared, so B's edits to them may be hidden.
    pub unverified_callers: usize,
}

type ByIdentity<'a> = HashMap<Identity, Vec<&'a ChangedDecl>>;
type ByName<'a> = HashMap<&'a str, Vec<&'a ChangedDecl>>;
type MoveKey<'a> = (Option<&'a Path>, &'a str, &'a NodeKind, &'static str);
type MovedFrom<'a> = HashMap<&'a NodeId, (&'a NodeId, Identity)>;

struct Lookup<'a> {
    by_identity: ByIdentity<'a>,
    by_name: ByName<'a>,
    b_moved_from: MovedFrom<'a>,
}

fn move_key(node: &Node) -> MoveKey<'_> {
    (
        node.file.parent(),
        node.qualified_name.as_str(),
        &node.kind,
        lang(node),
    )
}

/// Potential-evidence move aliases on B: maps a newly added declaration's
/// `NodeId` to its unique same-directory removed counterpart in `base` when
/// both share `(parent, qualified_name, kind, language)`, neither identity is
/// duplicated on its side, and both carry complete equal signature and body.
fn b_moved_from<'a>(base_nodes: &'a [Node], b_nodes: &'a [Node]) -> MovedFrom<'a> {
    let id_ref = |n: &'a Node| (n.qualified_name.as_str(), n.file.as_path(), &n.kind);
    let base_ids: HashSet<_> = base_nodes
        .iter()
        .filter(|n| has_text(&n.kind))
        .map(id_ref)
        .collect();
    let b_ids: HashSet<_> = b_nodes
        .iter()
        .filter(|n| has_text(&n.kind))
        .map(id_ref)
        .collect();

    let mut removed: HashMap<MoveKey<'a>, Vec<&'a Node>> = HashMap::new();
    for node in base_nodes.iter().filter(|n| has_text(&n.kind)) {
        if !b_ids.contains(&id_ref(node)) {
            removed.entry(move_key(node)).or_default().push(node);
        }
    }

    let mut added: HashMap<MoveKey<'a>, Vec<&'a Node>> = HashMap::new();
    for node in b_nodes.iter().filter(|n| has_text(&n.kind)) {
        if !base_ids.contains(&id_ref(node)) {
            added.entry(move_key(node)).or_default().push(node);
        }
    }

    let mut moved = HashMap::new();
    for (key, new_nodes) in added {
        let Some(old_nodes) = removed.get(&key) else {
            continue;
        };
        let ([new_node], [old_node]) = (new_nodes.as_slice(), old_nodes.as_slice()) else {
            continue;
        };
        let (old_def, new_def) = (&old_node.metadata.definition, &new_node.metadata.definition);
        if old_node.file != new_node.file
            && text_verifiable(old_node)
            && old_def.signature == new_def.signature
            && old_def.body == new_def.body
        {
            moved.insert(&new_node.id, (&old_node.id, identity(old_node)));
        }
    }
    moved
}

/// The base `NodeId` a B node had before a conservative same-directory move,
/// or the node's own ID when B did not move it.
fn prior_id<'a>(moved: &MovedFrom<'a>, id: &'a NodeId) -> &'a NodeId {
    moved.get(id).map_or(id, |(prior, _)| *prior)
}

/// Joins A's changed declarations with B's calls: calls whose (caller, callee)
/// pair is new on B, and existing calls inside callers whose text B edited,
/// since one edge per pair can hide an added call or changed arguments.
pub(super) fn join(decls: &[ChangedDecl], base: Graph, b: Graph) -> Joined {
    let b_by_id: HashMap<&NodeId, &Node> = b.nodes.iter().map(|n| (&n.id, n)).collect();
    let base_by_id: HashMap<&NodeId, &Node> = base.nodes.iter().map(|n| (&n.id, n)).collect();
    let base_pairs: HashSet<(&NodeId, &NodeId)> =
        calls(base.edges).map(|e| (&e.src, &e.dst)).collect();
    // Move aliases only feed matches against `decls`; with none, skip them.
    let b_moved_from = if decls.is_empty() {
        MovedFrom::new()
    } else {
        b_moved_from(base.nodes, b.nodes)
    };
    let mut by_identity: ByIdentity = HashMap::new();
    let mut by_name: ByName = HashMap::new();
    for decl in decls {
        by_identity
            .entry(decl.matched_on.clone())
            .or_default()
            .push(decl);
        by_name
            .entry(decl.declaration.name.as_str())
            .or_default()
            .push(decl);
    }
    let lookup = Lookup {
        by_identity,
        by_name,
        b_moved_from,
    };
    // A call site bound to several targets was linked by name, whatever
    // confidence its edges carry, so none of its targets is certain.
    let mut site_targets: HashMap<(&NodeId, Option<u32>), HashSet<&NodeId>> = HashMap::new();
    for edge in calls(b.edges) {
        site_targets
            .entry((&edge.src, edge.line))
            .or_default()
            .insert(&edge.dst);
    }

    let mut joined = Joined::default();
    let mut unverified_callers: HashSet<&NodeId> = HashSet::new();
    let mut grouped: BTreeMap<(String, String), Interaction> = BTreeMap::new();
    for edge in calls(b.edges) {
        let is_new_pair = !base_pairs.contains(&(&edge.src, &edge.dst));
        let (Some(caller), Some(callee)) = (b_by_id.get(&edge.src), b_by_id.get(&edge.dst)) else {
            joined.unresolved_references += usize::from(is_new_pair);
            continue;
        };
        // When B moved the caller and/or callee within the same directory,
        // a call the prior base pair already made is not a new call.
        let prior_src = prior_id(&lookup.b_moved_from, &edge.src);
        let prior_dst = prior_id(&lookup.b_moved_from, &edge.dst);
        let is_new = is_new_pair && !base_pairs.contains(&(prior_src, prior_dst));
        let base_caller = base_by_id.get(prior_src);
        // Equal captured text proves nothing when either side is empty or cut
        // at the capture limit, so such callers count as edited, unverified.
        let unverified = !is_new
            && match base_caller {
                Some(old) => !text_verifiable(old) || !text_verifiable(caller),
                None => true,
            };
        let base_reason = if is_new {
            Reason::NewCall
        } else if unverified
            || base_caller
                .is_some_and(|old| old.metadata.definition.body != caller.metadata.definition.body)
        {
            Reason::ExistingCallerModified
        } else {
            continue;
        };
        let fanned_out = site_targets
            .get(&(&edge.src, edge.line))
            .is_some_and(|targets| targets.len() > 1);
        let name_only = edge.confidence == EdgeConfidence::Inferred || fanned_out;
        let matches = classify(base_reason, name_only, caller, callee, &lookup);
        if unverified && !matches.is_empty() {
            unverified_callers.insert(&edge.src);
        }
        for (decl, label, reason) in matches {
            let key = (decl.declaration.id.as_str(), caller.id.as_str());
            let entry = grouped.entry(key).or_insert_with(|| Interaction {
                declaration: decl.declaration.clone(),
                caller: (*caller).clone(),
                line: edge.line,
                language: lang(&decl.declaration),
                confidence: edge.confidence,
                label,
                change: decl.change,
                reason,
            });
            entry.line = match (entry.line, edge.line) {
                (Some(first), Some(line)) => Some(first.min(line)),
                (first, line) => first.or(line),
            };
            if label == Label::Potential {
                entry.label = Label::Potential;
            }
        }
    }
    joined.interactions = grouped.into_values().collect();
    joined.unverified_callers = unverified_callers.len();
    joined
}

fn calls(edges: &[Edge]) -> impl Iterator<Item = &Edge> {
    edges.iter().filter(|e| e.kind == EdgeKind::Calls)
}

fn classify<'a>(
    base_reason: Reason,
    name_only: bool,
    caller: &Node,
    callee: &Node,
    lookup: &Lookup<'a>,
) -> Vec<(&'a ChangedDecl, Label, Reason)> {
    let certain = base_reason == Reason::NewCall && !name_only;
    if let Some(exact) = lookup.by_identity.get(&identity(callee)) {
        let unique = exact.len() == 1;
        return exact
            .iter()
            .map(|decl| {
                let identified = unique
                    && certain
                    && decl.change != Change::Moved
                    && lang(&decl.declaration) == lang(caller);
                let label = if identified {
                    Label::Identified
                } else {
                    Label::Potential
                };
                (*decl, label, base_reason)
            })
            .collect();
    }
    if let Some(moved) = lookup
        .b_moved_from
        .get(&callee.id)
        .and_then(|(_, prior)| lookup.by_identity.get(prior))
    {
        return moved
            .iter()
            .map(|decl| (*decl, Label::Potential, Reason::TargetMovedOnB))
            .collect();
    }
    // A name-only binding may have picked the wrong same-named symbol, so any
    // changed declaration with that name stays a potential, unresolved match.
    if name_only {
        if let Some(named) = lookup.by_name.get(callee.name.as_str()) {
            return named
                .iter()
                .map(|decl| (*decl, Label::Potential, base_reason))
                .collect();
        }
    }
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;
    use gitcortex_core::graph::{NodeMetadata, Span};

    fn node(name: &str, qualified: &str, file: &str, signature: &str) -> Node {
        let mut metadata = NodeMetadata::default();
        metadata.definition.signature = signature.to_owned();
        metadata.definition.body = format!("{signature} {{ }}");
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

    fn with_body(mut n: Node, body: &str) -> Node {
        n.metadata.definition.body = body.to_owned();
        n
    }

    fn of_kind(mut n: Node, kind: NodeKind) -> Node {
        n.kind = kind;
        n
    }

    fn call(src: &Node, dst: &Node, confidence: EdgeConfidence) -> Edge {
        Edge::call(src.id.clone(), dst.id.clone(), 7).with_confidence(confidence)
    }

    struct World {
        old_auth: Node,
        auth: ChangedDecl,
        billing: Node,
        caller: Node,
    }

    fn world() -> World {
        let sig = "func Validate(u, t string) bool";
        let old_auth = node("Validate", "auth.Validate", "auth/auth.go", sig);
        let new_auth = node(
            "Validate",
            "auth.Validate",
            "auth/auth.go",
            "func Validate(u string) bool",
        );
        World {
            auth: ChangedDecl {
                declaration: new_auth,
                matched_on: identity(&old_auth),
                change: Change::Signature,
            },
            old_auth,
            billing: node("Validate", "billing.Validate", "billing/billing.go", sig),
            caller: node("Signup", "api.Signup", "api/signup.go", "func Signup()"),
        }
    }

    fn run(decls: &[ChangedDecl], base: (&[Node], &[Edge]), b: (&[Node], &[Edge])) -> Joined {
        join(
            decls,
            Graph {
                nodes: base.0,
                edges: base.1,
            },
            Graph {
                nodes: b.0,
                edges: b.1,
            },
        )
    }

    fn labels(joined: &Joined) -> Vec<(String, Label, Reason)> {
        joined
            .interactions
            .iter()
            .map(|i| (i.declaration.qualified_name.clone(), i.label, i.reason))
            .collect()
    }

    fn changes(changes: &Changes) -> Vec<(String, Change)> {
        changes
            .changed
            .iter()
            .map(|c| (c.declaration.name.clone(), c.change))
            .collect()
    }

    #[test]
    fn signature_body_and_removal_changes_are_classified() {
        let kept = node("Keep", "a.Keep", "a.go", "func Keep()");
        let old_v = node("V", "a.V", "a.go", "func V(u, t string)");
        let new_v = node("V", "a.V", "a.go", "func V(u string)");
        let gone = node("Gone", "a.Gone", "a.go", "func Gone()");
        let old_body = node("Body", "a.Body", "a.go", "func Body()");
        let new_body = with_body(old_body.clone(), "func Body() { return 2 }");
        let got = changed_declarations(
            &[kept.clone(), old_v, gone, old_body],
            &[kept, new_v, new_body],
        );
        assert_eq!(
            changes(&got),
            vec![
                ("Body".to_owned(), Change::Body),
                ("Gone".to_owned(), Change::Removed),
                ("V".to_owned(), Change::Signature),
            ]
        );
        assert!(got.unverified.is_empty());
    }

    #[test]
    fn struct_field_enum_value_and_constant_changes_are_body_changes() {
        let cases = [
            (
                NodeKind::Struct,
                "type User struct {",
                "type User struct {\n\tName string\n}",
                "type User struct {\n\tName string\n\tAge int\n}",
            ),
            (
                NodeKind::Enum,
                "enum Mode {",
                "enum Mode { A }",
                "enum Mode { A, B }",
            ),
            (
                NodeKind::Constant,
                "const Limit = 1",
                "const Limit = 1",
                "const Limit = 2",
            ),
            (
                NodeKind::TypeAlias,
                "type Id = u32;",
                "type Id = u32;",
                "type Id = u64;",
            ),
        ];
        for (kind, sig, before, after) in cases {
            let old = of_kind(
                with_body(node("T", "a.T", "a.rs", sig), before),
                kind.clone(),
            );
            let new = with_body(old.clone(), after);
            let got = changed_declarations(&[old], &[new]);
            assert_eq!(
                changes(&got),
                vec![("T".to_owned(), Change::Body)],
                "{kind:?}"
            );
        }
    }

    #[test]
    fn uncaptured_or_truncated_text_is_unverified_not_unchanged() {
        let empty = with_body(of_kind(node("S", "a.S", "a.go", ""), NodeKind::Struct), "");
        let long = with_body(node("L", "a.L", "a.go", "func L()"), &"x".repeat(2048));
        let file = with_body(
            of_kind(node("a.go", "a.go", "a.go", ""), NodeKind::File),
            "",
        );
        let got = changed_declarations(
            &[empty.clone(), long.clone(), file.clone()],
            &[empty, long, file],
        );
        assert!(got.changed.is_empty());
        let names: Vec<_> = got.unverified.iter().map(|n| n.name.as_str()).collect();
        assert_eq!(names, vec!["L", "S"]);
    }

    #[test]
    fn declaration_moved_to_a_new_file_is_moved() {
        let old = node("V", "auth.V", "auth/auth.go", "func V()");
        let moved = node("V", "auth.V", "auth/v.go", "func V()");
        let other = node("V", "auth.V", "billing/v.go", "func V()");
        let got = changed_declarations(&[old.clone(), other.clone()], &[moved, other]);
        assert_eq!(changes(&got), vec![("V".to_owned(), Change::Moved)]);
        assert_eq!(got.changed[0].declaration.file, PathBuf::from("auth/v.go"));
        assert_eq!(got.changed[0].matched_on, identity(&old));
    }

    #[test]
    fn new_resolved_call_to_changed_identity_is_identified() {
        let w = world();
        let b_nodes = [w.old_auth.clone(), w.billing.clone(), w.caller.clone()];
        let edges = [call(&w.caller, &w.old_auth, EdgeConfidence::Resolved)];
        let got = run(&[w.auth], (&b_nodes, &[]), (&b_nodes, &edges));
        assert_eq!(
            labels(&got),
            vec![(
                "auth.Validate".to_owned(),
                Label::Identified,
                Reason::NewCall
            )]
        );
    }

    #[test]
    fn moved_declarations_are_potential_even_for_certain_edges() {
        let mut w = world();
        w.auth.change = Change::Moved;
        let b_nodes = [w.old_auth.clone(), w.caller.clone()];
        let edges = [call(&w.caller, &w.old_auth, EdgeConfidence::Extracted)];
        let got = run(&[w.auth], (&b_nodes, &[]), (&b_nodes, &edges));
        assert_eq!(got.interactions.len(), 1);
        assert_eq!(got.interactions[0].label, Label::Potential);
        assert_eq!(got.interactions[0].change, Change::Moved);
    }

    #[test]
    fn resolved_call_to_same_named_unrelated_symbol_is_excluded() {
        let w = world();
        let b_nodes = [w.billing.clone(), w.caller.clone()];
        let edges = [call(&w.caller, &w.billing, EdgeConfidence::Resolved)];
        assert!(run(&[w.auth], (&b_nodes, &[]), (&b_nodes, &edges))
            .interactions
            .is_empty());
    }

    #[test]
    fn name_only_call_stays_potential_even_when_bound_elsewhere() {
        let w = world();
        let b_nodes = [w.billing.clone(), w.caller.clone()];
        let edges = [call(&w.caller, &w.billing, EdgeConfidence::Inferred)];
        assert_eq!(
            labels(&run(&[w.auth], (&b_nodes, &[]), (&b_nodes, &edges))),
            vec![(
                "auth.Validate".to_owned(),
                Label::Potential,
                Reason::NewCall
            )]
        );
    }

    #[test]
    fn call_site_fanned_out_to_same_named_targets_is_potential() {
        let w = world();
        let b_nodes = [w.old_auth.clone(), w.billing.clone(), w.caller.clone()];
        let edges = [
            call(&w.caller, &w.old_auth, EdgeConfidence::Resolved),
            call(&w.caller, &w.billing, EdgeConfidence::Resolved),
        ];
        assert_eq!(
            labels(&run(&[w.auth], (&b_nodes, &[]), (&b_nodes, &edges))),
            vec![(
                "auth.Validate".to_owned(),
                Label::Potential,
                Reason::NewCall
            )]
        );
    }

    #[test]
    fn duplicate_identities_and_cross_language_matches_are_potential() {
        let w = world();
        let mut twin = w.auth.clone();
        twin.declaration = node(
            "Validate",
            "auth.Validate",
            "auth/auth.go",
            "func Validate(x int) bool",
        );
        let b_nodes = [w.old_auth.clone(), w.caller.clone()];
        let edges = [call(&w.caller, &w.old_auth, EdgeConfidence::Extracted)];
        let got = run(&[w.auth.clone(), twin], (&b_nodes, &[]), (&b_nodes, &edges));
        assert_eq!(got.interactions.len(), 2);
        assert!(got.interactions.iter().all(|i| i.label == Label::Potential));

        let py_caller = node("signup", "app.signup", "app/signup.py", "def signup()");
        let b_nodes = [w.old_auth.clone(), py_caller.clone()];
        let edges = [call(&py_caller, &w.old_auth, EdgeConfidence::Resolved)];
        let got = run(&[w.auth], (&b_nodes, &[]), (&b_nodes, &edges));
        assert_eq!(got.interactions[0].label, Label::Potential);
    }

    #[test]
    fn repeated_calls_group_into_one_interaction_at_the_first_line() {
        let w = world();
        let b_nodes = [w.old_auth.clone(), w.caller.clone()];
        let later = call(&w.caller, &w.old_auth, EdgeConfidence::Resolved);
        let mut earlier = later.clone();
        earlier.line = Some(3);
        let got = run(&[w.auth], (&b_nodes, &[]), (&b_nodes, &[later, earlier]));
        assert_eq!(got.interactions.len(), 1);
        assert_eq!(got.interactions[0].line, Some(3));
    }

    #[test]
    fn existing_call_in_a_caller_whose_body_b_edited_is_potential() {
        // Edges are keyed by (caller, callee), so a second call or changed
        // arguments inside a caller that already called the target are hidden.
        let w = world();
        let edge = call(&w.caller, &w.old_auth, EdgeConfidence::Resolved);
        let base_nodes = [w.old_auth.clone(), w.caller.clone()];
        let edited = with_body(
            w.caller.clone(),
            "func Signup() { Validate(a, b); Validate(c, d) }",
        );
        let b_nodes = [w.old_auth.clone(), edited];
        let got = run(
            std::slice::from_ref(&w.auth),
            (&base_nodes, std::slice::from_ref(&edge)),
            (&b_nodes, std::slice::from_ref(&edge)),
        );
        assert_eq!(
            labels(&got),
            vec![(
                "auth.Validate".to_owned(),
                Label::Potential,
                Reason::ExistingCallerModified
            )]
        );

        // Only the line moved: not B's change, nothing to report.
        let mut shifted = edge.clone();
        shifted.line = Some(40);
        let mut moved_caller = w.caller.clone();
        moved_caller.span.start_line = 39;
        let b_nodes = [w.old_auth.clone(), moved_caller];
        let got = run(&[w.auth], (&base_nodes, &[edge]), (&b_nodes, &[shifted]));
        assert!(got.interactions.is_empty(), "{:?}", got.interactions);
    }

    #[test]
    fn new_edges_with_missing_endpoints_count_as_unresolved() {
        let w = world();
        let ghost = node("Ghost", "api.Ghost", "api/ghost.go", "func Ghost()");
        let b_nodes = [w.old_auth.clone()];
        let edges = [call(&ghost, &w.old_auth, EdgeConfidence::Resolved)];
        let got = run(&[w.auth], (&b_nodes, &[]), (&b_nodes, &edges));
        assert!(got.interactions.is_empty());
        assert_eq!(got.unresolved_references, 1);
    }

    #[test]
    fn caller_text_past_the_capture_limit_or_empty_is_unverified_not_skipped() {
        let w = world();
        let edge = call(&w.caller, &w.old_auth, EdgeConfidence::Resolved);
        // B's edit sits past the 2 KiB cut, so both captured bodies are equal.
        let long = with_body(w.caller.clone(), &"x".repeat(2048));
        let empty = with_body(w.caller.clone(), "");
        for caller in [long, empty] {
            let nodes = [w.old_auth.clone(), caller];
            let got = run(
                std::slice::from_ref(&w.auth),
                (&nodes, std::slice::from_ref(&edge)),
                (&nodes, std::slice::from_ref(&edge)),
            );
            assert_eq!(
                labels(&got),
                vec![(
                    "auth.Validate".to_owned(),
                    Label::Potential,
                    Reason::ExistingCallerModified
                )]
            );
            assert_eq!(got.unverified_callers, 1);
        }
    }

    #[test]
    fn b_side_moved_callee_matches_as_potential_and_excludes_control_and_untouched_caller() {
        let w = world();
        let moved_auth = node(
            "Validate",
            "auth.Validate",
            "auth/validate.go",
            "func Validate(u, t string) bool",
        );
        let login = node("Login", "api.Login", "api/login.go", "func Login()");
        let charge = node("Charge", "api.Charge", "api/charge.go", "func Charge()");
        let base_nodes = [w.old_auth.clone(), w.billing.clone(), login.clone()];
        let base_edges = [call(&login, &w.old_auth, EdgeConfidence::Resolved)];
        let b_nodes = [
            moved_auth.clone(),
            w.billing.clone(),
            login.clone(),
            w.caller.clone(),
            charge.clone(),
        ];
        let b_edges = [
            call(&login, &moved_auth, EdgeConfidence::Resolved),
            call(&w.caller, &moved_auth, EdgeConfidence::Resolved),
            call(&charge, &w.billing, EdgeConfidence::Resolved),
        ];
        let got = run(&[w.auth], (&base_nodes, &base_edges), (&b_nodes, &b_edges));
        assert_eq!(
            labels(&got),
            vec![(
                "auth.Validate".to_owned(),
                Label::Potential,
                Reason::TargetMovedOnB
            )]
        );
        assert_eq!(got.interactions[0].caller.name, "Signup");
        assert_eq!(got.interactions[0].change, Change::Signature);
    }

    #[test]
    fn b_side_move_of_unchanged_caller_and_callee_in_one_file_is_not_a_new_call() {
        let w = world();
        let sig = "func Validate(u, t string) bool";
        let check = node("Check", "auth.Check", "auth/auth.go", "func Check()");
        // `git mv auth/auth.go auth/validate.go`: both IDs change, text does not.
        let moved_auth = node("Validate", "auth.Validate", "auth/validate.go", sig);
        let moved_check = node("Check", "auth.Check", "auth/validate.go", "func Check()");
        let base_nodes = [w.old_auth.clone(), check.clone()];
        let base_edges = [call(&check, &w.old_auth, EdgeConfidence::Resolved)];
        let b_nodes = [moved_auth.clone(), moved_check.clone(), w.caller.clone()];
        let b_edges = [
            call(&moved_check, &moved_auth, EdgeConfidence::Resolved),
            call(&w.caller, &moved_auth, EdgeConfidence::Resolved),
        ];
        let got = run(&[w.auth], (&base_nodes, &base_edges), (&b_nodes, &b_edges));
        // Only the genuinely new Signup call is reported; Check is untouched.
        assert_eq!(
            labels(&got),
            vec![(
                "auth.Validate".to_owned(),
                Label::Potential,
                Reason::TargetMovedOnB
            )]
        );
        assert_eq!(got.interactions[0].caller.name, "Signup");
        assert_eq!(got.unverified_callers, 0);
    }

    #[test]
    fn b_side_caller_only_move_without_edited_call_is_not_reported() {
        let w = world();
        let login = node("Login", "api.Login", "api/login.go", "func Login()");
        let moved_login = node("Login", "api.Login", "api/auth_login.go", "func Login()");
        let base_nodes = [w.old_auth.clone(), login.clone()];
        let base_edges = [call(&login, &w.old_auth, EdgeConfidence::Resolved)];
        let b_nodes = [w.old_auth.clone(), moved_login.clone()];
        let b_edges = [call(&moved_login, &w.old_auth, EdgeConfidence::Resolved)];
        let got = run(
            std::slice::from_ref(&w.auth),
            (&base_nodes, &base_edges),
            (&b_nodes, &b_edges),
        );
        assert!(got.interactions.is_empty(), "{:?}", got.interactions);
        assert_eq!(got.unverified_callers, 0);

        // An edited caller in the new file is no move alias, so it still reports.
        let edited = with_body(
            moved_login,
            "func Login() { Validate(a, b); Validate(c, d) }",
        );
        let b_nodes = [w.old_auth.clone(), edited.clone()];
        let b_edges = [call(&edited, &w.old_auth, EdgeConfidence::Resolved)];
        let got = run(&[w.auth], (&base_nodes, &base_edges), (&b_nodes, &b_edges));
        assert_eq!(
            labels(&got),
            vec![(
                "auth.Validate".to_owned(),
                Label::Identified,
                Reason::NewCall
            )]
        );
    }

    #[test]
    fn ambiguous_b_side_move_does_not_match() {
        let w = world();
        let second_base = node(
            "Validate",
            "auth.Validate",
            "auth/legacy.go",
            "func Validate(u, t string) bool",
        );
        let moved_auth = node(
            "Validate",
            "auth.Validate",
            "auth/validate.go",
            "func Validate(u, t string) bool",
        );
        // Two base declarations with the same (qualified_name, kind, lang)
        // disappeared on B, so the prior identity of auth/validate.go is not unique.
        let base_nodes = [w.old_auth.clone(), second_base];
        let b_nodes = [moved_auth.clone(), w.caller.clone()];
        let b_edges = [call(&w.caller, &moved_auth, EdgeConfidence::Resolved)];
        let got = run(&[w.auth], (&base_nodes, &[]), (&b_nodes, &b_edges));
        assert!(got.interactions.is_empty(), "{:?}", got.interactions);
    }

    #[test]
    fn b_side_move_rejects_cross_package_overloads_and_edited_or_truncated_targets() {
        let w = world();
        let sig = "func Validate(u, t string) bool";
        // Cross-package delete/add with bare Go qualified_name and equal text.
        let bare_old = node("Validate", "Validate", "auth/auth.go", sig);
        let bare_billing = node("Validate", "Validate", "billing/billing.go", sig);
        let bare_decl = ChangedDecl {
            declaration: node(
                "Validate",
                "Validate",
                "auth/auth.go",
                "func Validate(u string) bool",
            ),
            matched_on: identity(&bare_old),
            change: Change::Signature,
        };
        let got = run(
            &[bare_decl],
            (&[bare_old], &[]),
            (
                &[bare_billing.clone(), w.caller.clone()],
                &[call(&w.caller, &bare_billing, EdgeConfidence::Resolved)],
            ),
        );
        assert!(got.interactions.is_empty(), "{:?}", got.interactions);

        // Same-file duplicate identities (overloads) on base or on B.
        let moved_auth = node("Validate", "auth.Validate", "auth/validate.go", sig);
        let base_overload = node(
            "Validate",
            "auth.Validate",
            "auth/auth.go",
            "func Validate(x int) bool",
        );
        let b_overload = node(
            "Validate",
            "auth.Validate",
            "auth/validate.go",
            "func Validate(x int) bool",
        );
        let edge = [call(&w.caller, &moved_auth, EdgeConfidence::Resolved)];
        let got = run(
            std::slice::from_ref(&w.auth),
            (&[w.old_auth.clone(), base_overload], &[]),
            (&[moved_auth.clone(), w.caller.clone()], &edge),
        );
        assert!(got.interactions.is_empty(), "{:?}", got.interactions);
        let got = run(
            std::slice::from_ref(&w.auth),
            (std::slice::from_ref(&w.old_auth), &[]),
            (&[moved_auth.clone(), b_overload, w.caller.clone()], &edge),
        );
        assert!(got.interactions.is_empty(), "{:?}", got.interactions);

        // Edited body or capture-limited text on the moved pair.
        let edited_moved = with_body(
            moved_auth.clone(),
            "func Validate(u, t string) bool { return true }",
        );
        let got = run(
            std::slice::from_ref(&w.auth),
            (std::slice::from_ref(&w.old_auth), &[]),
            (
                &[edited_moved.clone(), w.caller.clone()],
                &[call(&w.caller, &edited_moved, EdgeConfidence::Resolved)],
            ),
        );
        assert!(got.interactions.is_empty(), "{:?}", got.interactions);

        let long_body = "x".repeat(2048);
        let long_old = with_body(w.old_auth.clone(), &long_body);
        let long_moved = with_body(moved_auth, &long_body);
        let got = run(
            &[w.auth],
            (&[long_old], &[]),
            (
                &[long_moved.clone(), w.caller.clone()],
                &[call(&w.caller, &long_moved, EdgeConfidence::Resolved)],
            ),
        );
        assert!(got.interactions.is_empty(), "{:?}", got.interactions);
    }

    #[test]
    fn dedup_preserves_distinct_base_identities_for_shared_moved_target() {
        let old_a = node("V", "auth.V", "auth/a.go", "func V()");
        let old_b = node("V", "auth.V", "auth/b.go", "func V()");
        let moved = node("V", "auth.V", "auth/v.go", "func V()");
        let got = changed_declarations(&[old_a.clone(), old_b.clone()], &[moved]);
        assert_eq!(got.changed.len(), 2, "{:?}", got.changed);
        let matched: Vec<_> = got.changed.iter().map(|c| c.matched_on.1.clone()).collect();
        assert_eq!(
            matched,
            vec![PathBuf::from("auth/a.go"), PathBuf::from("auth/b.go")]
        );
        assert!(got.changed.iter().all(|c| c.change == Change::Moved));

        let caller = node("Signup", "api.Signup", "api/signup.go", "func Signup()");
        let b_nodes = [old_b.clone(), caller.clone()];
        let b_edges = [call(&caller, &old_b, EdgeConfidence::Resolved)];
        let joined = run(&got.changed, (&[old_a, old_b], &[]), (&b_nodes, &b_edges));
        assert_eq!(joined.interactions.len(), 1);
        assert_eq!(joined.interactions[0].label, Label::Potential);
        assert_eq!(joined.interactions[0].change, Change::Moved);
    }
}
