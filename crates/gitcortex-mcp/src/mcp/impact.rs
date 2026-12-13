use anyhow::{Context, Result};
use gitcortex_core::graph::NodeId;
use gitcortex_core::{
    graph::{Edge, GraphDiff, Node},
    schema::{EdgeConfidence, EdgeKind},
    store::GraphStore,
};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet, VecDeque};

use super::agent::weighted_risk_band;

pub struct Impact {
    pub changed: Vec<Node>,
    pub affected: Vec<(Node, u8, &'static str)>,
    pub risk: &'static str,
}

pub fn analyze(
    store: &dyn GraphStore,
    base_key: &str,
    head_key: &str,
    depth: u8,
) -> Result<Impact> {
    let diff = store
        .branch_diff(base_key, head_key)
        .context("branch diff failed")?;
    let base_nodes = store
        .list_all_nodes(base_key)
        .context("list base nodes failed")?;
    let all_nodes = store
        .list_all_nodes(head_key)
        .context("list head nodes failed")?;
    let changed_nodes = changed_nodes_from_diff(diff, &base_nodes, &all_nodes);

    if changed_nodes.is_empty() {
        return Ok(Impact {
            changed: changed_nodes,
            affected: Vec::new(),
            risk: "NONE",
        });
    }
    let base_edges = store
        .list_all_edges(base_key)
        .context("list base edges failed")?;
    let all_edges = store
        .list_all_edges(head_key)
        .context("list head edges failed")?;

    // node_id → Node lookup
    let mut node_map: HashMap<NodeId, &Node> =
        base_nodes.iter().map(|n| (n.id.clone(), n)).collect();
    node_map.extend(all_nodes.iter().map(|n| (n.id.clone(), n)));

    // Reverse call graph: callee → [(caller, edge confidence)] (Calls edges only)
    let reverse_calls = build_reverse_calls(&base_edges, &all_edges);

    // BFS from each changed node up to `depth` hops through the reverse call graph.
    let changed_ids: HashSet<NodeId> = changed_nodes.iter().map(|n| n.id.clone()).collect();
    let mut visited = HashMap::new();
    let mut queue: VecDeque<(NodeId, u8)> = VecDeque::new();

    for id in &changed_ids {
        queue.push_back((id.clone(), 0));
    }

    let mut affected: Vec<(Node, u8, &'static str)> = Vec::new();
    // Confidence mix of the edges that pulled each affected node into the
    // blast radius, accumulated for the PR-level risk band below.

    while let Some((node_id, hop)) = queue.pop_front() {
        if hop >= depth {
            continue;
        }
        if let Some(callers) = reverse_calls.get(&node_id) {
            for (caller_id, confidence) in callers {
                if !changed_ids.contains(caller_id)
                    && record_path(&mut visited, caller_id, hop + 1, *confidence)
                {
                    if let Some(&node) = node_map.get(caller_id) {
                        // This affected node's own direct-caller fan-in: a
                        // hub that's itself widely called makes the cascade
                        // through it riskier than a leaf caller, independent
                        // of how far it sits from the actual change.
                        let own_mix = confidence_mix(reverse_calls.get(caller_id));
                        let (_, item_risk) = weighted_risk_band(own_mix.0, own_mix.1, own_mix.2);
                        affected.push((node.clone(), hop + 1, item_risk));
                    }
                    queue.push_back((caller_id.clone(), hop + 1));
                }
            }
        }
    }

    affected.sort_by_cached_key(|(node, hop, _)| (*hop, node.id.as_str()));
    let mut overall_mix = (0usize, 0usize, 0usize);
    for (_, confidence) in visited.values() {
        match confidence {
            EdgeConfidence::Extracted => overall_mix.0 += 1,
            EdgeConfidence::Resolved => overall_mix.1 += 1,
            EdgeConfidence::Inferred => overall_mix.2 += 1,
        }
    }
    // Same bucketing pre_edit_impact uses for a symbol's own caller count,
    // applied here to the whole PR's affected-caller count, so a "HIGH risk"
    // PR-level report and a "HIGH risk" single-symbol MCP answer mean the
    // same thing.
    let (_, risk) = weighted_risk_band(overall_mix.0, overall_mix.1, overall_mix.2);

    Ok(Impact {
        changed: changed_nodes,
        affected,
        risk,
    })
}

fn strength(c: EdgeConfidence) -> u8 {
    match c {
        EdgeConfidence::Extracted => 3,
        EdgeConfidence::Resolved => 2,
        EdgeConfidence::Inferred => 1,
    }
}

// BFS guarantees first discovery at minimum distance. A later edge at
// the same distance can improve confidence without re-enqueueing the node.
fn record_path(
    paths: &mut HashMap<NodeId, (u8, EdgeConfidence)>,
    id: &NodeId,
    hop: u8,
    confidence: EdgeConfidence,
) -> bool {
    if let Some((distance, best)) = paths.get_mut(id) {
        if hop == *distance && strength(confidence) > strength(*best) {
            *best = confidence;
        }
        return false;
    }
    paths.insert(id.clone(), (hop, confidence));
    true
}

fn changed_nodes_from_diff(diff: GraphDiff, base_nodes: &[Node], head_nodes: &[Node]) -> Vec<Node> {
    let base_by_id: HashMap<_, _> = base_nodes.iter().map(|node| (&node.id, node)).collect();
    let head_by_id: HashMap<_, _> = head_nodes.iter().map(|node| (&node.id, node)).collect();
    let mut seen = HashSet::new();
    let mut changed = Vec::new();

    for node in diff.added_nodes.into_iter().chain(diff.modified_nodes) {
        push_changed_node(&mut changed, &mut seen, node);
    }
    for id in diff.removed_node_ids {
        if let Some(node) = base_by_id.get(&id) {
            push_changed_node(&mut changed, &mut seen, (*node).clone());
        }
    }
    {
        for edge in diff.added_edges {
            if let Some(node) = head_by_id.get(&edge.src) {
                push_changed_node(&mut changed, &mut seen, (*node).clone());
            }
        }
        for (src, _, _) in diff.removed_edges {
            if let Some(node) = base_by_id.get(&src) {
                push_changed_node(&mut changed, &mut seen, (*node).clone());
            }
        }
    }
    changed.sort_by_cached_key(|node| node.id.as_str());
    changed
}

fn push_changed_node(changed: &mut Vec<Node>, seen: &mut HashSet<NodeId>, node: Node) {
    if seen.insert(node.id.clone()) {
        changed.push(node);
    }
}

fn build_reverse_calls(
    base_edges: &[Edge],
    head_edges: &[Edge],
) -> HashMap<NodeId, Vec<(NodeId, EdgeConfidence)>> {
    let mut reverse_calls: HashMap<NodeId, Vec<(NodeId, EdgeConfidence)>> = HashMap::new();
    let mut strongest = HashMap::new();
    for edge in base_edges
        .iter()
        .chain(head_edges)
        .filter(|edge| edge.kind == EdgeKind::Calls)
    {
        let entry = strongest
            .entry((&edge.src, &edge.dst))
            .or_insert(edge.confidence);
        if strength(edge.confidence) > strength(*entry) {
            *entry = edge.confidence;
        }
    }
    for ((src, dst), confidence) in strongest {
        reverse_calls
            .entry(dst.clone())
            .or_default()
            .push((src.clone(), confidence));
    }
    reverse_calls
}

/// Sums the `EdgeConfidence` mix of a caller list into (extracted, resolved,
/// inferred) counts, for feeding into `weighted_risk_band`.
fn confidence_mix(callers: Option<&Vec<(NodeId, EdgeConfidence)>>) -> (usize, usize, usize) {
    let mut mix = (0usize, 0usize, 0usize);
    if let Some(callers) = callers {
        for (_, confidence) in callers {
            match confidence {
                EdgeConfidence::Extracted => mix.0 += 1,
                EdgeConfidence::Resolved => mix.1 += 1,
                EdgeConfidence::Inferred => mix.2 += 1,
            }
        }
    }
    mix
}

pub fn report_json(
    changed: &[Node],
    affected: &[(Node, u8, &str)],
    base: &str,
    head: &str,
    risk: &str,
) -> Value {
    let changed_json: Vec<Value> = changed.iter().map(node_to_json).collect();
    let affected_json: Vec<Value> = affected
        .iter()
        .map(|(n, hop, item_risk)| {
            let mut v = node_to_json(n);
            v["hop"] = json!(hop);
            v["risk"] = json!(item_risk);
            v
        })
        .collect();

    json!({
        "base": base,
        "head": head,
        "risk": risk,
        "changed_count": changed.len(),
        "affected_count": affected.len(),
        "changed_nodes": changed_json,
        "affected_callers": affected_json,
    })
}

fn node_to_json(n: &Node) -> Value {
    json!({
        "id": n.id.as_str(),
        "kind": n.kind.to_string(),
        "name": n.name,
        "qualified_name": n.qualified_name,
        "file": n.file.to_string_lossy(),
        "start_line": n.span.start_line,
    })
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use gitcortex_core::{
        graph::{GraphDiff, NodeMetadata, Span},
        schema::NodeKind,
    };

    fn test_node(name: &str) -> Node {
        Node {
            id: NodeId::new(),
            kind: NodeKind::Function,
            name: name.to_owned(),
            qualified_name: name.to_owned(),
            file: PathBuf::from(format!("{name}.rs")),
            span: Span {
                start_line: 1,
                end_line: 1,
            },
            metadata: NodeMetadata::default(),
        }
    }

    #[test]
    fn changed_nodes_include_added_modified_and_removed_symbols() {
        let added = test_node("added");
        let modified = test_node("modified");
        let removed = test_node("removed");
        let diff = GraphDiff {
            added_nodes: vec![added.clone()],
            modified_nodes: vec![modified.clone()],
            removed_node_ids: vec![removed.id.clone()],
            ..GraphDiff::default()
        };

        let changed =
            changed_nodes_from_diff(diff, std::slice::from_ref(&removed), &[added, modified]);
        let names: HashSet<_> = changed.iter().map(|node| node.name.as_str()).collect();
        assert_eq!(names, HashSet::from(["added", "modified", "removed"]));
    }

    #[test]
    fn confidence_uses_strongest_edge_at_shortest_distance() {
        use EdgeConfidence::*;
        let id = NodeId::new();
        for (first, second) in [(Inferred, Resolved), (Resolved, Inferred)] {
            let mut paths = HashMap::new();
            assert!(record_path(&mut paths, &id, 1, first));
            assert!(!record_path(&mut paths, &id, 1, second));
            assert!(!record_path(&mut paths, &id, 2, Extracted));
            assert_eq!(paths[&id], (1, Resolved));
        }
    }

    #[test]
    fn stable_mixed_changes_before_paging() {
        let source = test_node("added_caller");
        let mut diff = GraphDiff {
            added_nodes: (0..60).map(|i| test_node(&format!("n{i}"))).collect(),
            added_edges: vec![Edge::call(source.id.clone(), NodeId::new(), 1)],
            ..GraphDiff::default()
        };
        let nodes = changed_nodes_from_diff(diff.clone(), &[], std::slice::from_ref(&source));
        diff.added_nodes.reverse();
        assert_eq!(nodes.len(), 61);
        assert_eq!(nodes, changed_nodes_from_diff(diff, &[], &[source]));
    }

    #[test]
    fn changed_nodes_include_edge_only_change_endpoints() {
        let base_source = test_node("base_source");
        let base_target = test_node("base_target");
        let head_source = test_node("head_source");
        let head_target = test_node("head_target");
        let diff = GraphDiff {
            added_edges: vec![gitcortex_core::graph::Edge::call(
                head_source.id.clone(),
                head_target.id.clone(),
                1,
            )],
            removed_edges: vec![(
                base_source.id.clone(),
                base_target.id.clone(),
                EdgeKind::Calls,
            )],
            ..GraphDiff::default()
        };
        let changed = changed_nodes_from_diff(
            diff,
            &[base_source, base_target],
            &[head_source, head_target],
        );
        assert_eq!(changed.len(), 2);
    }

    #[test]
    fn reverse_calls_include_relationships_removed_from_head() {
        let caller = test_node("caller");
        let callee = test_node("callee");
        let removed_call =
            gitcortex_core::graph::Edge::call(caller.id.clone(), callee.id.clone(), 1);
        let reverse = build_reverse_calls(&[removed_call], &[]);
        assert_eq!(reverse.get(&callee.id).map(Vec::len), Some(1));
        assert_eq!(reverse[&callee.id][0].0, caller.id);
    }
}
