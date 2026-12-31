//! Shared compact responses for agent-facing MCP and CLI queries.
//!
//! This module is the contract boundary between graph retrieval and agent
//! presentation. Both interfaces must call these functions so ranking,
//! ambiguity handling, and response budgets cannot drift.

use std::collections::{HashMap, HashSet};

use gitcortex_core::{
    error::{GitCortexError, Result},
    graph::Node,
    schema::{EdgeConfidence, EdgeKind, NodeKind, Visibility},
    store::{GraphStore, SymbolContext, SymbolSelection, SymbolView},
};
use gitcortex_indexer::parser::MAX_BODY_BYTES;
use serde::Serialize;

use super::{
    guidance::hint_is_redundant,
    helpers::{confidence_rank, is_test_file, sig_line},
    possible::{self, next_trim, Hidden, PossibleMatch, Trim},
    search::SearchHit,
};

const DEFAULT_LIMIT: usize = 25;
const MAX_LIMIT: usize = 100;
const DEFAULT_BUDGET_TOKENS: usize = 2_000;
const MIN_BUDGET_TOKENS: usize = 400;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentStatus {
    Ok,
    Ambiguous,
    NotFound,
}

#[derive(Debug, Clone, Serialize)]
pub struct SymbolCandidate {
    pub id: String,
    pub name: String,
    pub qualified_name: String,
    pub kind: String,
    pub file: String,
    pub start_line: u32,
    pub visibility: String,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct ConfidenceMix {
    pub extracted: usize,
    pub resolved: usize,
    pub inferred: usize,
    /// Name-only matches left out because `include_inferred` was not set.
    #[serde(skip_serializing_if = "is_zero")]
    pub inferred_omitted: usize,
}

fn is_zero(n: &usize) -> bool {
    *n == 0
}

#[derive(Debug, Clone, Serialize)]
pub struct Coverage {
    pub total: usize,
    pub returned: usize,
    pub truncated: bool,
    pub confidence_mix: ConfidenceMix,
}

#[derive(Debug, Clone, Serialize)]
pub struct CallerEvidence {
    pub hop: u8,
    pub symbol: String,
    pub qualified_name: String,
    pub kind: String,
    pub file: String,
    pub line: u32,
    pub signature: String,
    pub confidence: String,
    pub is_test: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct AgentCallersResponse {
    pub status: AgentStatus,
    pub answer: String,
    pub query: String,
    pub branch: String,
    pub depth: u8,
    pub risk_level: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub symbol: Option<SymbolCandidate>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub candidates: Vec<SymbolCandidate>,
    pub evidence: Vec<CallerEvidence>,
    /// Hidden name-only matches: unverified and in no count above.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub possible_matches: Vec<PossibleMatch>,
    pub coverage: Coverage,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_action: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RelationEvidence {
    pub relation: String,
    pub direction: String,
    pub symbol: String,
    pub qualified_name: String,
    pub kind: String,
    pub file: String,
    pub line: u32,
    pub confidence: String,
    pub is_test: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct NeighborhoodCoverage {
    pub graph_nodes: usize,
    pub graph_edges: usize,
    pub direct_relations: usize,
    pub returned: usize,
    pub truncated: bool,
    pub confidence_mix: ConfidenceMix,
}

#[derive(Debug, Clone, Serialize)]
pub struct AgentSubgraphResponse {
    pub status: AgentStatus,
    pub answer: String,
    pub query: String,
    pub branch: String,
    pub depth: u8,
    pub direction: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub symbol: Option<SymbolCandidate>,
    /// Source of a small resolved target, so no follow-up file read is needed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub candidates: Vec<SymbolCandidate>,
    pub relation_counts: std::collections::BTreeMap<String, usize>,
    pub evidence: Vec<RelationEvidence>,
    /// Hidden name-only matches: unverified and in no count above.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub possible_matches: Vec<PossibleMatch>,
    pub coverage: NeighborhoodCoverage,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_action: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SearchEvidence {
    pub symbol: String,
    pub qualified_name: String,
    pub kind: String,
    pub file: String,
    pub line: u32,
    pub end_line: u32,
    pub signature: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub doc: Option<String>,
    pub score: i32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchDetail {
    Compact,
    Full,
}

#[derive(Debug, Clone, Serialize)]
pub struct SearchCoverage {
    pub total: usize,
    pub returned: usize,
    pub truncated: bool,
    pub offset: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_offset: Option<usize>,
}

#[derive(Debug, Clone, Serialize)]
pub struct AgentSearchResponse {
    pub status: AgentStatus,
    pub answer: String,
    pub query: String,
    pub semantic_available: bool,
    pub file_count: usize,
    pub evidence: Vec<SearchEvidence>,
    pub coverage: SearchCoverage,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_action: Option<String>,
}

#[derive(Debug, Clone, Copy)]
pub struct AgentQueryOptions {
    pub limit: usize,
    pub budget_tokens: usize,
    /// Include name-only (`inferred`) edges. Off by default: they are
    /// guesses and crowd out resolved evidence.
    pub include_inferred: bool,
}

impl Default for AgentQueryOptions {
    fn default() -> Self {
        Self {
            limit: DEFAULT_LIMIT,
            budget_tokens: DEFAULT_BUDGET_TOKENS,
            include_inferred: false,
        }
    }
}

enum Resolution {
    Exact(Box<Node>),
    Ambiguous(Vec<Node>),
    NotFound(Vec<Node>),
}

/// Format ranked search hits as compact implementation evidence shared by CLI
/// and MCP. Retrieval may be lexical-only or RRF hybrid; presentation is stable.
pub fn format_search<S: GraphStore + ?Sized>(
    store: &S,
    branch: &str,
    query: &str,
    hits: Vec<SearchHit>,
    semantic_available: bool,
    budget_tokens: usize,
) -> Result<AgentSearchResponse> {
    let limit = hits.len().max(1);
    format_search_page(
        store,
        branch,
        query,
        hits,
        semantic_available,
        0,
        limit,
        SearchDetail::Full,
        budget_tokens,
    )
}

/// The first three distinct files among ranked hits, in rank order.
fn top_files(evidence: &[SearchEvidence]) -> String {
    let mut seen = HashSet::new();
    evidence
        .iter()
        .map(|item| item.file.as_str())
        .filter(|file| seen.insert(*file))
        .take(3)
        .collect::<Vec<_>>()
        .join(", ")
}

/// Compact search pages carry signature and doc line for this many top hits.
const COMPACT_DETAILED_HITS: usize = 3;

#[allow(clippy::too_many_arguments)]
pub fn format_search_page<S: GraphStore + ?Sized>(
    store: &S,
    branch: &str,
    query: &str,
    hits: Vec<SearchHit>,
    semantic_available: bool,
    offset: usize,
    limit: usize,
    detail: SearchDetail,
    budget_tokens: usize,
) -> Result<AgentSearchResponse> {
    let total = hits.len();
    let total_file_count = hits
        .iter()
        .map(|hit| hit.file.as_str())
        .collect::<HashSet<_>>()
        .len();
    let page: Vec<SearchHit> = hits.into_iter().skip(offset).take(limit.max(1)).collect();
    let ids: Vec<String> = page.iter().map(|hit| hit.id.clone()).collect();
    let nodes = store.get_nodes_by_ids(branch, &ids)?;
    let by_id: HashMap<String, Node> = nodes
        .into_iter()
        .map(|node| (node.id.as_str(), node))
        .collect();
    let mut evidence = Vec::new();
    for (rank, hit) in page.into_iter().enumerate() {
        let node = by_id.get(&hit.id);
        // Compact pages give only the top hits a signature and doc line: enough to
        // verify a match without reading the file, cheap enough to keep page size.
        let detail_bytes = match detail {
            SearchDetail::Full => Some((160, 180)),
            SearchDetail::Compact if rank < COMPACT_DETAILED_HITS => Some((120, 120)),
            SearchDetail::Compact => None,
        };
        let doc = if let Some((_, doc_bytes)) = detail_bytes {
            node.and_then(|node| node.metadata.definition.doc_comment.as_deref())
                .and_then(|text| text.lines().find(|line| !line.trim().is_empty()))
                .map(|line| truncate_utf8_bytes(line.trim().to_owned(), doc_bytes))
        } else {
            None
        };
        evidence.push(SearchEvidence {
            symbol: truncate_utf8_bytes(hit.name, 96),
            qualified_name: truncate_utf8_bytes(hit.qualified_name, 160),
            kind: truncate_utf8_bytes(hit.kind, 32),
            file: truncate_utf8_bytes(hit.file, 96),
            line: hit.start_line,
            end_line: node.map_or(hit.start_line, |node| {
                node.span.end_line.max(hit.start_line)
            }),
            signature: detail_bytes.map_or_else(String::new, |(sig_bytes, _)| {
                truncate_utf8_bytes(node.map(sig_line).unwrap_or_default(), sig_bytes)
            }),
            doc,
            score: hit.score,
        });
    }
    let answer = if total == 0 {
        format!("No code symbols matched '{query}'.")
    } else {
        let top_files = top_files(&evidence);
        format!(
            "{total} ranked symbol match(es) across {} file(s). Top files: {top_files}.",
            total_file_count
        )
    };
    let mut response = AgentSearchResponse {
        status: if total == 0 {
            AgentStatus::NotFound
        } else {
            AgentStatus::Ok
        },
        answer: truncate_utf8_bytes(answer, 256),
        query: truncate_utf8_bytes(query.to_owned(), 128),
        semantic_available,
        file_count: total_file_count,
        evidence,
        coverage: SearchCoverage {
            total,
            returned: 0,
            truncated: false,
            offset,
            next_offset: None,
        },
        next_action: if total == 0 {
            Some("Try a concrete symbol fragment or alternate spelling.".to_owned())
        } else {
            None
        },
    };
    apply_search_budget(&mut response, budget_tokens.max(MIN_BUDGET_TOKENS))?;
    Ok(response)
}

/// Find callers for exactly one symbol and return a globally-budgeted response.
/// Ambiguous short names return candidates without traversing the graph.
pub fn find_callers<S: GraphStore + ?Sized>(
    store: &S,
    branch: &str,
    query: &str,
    depth: u8,
    options: AgentQueryOptions,
) -> Result<AgentCallersResponse> {
    let depth = depth.clamp(1, 5);
    let options = AgentQueryOptions {
        limit: options.limit.clamp(1, MAX_LIMIT),
        budget_tokens: options.budget_tokens.max(MIN_BUDGET_TOKENS),
        include_inferred: options.include_inferred,
    };

    let target = match resolve_symbol(store, branch, query)? {
        Resolution::Exact(node) => *node,
        Resolution::Ambiguous(nodes) => {
            let total_candidates = nodes.len();
            let candidates = candidate_head(nodes, 5);
            return Ok(AgentCallersResponse {
                status: AgentStatus::Ambiguous,
                answer: format!(
                    "'{}' matches {total_candidates} code symbols; choose a qualified symbol before computing impact.",
                    query
                ),
                query: query.to_owned(),
                branch: branch.to_owned(),
                depth,
                risk_level: "UNKNOWN".to_owned(),
                symbol: None,
                candidates,
                evidence: Vec::new(),
                possible_matches: Vec::new(),
                coverage: Coverage {
                    total: 0,
                    returned: 0,
                    truncated: false,
                    confidence_mix: ConfidenceMix::default(),
                },
                next_action: Some(
                    ambiguity_next_action("find_callers"),
                ),
            });
        }
        Resolution::NotFound(nodes) => {
            let candidates = candidate_head(nodes, 5);
            return Ok(AgentCallersResponse {
                status: AgentStatus::NotFound,
                answer: format!("No exact code symbol matching '{query}' was found."),
                query: query.to_owned(),
                branch: branch.to_owned(),
                depth,
                risk_level: "UNKNOWN".to_owned(),
                symbol: None,
                candidates,
                evidence: Vec::new(),
                possible_matches: Vec::new(),
                coverage: Coverage {
                    total: 0,
                    returned: 0,
                    truncated: false,
                    confidence_mix: ConfidenceMix::default(),
                },
                next_action: Some("Use search_code to find the exact qualified symbol.".to_owned()),
            });
        }
    };

    let target_file = target.file.display().to_string();
    let target_summary = to_candidate(&target);
    let mut best: HashMap<String, EdgeConfidence> = HashMap::new();
    let mut visited: HashSet<String> = HashSet::from([target.id.as_str()]);
    let mut frontier = vec![target.id.as_str()];
    let mut hop_pairs: Vec<Vec<(Node, EdgeConfidence)>> = Vec::new();
    let mut mix = ConfidenceMix::default();
    let mut omitted: Vec<Hidden> = Vec::new();
    let mut hidden_via = HiddenVia::default();

    for hop in 1..=depth {
        let mut pairs = Vec::new();
        let mut hop_omitted = Vec::new();
        for target_id in &frontier {
            let found = store.find_callers_by_id_with_confidence(branch, target_id)?;
            hidden_via.record(target_id, &found);
            pairs.extend(found);
        }
        frontier = collect_hop(
            &target.id.as_str(),
            &mut pairs,
            &mut best,
            &mut visited,
            &mut hop_omitted,
            options.include_inferred,
        );
        omitted.extend(hidden_via.rows(hop_omitted, hop));
        hop_pairs.push(pairs);
        if frontier.is_empty() {
            break;
        }
    }
    retain_strongest(&mut hop_pairs, &best);

    let mut evidence = Vec::new();
    for (i, pairs) in hop_pairs.into_iter().enumerate() {
        let hop = (i + 1) as u8;
        let mut hop_evidence = Vec::with_capacity(pairs.len());
        for (node, confidence) in pairs {
            match confidence {
                EdgeConfidence::Extracted => mix.extracted += 1,
                EdgeConfidence::Resolved => mix.resolved += 1,
                EdgeConfidence::Inferred => mix.inferred += 1,
            }
            hop_evidence.push(to_evidence(node, confidence, hop));
        }
        diversify_caller_evidence(&mut hop_evidence, &target_file);
        evidence.extend(hop_evidence);
    }

    let total = evidence.len();
    let hidden = still_hidden(omitted, &best);
    mix.inferred_omitted = hidden.len();
    // Hidden name-only callers still count toward risk: they are unverified,
    // not absent, and a LOW band built only from the visible set would mislead.
    let (_, risk_level) = weighted_risk_band(
        mix.extracted,
        mix.resolved,
        mix.inferred + mix.inferred_omitted,
    );
    // Stable: verified evidence survives the limit ahead of name-only rows.
    evidence.sort_by_key(|item| item.confidence == "inferred");
    evidence.truncate(options.limit);

    let omitted_count = mix.inferred_omitted;
    let omitted_note = omitted_note(omitted_count);
    let confirmed = confirmed_word(omitted_count);
    let answer = if total == 0 {
        format!(
            "No {confirmed}callers found for '{}' ({}).{omitted_note}",
            target.name, target.qualified_name
        )
    } else {
        format!(
            "{total} {confirmed}caller(s) within {depth} hop(s) of '{}' — change risk {risk_level}.{omitted_note}",
            target.qualified_name
        )
    };

    let mut response = AgentCallersResponse {
        status: AgentStatus::Ok,
        answer,
        query: query.to_owned(),
        branch: branch.to_owned(),
        depth,
        risk_level: risk_level.to_owned(),
        symbol: Some(target_summary),
        candidates: Vec::new(),
        evidence,
        possible_matches: possible::from_hops("called_by", hidden, &target_file, total),
        coverage: Coverage {
            total,
            returned: 0,
            truncated: false,
            confidence_mix: mix,
        },
        next_action: omitted_next_action(omitted_count),
    };
    apply_budget(&mut response, options.budget_tokens);
    Ok(response)
}

/// Return a compact, exact-ID neighborhood digest. Only direct relationships
/// are serialized as evidence; deeper traversal contributes coverage counts.
pub fn get_subgraph<S: GraphStore + ?Sized>(
    store: &S,
    branch: &str,
    query: &str,
    depth: u8,
    direction: &str,
    options: AgentQueryOptions,
) -> Result<AgentSubgraphResponse> {
    let depth = depth.clamp(1, 5);
    let direction = match direction {
        "in" | "out" | "both" => direction,
        _ => "both",
    };
    let options = AgentQueryOptions {
        limit: options.limit.clamp(1, MAX_LIMIT),
        budget_tokens: options.budget_tokens.max(MIN_BUDGET_TOKENS),
        include_inferred: options.include_inferred,
    };

    let target = match resolve_symbol(store, branch, query)? {
        Resolution::Exact(node) => *node,
        Resolution::Ambiguous(nodes) => {
            let total = nodes.len();
            return Ok(AgentSubgraphResponse {
                body: None,
                status: AgentStatus::Ambiguous,
                answer: format!(
                    "'{query}' matches {total} code symbols; choose a qualified symbol before traversing its neighborhood."
                ),
                query: query.to_owned(),
                branch: branch.to_owned(),
                depth,
                direction: direction.to_owned(),
                symbol: None,
                candidates: candidate_head(nodes, 5),
                relation_counts: Default::default(),
                evidence: Vec::new(),
                possible_matches: Vec::new(),
                coverage: NeighborhoodCoverage {
                    graph_nodes: 0,
                    graph_edges: 0,
                    direct_relations: 0,
                    returned: 0,
                    truncated: false,
                    confidence_mix: ConfidenceMix::default(),
                },
                next_action: Some(
                    ambiguity_next_action("get_subgraph"),
                ),
            });
        }
        Resolution::NotFound(nodes) => {
            return Ok(AgentSubgraphResponse {
                body: None,
                status: AgentStatus::NotFound,
                answer: format!("No exact code symbol matching '{query}' was found."),
                query: query.to_owned(),
                branch: branch.to_owned(),
                depth,
                direction: direction.to_owned(),
                symbol: None,
                candidates: candidate_head(nodes, 5),
                relation_counts: Default::default(),
                evidence: Vec::new(),
                possible_matches: Vec::new(),
                coverage: NeighborhoodCoverage {
                    graph_nodes: 0,
                    graph_edges: 0,
                    direct_relations: 0,
                    returned: 0,
                    truncated: false,
                    confidence_mix: ConfidenceMix::default(),
                },
                next_action: Some("Use search_code to find the exact qualified symbol.".to_owned()),
            });
        }
    };

    let target_id = target.id.as_str();
    let (graph, inferred_omitted) = if options.include_inferred {
        let graph = store.get_subgraph_by_id(branch, &target_id, depth, direction)?;
        (graph, 0)
    } else {
        store.verified_subgraph_by_id(branch, &target_id, depth, direction)?
    };
    let by_id = code_nodes(&graph.nodes);
    let mut evidence = Vec::new();
    let mut seen = HashSet::new();
    let mut counts = std::collections::BTreeMap::new();
    let mut mix = ConfidenceMix {
        inferred_omitted,
        ..Default::default()
    };

    // Strongest confidence first, so a parallel verified edge is never shadowed.
    let mut ordered: Vec<&gitcortex_core::graph::Edge> = graph.edges.iter().collect();
    ordered.sort_by_key(|edge| confidence_rank(&edge.confidence));
    for edge in ordered {
        let src = edge.src.as_str();
        let dst = edge.dst.as_str();
        let (other_id, edge_direction) = if src == target_id {
            (dst, "out")
        } else if dst == target_id {
            (src, "in")
        } else {
            continue;
        };
        if direction != "both" && direction != edge_direction {
            continue;
        }
        let Some(other) = by_id.get(&other_id) else {
            continue;
        };
        let relation = relation_label(&edge.kind, edge_direction);
        if !seen.insert((relation, other_id)) {
            continue;
        }
        *counts.entry(relation.to_owned()).or_insert(0) += 1;
        match edge.confidence {
            EdgeConfidence::Extracted => mix.extracted += 1,
            EdgeConfidence::Resolved => mix.resolved += 1,
            EdgeConfidence::Inferred => mix.inferred += 1,
        }
        evidence.push(RelationEvidence {
            relation: relation.to_owned(),
            direction: edge_direction.to_owned(),
            symbol: other.name.clone(),
            qualified_name: other.qualified_name.clone(),
            kind: other.kind.to_string(),
            file: other.file.display().to_string(),
            line: relation_line(edge_direction, edge.line, other),
            confidence: edge.confidence.to_string(),
            is_test: is_test_file(&other.file),
        });
    }
    let direct_relations = evidence.len();
    let evidence = rank_subgraph_evidence(evidence, options.limit);
    let count_summary = counts
        .iter()
        .map(|(relation, count)| format!("{relation}={count}"))
        .collect::<Vec<_>>()
        .join(", ");
    let possible_matches = if inferred_omitted > 0 {
        let direct =
            store.get_neighborhood_by_id(branch, &target_id, direction, i64::MAX as usize)?;
        possible::from_edges(
            &target,
            &direct.edges,
            &code_nodes(&direct.nodes),
            direction,
            direct_relations,
        )
    } else {
        Vec::new()
    };
    let omitted_note = omitted_note(inferred_omitted);
    let confirmed = confirmed_word(inferred_omitted);
    let answer = if count_summary.is_empty() {
        format!(
            "'{}' has no {confirmed}direct relationships in the selected direction.{omitted_note}",
            target.qualified_name
        )
    } else {
        format!(
            "{} for '{}': {count_summary}.{omitted_note}",
            if inferred_omitted > 0 {
                "Confirmed direct relationships"
            } else {
                "Direct relationships"
            },
            target.qualified_name
        )
    };
    let mut response = AgentSubgraphResponse {
        body: small_body(&target),
        status: AgentStatus::Ok,
        answer,
        query: query.to_owned(),
        branch: branch.to_owned(),
        depth,
        direction: direction.to_owned(),
        symbol: Some(to_candidate(&target)),
        candidates: Vec::new(),
        relation_counts: counts,
        evidence,
        possible_matches,
        coverage: NeighborhoodCoverage {
            graph_nodes: by_id.len(),
            graph_edges: graph.edges.len(),
            direct_relations,
            returned: 0,
            truncated: false,
            confidence_mix: mix,
        },
        next_action: omitted_next_action(inferred_omitted),
    };
    apply_subgraph_budget(&mut response, options.budget_tokens);
    Ok(response)
}

#[derive(Debug, Clone, Serialize)]
pub struct AgentSymbolContextResponse {
    pub status: AgentStatus,
    pub answer: String,
    pub query: String,
    pub branch: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub symbol: Option<SymbolCandidate>,
    /// Source of a small resolved target, so no follow-up file read is needed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub candidates: Vec<SymbolCandidate>,
    pub callers: Vec<RelationEvidence>,
    pub callees: Vec<RelationEvidence>,
    pub used_by: Vec<RelationEvidence>,
    /// Hidden name-only matches: unverified and in no count above.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub possible_matches: Vec<PossibleMatch>,
    pub coverage: Coverage,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_action: Option<String>,
}

/// 360° view of exactly one resolved symbol: direct callers, callees, and
/// type usages. Unlike the old name-based `GraphStore::symbol_context`, this
/// goes through `resolve_symbol` first so an ambiguous short name (e.g. two
/// unrelated `beginArray` methods) surfaces candidates instead of silently
/// picking one — the same ambiguity handling `find_callers`/`get_subgraph`
/// already have.
pub fn symbol_context<S: GraphStore + ?Sized>(
    store: &S,
    branch: &str,
    query: &str,
    options: AgentQueryOptions,
) -> Result<AgentSymbolContextResponse> {
    let options = AgentQueryOptions {
        limit: options.limit.clamp(1, MAX_LIMIT),
        budget_tokens: options.budget_tokens.max(MIN_BUDGET_TOKENS),
        include_inferred: options.include_inferred,
    };

    let target = match resolve_symbol(store, branch, query)? {
        Resolution::Exact(node) => *node,
        Resolution::Ambiguous(nodes) => {
            let total = nodes.len();
            return Ok(AgentSymbolContextResponse {
                body: None,
                status: AgentStatus::Ambiguous,
                answer: format!(
                    "'{query}' matches {total} code symbols; choose a qualified symbol before requesting its context."
                ),
                query: query.to_owned(),
                branch: branch.to_owned(),
                symbol: None,
                candidates: candidate_head(nodes, 5),
                callers: Vec::new(),
                callees: Vec::new(),
                used_by: Vec::new(),
                possible_matches: Vec::new(),
                coverage: Coverage {
                    total: 0,
                    returned: 0,
                    truncated: false,
                    confidence_mix: ConfidenceMix::default(),
                },
                next_action: Some(
                    ambiguity_next_action("symbol_context"),
                ),
            });
        }
        Resolution::NotFound(nodes) => {
            return Ok(AgentSymbolContextResponse {
                body: None,
                status: AgentStatus::NotFound,
                answer: format!("No exact code symbol matching '{query}' was found."),
                query: query.to_owned(),
                branch: branch.to_owned(),
                symbol: None,
                candidates: candidate_head(nodes, 5),
                callers: Vec::new(),
                callees: Vec::new(),
                used_by: Vec::new(),
                possible_matches: Vec::new(),
                coverage: Coverage {
                    total: 0,
                    returned: 0,
                    truncated: false,
                    confidence_mix: ConfidenceMix::default(),
                },
                next_action: Some("Use search_code to find the exact qualified symbol.".to_owned()),
            });
        }
    };

    let graph = store.get_subgraph_by_id(branch, &target.id.as_str(), 1, "both")?;
    let by_id = code_nodes(&graph.nodes);
    let target_id = target.id.as_str();

    let mut callers = Vec::new();
    let mut callees = Vec::new();
    let mut used_by = Vec::new();
    let mut seen = HashSet::new();
    let mut mix = ConfidenceMix::default();

    // Strongest confidence first so a parallel verified edge is never shadowed
    // by a name-only one, whichever order the store returned them in.
    let mut ordered: Vec<&gitcortex_core::graph::Edge> = graph.edges.iter().collect();
    ordered.sort_by_key(|edge| confidence_rank(&edge.confidence));
    let mut omitted_keys = HashSet::new();
    for edge in ordered {
        let src = edge.src.as_str();
        let dst = edge.dst.as_str();
        let (other_id, edge_direction) = if src == target_id {
            (dst, "out")
        } else if dst == target_id {
            (src, "in")
        } else {
            continue;
        };
        let Some(other) = by_id.get(&other_id) else {
            continue;
        };
        let bucket = match (&edge.kind, edge_direction) {
            (EdgeKind::Calls, "in") => &mut callers,
            (EdgeKind::Calls, "out") => &mut callees,
            (EdgeKind::Uses, "in") => &mut used_by,
            _ => continue,
        };
        let key = (edge.kind.to_string(), edge_direction, other_id);
        if seen.contains(&key) {
            continue;
        }
        if edge.confidence == EdgeConfidence::Inferred && !options.include_inferred {
            omitted_keys.insert(key);
            continue;
        }
        seen.insert(key);
        match edge.confidence {
            EdgeConfidence::Extracted => mix.extracted += 1,
            EdgeConfidence::Resolved => mix.resolved += 1,
            EdgeConfidence::Inferred => mix.inferred += 1,
        }
        bucket.push(RelationEvidence {
            relation: relation_label(&edge.kind, edge_direction).to_owned(),
            direction: edge_direction.to_owned(),
            symbol: other.name.clone(),
            qualified_name: other.qualified_name.clone(),
            kind: other.kind.to_string(),
            file: other.file.display().to_string(),
            line: relation_line(edge_direction, edge.line, other),
            confidence: edge.confidence.to_string(),
            is_test: is_test_file(&other.file),
        });
    }
    mix.inferred_omitted = omitted_keys.difference(&seen).count();
    let total = callers.len() + callees.len() + used_by.len();
    let possible_matches = if mix.inferred_omitted > 0 {
        let related: Vec<_> = graph
            .edges
            .iter()
            .filter(|edge| match edge.kind {
                EdgeKind::Calls => true,
                EdgeKind::Uses => edge.dst.as_str() == target_id && edge.src != edge.dst,
                _ => false,
            })
            .cloned()
            .collect();
        possible::from_edges(&target, &related, &by_id, "both", total)
    } else {
        Vec::new()
    };
    let target_file = target.file.display().to_string();
    for bucket in [&mut callers, &mut callees, &mut used_by] {
        diversify_relation_evidence(bucket, &target_file);
    }

    for bucket in [&mut callers, &mut callees, &mut used_by] {
        bucket.truncate(options.limit);
    }
    let confirmed = confirmed_word(mix.inferred_omitted);
    let answer = format!(
        "'{}' has {} {confirmed}caller(s), {} {confirmed}callee(s), {} {confirmed}usage site(s).{}",
        target.qualified_name,
        callers.len(),
        callees.len(),
        used_by.len(),
        omitted_note(mix.inferred_omitted)
    );
    let next_action = omitted_next_action(mix.inferred_omitted);
    let mut response = AgentSymbolContextResponse {
        body: small_body(&target),
        status: AgentStatus::Ok,
        answer,
        query: query.to_owned(),
        branch: branch.to_owned(),
        symbol: Some(to_candidate(&target)),
        candidates: Vec::new(),
        callers,
        callees,
        used_by,
        possible_matches,
        coverage: Coverage {
            total,
            returned: 0,
            truncated: false,
            confidence_mix: mix,
        },
        next_action,
    };
    apply_symbol_context_budget(&mut response, options.budget_tokens);
    Ok(response)
}

/// The [`SymbolView::Page`] leniencies on top of `resolve_symbol`.
fn page_resolution<S: GraphStore + ?Sized>(
    store: &S,
    branch: &str,
    query: &str,
    resolution: Resolution,
) -> Result<Resolution> {
    Ok(match resolution {
        Resolution::Ambiguous(nodes) if !query.contains("::") && !query.contains('.') => {
            match enclosing_type(&nodes) {
                Some(node) => Resolution::Exact(Box::new(node.clone())),
                None => Resolution::Ambiguous(nodes),
            }
        }
        Resolution::NotFound(near) => {
            let mut pages = store.list_all_nodes(branch)?;
            pages.retain(|n| {
                !is_code_node(n)
                    && (n.name == query || n.qualified_name == query || n.id.as_str() == query)
            });
            match pages.len() {
                0 => Resolution::NotFound(near),
                1 => Resolution::Exact(Box::new(pages.remove(0))),
                _ => Resolution::Ambiguous(pages),
            }
        }
        other => other,
    })
}

/// The one type declaration that every other homonym is a member of.
fn enclosing_type(nodes: &[Node]) -> Option<&Node> {
    let mut types = nodes.iter().filter(|n| {
        matches!(
            n.kind,
            NodeKind::Struct
                | NodeKind::Enum
                | NodeKind::Trait
                | NodeKind::Interface
                | NodeKind::TypeAlias
        )
    });
    let (Some(owner), None) = (types.next(), types.next()) else {
        return None;
    };
    // One directory rather than one file: a Go type's methods may sit in any
    // file of its package.
    let is_member = |n: &Node| {
        n.file.parent() == owner.file.parent()
            && n.qualified_name
                .strip_prefix(&owner.qualified_name)
                .is_some_and(|rest| rest.starts_with("::") || rest.starts_with('.'))
    };
    nodes
        .iter()
        .all(|n| n.id == owner.id || is_member(n))
        .then_some(owner)
}

/// Resolves `query` like `symbol_context` does and returns that definition's
/// neighbors as nodes, for surfaces that render them (wiki, viz).
pub fn select_symbol<S: GraphStore + ?Sized>(
    store: &S,
    branch: &str,
    query: &str,
    include_inferred: bool,
    view: SymbolView,
) -> Result<SymbolSelection> {
    let mut resolution = resolve_symbol(store, branch, query)?;
    if view == SymbolView::Page {
        resolution = page_resolution(store, branch, query.trim(), resolution)?;
    }
    let target = match resolution {
        Resolution::Exact(node) => *node,
        Resolution::Ambiguous(mut nodes) => {
            nodes.sort_by(rank_candidates);
            return Ok(SymbolSelection::Ambiguous(nodes));
        }
        Resolution::NotFound(nodes) => return Ok(SymbolSelection::NotFound(nodes)),
    };
    let target_id = target.id.as_str();
    let graph = store.get_subgraph_by_id(branch, &target_id, 1, "both")?;
    let by_id = code_nodes(&graph.nodes);
    let mut inferred_omitted = 0;
    let mut neighbors = |kind: EdgeKind, incoming: bool| -> Vec<Node> {
        let mut pairs: Vec<(Node, EdgeConfidence)> = graph
            .edges
            .iter()
            .filter(|edge| edge.kind == kind)
            .filter_map(|edge| {
                let (this, other) = if incoming {
                    (&edge.dst, &edge.src)
                } else {
                    (&edge.src, &edge.dst)
                };
                let node = by_id.get(&other.as_str())?;
                (this.as_str() == target_id).then(|| ((*node).clone(), edge.confidence))
            })
            .collect();
        let mut best = HashMap::new();
        let mut omitted = Vec::new();
        collect_hop(
            &target_id,
            &mut pairs,
            &mut best,
            &mut HashSet::new(),
            &mut omitted,
            include_inferred,
        );
        let omitted = HiddenVia::default().rows(omitted, 1);
        inferred_omitted += still_hidden(omitted, &best).len();
        pairs.into_iter().map(|(node, _)| node).collect()
    };
    let callers = neighbors(EdgeKind::Calls, true);
    let callees = neighbors(EdgeKind::Calls, false);
    let used_by = neighbors(EdgeKind::Uses, true);
    Ok(SymbolSelection::Resolved {
        context: Box::new(SymbolContext {
            definition: target,
            callers,
            callees,
            used_by,
        }),
        inferred_omitted,
    })
}

/// The edge line is a call site in the caller's file, so it only pairs with
/// an incoming row; an outgoing row names the callee's file and must use the
/// callee's own definition line.
pub(super) fn relation_line(direction: &str, edge_line: Option<u32>, other: &Node) -> u32 {
    match direction {
        "in" => edge_line.unwrap_or(other.span.start_line),
        _ => other.span.start_line,
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct CalleeNode {
    pub kind: String,
    pub name: String,
    pub qualified_name: String,
    pub file: String,
    pub start_line: u32,
    pub confidence: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct CalleeHop {
    pub hop: usize,
    pub callees: Vec<CalleeNode>,
}

/// Keeps the pre-GCX-7 `function`/`depth`/`hops` shape and adds resolution,
/// confidence, and coverage fields next to it.
#[derive(Debug, Clone, Serialize)]
pub struct AgentCalleesResponse {
    pub status: AgentStatus,
    pub answer: String,
    pub function: String,
    pub branch: String,
    pub depth: u8,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub symbol: Option<SymbolCandidate>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub candidates: Vec<SymbolCandidate>,
    pub hops: Vec<CalleeHop>,
    /// Hidden name-only matches: unverified and in no count above.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub possible_matches: Vec<PossibleMatch>,
    pub coverage: Coverage,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_action: Option<String>,
}

/// Callees of exactly one resolved symbol, by node ID, strongest edge first.
/// Name-only (inferred) edges are left out unless `include_inferred` is set.
pub fn find_callees<S: GraphStore + ?Sized>(
    store: &S,
    branch: &str,
    query: &str,
    depth: u8,
    options: AgentQueryOptions,
) -> Result<AgentCalleesResponse> {
    let depth = depth.clamp(1, 5);
    let limit = options.limit.clamp(1, MAX_LIMIT);
    let empty = |status, answer: String, candidates, next: Option<String>| AgentCalleesResponse {
        status,
        answer,
        function: query.to_owned(),
        branch: branch.to_owned(),
        depth,
        symbol: None,
        candidates,
        hops: Vec::new(),
        possible_matches: Vec::new(),
        coverage: Coverage {
            total: 0,
            returned: 0,
            truncated: false,
            confidence_mix: ConfidenceMix::default(),
        },
        next_action: next,
    };
    let target = match resolve_symbol(store, branch, query)? {
        Resolution::Exact(node) => *node,
        Resolution::Ambiguous(nodes) => {
            return Ok(empty(
                AgentStatus::Ambiguous,
                format!(
                    "'{query}' matches {} code symbols; choose a qualified symbol before listing callees.",
                    nodes.len()
                ),
                candidate_head(nodes, 5),
                Some(ambiguity_next_action("find_callees")),
            ));
        }
        Resolution::NotFound(nodes) => {
            return Ok(empty(
                AgentStatus::NotFound,
                format!("No exact code symbol matching '{query}' was found."),
                candidate_head(nodes, 5),
                Some("Use search_code to find the exact qualified symbol.".to_owned()),
            ));
        }
    };

    let mut best: HashMap<String, EdgeConfidence> = HashMap::new();
    let mut visited: HashSet<String> = HashSet::from([target.id.as_str()]);
    let mut omitted: Vec<Hidden> = Vec::new();
    let mut hidden_via = HiddenVia::default();
    let mut frontier = vec![target.id.as_str()];
    let mut mix = ConfidenceMix::default();
    let mut hops: Vec<Vec<(Node, EdgeConfidence)>> = Vec::new();
    for hop in 1..=depth {
        let mut pairs = Vec::new();
        let mut hop_omitted = Vec::new();
        for id in &frontier {
            let found = store.find_callees_by_id_with_confidence(branch, id)?;
            hidden_via.record(id, &found);
            pairs.extend(found);
        }
        frontier = collect_hop(
            &target.id.as_str(),
            &mut pairs,
            &mut best,
            &mut visited,
            &mut hop_omitted,
            options.include_inferred,
        );
        omitted.extend(hidden_via.rows(hop_omitted, hop));
        hops.push(pairs);
        if frontier.is_empty() {
            break;
        }
    }
    retain_strongest(&mut hops, &best);
    let hidden = still_hidden(omitted, &best);
    mix.inferred_omitted = hidden.len();

    let total: usize = hops.iter().map(Vec::len).sum();
    // Verified rows across all hops claim the budget before any inferred row.
    let mut budget = limit;
    let mut keep: Vec<Vec<bool>> = hops.iter().map(|h| vec![false; h.len()]).collect();
    for want_inferred in [false, true] {
        for (hi, pairs) in hops.iter().enumerate() {
            for (i, (_, confidence)) in pairs.iter().enumerate() {
                if budget == 0 {
                    break;
                }
                if (*confidence == EdgeConfidence::Inferred) == want_inferred {
                    keep[hi][i] = true;
                    budget -= 1;
                }
            }
        }
    }
    let hops: Vec<CalleeHop> = hops
        .into_iter()
        .zip(keep)
        .enumerate()
        .map(|(i, (pairs, keep))| {
            let callees = pairs
                .into_iter()
                .zip(keep)
                .filter(|(_, kept)| *kept)
                .map(|((node, confidence), _)| {
                    match confidence {
                        EdgeConfidence::Extracted => mix.extracted += 1,
                        EdgeConfidence::Resolved => mix.resolved += 1,
                        EdgeConfidence::Inferred => mix.inferred += 1,
                    }
                    CalleeNode {
                        kind: node.kind.to_string(),
                        name: node.name.clone(),
                        qualified_name: node.qualified_name.clone(),
                        file: node.file.display().to_string(),
                        start_line: node.span.start_line,
                        confidence: confidence.to_string(),
                    }
                })
                .collect::<Vec<_>>();
            CalleeHop {
                hop: i + 1,
                callees,
            }
        })
        .collect();
    let returned: usize = hops.iter().map(|h| h.callees.len()).sum();
    let next_action = omitted_next_action(mix.inferred_omitted);
    let target_file = target.file.display().to_string();
    Ok(AgentCalleesResponse {
        status: AgentStatus::Ok,
        answer: format!(
            "{total} {}callee(s) within {depth} hop(s) of '{}'.{}",
            confirmed_word(mix.inferred_omitted),
            target.qualified_name,
            omitted_note(mix.inferred_omitted)
        ),
        function: query.to_owned(),
        branch: branch.to_owned(),
        depth,
        symbol: Some(to_candidate(&target)),
        candidates: Vec::new(),
        hops,
        possible_matches: possible::from_hops("calls", hidden, &target_file, total),
        coverage: Coverage {
            total,
            returned,
            truncated: returned < total,
            confidence_mix: mix,
        },
        next_action,
    })
}

pub(super) fn ambiguity_next_action(tool: &str) -> String {
    format!(
        "Repeat {tool} with one candidate's qualified_name, or its node id when qualified names are identical."
    )
}

pub(super) fn omitted_next_action(omitted: usize) -> Option<String> {
    (omitted > 0).then(|| {
        "Verify name-only matches in source; include_inferred=true includes them all.".to_owned()
    })
}

/// Marks counts as confirmed-only while name-only matches are hidden.
fn confirmed_word(omitted: usize) -> &'static str {
    if omitted > 0 {
        "confirmed "
    } else {
        ""
    }
}

/// Sentence appended to an answer, also one rewritten for an unverified tree,
/// so hidden name-only edges are never silently dropped from the message.
pub fn omitted_note(omitted: usize) -> String {
    if omitted == 0 {
        String::new()
    } else {
        format!(
            " {omitted} possible match(es) by name only, unverified; include_inferred adds them."
        )
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct PathStep {
    pub symbol: String,
    /// Same as `symbol`; kept so clients of the pre-GCX-7 response still parse.
    pub name: String,
    /// Same as `line`; kept for the same reason.
    pub start_line: u32,
    pub qualified_name: String,
    pub kind: String,
    pub file: String,
    pub line: u32,
    /// Confidence of the call edge that reaches this step; absent for the start.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub confidence: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct AgentTracePathResponse {
    pub status: AgentStatus,
    pub answer: String,
    pub from: String,
    pub to: String,
    pub branch: String,
    pub found: bool,
    /// A traversal bound stopped the search: `found: false` is then
    /// "not found within the bound", not "no path".
    pub truncated: bool,
    /// No path was found, and name-only edges were not followed.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub inferred_excluded: bool,
    pub hops: usize,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub candidates: Vec<SymbolCandidate>,
    pub path: Vec<PathStep>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_action: Option<String>,
}

/// Shortest call path between exactly two resolved symbols. Both endpoints go
/// through `resolve_symbol`, so an ambiguous or unknown name returns
/// candidates instead of traversing, and traversal is by node ID so same-named
/// symbols in different modules never merge into a fabricated path.
pub fn trace_path<S: GraphStore + ?Sized>(
    store: &S,
    branch: &str,
    from: &str,
    to: &str,
    options: AgentQueryOptions,
) -> Result<AgentTracePathResponse> {
    let respond =
        |status, answer: String, candidates, path: Vec<PathStep>, next: Option<String>| {
            AgentTracePathResponse {
                status,
                answer,
                from: from.to_owned(),
                to: to.to_owned(),
                branch: branch.to_owned(),
                found: !path.is_empty(),
                truncated: false,
                inferred_excluded: false,
                hops: path.len().saturating_sub(1),
                candidates,
                path,
                next_action: next,
            }
        };

    let mut endpoints = Vec::with_capacity(2);
    for (role, query) in [("from", from), ("to", to)] {
        match resolve_symbol(store, branch, query)? {
            Resolution::Exact(node) => endpoints.push(*node),
            Resolution::Ambiguous(nodes) => {
                let total = nodes.len();
                return Ok(respond(
                    AgentStatus::Ambiguous,
                    format!(
                        "`{role}` '{query}' matches {total} code symbols; choose a qualified symbol before tracing."
                    ),
                    candidate_head(nodes, 5),
                    Vec::new(),
                    Some(ambiguity_next_action(&format!("trace_path as `{role}`"))),
                ));
            }
            Resolution::NotFound(nodes) => {
                return Ok(respond(
                    AgentStatus::NotFound,
                    format!("No exact code symbol matching `{role}` '{query}' was found."),
                    candidate_head(nodes, 5),
                    Vec::new(),
                    Some("Use search_code to find the exact qualified symbol.".to_owned()),
                ));
            }
        }
    }
    let (start, end) = (&endpoints[0], &endpoints[1]);
    let (start_id, end_id) = (start.id.as_str(), end.id.as_str());

    let outcome = store.trace_path_by_id(branch, &start_id, &end_id, options.include_inferred)?;
    if outcome.truncated {
        let mut response = respond(
            AgentStatus::Ok,
            format!(
                "Search incomplete: the traversal bound was reached before '{}' could be connected to '{}'; this is not evidence that no path exists.",
                start.qualified_name, end.qualified_name
            ),
            Vec::new(),
            Vec::new(),
            Some(
                "Narrow the endpoints (use qualified names or node ids closer together) or trace from an intermediate symbol."
                    .to_owned(),
            ),
        );
        response.truncated = true;
        response.inferred_excluded = !options.include_inferred;
        return Ok(response);
    }
    let path = outcome.path;
    if path.is_empty() {
        let max = gitcortex_core::store::TRACE_PATH_MAX_HOPS;
        let (answer, next) = if options.include_inferred {
            (
                format!(
                    "No call path from '{}' to '{}' within {max} hops.",
                    start.qualified_name, end.qualified_name
                ),
                None,
            )
        } else {
            (
                format!(
                    "No resolved call path from '{}' to '{}' within {max} hops (name-only edges excluded).",
                    start.qualified_name, end.qualified_name
                ),
                Some(
                    "Repeat with include_inferred to also follow unverified name-only call edges."
                        .to_owned(),
                ),
            )
        };
        let mut response = respond(AgentStatus::Ok, answer, Vec::new(), Vec::new(), next);
        response.inferred_excluded = !options.include_inferred;
        return Ok(response);
    }

    let steps: Vec<PathStep> = path
        .into_iter()
        .enumerate()
        .map(|(i, (node, confidence))| PathStep {
            symbol: node.name.clone(),
            name: node.name.clone(),
            start_line: node.span.start_line,
            qualified_name: node.qualified_name.clone(),
            kind: node.kind.to_string(),
            file: node.file.display().to_string(),
            line: node.span.start_line,
            confidence: (i > 0).then(|| confidence.to_string()),
        })
        .collect();
    let answer = format!(
        "{} hop(s) from '{}' to '{}'.",
        steps.len() - 1,
        start.qualified_name,
        end.qualified_name
    );
    Ok(respond(AgentStatus::Ok, answer, Vec::new(), steps, None))
}

/// Rank relation evidence so cross-file production dependents appear before
/// same-file references and tests, and round-robin across distinct files within
/// each tier so one high-fanout file cannot crowd out other dependent modules
/// when the bucket is truncated to `limit` or trimmed to `budget_tokens`.
fn diversify_relation_evidence(bucket: &mut Vec<RelationEvidence>, target_file: &str) {
    if bucket.len() <= 1 {
        return;
    }
    bucket.sort_by(|a, b| {
        (a.confidence == "inferred")
            .cmp(&(b.confidence == "inferred"))
            .then_with(|| a.is_test.cmp(&b.is_test))
            .then_with(|| (a.file == target_file).cmp(&(b.file == target_file)))
            .then_with(|| {
                confidence_label_rank(&a.confidence).cmp(&confidence_label_rank(&b.confidence))
            })
            .then_with(|| a.file.cmp(&b.file))
            .then_with(|| a.qualified_name.cmp(&b.qualified_name))
            .then_with(|| a.line.cmp(&b.line))
    });

    let mut tiers: [Vec<Vec<RelationEvidence>>; 8] = Default::default();
    let mut file_indices: [HashMap<String, usize>; 8] = Default::default();
    for item in bucket.drain(..) {
        let tier = usize::from(item.confidence == "inferred") * 4
            + usize::from(item.is_test) * 2
            + usize::from(item.file == target_file);
        if let Some(&idx) = file_indices[tier].get(&item.file) {
            tiers[tier][idx].push(item);
        } else {
            let idx = tiers[tier].len();
            file_indices[tier].insert(item.file.clone(), idx);
            tiers[tier].push(vec![item]);
        }
    }

    for groups in tiers {
        let mut queues: Vec<std::collections::VecDeque<RelationEvidence>> =
            groups.into_iter().map(Into::into).collect();
        loop {
            let mut progressed = false;
            for queue in &mut queues {
                if let Some(item) = queue.pop_front() {
                    bucket.push(item);
                    progressed = true;
                }
            }
            if !progressed {
                break;
            }
        }
    }
}

/// Rank direct relations, then greedily pick up to `limit` rows: production
/// before tests, then by relation rank; within a tier every file gets one row
/// before any file gets a second, and incoming/outgoing rows alternate.
/// Budget trimming pops from the end, so the spread survives it too.
fn rank_subgraph_evidence(
    mut evidence: Vec<RelationEvidence>,
    limit: usize,
) -> Vec<RelationEvidence> {
    evidence.sort_by(|a, b| {
        (a.confidence == "inferred")
            .cmp(&(b.confidence == "inferred"))
            .then_with(|| relation_rank(&a.relation).cmp(&relation_rank(&b.relation)))
            .then_with(|| a.is_test.cmp(&b.is_test))
            .then_with(|| {
                confidence_label_rank(&a.confidence).cmp(&confidence_label_rank(&b.confidence))
            })
            .then_with(|| a.file.cmp(&b.file))
            .then_with(|| a.qualified_name.cmp(&b.qualified_name))
    });

    let mut remaining: Vec<Option<RelationEvidence>> = evidence.into_iter().map(Some).collect();
    let mut per_file: HashMap<String, usize> = HashMap::new();
    let mut last_direction: Option<String> = None;
    let mut picked = Vec::with_capacity(limit.min(remaining.len()));
    while picked.len() < limit {
        let best = remaining
            .iter()
            .enumerate()
            .filter_map(|(idx, item)| item.as_ref().map(|item| (idx, item)))
            .min_by_key(|(idx, item)| {
                (
                    item.confidence == "inferred",
                    item.is_test,
                    relation_rank(&item.relation),
                    per_file.get(&item.file).copied().unwrap_or(0),
                    last_direction.as_deref() == Some(item.direction.as_str()),
                    *idx,
                )
            })
            .map(|(idx, _)| idx);
        let Some(item) = best.and_then(|idx| remaining[idx].take()) else {
            break;
        };
        *per_file.entry(item.file.clone()).or_insert(0) += 1;
        last_direction = Some(item.direction.clone());
        picked.push(item);
    }
    picked
}

/// Reorder single-hop caller evidence (already ordered by `rank_callers`) so
/// cross-file production callers precede same-file helpers and tests, and
/// round-robin across distinct files within each tier so one high-fanout file
/// cannot crowd out external dependents under `limit` or `budget_tokens`.
fn diversify_caller_evidence(bucket: &mut Vec<CallerEvidence>, target_file: &str) {
    if bucket.len() <= 1 {
        return;
    }

    let mut tiers: [Vec<Vec<CallerEvidence>>; 8] = Default::default();
    let mut file_indices: [HashMap<String, usize>; 8] = Default::default();
    for item in bucket.drain(..) {
        let tier = usize::from(item.confidence == "inferred") * 4
            + usize::from(item.is_test) * 2
            + usize::from(item.file == target_file);
        if let Some(&idx) = file_indices[tier].get(&item.file) {
            tiers[tier][idx].push(item);
        } else {
            let idx = tiers[tier].len();
            file_indices[tier].insert(item.file.clone(), idx);
            tiers[tier].push(vec![item]);
        }
    }

    for groups in tiers {
        let mut queues: Vec<std::collections::VecDeque<CallerEvidence>> =
            groups.into_iter().map(Into::into).collect();
        loop {
            let mut progressed = false;
            for queue in &mut queues {
                if let Some(item) = queue.pop_front() {
                    bucket.push(item);
                    progressed = true;
                }
            }
            if !progressed {
                break;
            }
        }
    }
}

/// Largest target whose source is inlined; a cut-off body would mislead, so larger ones get none.
const INLINE_BODY_MAX_LINES: u32 = 40;
/// The indexer truncates at a char boundary, so a truncated body is within 3 bytes of
/// `MAX_BODY_BYTES`; only bodies shorter than that window are provably complete.
const INLINE_BODY_MAX_BYTES: usize = MAX_BODY_BYTES - 4;

fn small_body(node: &Node) -> Option<String> {
    let lines = node.span.end_line.saturating_sub(node.span.start_line) + 1;
    let body = node.metadata.definition.body.as_str();
    // Span and body come from the same tree-sitter node, so rows match newline count.
    let body_lines = body.split('\n').count();
    (lines <= INLINE_BODY_MAX_LINES
        && !body.is_empty()
        && body.len() <= INLINE_BODY_MAX_BYTES
        && body_lines == lines as usize)
        .then(|| body.to_owned())
}

fn apply_symbol_context_budget(response: &mut AgentSymbolContextResponse, budget_tokens: usize) {
    let budget_bytes = budget_tokens.saturating_mul(4);
    loop {
        response.coverage.returned =
            response.callers.len() + response.callees.len() + response.used_by.len();
        response.coverage.truncated = response.coverage.returned < response.coverage.total;
        if serialized_json_len(response)
            .map(|len| len <= budget_bytes)
            .unwrap_or(true)
        {
            break;
        }
        match next_trim(
            response.coverage.returned,
            response.body.is_some(),
            response.possible_matches.len(),
        ) {
            Trim::Possible => drop(response.possible_matches.pop()),
            Trim::Body => response.body = None,
            Trim::Confirmed if !response.used_by.is_empty() => drop(response.used_by.pop()),
            Trim::Confirmed if !response.callees.is_empty() => drop(response.callees.pop()),
            Trim::Confirmed => drop(response.callers.pop()),
            Trim::Nothing => break,
        }
    }
}

pub(super) fn relation_label(kind: &EdgeKind, direction: &str) -> &'static str {
    match (kind, direction) {
        (EdgeKind::Calls, "out") => "calls",
        (EdgeKind::Calls, _) => "called_by",
        (EdgeKind::Uses, "out") => "uses",
        (EdgeKind::Uses, _) => "used_by",
        (EdgeKind::Implements, "out") => "implements",
        (EdgeKind::Implements, _) => "implemented_by",
        (EdgeKind::Imports, "out") => "imports",
        (EdgeKind::Imports, _) => "imported_by",
        (EdgeKind::Contains, "out") => "contains",
        (EdgeKind::Contains, _) => "contained_by",
        (EdgeKind::Inherits, "out") => "inherits",
        (EdgeKind::Inherits, _) => "inherited_by",
        (EdgeKind::References, "out") => "references",
        (EdgeKind::References, _) => "referenced_by",
        _ => "related",
    }
}

pub(super) fn relation_rank(relation: &str) -> u8 {
    match relation {
        "called_by" | "calls" => 0,
        "used_by" | "uses" => 1,
        "implemented_by" | "implements" | "inherited_by" | "inherits" => 2,
        "imported_by" | "imports" => 3,
        "contained_by" | "contains" => 4,
        _ => 5,
    }
}

fn confidence_label_rank(confidence: &str) -> u8 {
    match confidence {
        "extracted" => 0,
        "resolved" => 1,
        _ => 2,
    }
}

fn resolve_symbol<S: GraphStore + ?Sized>(
    store: &S,
    branch: &str,
    query: &str,
) -> Result<Resolution> {
    let query = query.trim();
    // A node ID (as returned in `candidates`) is the one selector that stays
    // unambiguous when several symbols share a qualified name.
    if let Ok(node_id) = gitcortex_core::graph::NodeId::try_from(query) {
        let mut by_id = store.get_nodes_by_ids(branch, &[node_id.as_str()])?;
        by_id.retain(is_code_node);
        if let Some(node) = by_id.pop() {
            return Ok(Resolution::Exact(Box::new(node)));
        }
    }
    let mut exact = store.lookup_symbol(branch, query, false)?;
    exact.retain(is_code_node);

    // A qualified query may not match `lookup_symbol`, which is intentionally
    // short-name based. Search a bounded candidate set and compare exactly.
    let mut searched = store.search_nodes(branch, query, 50)?;
    searched.retain(is_code_node);
    // Tried before the exact-name fallback below because `exact` (from
    // `lookup_symbol`) can never satisfy a qualified query: it matches on
    // bare `node.name`, and a qualified string like `Foo::bar` never equals
    // a node's short name. Without this branch, a qualified query would fall
    // straight through to `exact.len() == 0` and wrongly report NotFound
    // even when the symbol exists. A qualified query is also unambiguous
    // intent (the caller is disambiguating on purpose), so an exact
    // qualified-name match here should win outright rather than being
    // treated as one candidate among short-name matches.
    if query.contains("::") || query.contains('.') {
        // `search_nodes` is capped and substring-ranked, so an exact qualified
        // name can fall outside it; the exact short-name lookup cannot.
        let leaf = query.rsplit(['.', ':']).next().unwrap_or(query);
        let mut qualified: Vec<Node> = store
            .lookup_symbol(branch, leaf, false)?
            .into_iter()
            .chain(searched.iter().cloned())
            .filter(|node| is_code_node(node) && node.qualified_name.eq_ignore_ascii_case(query))
            .collect();
        dedup_nodes(&mut qualified);
        // `Client.Run` and `Client.run` can coexist; exact spelling decides.
        if qualified.iter().any(|node| node.qualified_name == query) {
            qualified.retain(|node| node.qualified_name == query);
        }
        if qualified.len() == 1 {
            return Ok(Resolution::Exact(Box::new(qualified[0].clone())));
        }
        if qualified.len() > 1 {
            return Ok(Resolution::Ambiguous(qualified));
        }
    }

    // Falls through here for unqualified queries (or a qualified query with
    // zero exact qualified-name matches, e.g. it doesn't match this branch's
    // case-sensitivity/whitespace assumptions): resolve by bare short name
    // instead, deduping so the same symbol isn't reported as ambiguous
    // against itself.
    dedup_nodes(&mut exact);
    match exact.len() {
        1 => Ok(Resolution::Exact(Box::new(exact.remove(0)))),
        n if n > 1 => Ok(Resolution::Ambiguous(exact)),
        _ => {
            searched.sort_by(rank_candidates);
            dedup_nodes(&mut searched);
            Ok(Resolution::NotFound(searched))
        }
    }
}

fn is_code_node(node: &Node) -> bool {
    node.kind.is_code()
}

fn code_nodes(nodes: &[Node]) -> HashMap<String, &Node> {
    nodes
        .iter()
        .filter(|node| is_code_node(node))
        .map(|node| (node.id.as_str(), node))
        .collect()
}

fn dedup_nodes(nodes: &mut Vec<Node>) {
    let mut seen = HashSet::new();
    nodes.retain(|node| seen.insert(node.id.as_str()));
}

pub(super) fn candidate_head(mut nodes: Vec<Node>, limit: usize) -> Vec<SymbolCandidate> {
    nodes.sort_by(rank_candidates);
    nodes
        .into_iter()
        .take(limit)
        .map(|n| to_candidate(&n))
        .collect()
}

fn rank_candidates(a: &Node, b: &Node) -> std::cmp::Ordering {
    candidate_rank(a)
        .cmp(&candidate_rank(b))
        .then_with(|| a.file.cmp(&b.file))
        .then_with(|| a.qualified_name.cmp(&b.qualified_name))
}

fn candidate_rank(node: &Node) -> (u8, u8) {
    let test = is_test_file(&node.file) as u8;
    let visibility = match node.metadata.visibility {
        Visibility::Pub => 0,
        Visibility::PubCrate => 1,
        Visibility::Private => 2,
    };
    (test, visibility)
}

/// Sorts one hop strongest-first and drops rows already held at equal or
/// stronger confidence. A node first reached by a name-only edge stays
/// eligible for a later verified edge; only first-time nodes extend the
/// frontier. Returns the next frontier.
fn collect_hop(
    target_id: &str,
    pairs: &mut Vec<(Node, EdgeConfidence)>,
    best: &mut HashMap<String, EdgeConfidence>,
    visited: &mut HashSet<String>,
    omitted: &mut Vec<Node>,
    include_inferred: bool,
) -> Vec<String> {
    pairs.sort_by(rank_callers);
    let mut next = Vec::new();
    pairs.retain(|(node, confidence)| {
        let id = node.id.as_str();
        if id == target_id {
            return false;
        }
        if *confidence == EdgeConfidence::Inferred && !include_inferred {
            omitted.push(node.clone());
            return false;
        }
        if best
            .get(&id)
            .is_some_and(|held| confidence_rank(held) <= confidence_rank(confidence))
        {
            return false;
        }
        best.insert(id.clone(), *confidence);
        if visited.insert(id.clone()) {
            next.push(id);
        }
        true
    });
    next
}

/// Remembers which confirmed symbol a hidden edge hangs off.
#[derive(Default)]
struct HiddenVia {
    /// Qualified names of the confirmed nodes found so far.
    names: HashMap<String, String>,
    /// Hidden node → name of the confirmed node next to it.
    via: HashMap<String, String>,
}

impl HiddenVia {
    fn record(&mut self, from: &str, found: &[(Node, EdgeConfidence)]) {
        let via = self.names.get(from).cloned();
        for (node, confidence) in found {
            let id = node.id.as_str();
            if *confidence != EdgeConfidence::Inferred {
                self.names.insert(id, node.qualified_name.clone());
            } else if let Some(via) = &via {
                self.via.entry(id).or_insert_with(|| via.clone());
            }
        }
    }

    fn rows(&self, nodes: Vec<Node>, hop: u8) -> Vec<Hidden> {
        nodes
            .into_iter()
            .map(|node| Hidden {
                via: (hop > 1)
                    .then(|| self.via.get(&node.id.as_str()).cloned())
                    .flatten(),
                node,
                hop,
            })
            .collect()
    }
}

/// Nodes seen only through hidden name-only edges, once each at their nearest hop.
fn still_hidden(omitted: Vec<Hidden>, best: &HashMap<String, EdgeConfidence>) -> Vec<Hidden> {
    let mut seen = HashSet::new();
    omitted
        .into_iter()
        .filter(|hidden| {
            let id = hidden.node.id.as_str();
            !best.contains_key(&id) && seen.insert(id)
        })
        .collect()
}

/// Drops earlier name-only rows whose node later gained a verified edge.
fn retain_strongest(
    hops: &mut [Vec<(Node, EdgeConfidence)>],
    best: &HashMap<String, EdgeConfidence>,
) {
    for pairs in hops {
        pairs.retain(|(node, confidence)| best.get(&node.id.as_str()) == Some(confidence));
    }
}

fn rank_callers(
    (a, ac): &(Node, EdgeConfidence),
    (b, bc): &(Node, EdgeConfidence),
) -> std::cmp::Ordering {
    confidence_rank(ac)
        .cmp(&confidence_rank(bc))
        .then_with(|| candidate_rank(a).cmp(&candidate_rank(b)))
        .then_with(|| a.file.cmp(&b.file))
        .then_with(|| a.qualified_name.cmp(&b.qualified_name))
}

/// Confidence-weighted risk band for a caller set, given its `EdgeConfidence`
/// mix. Shared by symbol impact and exact-revision blast radius. Keep the
/// visualizer's copy aligned with these thresholds.
///
/// Score = extracted*1.0 + resolved*0.6 + inferred*0.3 — an `Inferred` edge
/// (unqualified name match only) counts for less than a `Resolved` edge
/// (import-verified), which counts for less than an `Extracted` edge
/// (directly observed). This replaces bucketing on raw `evidence.len()`,
/// which weighted a heuristic guess the same as an AST-certain call.
///
/// Threshold reasoning:
/// - LOW/MEDIUM boundary (score < 3.0 / < 11.0) is unchanged from the old
///   raw-count thresholds (0-2 / 3-10). Extracted weight is 1.0, so an
///   all-extracted mix scores exactly its raw count — today's behavior for
///   small, high-confidence findings (e.g. 3 extracted callers is still
///   MEDIUM) is preserved exactly.
/// - HIGH/CRITICAL boundary is widened from the old 31 to 350. The old
///   threshold was calibrated for raw counts, where every caller counted
///   equally; it's too low once `Inferred` (weight 0.3) callers are
///   discounted. The spike's worked example — Django's `QuerySet.filter`,
///   1085 total callers (4 `Extracted`, 1081 `Inferred`) — scores 328.3
///   under this formula. 350 was chosen so this real-world, evidence-poor
///   case lands HIGH rather than CRITICAL, while a similarly large finding
///   backed by materially more confident evidence (e.g. 50+ `Extracted`/
///   `Resolved` callers on top of a large `Inferred` tail) still clears
///   into CRITICAL.
pub(super) fn weighted_risk_band(
    extracted: usize,
    resolved: usize,
    inferred: usize,
) -> (f64, &'static str) {
    let score = extracted as f64 + resolved as f64 * 0.6 + inferred as f64 * 0.3;
    let band = if score < 3.0 {
        "LOW"
    } else if score < 11.0 {
        "MEDIUM"
    } else if score < 350.0 {
        "HIGH"
    } else {
        "CRITICAL"
    };
    (score, band)
}

fn to_candidate(node: &Node) -> SymbolCandidate {
    SymbolCandidate {
        id: node.id.as_str(),
        name: node.name.clone(),
        qualified_name: node.qualified_name.clone(),
        kind: node.kind.to_string(),
        file: node.file.display().to_string(),
        start_line: node.span.start_line,
        visibility: node.metadata.visibility.to_string(),
    }
}

fn to_evidence(node: Node, confidence: EdgeConfidence, hop: u8) -> CallerEvidence {
    CallerEvidence {
        hop,
        symbol: node.name.clone(),
        qualified_name: node.qualified_name.clone(),
        kind: node.kind.to_string(),
        file: node.file.display().to_string(),
        line: node.span.start_line,
        signature: sig_line(&node),
        confidence: confidence.to_string(),
        is_test: is_test_file(&node.file),
    }
}

fn apply_search_budget(response: &mut AgentSearchResponse, budget_tokens: usize) -> Result<()> {
    let budget_bytes = budget_tokens.saturating_mul(4);
    let mut compaction_stage = 0;
    loop {
        response.coverage.returned = response.evidence.len();
        let next = response.coverage.offset + response.coverage.returned;
        response.coverage.truncated = next < response.coverage.total;
        response.coverage.next_offset = response.coverage.truncated.then_some(next);
        response.next_action = response
            .coverage
            .next_offset
            .map(|offset| format!("Request the next search page with offset={offset}."));

        let over_budget = serde_json::to_vec(response)
            .map_err(|error| GitCortexError::Config(error.to_string()))?
            .len()
            > budget_bytes;
        if !over_budget {
            return Ok(());
        }
        if response.evidence.len() == 1 && compaction_stage == 0 {
            let item = &mut response.evidence[0];
            item.signature.clear();
            item.doc = None;
            item.symbol = truncate_utf8_bytes(std::mem::take(&mut item.symbol), 64);
            item.qualified_name = truncate_utf8_bytes(std::mem::take(&mut item.qualified_name), 64);
            item.kind = truncate_utf8_bytes(std::mem::take(&mut item.kind), 16);
            item.file = truncate_utf8_bytes(std::mem::take(&mut item.file), 64);
            response.answer = truncate_utf8_bytes(std::mem::take(&mut response.answer), 128);
            response.query = truncate_utf8_bytes(std::mem::take(&mut response.query), 64);
            compaction_stage = 1;
            continue;
        }
        if response.evidence.len() == 1 && compaction_stage == 1 {
            let item = &mut response.evidence[0];
            item.symbol.clear();
            item.qualified_name.clear();
            item.kind.clear();
            item.file.clear();
            item.signature.clear();
            item.doc = None;
            response.answer.clear();
            response.query.clear();
            compaction_stage = 2;
            continue;
        }
        if response.evidence.len() <= 1 {
            return Err(GitCortexError::Config(
                "search response metadata exceeds the minimum response budget".to_owned(),
            ));
        }
        response.evidence.pop();
    }
}

fn truncate_utf8_bytes(mut value: String, limit: usize) -> String {
    if value.len() <= limit {
        value
    } else {
        let mut end = limit;
        while !value.is_char_boundary(end) {
            end -= 1;
        }
        value.truncate(end);
        value
    }
}

struct ByteCounter(usize);

impl std::io::Write for ByteCounter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0 = self.0.saturating_add(buf.len());
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn serialized_json_len<T: Serialize + ?Sized>(value: &T) -> Option<usize> {
    let mut counter = ByteCounter(0);
    serde_json::to_writer(&mut counter, value).ok()?;
    Some(counter.0)
}

fn fits_byte_budget<T: Serialize + ?Sized>(
    value: &T,
    budget_bytes: usize,
    trailing_bytes: usize,
) -> bool {
    serialized_json_len(value)
        .map(|len| len.saturating_add(trailing_bytes) <= budget_bytes)
        .unwrap_or(true)
}

fn truncate_json_string_field(
    object: &mut serde_json::Map<String, serde_json::Value>,
    key: &str,
    limit: usize,
) {
    if let Some(serde_json::Value::String(value)) = object.get_mut(key) {
        let taken = std::mem::take(value);
        *value = truncate_utf8_bytes(taken, limit);
    }
}

fn clear_json_string_field(object: &mut serde_json::Map<String, serde_json::Value>, key: &str) {
    if let Some(serde_json::Value::String(value)) = object.get_mut(key) {
        value.clear();
    }
}

/// Enforce `budget_tokens` (`payload_bytes <= budget_tokens * 4`, equivalently
/// `(payload_bytes + 3) / 4 <= budget_tokens`) against the final serialized
/// JSON object AFTER wrapper metadata (such as `index`, `evidence_complete`,
/// `graph_generation`, and `warning`) has been injected.
///
/// `trailing_bytes` accounts for framing added by the caller when writing the
/// payload (e.g. `1` for the trailing newline emitted by CLI `println!`, `0`
/// for MCP JSON strings).
pub fn enforce_envelope_budget(
    data: &mut serde_json::Map<String, serde_json::Value>,
    budget_tokens: usize,
    trailing_bytes: usize,
) {
    let budget_bytes = budget_tokens.max(MIN_BUDGET_TOKENS).saturating_mul(4);
    if fits_byte_budget(data, budget_bytes, trailing_bytes) {
        return;
    }
    let is_search = data.get("evidence").and_then(|v| v.as_array()).is_some()
        && data.get("coverage").and_then(|c| c.get("offset")).is_some();

    if is_search {
        let offset = data
            .get("coverage")
            .and_then(|c| c.get("offset"))
            .and_then(|v| v.as_u64())
            .unwrap_or(0) as usize;
        let total = data
            .get("coverage")
            .and_then(|c| c.get("total"))
            .and_then(|v| v.as_u64())
            .unwrap_or(0) as usize;
        let mut compaction_stage = 0u8;
        loop {
            let returned = data
                .get("evidence")
                .and_then(|v| v.as_array())
                .map_or(0, Vec::len);
            let next = offset.saturating_add(returned);
            let truncated = next < total;
            if let Some(cov) = data.get_mut("coverage").and_then(|v| v.as_object_mut()) {
                cov.insert("returned".to_owned(), serde_json::json!(returned));
                cov.insert("truncated".to_owned(), serde_json::json!(truncated));
                if truncated {
                    cov.insert("next_offset".to_owned(), serde_json::json!(next));
                } else {
                    cov.remove("next_offset");
                }
            }
            if truncated {
                data.insert(
                    "next_action".to_owned(),
                    serde_json::json!(format!("Request the next search page with offset={next}.")),
                );
            } else if total > 0 {
                data.remove("next_action");
            }

            if fits_byte_budget(data, budget_bytes, trailing_bytes) {
                return;
            }

            if returned > 1 {
                if let Some(ev) = data.get_mut("evidence").and_then(|v| v.as_array_mut()) {
                    ev.pop();
                }
                continue;
            }
            if returned == 1 && compaction_stage == 0 {
                if let Some(item) = data
                    .get_mut("evidence")
                    .and_then(|v| v.as_array_mut())
                    .and_then(|ev| ev.first_mut())
                    .and_then(|v| v.as_object_mut())
                {
                    clear_json_string_field(item, "signature");
                    item.remove("doc");
                    truncate_json_string_field(item, "symbol", 64);
                    truncate_json_string_field(item, "qualified_name", 64);
                    truncate_json_string_field(item, "kind", 16);
                    truncate_json_string_field(item, "file", 64);
                }
                truncate_json_string_field(data, "answer", 128);
                truncate_json_string_field(data, "query", 64);
                compaction_stage = 1;
                continue;
            }
            if returned == 1 && compaction_stage == 1 {
                if let Some(item) = data
                    .get_mut("evidence")
                    .and_then(|v| v.as_array_mut())
                    .and_then(|ev| ev.first_mut())
                    .and_then(|v| v.as_object_mut())
                {
                    clear_json_string_field(item, "symbol");
                    clear_json_string_field(item, "qualified_name");
                    clear_json_string_field(item, "kind");
                    clear_json_string_field(item, "file");
                    clear_json_string_field(item, "signature");
                    item.remove("doc");
                }
                clear_json_string_field(data, "answer");
                clear_json_string_field(data, "query");
                compaction_stage = 2;
                continue;
            }
            return;
        }
    }

    if data.get("evidence").and_then(|v| v.as_array()).is_some() {
        let total = data
            .get("coverage")
            .and_then(|c| c.get("total").or_else(|| c.get("direct_relations")))
            .and_then(|v| v.as_u64())
            .unwrap_or(0) as usize;
        loop {
            let returned = data
                .get("evidence")
                .and_then(|v| v.as_array())
                .map_or(0, Vec::len);
            if let Some(cov) = data.get_mut("coverage").and_then(|v| v.as_object_mut()) {
                cov.insert("returned".to_owned(), serde_json::json!(returned));
                cov.insert("truncated".to_owned(), serde_json::json!(returned < total));
            }
            if fits_byte_budget(data, budget_bytes, trailing_bytes)
                || !trim_envelope(data, returned, &["evidence"])
            {
                return;
            }
        }
    }

    if data.get("callers").and_then(|v| v.as_array()).is_some()
        && data.get("callees").and_then(|v| v.as_array()).is_some()
        && data.get("used_by").and_then(|v| v.as_array()).is_some()
    {
        let total = data
            .get("coverage")
            .and_then(|c| c.get("total"))
            .and_then(|v| v.as_u64())
            .unwrap_or(0) as usize;
        loop {
            let callers_len = data
                .get("callers")
                .and_then(|v| v.as_array())
                .map_or(0, Vec::len);
            let callees_len = data
                .get("callees")
                .and_then(|v| v.as_array())
                .map_or(0, Vec::len);
            let used_by_len = data
                .get("used_by")
                .and_then(|v| v.as_array())
                .map_or(0, Vec::len);
            let returned = callers_len + callees_len + used_by_len;
            if let Some(cov) = data.get_mut("coverage").and_then(|v| v.as_object_mut()) {
                cov.insert("returned".to_owned(), serde_json::json!(returned));
                cov.insert("truncated".to_owned(), serde_json::json!(returned < total));
            }
            if fits_byte_budget(data, budget_bytes, trailing_bytes)
                || !trim_envelope(data, returned, &["used_by", "callees", "callers"])
            {
                return;
            }
        }
    }
}

/// Drops one item from an over-budget envelope; confirmed rows go from the
/// first non-empty list in `confirmed_keys`. Returns false when nothing is left.
fn trim_envelope(
    data: &mut serde_json::Map<String, serde_json::Value>,
    confirmed: usize,
    confirmed_keys: &[&str],
) -> bool {
    let possible = data
        .get("possible_matches")
        .and_then(|v| v.as_array())
        .map_or(0, Vec::len);
    if possible > 0 && hint_is_redundant(data) && data.remove("next").is_some() {
        return true;
    }
    let has_body = data.contains_key("body");
    let mut pop = |key: &str| {
        data.get_mut(key)
            .and_then(|v| v.as_array_mut())
            .and_then(Vec::pop)
            .is_some()
    };
    match next_trim(confirmed, has_body, possible) {
        Trim::Possible if possible == 1 => data.remove("possible_matches").is_some(),
        Trim::Possible => pop("possible_matches"),
        Trim::Body => data.remove("body").is_some(),
        Trim::Confirmed => confirmed_keys.iter().any(|key| pop(key)),
        Trim::Nothing => false,
    }
}

fn apply_subgraph_budget(response: &mut AgentSubgraphResponse, budget_tokens: usize) {
    let budget_bytes = budget_tokens.saturating_mul(4);
    loop {
        response.coverage.returned = response.evidence.len();
        response.coverage.truncated =
            response.coverage.returned < response.coverage.direct_relations;
        if fits_byte_budget(response, budget_bytes, 0) {
            break;
        }
        match next_trim(
            response.evidence.len(),
            response.body.is_some(),
            response.possible_matches.len(),
        ) {
            Trim::Possible => drop(response.possible_matches.pop()),
            Trim::Body => response.body = None,
            Trim::Confirmed => drop(response.evidence.pop()),
            Trim::Nothing => break,
        }
    }
}

fn apply_budget(response: &mut AgentCallersResponse, budget_tokens: usize) {
    let budget_bytes = budget_tokens.saturating_mul(4);
    loop {
        response.coverage.returned = response.evidence.len();
        response.coverage.truncated = response.coverage.returned < response.coverage.total;
        if fits_byte_budget(response, budget_bytes, 0) {
            break;
        }
        match next_trim(
            response.evidence.len(),
            false,
            response.possible_matches.len(),
        ) {
            Trim::Possible => drop(response.possible_matches.pop()),
            Trim::Confirmed => drop(response.evidence.pop()),
            Trim::Body | Trim::Nothing => break,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gitcortex_core::schema::NodeKind;

    #[test]
    fn context_budget_drops_inline_body_before_evidence() {
        let relation = |i: u32| RelationEvidence {
            relation: "called_by".to_owned(),
            direction: "in".to_owned(),
            symbol: format!("caller_{i}"),
            qualified_name: format!("mod::caller_{i}"),
            kind: "function".to_owned(),
            file: "src/a.rs".to_owned(),
            line: i,
            confidence: "resolved".to_owned(),
            is_test: false,
        };
        let mut ctx = AgentSymbolContextResponse {
            status: AgentStatus::Ok,
            answer: String::new(),
            query: "target".to_owned(),
            branch: "main".to_owned(),
            symbol: None,
            body: Some("x".repeat(3000)),
            candidates: Vec::new(),
            callers: (0..3).map(relation).collect(),
            callees: Vec::new(),
            used_by: Vec::new(),
            possible_matches: Vec::new(),
            coverage: Coverage {
                total: 3,
                returned: 0,
                truncated: false,
                confidence_mix: ConfidenceMix::default(),
            },
            next_action: None,
        };
        apply_symbol_context_budget(&mut ctx, MIN_BUDGET_TOKENS);
        assert!(ctx.body.is_none());
        assert_eq!(ctx.callers.len(), 3);
    }

    fn node_with_body(start_line: u32, end_line: u32, body: String) -> Node {
        let metadata = gitcortex_core::graph::NodeMetadata {
            definition: gitcortex_core::graph::DefinitionText {
                body,
                ..Default::default()
            },
            ..Default::default()
        };
        Node {
            id: gitcortex_core::graph::NodeId::new(),
            kind: NodeKind::Function,
            name: "target".to_owned(),
            qualified_name: "mod::target".to_owned(),
            file: std::path::PathBuf::from("src/a.rs"),
            span: gitcortex_core::graph::Span {
                start_line,
                end_line,
            },
            metadata,
        }
    }

    #[test]
    fn small_body_skips_body_at_indexer_truncation_cap() {
        let line = format!("{}\n", "x".repeat(68));
        let mut body = line.repeat(30);
        body.truncate(MAX_BODY_BYTES - 1);
        body.push('}');
        assert_eq!(body.len(), MAX_BODY_BYTES);
        let lines = body.split('\n').count() as u32;
        assert!(lines <= INLINE_BODY_MAX_LINES);
        assert!(small_body(&node_with_body(10, 10 + lines - 1, body)).is_none());
    }

    #[test]
    fn small_body_inlines_small_complete_body() {
        let body = "fn target() {\n    1\n}".to_owned();
        let node = node_with_body(5, 7, body.clone());
        assert_eq!(small_body(&node), Some(body));
    }

    #[test]
    fn small_body_skips_body_shorter_than_span() {
        let body = "fn target() {\n    1\n}".to_owned();
        assert!(small_body(&node_with_body(5, 20, body)).is_none());
    }

    #[test]
    fn top_files_lists_each_file_once_in_rank_order() {
        let hit = |file: &str| SearchEvidence {
            symbol: String::new(),
            qualified_name: String::new(),
            kind: String::new(),
            file: file.to_owned(),
            line: 1,
            end_line: 1,
            signature: String::new(),
            doc: None,
            score: 0,
        };
        let evidence = [
            hit("sessions.py"),
            hit("sessions.py"),
            hit("api.py"),
            hit("sessions.py"),
            hit("models.py"),
            hit("utils.py"),
        ];
        assert_eq!(top_files(&evidence), "sessions.py, api.py, models.py");
    }

    #[test]
    fn test_file_detection_covers_supported_languages() {
        for path in [
            "tests/api.rs",
            "src/api_test.go",
            "src/api.test.ts",
            "src/__tests__/api.tsx",
            "src/ApiTest.java",
        ] {
            assert!(
                is_test_file(std::path::Path::new(path)),
                "expected test path: {path}"
            );
        }
        assert!(!is_test_file(std::path::Path::new("src/api.rs")));
    }

    #[test]
    fn confidence_order_is_strongest_first() {
        assert!(
            confidence_rank(&EdgeConfidence::Extracted)
                < confidence_rank(&EdgeConfidence::Resolved)
        );
        assert!(
            confidence_rank(&EdgeConfidence::Resolved) < confidence_rank(&EdgeConfidence::Inferred)
        );
    }

    #[test]
    fn weighted_risk_band_preserves_uniform_extracted_bands() {
        // extracted weight is 1.0, so an all-extracted mix scores exactly the
        // raw count — today's LOW/MEDIUM boundary at count 3 must not move.
        assert_eq!(weighted_risk_band(0, 0, 0).1, "LOW");
        assert_eq!(weighted_risk_band(2, 0, 0).1, "LOW");
        assert_eq!(weighted_risk_band(3, 0, 0), (3.0, "MEDIUM"));
        assert_eq!(weighted_risk_band(10, 0, 0).1, "MEDIUM");
        assert_eq!(weighted_risk_band(11, 0, 0).1, "HIGH");
    }

    #[test]
    fn weighted_risk_band_uniform_inferred_needs_far_more_evidence() {
        // inferred weight is 0.3, so it takes ~3.3x the raw count of an
        // all-extracted mix to reach the same band.
        assert_eq!(weighted_risk_band(0, 0, 3).1, "LOW"); // score 0.9
        assert_eq!(weighted_risk_band(0, 0, 10).1, "MEDIUM"); // score 3.0
        assert_eq!(weighted_risk_band(0, 0, 40).1, "HIGH"); // score 12.0
        assert_eq!(weighted_risk_band(0, 0, 1200).1, "CRITICAL"); // score 360.0
    }

    #[test]
    fn weighted_risk_band_mixed_django_worked_example_is_not_critical() {
        // Spike's worked example: 1085 total callers (4 extracted, 0
        // resolved, 1081 inferred) for Django's QuerySet.filter. Raw-count
        // bucketing put this at CRITICAL (31+); weighted, the confident
        // evidence is only 4 callers and the score lands at HIGH, not
        // CRITICAL.
        let (score, band) = weighted_risk_band(4, 0, 1081);
        assert!((score - 328.3).abs() < 0.01, "score was {score}");
        assert_eq!(band, "HIGH");
        assert_ne!(band, "CRITICAL");
    }

    #[test]
    fn weighted_risk_band_mixed_case_medium() {
        // 3 extracted + 3 inferred = 3.0 + 0.9 = 3.9 -> MEDIUM, distinct from
        // an all-extracted 3 which also lands MEDIUM but with a lower score.
        let (score, band) = weighted_risk_band(3, 0, 3);
        assert!((score - 3.9).abs() < 0.001);
        assert_eq!(band, "MEDIUM");
    }

    fn realistic_index_envelope() -> serde_json::Value {
        serde_json::json!({
            "branch": "gcx-bench",
            "checkout_branch": "gcx-bench",
            "checkout_revision": "227381db0ee83dfa4341f1e27ff9617c0f5ad992",
            "indexed_revision": "227381db0ee83dfa4341f1e27ff9617c0f5ad992",
            "next_action": "Verify source and tests; ignored, oversized, unsupported, and dynamic code can be absent from the static graph.",
            "state": "ready",
            "target_revision": "227381db0ee83dfa4341f1e27ff9617c0f5ad992",
            "working_tree_verified": true
        })
    }

    #[test]
    fn enforce_envelope_budget_caps_callers_subgraph_context_and_search() {
        // 1. Callers (mirrors ripgrep-impact-line-number at 1200 tokens)
        let mut callers = AgentCallersResponse {
            status: AgentStatus::Ok,
            answer:
                "55 caller(s) within 2 hop(s) of 'crate::Searcher::line_number' — change risk HIGH."
                    .to_owned(),
            query: "crate::Searcher::line_number".to_owned(),
            branch: "gcx-bench".to_owned(),
            depth: 2,
            risk_level: "HIGH".to_owned(),
            symbol: Some(SymbolCandidate {
                id: "8f103bfc-34b8-509d-9899-c2bee5a7be97".to_owned(),
                name: "line_number".to_owned(),
                qualified_name: "crate::Searcher::line_number".to_owned(),
                kind: "method".to_owned(),
                file: "crates/searcher/src/searcher/mod.rs".to_owned(),
                start_line: 857,
                visibility: "pub".to_owned(),
            }),
            candidates: Vec::new(),
            possible_matches: Vec::new(),
            evidence: (0..25)
                .map(|i| CallerEvidence {
                    hop: 1,
                    symbol: format!("caller_{i}"),
                    qualified_name: format!("crate::tests::caller_{i}"),
                    kind: "function".to_owned(),
                    file: "crates/searcher/src/searcher/glue.rs".to_owned(),
                    line: 100 + i as u32,
                    signature: format!("fn caller_{i}(arg: &Searcher) -> Result<()>"),
                    confidence: "inferred".to_owned(),
                    is_test: false,
                })
                .collect(),
            coverage: Coverage {
                total: 55,
                returned: 0,
                truncated: false,
                confidence_mix: ConfidenceMix {
                    extracted: 1,
                    resolved: 0,
                    inferred: 54,
                    inferred_omitted: 0,
                },
            },
            next_action: None,
        };
        apply_budget(&mut callers, 1200);
        let mut map = serde_json::to_value(&callers)
            .unwrap()
            .as_object()
            .unwrap()
            .clone();
        map.insert("index".to_owned(), realistic_index_envelope());
        map.insert("evidence_complete".to_owned(), serde_json::json!(true));
        enforce_envelope_budget(&mut map, 1200, 1);
        let payload_bytes = serde_json::Value::Object(map.clone()).to_string().len() + 1;
        assert!(
            payload_bytes.div_ceil(4) <= 1200,
            "callers payload_bytes={payload_bytes} exceeded 1200 tokens"
        );
        let returned = map["evidence"].as_array().unwrap().len();
        assert!(returned >= 1, "minimum evidence must be preserved");
        assert_eq!(map["coverage"]["returned"], returned);
        assert_eq!(map["coverage"]["truncated"], true);

        // 2. Subgraph at 400 tokens
        let mut subgraph = AgentSubgraphResponse {
            body: None,
            status: AgentStatus::Ok,
            answer: "Direct relationships for 'Session': contains=19, used_by=2.".to_owned(),
            query: "Session".to_owned(),
            branch: "gcx-bench".to_owned(),
            depth: 1,
            direction: "both".to_owned(),
            symbol: Some(SymbolCandidate {
                id: "b8d887e9-4024-5f40-8ea7-afb08316e499".to_owned(),
                name: "Session".to_owned(),
                qualified_name: "Session".to_owned(),
                kind: "struct".to_owned(),
                file: "src/requests/sessions.py".to_owned(),
                start_line: 395,
                visibility: "pub".to_owned(),
            }),
            candidates: Vec::new(),
            relation_counts: std::collections::BTreeMap::from([
                ("contains".to_owned(), 19),
                ("used_by".to_owned(), 2),
            ]),
            possible_matches: Vec::new(),
            evidence: (0..12)
                .map(|i| RelationEvidence {
                    relation: if i == 0 { "used_by" } else { "contains" }.to_owned(),
                    direction: if i == 0 { "in" } else { "out" }.to_owned(),
                    symbol: format!("method_{i}"),
                    qualified_name: format!("Session.method_{i}"),
                    kind: "method".to_owned(),
                    file: "src/requests/sessions.py".to_owned(),
                    line: 400 + i as u32,
                    confidence: "extracted".to_owned(),
                    is_test: false,
                })
                .collect(),
            coverage: NeighborhoodCoverage {
                graph_nodes: 277,
                graph_edges: 1539,
                direct_relations: 21,
                returned: 0,
                truncated: false,
                confidence_mix: ConfidenceMix::default(),
            },
            next_action: None,
        };
        apply_subgraph_budget(&mut subgraph, 400);
        let mut map = serde_json::to_value(&subgraph)
            .unwrap()
            .as_object()
            .unwrap()
            .clone();
        map.insert("index".to_owned(), realistic_index_envelope());
        map.insert("evidence_complete".to_owned(), serde_json::json!(true));
        enforce_envelope_budget(&mut map, 400, 1);
        let payload_bytes = serde_json::Value::Object(map.clone()).to_string().len() + 1;
        assert!(
            payload_bytes.div_ceil(4) <= 400,
            "subgraph payload_bytes={payload_bytes} exceeded 400 tokens"
        );
        let returned = map["evidence"].as_array().unwrap().len();
        assert!(returned >= 1);
        assert_eq!(map["coverage"]["returned"], returned);
        assert_eq!(map["coverage"]["truncated"], true);

        // 3. SymbolContext at 800 tokens
        let mut ctx = AgentSymbolContextResponse {
            body: None,
            status: AgentStatus::Ok,
            answer: "'Session' has 10 caller(s), 5 callee(s), 5 usage site(s).".to_owned(),
            query: "Session".to_owned(),
            branch: "gcx-bench".to_owned(),
            symbol: None,
            candidates: Vec::new(),
            callers: (0..10)
                .map(|i| RelationEvidence {
                    relation: "called_by".to_owned(),
                    direction: "in".to_owned(),
                    symbol: format!("caller_{i}"),
                    qualified_name: format!("mod::caller_{i}"),
                    kind: "function".to_owned(),
                    file: "src/caller.rs".to_owned(),
                    line: 10 + i as u32,
                    confidence: "resolved".to_owned(),
                    is_test: false,
                })
                .collect(),
            callees: (0..5)
                .map(|i| RelationEvidence {
                    relation: "calls".to_owned(),
                    direction: "out".to_owned(),
                    symbol: format!("callee_{i}"),
                    qualified_name: format!("mod::callee_{i}"),
                    kind: "function".to_owned(),
                    file: "src/callee.rs".to_owned(),
                    line: 10 + i as u32,
                    confidence: "resolved".to_owned(),
                    is_test: false,
                })
                .collect(),
            possible_matches: Vec::new(),
            used_by: (0..5)
                .map(|i| RelationEvidence {
                    relation: "used_by".to_owned(),
                    direction: "in".to_owned(),
                    symbol: format!("user_{i}"),
                    qualified_name: format!("mod::user_{i}"),
                    kind: "function".to_owned(),
                    file: "src/user.rs".to_owned(),
                    line: 10 + i as u32,
                    confidence: "inferred".to_owned(),
                    is_test: false,
                })
                .collect(),
            coverage: Coverage {
                total: 20,
                returned: 0,
                truncated: false,
                confidence_mix: ConfidenceMix::default(),
            },
            next_action: None,
        };
        apply_symbol_context_budget(&mut ctx, 800);
        let mut map = serde_json::to_value(&ctx)
            .unwrap()
            .as_object()
            .unwrap()
            .clone();
        map.insert("index".to_owned(), realistic_index_envelope());
        map.insert("evidence_complete".to_owned(), serde_json::json!(true));
        enforce_envelope_budget(&mut map, 800, 1);
        let payload_bytes = serde_json::Value::Object(map.clone()).to_string().len() + 1;
        assert!(
            payload_bytes.div_ceil(4) <= 800,
            "symbol_context payload_bytes={payload_bytes} exceeded 800 tokens"
        );
        let returned = map["callers"].as_array().unwrap().len()
            + map["callees"].as_array().unwrap().len()
            + map["used_by"].as_array().unwrap().len();
        assert!(returned >= 1);
        assert_eq!(map["coverage"]["returned"], returned);
        assert_eq!(map["coverage"]["truncated"], true);

        // 4. Search at 600 tokens (including pagination next_offset & next_action)
        let mut search = AgentSearchResponse {
            status: AgentStatus::Ok,
            answer: "15 ranked symbol match(es) across 5 file(s).".to_owned(),
            query: "Searcher".to_owned(),
            semantic_available: false,
            file_count: 5,
            evidence: (0..12)
                .map(|i| SearchEvidence {
                    symbol: format!("Searcher_{i}"),
                    qualified_name: format!("crate::searcher::Searcher_{i}"),
                    kind: "struct".to_owned(),
                    file: format!("crates/searcher/src/searcher/file_{i}.rs"),
                    line: 20 + i as u32,
                    end_line: 20 + i as u32,
                    signature: format!("pub struct Searcher_{i}<M: Matcher>"),
                    doc: None,
                    score: 100 - i,
                })
                .collect(),
            coverage: SearchCoverage {
                total: 15,
                returned: 0,
                truncated: false,
                offset: 0,
                next_offset: None,
            },
            next_action: None,
        };
        apply_search_budget(&mut search, 600).unwrap();
        let mut map = serde_json::to_value(&search)
            .unwrap()
            .as_object()
            .unwrap()
            .clone();
        map.insert("index".to_owned(), realistic_index_envelope());
        map.insert("evidence_complete".to_owned(), serde_json::json!(true));
        enforce_envelope_budget(&mut map, 600, 1);
        let payload_bytes = serde_json::Value::Object(map.clone()).to_string().len() + 1;
        assert!(
            payload_bytes.div_ceil(4) <= 600,
            "search payload_bytes={payload_bytes} exceeded 600 tokens"
        );
        let returned = map["evidence"].as_array().unwrap().len();
        assert!(returned >= 1);
        assert_eq!(map["coverage"]["returned"], returned);
        assert_eq!(map["coverage"]["truncated"], true);
        assert_eq!(map["coverage"]["next_offset"], returned);
        assert!(map["next_action"]
            .as_str()
            .unwrap()
            .contains(&format!("offset={returned}")));
    }

    #[test]
    fn diversify_relation_evidence_spreads_files_before_repeating() {
        let mk = |file: &str, sym: &str, confidence: &str, is_test: bool| RelationEvidence {
            relation: "used_by".to_owned(),
            direction: "in".to_owned(),
            symbol: sym.to_owned(),
            qualified_name: format!("crate::{sym}"),
            kind: "method".to_owned(),
            file: file.to_owned(),
            line: 10,
            confidence: confidence.to_owned(),
            is_test,
        };
        let mut bucket = vec![
            mk("crates/searcher/src/mod.rs", "new", "extracted", false),
            mk("crates/printer/src/json.rs", "a", "resolved", false),
            mk("crates/printer/src/json.rs", "b", "resolved", false),
            mk("crates/printer/src/json.rs", "c", "resolved", false),
            mk("crates/printer/src/text.rs", "d", "resolved", false),
            mk("crates/core/search.rs", "run", "inferred", false),
            mk("tests/search_test.rs", "t1", "resolved", true),
        ];
        diversify_relation_evidence(&mut bucket, "crates/searcher/src/mod.rs");
        let files: Vec<&str> = bucket.iter().map(|e| e.file.as_str()).collect();
        // Non-inferred evidence always precedes inferred; within it, cross-file
        // production comes before same-file production, then tests.
        assert_eq!(
            files,
            vec![
                "crates/printer/src/json.rs",
                "crates/printer/src/text.rs",
                "crates/printer/src/json.rs",
                "crates/printer/src/json.rs",
                "crates/searcher/src/mod.rs",
                "tests/search_test.rs",
                "crates/core/search.rs",
            ]
        );
    }

    #[test]
    fn rank_subgraph_evidence_keeps_other_file_callers_under_tight_limit() {
        let mk = |relation: &str, direction: &str, file: &str, sym: &str| RelationEvidence {
            relation: relation.to_owned(),
            direction: direction.to_owned(),
            symbol: sym.to_owned(),
            qualified_name: format!("cobra.{sym}"),
            kind: "function".to_owned(),
            file: file.to_owned(),
            line: 10,
            confidence: "extracted".to_owned(),
            is_test: false,
        };
        // Cobra `Command.ParseFlags`: outgoing calls in its own file sort first.
        let evidence = vec![
            mk("calls", "out", "command.go", "Flags"),
            mk("calls", "out", "command.go", "PersistentFlags"),
            mk("calls", "out", "command.go", "InheritedFlags"),
            mk("calls", "out", "command.go", "LocalFlags"),
            mk("calls", "out", "command.go", "mergePersistentFlags"),
            mk("called_by", "in", "completions.go", "getCompletions"),
            mk("called_by", "in", "completions.go", "initCompleteCmd"),
            mk("called_by", "in", "command.go", "execute"),
            mk("contained_by", "in", "command.go", "Command"),
        ];

        let top = rank_subgraph_evidence(evidence.clone(), 2);
        let files: Vec<&str> = top.iter().map(|e| e.file.as_str()).collect();
        assert_eq!(files, vec!["command.go", "completions.go"]);
        assert_eq!(top[1].direction, "in");

        let all = rank_subgraph_evidence(evidence, 9);
        let order: Vec<(&str, &str)> = all
            .iter()
            .map(|e| (e.direction.as_str(), e.file.as_str()))
            .collect();
        assert_eq!(
            order,
            vec![
                ("out", "command.go"),
                ("in", "completions.go"),
                ("out", "command.go"),
                ("in", "completions.go"),
                ("out", "command.go"),
                ("in", "command.go"),
                ("out", "command.go"),
                ("out", "command.go"),
                ("in", "command.go"),
            ]
        );
    }

    #[test]
    fn rank_subgraph_evidence_keeps_production_rows_ahead_of_test_files() {
        let mk = |file: &str, sym: &str, is_test: bool| RelationEvidence {
            relation: "called_by".to_owned(),
            direction: "in".to_owned(),
            symbol: sym.to_owned(),
            qualified_name: format!("pkg.{sym}"),
            kind: "function".to_owned(),
            file: file.to_owned(),
            line: 10,
            confidence: "extracted".to_owned(),
            is_test,
        };
        let mut evidence = vec![
            mk("a.go", "a1", false),
            mk("a.go", "a2", false),
            mk("a.go", "a3", false),
            mk("b.go", "b1", false),
        ];
        evidence.extend((0..5).map(|i| mk(&format!("t{i}_test.go"), &format!("t{i}"), true)));

        let top = rank_subgraph_evidence(evidence, 4);
        assert!(top.iter().all(|e| !e.is_test));
        let files: Vec<&str> = top.iter().map(|e| e.file.as_str()).collect();
        assert_eq!(files, vec!["a.go", "b.go", "a.go", "a.go"]);
    }

    #[test]
    fn diversify_caller_evidence_ranks_inferred_last_then_spreads_files() {
        let mk = |file: &str, sym: &str, confidence: &str, is_test: bool| CallerEvidence {
            hop: 1,
            symbol: sym.to_owned(),
            qualified_name: format!("QuerySet.{sym}"),
            kind: "method".to_owned(),
            file: file.to_owned(),
            line: 10,
            signature: format!("def {sym}(self):"),
            confidence: confidence.to_owned(),
            is_test,
        };
        let mut bucket = vec![
            mk("django/db/models/query.py", "get", "extracted", false),
            mk("django/db/models/query.py", "dates", "extracted", false),
            mk(
                "django/contrib/admin/filters.py",
                "queryset",
                "inferred",
                false,
            ),
            mk(
                "django/contrib/admin/filters.py",
                "other",
                "inferred",
                false,
            ),
            mk(
                "django/contrib/admin/options.py",
                "get_search_results",
                "inferred",
                false,
            ),
            mk("tests/queries/tests.py", "test_filter", "inferred", true),
        ];
        diversify_caller_evidence(&mut bucket, "django/db/models/query.py");
        let files: Vec<&str> = bucket.iter().map(|e| e.file.as_str()).collect();
        assert_eq!(
            files,
            vec![
                "django/db/models/query.py",
                "django/db/models/query.py",
                "django/contrib/admin/filters.py",
                "django/contrib/admin/options.py",
                "django/contrib/admin/filters.py",
                "tests/queries/tests.py",
            ]
        );
    }

    #[test]
    fn envelope_budget_keeps_confirmed_rows_over_possible_ones() {
        let row = |i: usize| serde_json::json!({"qualified_name": format!("m::f{i}"), "pad": "x".repeat(120)});
        let rows = |n: usize| (0..n).map(row).collect::<Vec<_>>();
        let trimmed = |confirmed: usize, possible: usize| {
            let mut data = serde_json::json!({
                "body": "x".repeat(200),
                "evidence": rows(confirmed),
                "possible_matches": rows(possible),
                "coverage": {"total": confirmed, "confidence_mix": {"inferred_omitted": possible}},
                "index": {"state": "ready"},
                "next": "check them in source",
                "next_action": "verify in source",
            });
            let object = data.as_object_mut().unwrap();
            enforce_envelope_budget(object, MIN_BUDGET_TOKENS, 0);
            assert!(fits_byte_budget(object, MIN_BUDGET_TOKENS * 4, 0));
            let len = |key: &str| object[key].as_array().unwrap().len();
            // The body and the repeated hint are gone before any row is.
            let rows_cut = len("evidence") + len("possible_matches") < confirmed + possible;
            assert!(!rows_cut || !(object.contains_key("body") || object.contains_key("next")));
            assert!(object.contains_key("next_action"));
            (len("evidence"), len("possible_matches"))
        };
        assert_eq!(trimmed(2, 5), (2, 5));
        assert_eq!(trimmed(5, 5), (5, 4));
        assert_eq!(trimmed(20, 5), (6, 3));
        assert_eq!(trimmed(0, 20).0, 0);
        assert!(trimmed(0, 20).1 > 3);

        let mut data = serde_json::json!({
            "evidence": [],
            "possible_matches": [{"pad": "x".repeat(2000)}],
            "coverage": {"total": 0},
        });
        let object = data.as_object_mut().unwrap();
        enforce_envelope_budget(object, MIN_BUDGET_TOKENS, 0);
        assert!(!object.contains_key("possible_matches"), "{object:?}");
    }
}
