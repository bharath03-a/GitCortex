use std::{
    collections::{HashMap, HashSet},
    path::Path,
};

use gitcortex_core::{
    error::{GitCortexError, Result},
    graph::{Edge, GraphDiff, Node, NodeId},
    resolution::{
        database_candidate_count_is_resolvable, qualified_call_falls_back_to_name,
        qualified_call_target_matches, qualified_call_targets, qualifier_match_is_proven,
        split_call_target, target_kind_labels,
    },
    schema::{EdgeConfidence, EdgeKind, NodeKind, SCHEMA_VERSION},
    store::{
        AttributeFilter, CallSite, CallersDeep, GraphStats, GraphStore, SubGraph, SymbolContext,
        TypeHierarchy,
    },
};
use kuzu::{Connection, Database, SystemConfig};

use crate::{branch, schema as db_schema};

mod bulk;
mod clears;
mod compact;
mod conv;
mod escape;
mod queries;
#[cfg(test)]
mod reconcile_fault_tests;
mod values;

pub use compact::{CompactPhase, CompactReport};

use clears::{EdgeView, ReferenceClears};
use conv::{edge_kind_from_str, kind_from_str, lang_scope_clause, vis_str};
use escape::{esc, esc_multiline};
use queries::{row_to_node, rows_to_nodes, NODE_COLS, NODE_COL_COUNT, SYMBOL_RANK};
use values::{i64_val, str_val};

// Batch sizes for `UNWIND`-based inserts. Nodes carry a (≤16 KB) def_body, so
// their chunk is kept small to bound query-string size; edges are three ids
// each, so they batch much larger.
const NODE_INSERT_CHUNK: usize = 128;
const EDGE_INSERT_CHUNK: usize = 1000;

#[derive(Debug)]
struct IncomingEdgeFact {
    src_id: String,
    target_file: String,
    target_qualified_name: String,
    target_kind: String,
    edge_kind: String,
    line: i64,
    confidence: String,
}

/// Capture relationships originating in unchanged files before replacement
/// nodes are detached. The target's source identity lets us reconnect the edge
/// after the changed file has been parsed into fresh node IDs.
fn incoming_edges_to_node_ids(
    conn: &Connection,
    nt: &str,
    et: &str,
    target_ids: &HashSet<String>,
    removed_files: &HashSet<String>,
) -> Result<Vec<IncomingEdgeFact>> {
    if target_ids.is_empty() {
        return Ok(Vec::new());
    }

    let all_ids: Vec<&String> = target_ids.iter().collect();
    let mut preserved = Vec::new();
    for chunk in all_ids.chunks(DEFERRED_CHUNK) {
        let ids = chunk
            .iter()
            .map(|id| format!("'{}'", esc(id)))
            .collect::<Vec<_>>()
            .join(", ");
        let mut rows = conn
            .query(&format!(
                "MATCH (src:{nt})-[e:{et}]->(dst:{nt}) \
                 WHERE dst.id IN [{ids}] AND dst.kind <> 'folder' \
                 RETURN src.id, src.file, dst.file, dst.qualified_name, dst.kind, \
                        e.kind, e.line, e.confidence"
            ))
            .map_err(|e| GitCortexError::Store(format!("capture incoming edges: {e}")))?;

        for row in rows.by_ref() {
            let src_file = str_val(&row[1])?;
            if removed_files.contains(&src_file) {
                continue;
            }
            let edge_kind = str_val(&row[5])?;
            if edge_kind == "contains" {
                continue;
            }
            preserved.push(IncomingEdgeFact {
                src_id: str_val(&row[0])?,
                target_file: str_val(&row[2])?,
                target_qualified_name: str_val(&row[3])?,
                target_kind: str_val(&row[4])?,
                edge_kind,
                line: i64_val(&row[6])?,
                confidence: str_val(&row[7])?,
            });
        }
    }
    Ok(preserved)
}

fn folder_edges(
    conn: &Connection,
    nt: &str,
    et: &str,
    include_folder_to_folder: bool,
    surviving_ids: &HashSet<String>,
) -> Result<HashSet<(String, String, String)>> {
    let mut edges = HashSet::new();
    if include_folder_to_folder {
        let mut rows = conn
            .query(&format!(
                "MATCH (s:{nt})-[e:{et}]->(d:{nt}) \
                 WHERE s.kind = 'folder' AND d.kind = 'folder' \
                 RETURN s.id, d.id, e.kind"
            ))
            .map_err(|e| GitCortexError::Store(format!("read folder edges: {e}")))?;
        for row in rows.by_ref() {
            edges.insert((str_val(&row[0])?, str_val(&row[1])?, str_val(&row[2])?));
        }
    }
    if !surviving_ids.is_empty() {
        let all_ids: Vec<&String> = surviving_ids.iter().collect();
        for chunk in all_ids.chunks(DEFERRED_CHUNK) {
            let ids = chunk
                .iter()
                .map(|id| format!("'{}'", esc(id)))
                .collect::<Vec<_>>()
                .join(", ");
            let mut rows = conn
                .query(&format!(
                    "MATCH (s:{nt})-[e:{et}]->(d:{nt}) \
                     WHERE s.kind = 'folder' AND d.id IN [{ids}] \
                     RETURN s.id, d.id, e.kind"
                ))
                .map_err(|e| GitCortexError::Store(format!("read surviving folder edges: {e}")))?;
            for row in rows.by_ref() {
                edges.insert((str_val(&row[0])?, str_val(&row[1])?, str_val(&row[2])?));
            }
        }
    }
    Ok(edges)
}

fn restore_incoming_edges(
    conn: &Connection,
    nt: &str,
    et: &str,
    incoming: &[IncomingEdgeFact],
    added_nodes: &[Node],
    clears: &ReferenceClears<'_>,
    seen_edges: &mut HashSet<(String, String, String)>,
) -> Result<()> {
    let names: HashMap<String, &str> = added_nodes
        .iter()
        .map(|node| (node.id.as_str(), node.name.as_str()))
        .collect();
    let mut target_ids: HashMap<(String, String, String), HashSet<String>> = HashMap::new();
    for node in added_nodes {
        target_ids
            .entry((
                node.file.to_string_lossy().into_owned(),
                node.qualified_name.clone(),
                node.kind.to_string(),
            ))
            .or_default()
            .insert(node.id.as_str());
    }

    let prior_seen = seen_edges.clone();
    for chunk in incoming.chunks(EDGE_INSERT_CHUNK) {
        let facts = chunk
            .iter()
            .filter_map(|fact| {
                let key = (
                    fact.target_file.clone(),
                    fact.target_qualified_name.clone(),
                    fact.target_kind.clone(),
                );
                let candidates = target_ids.get(&key)?;
                if candidates.len() != 1 {
                    return None;
                }
                let target_id = candidates.iter().next()?;
                if clears.clears(&EdgeView {
                    src_id: &fact.src_id,
                    kind: &edge_kind_from_str(&fact.edge_kind),
                    dst_file: &fact.target_file,
                    dst_qualified_name: &fact.target_qualified_name,
                    dst_name: names.get(target_id)?,
                    line: fact.line,
                    confidence: EdgeConfidence::from_label(&fact.confidence),
                }) {
                    return None;
                }
                let edge_key = (
                    fact.src_id.clone(),
                    target_id.clone(),
                    fact.edge_kind.clone(),
                );
                if fact.edge_kind == "calls" {
                    if prior_seen.contains(&edge_key) {
                        return None;
                    }
                    seen_edges.insert(edge_key);
                } else if !seen_edges.insert(edge_key) {
                    return None;
                }
                format!(
                    "{{s:'{}',d:'{}',ek:'{}',ln:{},cf:'{}'}}",
                    esc(&fact.src_id),
                    esc(target_id),
                    esc(&fact.edge_kind),
                    fact.line,
                    esc(&fact.confidence),
                )
                .into()
            })
            .collect::<Vec<_>>()
            .join(", ");
        if facts.is_empty() {
            continue;
        }
        conn.query(&format!(
            "UNWIND [{facts}] AS r \
             MATCH (src:{nt} {{id: r.s}}), (dst:{nt} {{id: r.d}}) \
             CREATE (src)-[:{et} {{kind: r.ek, line: r.ln, confidence: r.cf}}]->(dst)"
        ))
        .map_err(|e| GitCortexError::Store(format!("restore incoming edges: {e}")))?;
    }
    Ok(())
}

/// Render a `Node` as a Cypher struct literal `{id:'…', kind:'…', …}` for use
/// inside an `UNWIND [...] AS r CREATE` batch. String fields are escaped and
/// single-quoted; bools/ints are emitted bare.
fn node_struct_literal(node: &Node) -> String {
    let id = esc(&node.id.as_str());
    let kind = esc(&node.kind.to_string());
    let name = esc(&node.name);
    let qname = esc(&node.qualified_name);
    let file = esc(node.file.to_string_lossy().as_ref());
    let sl = node.span.start_line as i64;
    let el = node.span.end_line as i64;
    let loc = node.metadata.loc as i64;
    let vis = esc(&vis_str(&node.metadata.visibility));
    let m = &node.metadata;
    let generic_bounds = esc(&m.generic_bounds.join("|"));
    let annotations = esc(&m.annotations.join("|"));
    let def_sig = esc_multiline(&m.definition.signature);
    let def_body = esc_multiline(&m.definition.body);
    let def_doc = esc_multiline(m.definition.doc_comment.as_deref().unwrap_or(""));
    let def_start_byte = m.definition.start_byte as i64;
    let def_end_byte = m.definition.end_byte as i64;
    let complexity = match m.lld.complexity {
        Some(c) => c as i64,
        None => -1i64,
    };

    format!(
        "{{id:'{id}', kind:'{kind}', name:'{name}', qualified_name:'{qname}', file:'{file}', \
         start_line:{sl}, end_line:{el}, loc:{loc}, visibility:'{vis}', \
         is_async:{ia}, is_unsafe:{iu}, is_static:{ist}, is_abstract:{iab}, is_final:{ifi}, \
         is_property:{ip}, is_generator:{ig}, is_const:{ic}, generic_bounds:'{generic_bounds}', \
         def_signature:'{def_sig}', def_body:'{def_body}', def_doc:'{def_doc}', \
         def_start_byte:{def_start_byte}, def_end_byte:{def_end_byte}, \
         complexity:{complexity}, annotations:'{annotations}'}}",
        ia = m.is_async,
        iu = m.is_unsafe,
        ist = m.is_static,
        iab = m.is_abstract,
        ifi = m.is_final,
        ip = m.is_property,
        ig = m.is_generator,
        ic = m.is_const,
    )
}

/// True when the branch's node table has zero rows (fresh / never indexed).
fn node_table_is_empty(conn: &Connection, nt: &str) -> Result<bool> {
    let mut r = conn
        .query(&format!("MATCH (n:{nt}) RETURN count(n) AS c LIMIT 1"))
        .map_err(|e| GitCortexError::Store(format!("count nodes: {e}")))?;
    match r.by_ref().next() {
        Some(row) => match &row[0] {
            kuzu::Value::Int64(n) => Ok(*n == 0),
            _ => Ok(false),
        },
        None => Ok(true),
    }
}

/// True when the branch's reference-fact table has zero rows.
fn reference_table_is_empty(conn: &Connection, rt: &str) -> Result<bool> {
    let mut r = conn
        .query(&format!("MATCH (ref:{rt}) RETURN count(ref) AS c LIMIT 1"))
        .map_err(|e| GitCortexError::Store(format!("count refs: {e}")))?;
    match r.by_ref().next() {
        Some(row) => match &row[0] {
            kuzu::Value::Int64(n) => Ok(*n == 0),
            _ => Ok(false),
        },
        None => Ok(true),
    }
}

fn rows_to_edges(result: kuzu::QueryResult) -> Result<Vec<Edge>> {
    let mut out = Vec::new();
    for row in result {
        let src_str = str_val(&row[0])?;
        let dst_str = str_val(&row[1])?;
        let kind_str = str_val(&row[2])?;
        let line = i64_val(&row[3])
            .ok()
            .filter(|line| *line >= 0)
            .map(|line| line as u32);
        let confidence = EdgeConfidence::from_label(&str_val(&row[4]).unwrap_or_default());
        out.push(Edge {
            src: NodeId::try_from(src_str.as_str())
                .map_err(|e| GitCortexError::Store(format!("bad src id: {e}")))?,
            dst: NodeId::try_from(dst_str.as_str())
                .map_err(|e| GitCortexError::Store(format!("bad dst id: {e}")))?,
            kind: edge_kind_from_str(&kind_str),
            line,
            confidence,
        });
    }
    Ok(out)
}

/// Bulk-load a fresh branch's nodes, reconciled edges, and raw reference facts
/// via CSV `COPY`. Stages CSVs in a unique temp dir, loads them, then removes
/// the dir. See [`bulk`] for the rationale.
fn bulk_apply(
    conn: &Connection,
    nt: &str,
    et: &str,
    rt: &str,
    nodes: &[Node],
    edges: &[Edge],
    refs: &[RawReference],
) -> Result<()> {
    // Unique staging dir per call: pid + nanos + a process-wide atomic counter,
    // so concurrent `apply_diff`s (e.g. parallel tests in one binary) never
    // share a directory.
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let stage = std::env::temp_dir().join(format!(
        "gcx-bulk-{}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0),
        SEQ.fetch_add(1, Ordering::Relaxed),
    ));
    std::fs::create_dir_all(&stage)
        .map_err(|e| GitCortexError::Store(format!("create staging dir: {e}")))?;

    let result = bulk::bulk_load(
        conn,
        bulk::BranchTables {
            nodes: nt,
            edges: et,
            refs: rt,
        },
        &stage,
        nodes,
        edges,
        refs,
    );

    // Best-effort cleanup regardless of load outcome.
    let _ = std::fs::remove_dir_all(&stage);

    result.map(|_| ())
}

const DEFERRED_CHUNK: usize = 500;

fn resolvable_target_ids(
    conn: &Connection,
    nt: &str,
    names: &HashSet<String>,
    edge_kind: &EdgeKind,
    scope_clause: &str,
) -> Result<HashMap<String, Vec<String>>> {
    let mut by_name: HashMap<String, Vec<String>> =
        target_candidates(conn, nt, names, edge_kind, scope_clause)?
            .into_iter()
            .map(|(name, found)| {
                (
                    name,
                    found.into_iter().map(|candidate| candidate.id).collect(),
                )
            })
            .collect();
    by_name.retain(|_, ids| database_candidate_count_is_resolvable(ids.len() as i64));
    Ok(by_name)
}

struct Candidate {
    id: String,
    file: String,
    qualified_name: String,
    kind: NodeKind,
}

/// Every definition named in `names`, before fan-out limits.
fn target_candidates(
    conn: &Connection,
    nt: &str,
    names: &HashSet<String>,
    edge_kind: &EdgeKind,
    scope_clause: &str,
) -> Result<HashMap<String, Vec<Candidate>>> {
    if names.is_empty() {
        return Ok(HashMap::new());
    }
    let kind_and = target_kind_labels(edge_kind)
        .map(|labels| {
            let predicates = labels
                .iter()
                .map(|label| format!("tgt.kind = '{}'", esc(label)))
                .collect::<Vec<_>>()
                .join(" OR ");
            format!(" AND ({predicates})")
        })
        .unwrap_or_default();
    let all_names: Vec<&String> = names.iter().collect();
    let mut by_name: HashMap<String, Vec<Candidate>> = HashMap::new();
    for chunk in all_names.chunks(DEFERRED_CHUNK) {
        let name_list = chunk
            .iter()
            .map(|name| format!("'{}'", esc(name)))
            .collect::<Vec<_>>()
            .join(",");
        let mut rows = conn
            .query(&format!(
                "MATCH (tgt:{nt}) \
                 WHERE tgt.name IN [{name_list}]{kind_and}{scope_clause} \
                 RETURN tgt.name, tgt.id, tgt.file, tgt.qualified_name, tgt.kind"
            ))
            .map_err(|e| GitCortexError::Store(format!("resolve deferred candidates: {e}")))?;
        for row in rows.by_ref() {
            by_name
                .entry(str_val(&row[0])?)
                .or_default()
                .push(Candidate {
                    id: str_val(&row[1])?,
                    file: str_val(&row[2])?,
                    qualified_name: str_val(&row[3])?,
                    kind: kind_from_str(&str_val(&row[4])?),
                });
        }
    }
    Ok(by_name)
}

fn imported_target_names_by_file(
    conn: &Connection,
    nt: &str,
    et: &str,
    files: &HashSet<String>,
) -> Result<HashMap<String, HashSet<String>>> {
    if files.is_empty() {
        return Ok(HashMap::new());
    }
    let all_files: Vec<&String> = files.iter().collect();
    let mut by_file: HashMap<String, HashSet<String>> = HashMap::new();
    for chunk in all_files.chunks(DEFERRED_CHUNK) {
        let file_list = chunk
            .iter()
            .map(|file| format!("'{}'", esc(file)))
            .collect::<Vec<_>>()
            .join(",");
        let mut rows = conn
            .query(&format!(
                "MATCH (imp:{nt})-[:{et} {{kind:'imports'}}]->(tgt:{nt}) \
                 WHERE imp.file IN [{file_list}] \
                 RETURN DISTINCT imp.file, tgt.name"
            ))
            .map_err(|e| GitCortexError::Store(format!("load file imports: {e}")))?;
        for row in rows.by_ref() {
            by_file
                .entry(str_val(&row[0])?)
                .or_default()
                .insert(str_val(&row[1])?);
        }
    }
    Ok(by_file)
}

/// Resolve a batch of deferred cross-file edges via bounded lookup queries and
/// primary-key edge inserts instead of quadratic Cypher name/import joins.
fn resolve_deferred_batch(
    conn: &Connection,
    nt: &str,
    et: &str,
    pairs: &[(NodeId, String)],
    caller_file: &HashMap<String, String>,
    edge_kind: EdgeKind,
    imported_by_file: &mut HashMap<String, HashSet<String>>,
) -> Result<()> {
    if pairs.is_empty() {
        return Ok(());
    }
    let edge_label = edge_kind.to_string();
    let mut by_scope: HashMap<String, Vec<(String, String)>> = HashMap::new();
    for (src_id, tgt_name) in pairs {
        let src_str = src_id.as_str();
        let scope = caller_file
            .get(src_str.as_str())
            .map(|f| lang_scope_clause(f, "tgt"))
            .unwrap_or_default();
        by_scope
            .entry(scope)
            .or_default()
            .push((src_str, tgt_name.clone()));
    }
    for (scope_clause, group) in &by_scope {
        let names: HashSet<String> = group.iter().map(|(_, name)| name.clone()).collect();
        let targets = resolvable_target_ids(conn, nt, &names, &edge_kind, scope_clause)?;
        if targets.is_empty() {
            continue;
        }
        let mut rows = Vec::new();
        for (src, tgt_name) in group {
            let Some(tgt_ids) = targets.get(tgt_name) else {
                continue;
            };
            if edge_kind == EdgeKind::Imports {
                if let Some(file) = caller_file.get(src.as_str()) {
                    imported_by_file
                        .entry(file.clone())
                        .or_default()
                        .insert(tgt_name.clone());
                }
            }
            let verified = edge_kind != EdgeKind::Imports
                && tgt_ids.len() == 1
                && caller_file
                    .get(src.as_str())
                    .and_then(|file| imported_by_file.get(file))
                    .is_some_and(|names| names.contains(tgt_name));
            let conf = if verified { "resolved" } else { "inferred" };
            for tgt_id in tgt_ids {
                rows.push(format!(
                    "{{s:'{}',t:'{}',cf:'{conf}'}}",
                    esc(src),
                    esc(tgt_id)
                ));
            }
        }
        for chunk in rows.chunks(EDGE_INSERT_CHUNK) {
            let list = chunk.join(",");
            conn.query(&format!(
                "UNWIND [{list}] AS r \
                 MATCH (src:{nt} {{id: r.s}}), (tgt:{nt} {{id: r.t}}) \
                 CREATE (src)-[:{et} {{kind: '{edge_label}', line: -1, confidence: r.cf}}]->(tgt)"
            ))
            .map_err(|e| GitCortexError::Store(format!("batch deferred {edge_label}: {e}")))?;
        }
    }
    Ok(())
}

/// Like [`resolve_deferred_batch`] but for `Calls` edges, carrying each call's
/// source line onto the created edge. Tuples are `(caller_id, callee_name, line)`.
fn resolve_calls_batch(
    conn: &Connection,
    nt: &str,
    et: &str,
    triples: &[(NodeId, String, u32)],
    caller_file: &HashMap<String, String>,
    imported_by_file: &HashMap<String, HashSet<String>>,
) -> Result<()> {
    if triples.is_empty() {
        return Ok(());
    }
    let mut by_scope: HashMap<String, Vec<(String, String, u32)>> = HashMap::new();
    for (src_id, tgt_name, line) in triples {
        let src_str = src_id.as_str();
        let scope = caller_file
            .get(src_str.as_str())
            .map(|f| lang_scope_clause(f, "tgt"))
            .unwrap_or_default();
        by_scope
            .entry(scope)
            .or_default()
            .push((src_str, tgt_name.clone(), *line));
    }
    for (scope_clause, group) in &by_scope {
        let targets_of = |src: &str, tgt_name: &str| -> (Option<String>, String) {
            let file = caller_file.get(src).map(String::as_str).unwrap_or_default();
            let (package, name) = split_call_target(file, tgt_name);
            (package.map(str::to_owned), name.to_owned())
        };
        let names: HashSet<String> = group
            .iter()
            .map(|(src, name, _)| targets_of(src, name).1)
            .collect();
        let candidates = target_candidates(conn, nt, &names, &EdgeKind::Calls, scope_clause)?;
        if candidates.is_empty() {
            continue;
        }
        let mut rows = Vec::new();
        let mut placed: HashSet<(&str, &str, u32)> = HashSet::new();
        let mut fallbacks: Vec<(&str, &str, u32)> = Vec::new();
        for (src, tgt_name, line) in group {
            let src_file = caller_file
                .get(src.as_str())
                .map(String::as_str)
                .unwrap_or_default();
            let (qualifier, name) = targets_of(src, tgt_name);
            let Some(found) = candidates.get(&name) else {
                continue;
            };
            let targets: Vec<&Candidate> = found
                .iter()
                .filter(|candidate| {
                    qualifier.as_deref().map_or(true, |q| {
                        qualified_call_target_matches(
                            src_file,
                            &candidate.file,
                            &candidate.qualified_name,
                            &name,
                            &candidate.kind,
                            q,
                        )
                    })
                })
                .collect();
            if targets.is_empty()
                && qualifier.is_some()
                && qualified_call_falls_back_to_name(src_file)
                && database_candidate_count_is_resolvable(found.len() as i64)
            {
                fallbacks.extend(
                    found
                        .iter()
                        .map(|candidate| (src.as_str(), candidate.id.as_str(), *line)),
                );
                continue;
            }
            if targets.is_empty() || !database_candidate_count_is_resolvable(targets.len() as i64) {
                continue;
            }
            let imported = imported_by_file
                .get(src_file)
                .is_some_and(|names| names.contains(&name));
            let verified = match (targets.as_slice(), qualifier.as_deref()) {
                ([candidate], Some(q)) => qualifier_match_is_proven(
                    src_file,
                    &candidate.file,
                    &candidate.qualified_name,
                    &name,
                    q,
                ),
                ([_], None) => imported,
                _ => src_file.ends_with(".go") && imported,
            };
            let conf = if verified { "resolved" } else { "inferred" };
            for candidate in targets {
                let tgt_id = &candidate.id;
                placed.insert((src, tgt_id, *line));
                rows.push(format!(
                    "{{s:'{}',t:'{}',ln:{line},cf:'{conf}'}}",
                    esc(src),
                    esc(tgt_id)
                ));
            }
        }
        for (src, tgt_id, line) in fallbacks {
            if placed.insert((src, tgt_id, line)) {
                rows.push(format!(
                    "{{s:'{}',t:'{}',ln:{line},cf:'inferred'}}",
                    esc(src),
                    esc(tgt_id)
                ));
            }
        }
        for chunk in rows.chunks(EDGE_INSERT_CHUNK) {
            let list = chunk.join(",");
            conn.query(&format!(
                "UNWIND [{list}] AS r \
                 MATCH (src:{nt} {{id: r.s}}), (tgt:{nt} {{id: r.t}}) \
                 CREATE (src)-[:{et} {{kind: 'calls', line: r.ln, confidence: r.cf}}]->(tgt)"
            ))
            .map_err(|e| GitCortexError::Store(format!("batch calls: {e}")))?;
        }
    }
    Ok(())
}

#[derive(Clone)]
pub(super) struct RawReference {
    pub(super) id: String,
    pub(super) src_id: String,
    pub(super) src_file: String,
    pub(super) target_name: String,
    pub(super) kind: EdgeKind,
    pub(super) line: i64,
}

impl RawReference {
    /// `(qualifier, name)` this reference resolves against.
    pub(super) fn target(&self) -> (Option<&str>, &str) {
        if self.kind == EdgeKind::Calls {
            split_call_target(&self.src_file, &self.target_name)
        } else {
            (None, &self.target_name)
        }
    }
}

/// Stored reference target names that may resolve to the definition `(file, qualified_name, name)`.
fn reference_names(file: &str, qualified_name: &str, name: &str) -> impl Iterator<Item = String> {
    std::iter::once(name.to_owned()).chain(qualified_call_targets(file, qualified_name, name))
}

fn raw_reference_id(
    src_id: &str,
    target_name: &str,
    kind: &EdgeKind,
    line: i64,
    occurrence: u32,
) -> String {
    let value = format!("{src_id}\0{target_name}\0{kind}\0{line}\0{occurrence}");
    blake3::hash(value.as_bytes()).to_hex().to_string()
}

fn reference_facts(diff: &GraphDiff, caller_file: &HashMap<String, String>) -> Vec<RawReference> {
    let mut facts = Vec::new();
    let mut push = |src: &NodeId, target: &str, kind: EdgeKind, line: i64, occurrence: u32| {
        let src_id = src.as_str();
        let Some(src_file) = caller_file.get(&src_id) else {
            return;
        };
        facts.push(RawReference {
            id: raw_reference_id(&src_id, target, &kind, line, occurrence),
            src_id,
            src_file: src_file.clone(),
            target_name: target.to_owned(),
            kind,
            line,
        });
    };
    let mut call_occurrences: HashMap<(String, String, u32), u32> = HashMap::new();
    for (src, target, line) in &diff.deferred_calls {
        let occurrence = call_occurrences
            .entry((src.as_str(), target.clone(), *line))
            .or_default();
        push(src, target, EdgeKind::Calls, *line as i64, *occurrence);
        *occurrence += 1;
    }
    for (pairs, kind) in [
        (&diff.deferred_uses, EdgeKind::Uses),
        (&diff.deferred_imports, EdgeKind::Imports),
        (&diff.deferred_implements, EdgeKind::Implements),
        (&diff.deferred_inherits, EdgeKind::Inherits),
        (&diff.deferred_throws, EdgeKind::Throws),
        (&diff.deferred_annotated, EdgeKind::Annotated),
        (&diff.deferred_doc_refs, EdgeKind::References),
    ] {
        for (src, target) in pairs {
            push(src, target, kind.clone(), -1, 0);
        }
    }
    facts
}

fn persist_reference_facts(conn: &Connection, rt: &str, facts: &[RawReference]) -> Result<()> {
    let mut seen = HashSet::new();
    let unique = facts
        .iter()
        .filter(|fact| seen.insert(fact.id.clone()))
        .collect::<Vec<_>>();
    for chunk in unique.chunks(EDGE_INSERT_CHUNK) {
        let ids = chunk
            .iter()
            .map(|fact| format!("'{}'", esc(&fact.id)))
            .collect::<Vec<_>>()
            .join(",");
        conn.query(&format!(
            "MATCH (ref:{rt}) WHERE ref.id IN [{ids}] DELETE ref"
        ))
        .map_err(|e| GitCortexError::Store(format!("replace reference facts: {e}")))?;
        let rows = chunk
            .iter()
            .map(|fact| {
                format!(
                    "{{id:'{}',s:'{}',f:'{}',t:'{}',k:'{}',ln:{}}}",
                    esc(&fact.id),
                    esc(&fact.src_id),
                    esc(&fact.src_file),
                    esc(&fact.target_name),
                    esc(&fact.kind.to_string()),
                    fact.line,
                )
            })
            .collect::<Vec<_>>()
            .join(",");
        conn.query(&format!(
            "UNWIND [{rows}] AS r CREATE (:{rt} {{\
             id:r.id, src_id:r.s, src_file:r.f, target_name:r.t, kind:r.k, line:r.ln}})"
        ))
        .map_err(|e| GitCortexError::Store(format!("insert reference facts: {e}")))?;
    }
    Ok(())
}

fn load_reference_facts(
    conn: &Connection,
    rt: &str,
    names: &HashSet<String>,
) -> Result<Vec<RawReference>> {
    if names.is_empty() {
        return Ok(Vec::new());
    }
    let list = names
        .iter()
        .map(|name| format!("'{}'", esc(name)))
        .collect::<Vec<_>>()
        .join(",");
    let mut rows = conn
        .query(&format!(
            "MATCH (ref:{rt}) WHERE ref.target_name IN [{list}] \
             RETURN ref.id, ref.src_id, ref.src_file, ref.target_name, ref.kind, ref.line"
        ))
        .map_err(|e| GitCortexError::Store(format!("load reference facts: {e}")))?;
    let mut facts = Vec::new();
    for row in rows.by_ref() {
        facts.push(reference_from_row(&row)?);
    }
    let seen: HashSet<String> = facts.iter().map(|fact| fact.id.clone()).collect();
    facts.extend(
        qualified_facts_by_leaf(conn, rt, &list)?
            .into_iter()
            .filter(|fact| !seen.contains(&fact.id)),
    );
    with_call_siblings(conn, rt, facts)
}

/// Rust and Python qualified calls whose leaf name is in `list`. Their
/// name-only fallback targets definitions the qualifier does not spell, so an
/// exact target-name lookup misses them.
fn qualified_facts_by_leaf(conn: &Connection, rt: &str, list: &str) -> Result<Vec<RawReference>> {
    let calls = esc(&EdgeKind::Calls.to_string());
    let mut rows = conn
        .query(&format!(
            "MATCH (ref:{rt}) WHERE ref.kind = '{calls}' \
             AND ((ref.src_file ENDS WITH '.rs' AND ref.target_name CONTAINS '::') \
               OR (ref.src_file ENDS WITH '.py' AND ref.target_name CONTAINS '.')) \
             AND regexp_extract(ref.target_name, '[^.:]+$') IN [{list}] \
             RETURN ref.id, ref.src_id, ref.src_file, ref.target_name, ref.kind, ref.line"
        ))
        .map_err(|e| GitCortexError::Store(format!("load qualified reference facts: {e}")))?;
    rows.by_ref().map(|row| reference_from_row(&row)).collect()
}

fn reference_from_row(row: &[kuzu::Value]) -> Result<RawReference> {
    Ok(RawReference {
        id: str_val(&row[0])?,
        src_id: str_val(&row[1])?,
        src_file: str_val(&row[2])?,
        target_name: str_val(&row[3])?,
        kind: edge_kind_from_str(&str_val(&row[4])?),
        line: i64_val(&row[5])?,
    })
}

/// Adds stored call facts from the same callers that share a leaf name with
/// a loaded call fact (`Validate` / `auth.Validate`): clearing one deletes
/// edges the other owns, so both must re-resolve together.
fn with_call_siblings(
    conn: &Connection,
    rt: &str,
    mut facts: Vec<RawReference>,
) -> Result<Vec<RawReference>> {
    let leaves: HashSet<(String, String)> = facts
        .iter()
        .filter(|fact| fact.kind == EdgeKind::Calls)
        .map(|fact| (fact.src_id.clone(), fact.target().1.to_owned()))
        .collect();
    let sources: Vec<String> = leaves
        .iter()
        .map(|(src, _)| format!("'{}'", esc(src)))
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let mut seen: HashSet<String> = facts.iter().map(|fact| fact.id.clone()).collect();
    let calls = esc(&EdgeKind::Calls.to_string());
    for chunk in sources.chunks(DEFERRED_CHUNK) {
        let list = chunk.join(",");
        let mut rows = conn
            .query(&format!(
                "MATCH (ref:{rt}) WHERE ref.src_id IN [{list}] AND ref.kind = '{calls}' \
                 RETURN ref.id, ref.src_id, ref.src_file, ref.target_name, ref.kind, ref.line"
            ))
            .map_err(|e| GitCortexError::Store(format!("load sibling reference facts: {e}")))?;
        for row in rows.by_ref() {
            let fact = reference_from_row(&row)?;
            let sibling = leaves.contains(&(fact.src_id.clone(), fact.target().1.to_owned()));
            if sibling && seen.insert(fact.id.clone()) {
                facts.push(fact);
            }
        }
    }
    Ok(facts)
}

fn reconcile_reference_names(
    conn: &Connection,
    nt: &str,
    et: &str,
    rt: &str,
    names: &HashSet<String>,
) -> Result<()> {
    let facts = load_reference_facts(conn, rt, names)?;
    reconcile_reference_facts(conn, nt, et, facts)
}

/// Facts to reconcile: only references emitted by updated files plus stored
/// references targeting symbols whose definition set `(id, kind, file)`
/// actually changed. Unchanged callers targeting unchanged definitions are
/// invariant and do not need global re-reconciliation.
fn incremental_reference_facts(
    conn: &Connection,
    rt: &str,
    new_facts: &[RawReference],
    changed_def_names: &HashSet<String>,
) -> Result<Vec<RawReference>> {
    let mut facts = load_reference_facts(conn, rt, changed_def_names)?;
    let mut seen: HashSet<String> = facts.iter().map(|fact| fact.id.clone()).collect();
    for fact in new_facts {
        if seen.insert(fact.id.clone()) {
            facts.push(fact.clone());
        }
    }
    Ok(facts)
}

struct TargetDefinition {
    file: String,
    qualified_name: String,
    name: String,
}

/// Definitions at the far end of `diff`'s new edges, for edges whose source has
/// a fact in `facts`. Targets already in the store are looked up there.
fn edge_target_definitions(
    conn: &Connection,
    nt: &str,
    diff: &GraphDiff,
    facts: &[RawReference],
) -> Result<HashMap<String, TargetDefinition>> {
    let mut targets: HashMap<String, TargetDefinition> = diff
        .added_nodes
        .iter()
        .map(|node| {
            let target = TargetDefinition {
                file: node.file.to_string_lossy().into_owned(),
                qualified_name: node.qualified_name.clone(),
                name: node.name.clone(),
            };
            (node.id.as_str(), target)
        })
        .collect();
    let sources: HashSet<&str> = facts.iter().map(|fact| fact.src_id.as_str()).collect();
    let stored: HashSet<String> = diff
        .added_edges
        .iter()
        .filter(|edge| sources.contains(edge.src.as_str().as_str()))
        .map(|edge| edge.dst.as_str())
        .filter(|id| !targets.contains_key(id))
        .collect();
    let stored: Vec<String> = stored.iter().map(|id| format!("'{}'", esc(id))).collect();
    for chunk in stored.chunks(DEFERRED_CHUNK) {
        let ids = chunk.join(",");
        let mut rows = conn
            .query(&format!(
                "MATCH (n:{nt}) WHERE n.id IN [{ids}] \
                 RETURN n.id, n.file, n.qualified_name, n.name"
            ))
            .map_err(|e| GitCortexError::Store(format!("load edge targets: {e}")))?;
        for row in rows.by_ref() {
            targets.insert(
                str_val(&row[0])?,
                TargetDefinition {
                    file: str_val(&row[1])?,
                    qualified_name: str_val(&row[2])?,
                    name: str_val(&row[3])?,
                },
            );
        }
    }
    Ok(targets)
}

/// Delete stored edges a fact set will re-resolve; see [`ReferenceClears`].
fn clear_resolved_references(
    conn: &Connection,
    nt: &str,
    et: &str,
    facts: &[RawReference],
) -> Result<()> {
    let clears = ReferenceClears::new(facts);
    let mut by_name: HashSet<String> = HashSet::new();
    let mut by_package: HashSet<String> = HashSet::new();
    for fact in facts {
        let (package, name) = fact.target();
        let row = format!(
            "{{s:'{}',t:'{}',k:'{}'}}",
            esc(&fact.src_id),
            esc(name),
            esc(&fact.kind.to_string()),
        );
        if package.is_some() {
            by_package.insert(row);
        } else {
            by_name.insert(row);
        }
    }
    // Where both fact types share a leaf, use the full ownership predicate so
    // the qualified fact still gets to clear the edges in its own scope.
    let by_name: Vec<String> = by_name.difference(&by_package).cloned().collect();
    let by_package: Vec<String> = by_package.into_iter().collect();
    for chunk in by_name.chunks(EDGE_INSERT_CHUNK) {
        let rows = chunk.join(",");
        conn.query(&format!(
            "UNWIND [{rows}] AS r \
             MATCH (src:{nt} {{id: r.s}})-[e:{et}]->(dst:{nt}) \
             WHERE dst.name = r.t AND e.kind = r.k \
               AND (r.k <> 'calls' \
                 OR coalesce(src.file, '') = '' \
                 OR coalesce(src.file, '') <> coalesce(dst.file, '') \
                 OR coalesce(e.confidence, '') IN ['resolved', 'inferred']) DELETE e"
        ))
        .map_err(|e| GitCortexError::Store(format!("clear resolved references: {e}")))?;
    }
    let mut doomed = Vec::new();
    for chunk in by_package.chunks(EDGE_INSERT_CHUNK) {
        let rows = chunk.join(",");
        let mut found = conn
            .query(&format!(
                "UNWIND [{rows}] AS r \
                 MATCH (src:{nt} {{id: r.s}})-[e:{et}]->(dst:{nt}) \
                 WHERE dst.name = r.t AND e.kind = r.k \
                 RETURN DISTINCT src.id, dst.id, e.kind, dst.file, dst.qualified_name, \
                                 dst.name, coalesce(e.line, -1), coalesce(e.confidence, '')"
            ))
            .map_err(|e| GitCortexError::Store(format!("find qualified references: {e}")))?;
        for row in found.by_ref() {
            let src_id = str_val(&row[0])?;
            let kind = str_val(&row[2])?;
            let line = i64_val(&row[6])?;
            let confidence = str_val(&row[7])?;
            if clears.clears(&EdgeView {
                src_id: &src_id,
                kind: &edge_kind_from_str(&kind),
                dst_file: &str_val(&row[3])?,
                dst_qualified_name: &str_val(&row[4])?,
                dst_name: &str_val(&row[5])?,
                line,
                confidence: EdgeConfidence::from_label(&confidence),
            }) {
                doomed.push(format!(
                    "{{s:'{}',d:'{}',k:'{}',ln:{line},cf:'{}'}}",
                    esc(&src_id),
                    esc(&str_val(&row[1])?),
                    esc(&kind),
                    esc(&confidence),
                ));
            }
        }
    }
    for chunk in doomed.chunks(EDGE_INSERT_CHUNK) {
        let rows = chunk.join(",");
        conn.query(&format!(
            "UNWIND [{rows}] AS r \
             MATCH (src:{nt} {{id: r.s}})-[e:{et}]->(dst:{nt} {{id: r.d}}) \
             WHERE e.kind = r.k AND coalesce(e.line, -1) = r.ln \
               AND coalesce(e.confidence, '') = r.cf DELETE e"
        ))
        .map_err(|e| GitCortexError::Store(format!("clear qualified references: {e}")))?;
    }
    Ok(())
}

#[cfg(test)]
thread_local! {
    static FAIL_RECONCILE_AFTER_CLEAR: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn reconcile_reference_facts(
    conn: &Connection,
    nt: &str,
    et: &str,
    facts: Vec<RawReference>,
) -> Result<()> {
    if facts.is_empty() {
        return Ok(());
    }

    clear_resolved_references(conn, nt, et, &facts)?;
    #[cfg(test)]
    if FAIL_RECONCILE_AFTER_CLEAR.with(std::cell::Cell::get) {
        return Err(GitCortexError::Store("injected reconcile failure".into()));
    }

    let caller_file = facts
        .iter()
        .map(|fact| (fact.src_id.clone(), fact.src_file.clone()))
        .collect::<HashMap<_, _>>();
    let mut calls = Vec::new();
    let mut by_kind: HashMap<EdgeKind, Vec<(NodeId, String)>> = HashMap::new();
    for fact in facts {
        let src = NodeId::try_from(fact.src_id.as_str())?;
        if fact.kind == EdgeKind::Calls {
            if fact.line >= 0 {
                calls.push((src, fact.target_name, fact.line as u32));
            }
        } else {
            by_kind
                .entry(fact.kind)
                .or_default()
                .push((src, fact.target_name));
        }
    }

    let caller_files: HashSet<String> = caller_file.values().cloned().collect();
    let mut imported_by_file = imported_target_names_by_file(conn, nt, et, &caller_files)?;

    // Imports must exist before other relationships are classified as
    // import-verified (`Resolved`). Newly resolved imports are merged into
    // `imported_by_file` in memory so subsequent lookups do not rely on
    // intra-transaction edge visibility.
    if let Some(imports) = by_kind.remove(&EdgeKind::Imports) {
        resolve_deferred_batch(
            conn,
            nt,
            et,
            &imports,
            &caller_file,
            EdgeKind::Imports,
            &mut imported_by_file,
        )?;
    }
    resolve_calls_batch(conn, nt, et, &calls, &caller_file, &imported_by_file)?;
    for kind in [
        EdgeKind::Uses,
        EdgeKind::Implements,
        EdgeKind::Inherits,
        EdgeKind::Throws,
        EdgeKind::Annotated,
        EdgeKind::References,
        EdgeKind::HandledBy,
    ] {
        if let Some(pairs) = by_kind.remove(&kind) {
            resolve_deferred_batch(
                conn,
                nt,
                et,
                &pairs,
                &caller_file,
                kind,
                &mut imported_by_file,
            )?;
        }
    }
    Ok(())
}

// ── KuzuGraphStore ────────────────────────────────────────────────────────────

/// Outcome of planning or executing [`KuzuGraphStore::prune_branches`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BranchGcReport {
    pub dropped: Vec<String>,
    pub kept: usize,
    /// Pre-registry Kuzu table keys not present in `branches.json`; reported
    /// for visibility and never dropped automatically.
    pub unregistered: Vec<String>,
}

/// Local KuzuDB-backed implementation of [`GraphStore`].
///
/// One database file per repo (`graph.kuzu`), with per-branch node/edge tables
/// inside it. A fresh `Connection` is created for each operation so we avoid
/// the self-referential lifetime that `Mutex<Connection<'db>>` would require.
pub struct KuzuGraphStore {
    db: Database,
    repo_id: String,
    /// Cache of sanitized branch keys already persisted in `branches.json` so
    /// read queries do not rewrite the registry on every `ensure_branch` call.
    registered_branches: std::sync::RwLock<HashSet<String>>,
    /// Held for the store's lifetime so every in-process Kuzu owner participates
    /// in the same cross-process exclusion protocol.
    _repository_lock: Option<branch::RepositoryLock>,
}

fn busy_lock_message(owner: &str) -> String {
    if owner.is_empty() {
        return "repository graph is busy (owner unknown); retry after current command completes or stop active `gcx` processes".to_owned();
    }
    if owner.contains("(viz)") {
        format!("repository graph is busy ({owner}); stop `gcx viz` with Ctrl-C, then retry")
    } else if owner.contains("(repository daemon)") {
        format!(
            "repository graph is busy ({owner}); close editor MCP sessions (or wait for the daemon), then retry"
        )
    } else {
        format!("repository graph is busy ({owner}); retry after current command completes")
    }
}

fn acquire_repository_lock(repo_root: &Path, operation: &str) -> Result<branch::RepositoryLock> {
    let mut lock = branch::RepositoryLock::try_acquire(repo_root)?.ok_or_else(|| {
        let owner = branch::repository_lock_owner(repo_root);
        GitCortexError::Store(busy_lock_message(&owner))
    })?;
    lock.set_owner(&format!("pid {} ({operation})", std::process::id()))?;
    Ok(lock)
}

impl KuzuGraphStore {
    /// Open (or create) the graph database for the repo at `repo_root`.
    ///
    /// Existing data with a different schema is never deleted as a side effect
    /// of a query, hook, or server startup. An explicit `gcx init` performs the
    /// rebuild through [`Self::open_for_init`].
    pub fn open(repo_root: &Path) -> Result<Self> {
        let lock = acquire_repository_lock(repo_root, "graph operation")?;
        Self::open_with_schema_policy(repo_root, false, Some(lock))
    }

    /// Open the graph as the shared local MCP owner.
    pub fn open_for_daemon(repo_root: &Path) -> Result<Self> {
        let lock = acquire_repository_lock(repo_root, "repository daemon")?;
        Self::open_with_schema_policy(repo_root, false, Some(lock))
    }

    /// Open the graph for `gcx viz`, recording the `viz` owner so contending
    /// CLI readers report actionable Ctrl-C recovery guidance.
    pub fn open_for_viz(repo_root: &Path) -> Result<Self> {
        let lock = acquire_repository_lock(repo_root, "viz")?;
        Self::open_with_schema_policy(repo_root, false, Some(lock))
    }

    /// Open the graph for an explicit initialization operation, rebuilding an
    /// incompatible store only while exclusive repository ownership is held.
    pub fn open_for_init(repo_root: &Path) -> Result<Self> {
        let lock = acquire_repository_lock(repo_root, "initialization")?;
        Self::open_with_schema_policy(repo_root, true, Some(lock))
    }

    /// Storage directory identifier for this open store.
    pub fn repo_id(&self) -> &str {
        &self.repo_id
    }

    /// Try to open the graph store without failing when another process holds
    /// the repository lock. Returns `Ok(None)` if the lock is currently held.
    pub fn try_open_if_unlocked(repo_root: &Path, operation: &str) -> Result<Option<Self>> {
        let Some(mut lock) = branch::RepositoryLock::try_acquire(repo_root)? else {
            return Ok(None);
        };
        lock.set_owner(&format!("pid {} ({operation})", std::process::id()))?;
        Self::open_with_schema_policy(repo_root, false, Some(lock)).map(Some)
    }

    /// List sanitized branch keys currently present as tables in the Kuzu DB.
    pub fn list_branch_tables(&self) -> Result<Vec<String>> {
        let conn = self.conn()?;
        db_schema::list_branch_table_keys(&conn)
    }

    /// Dry-run branch garbage collection using `keep`.
    ///
    /// [`branch::BranchKind::Commit`] entries are always retained regardless of
    /// what `keep` returns. Pre-registry Kuzu tables (keys absent from
    /// `branches.json`) are reported in `unregistered` and never dropped.
    pub fn plan_prune_branches(
        &self,
        keep: &dyn Fn(&crate::meta::BranchEntry) -> bool,
    ) -> Result<BranchGcReport> {
        let entries = crate::meta::read_branch_registry(&self.repo_id)?;
        let registered_keys: HashSet<&str> = entries.iter().map(|e| e.key.as_str()).collect();
        let conn = self.conn()?;
        let table_keys = db_schema::list_branch_table_keys(&conn)?;
        let unregistered = table_keys
            .into_iter()
            .filter(|k| !registered_keys.contains(k.as_str()))
            .collect();

        let mut dropped = Vec::new();
        let mut kept = 0usize;
        for entry in &entries {
            if entry.kind == branch::BranchKind::Commit || keep(entry) {
                kept += 1;
            } else {
                dropped.push(entry.name.clone());
            }
        }
        Ok(BranchGcReport {
            dropped,
            kept,
            unregistered,
        })
    }

    /// Drop Kuzu tables, sidecars (`{key}.sha`, `{key}.dirty`,
    /// `embeddings_{key}.bin`), and registry entries for every registered branch
    /// where `keep` returns `false`.
    ///
    /// [`branch::BranchKind::Commit`] entries are ALWAYS retained (both default
    /// and explicit GC preserve commit snapshots). Pre-registry Kuzu tables not
    /// present in `branches.json` are reported in `unregistered` and left
    /// untouched.
    pub fn prune_branches(
        &mut self,
        keep: &dyn Fn(&crate::meta::BranchEntry) -> bool,
    ) -> Result<BranchGcReport> {
        let entries = crate::meta::read_branch_registry(&self.repo_id)?;
        let registered_keys: HashSet<&str> = entries.iter().map(|e| e.key.as_str()).collect();
        let mut conn = self.conn()?;
        let table_keys = db_schema::list_branch_table_keys(&conn)?;
        let unregistered = table_keys
            .into_iter()
            .filter(|k| !registered_keys.contains(k.as_str()))
            .collect();

        let dir = branch::data_dir(&self.repo_id);
        let mut retained = Vec::with_capacity(entries.len());
        let mut dropped = Vec::new();
        let mut dropped_keys = Vec::new();

        for entry in entries {
            if entry.kind == branch::BranchKind::Commit || keep(&entry) {
                retained.push(entry);
            } else {
                db_schema::drop_branch(&mut conn, &entry.key)?;
                for sidecar in [
                    dir.join(format!("{}.sha", entry.key)),
                    dir.join(format!("{}.dirty", entry.key)),
                    dir.join(format!("{}.overlay", entry.key)),
                    dir.join(format!("{}.ignore", entry.key)),
                    dir.join(format!("{}.epoch", entry.key)),
                    dir.join(format!("embeddings_{}.bin", entry.key)),
                ] {
                    if let Err(err) = std::fs::remove_file(&sidecar) {
                        if err.kind() != std::io::ErrorKind::NotFound {
                            return Err(GitCortexError::Io(err));
                        }
                    }
                }
                dropped.push(entry.name);
                dropped_keys.push(entry.key);
            }
        }

        if !dropped.is_empty() {
            crate::meta::write_branch_registry(&self.repo_id, &retained)?;
            if let Ok(mut set) = self.registered_branches.write() {
                for key in &dropped_keys {
                    set.remove(key);
                }
            }
        }

        Ok(BranchGcReport {
            dropped,
            kept: retained.len(),
            unregistered,
        })
    }

    fn open_with_schema_policy(
        repo_root: &Path,
        allow_rebuild: bool,
        repository_lock: Option<branch::RepositoryLock>,
    ) -> Result<Self> {
        let repo_id = branch::storage_repo_id(repo_root);
        compact::recover_pre_compact_if_needed(&repo_id)?;
        let db_path = branch::db_path(&repo_id);
        let existing_store = db_path.exists();
        let persisted_schema = branch::read_schema_version(&repo_id);
        if persisted_schema != SCHEMA_VERSION {
            if existing_store && !allow_rebuild {
                return Err(GitCortexError::Store(format!(
                    "graph schema version {persisted_schema} is incompatible with expected version {SCHEMA_VERSION}; run `gcx init` to rebuild the local index"
                )));
            }
            if existing_store {
                eprintln!(
                    "gitcortex: schema version mismatch (expected {}); rebuilding graph store during explicit initialization",
                    SCHEMA_VERSION
                );
                branch::wipe_repo_data(&repo_id)?;
            }
            branch::write_schema_version(&repo_id, SCHEMA_VERSION)?;
        }

        let db_path = branch::db_path(&repo_id);
        if let Some(parent) = db_path.parent() {
            std::fs::create_dir_all(parent)?;
        }

        let db = Database::new(&db_path, SystemConfig::default()).map_err(|error| {
            let detail = error.to_string();
            if detail.to_ascii_lowercase().contains("lock") {
                GitCortexError::Store(
                    "graph store is already owned by another process; close active editor MCP sessions or stop `gcx viz`, then retry"
                        .to_owned(),
                )
            } else {
                GitCortexError::Store(format!("open db: {detail}"))
            }
        })?;

        crate::meta::record_repo_open(&repo_id, repo_root)?;
        let registered = crate::meta::read_branch_registry(&repo_id)
            .unwrap_or_default()
            .into_iter()
            .map(|entry| entry.key)
            .collect();

        Ok(Self {
            db,
            repo_id,
            registered_branches: std::sync::RwLock::new(registered),
            _repository_lock: repository_lock,
        })
    }

    /// Persisted raw reference facts as `(src_id, src_file, target_name, kind, line)`.
    /// Test support only: lets rebuild-equivalence checks cover the table that
    /// later edge resolution reads.
    #[doc(hidden)]
    #[allow(clippy::type_complexity)]
    pub fn list_reference_facts(
        &self,
        branch: &str,
    ) -> Result<Vec<(String, String, String, String, i64)>> {
        self.ensure_branch(branch)?;
        let rt = db_schema::reference_table(branch);
        let conn = self.conn()?;
        let mut rows = conn
            .query(&format!(
                "MATCH (ref:{rt}) RETURN ref.src_id, ref.src_file, ref.target_name, ref.kind, ref.line"
            ))
            .map_err(|e| GitCortexError::Store(format!("list reference facts: {e}")))?;
        let mut facts = Vec::new();
        for row in rows.by_ref() {
            facts.push((
                str_val(&row[0])?,
                str_val(&row[1])?,
                str_val(&row[2])?,
                str_val(&row[3])?,
                i64_val(&row[4])?,
            ));
        }
        Ok(facts)
    }

    // ── Private helpers ──────────────────────────────────────────────────────

    fn conn(&self) -> Result<Connection<'_>> {
        Connection::new(&self.db)
            .map_err(|e| GitCortexError::Store(format!("open connection: {e}")))
    }

    fn ensure_branch(&self, branch: &str) -> Result<()> {
        let mut conn = self.conn()?;
        db_schema::ensure_branch(&mut conn, branch)?;
        let key = branch::sanitize(branch);
        let already_registered = self
            .registered_branches
            .read()
            .map(|set| set.contains(&key))
            .unwrap_or(false);
        if !already_registered {
            crate::meta::ensure_branch_registered(&self.repo_id, branch)?;
            if let Ok(mut set) = self.registered_branches.write() {
                set.insert(key);
            }
        }
        Ok(())
    }
}

// ── GraphStore impl ───────────────────────────────────────────────────────────

impl GraphStore for KuzuGraphStore {
    // ── Write path ────────────────────────────────────────────────────────────

    fn apply_diff(&mut self, branch: &str, diff: &GraphDiff) -> Result<()> {
        if diff.is_empty() {
            return Ok(());
        }

        self.ensure_branch(branch)?;
        let nt = db_schema::node_table(branch);
        let et = db_schema::edge_table(branch);
        let rt = db_schema::reference_table(branch);
        let conn = self.conn()?;
        let caller_file: HashMap<String, String> = diff
            .added_nodes
            .iter()
            .map(|node| (node.id.as_str(), node.file.to_string_lossy().into_owned()))
            .collect();
        let new_reference_facts = reference_facts(diff, &caller_file);

        // ── Fast path: bulk COPY load for a fresh full index ───────────────────
        // When the branch's node table is empty this is a first full index.
        // Stage the nodes/edges as CSV and `COPY` them in — ~100× faster than
        // per-row MATCH/CREATE on large repos.
        //
        // The diff's `removed_*` fields are ignored on this path: the indexer
        // emits a `removed_files` entry for every parsed file (so an incremental
        // re-parse first clears the old nodes), but against an empty table those
        // deletes are vacuous. Deferred cross-file
        // resolution is likewise skipped — on a full index every in-repo name
        // is already in `added_edges`; the only `deferred_*` left are external
        // (stdlib) names the store couldn't resolve anyway.
        let empty = node_table_is_empty(&conn, &nt)?;
        let refs_empty = empty && reference_table_is_empty(&conn, &rt)?;
        if empty {
            if refs_empty {
                let mut seen_ref_ids = HashSet::with_capacity(new_reference_facts.len());
                let unique_refs: Vec<RawReference> = new_reference_facts
                    .into_iter()
                    .filter(|fact| seen_ref_ids.insert(fact.id.clone()))
                    .collect();
                let reconciled_edges = bulk::reconcile_full_index_edges(
                    &diff.added_nodes,
                    &diff.added_edges,
                    &unique_refs,
                );
                bulk_apply(
                    &conn,
                    &nt,
                    &et,
                    &rt,
                    &diff.added_nodes,
                    &reconciled_edges,
                    &unique_refs,
                )?;
            } else {
                let affected_names = diff
                    .added_nodes
                    .iter()
                    .flat_map(|node| {
                        reference_names(
                            &node.file.to_string_lossy(),
                            &node.qualified_name,
                            &node.name,
                        )
                    })
                    .chain(
                        new_reference_facts
                            .iter()
                            .map(|fact| fact.target_name.clone()),
                    )
                    .collect::<HashSet<_>>();
                bulk_apply(
                    &conn,
                    &nt,
                    &et,
                    &rt,
                    &diff.added_nodes,
                    &diff.added_edges,
                    &[],
                )?;
                persist_reference_facts(&conn, &rt, &new_reference_facts)?;
                reconcile_reference_names(&conn, &nt, &et, &rt, &affected_names)?;
            }
            branch::bump_mutation_epoch(&self.repo_id, branch)?;
            return Ok(());
        }

        let replaced_files: HashSet<String> = diff
            .removed_files
            .iter()
            .map(|file| file.to_string_lossy().into_owned())
            .collect();
        let mut before_defs: HashSet<(String, String, String, String, String)> = HashSet::new();
        let mut before_file_ids: HashSet<String> = HashSet::new();
        if !replaced_files.is_empty() {
            let files = replaced_files
                .iter()
                .map(|file| format!("'{}'", esc(file)))
                .collect::<Vec<_>>()
                .join(",");
            let mut rows = conn
                .query(&format!(
                    "MATCH (node:{nt}) WHERE node.file IN [{files}] AND node.kind <> 'folder' \
                     RETURN node.id, node.name, node.kind, node.file, node.qualified_name"
                ))
                .map_err(|e| GitCortexError::Store(format!("capture replaced defs: {e}")))?;
            for row in rows.by_ref() {
                let id = str_val(&row[0])?;
                before_file_ids.insert(id.clone());
                before_defs.insert((
                    id,
                    str_val(&row[1])?,
                    str_val(&row[2])?,
                    str_val(&row[3])?,
                    str_val(&row[4])?,
                ));
            }
        }
        let explicit_removed_ids: HashSet<String> =
            diff.removed_node_ids.iter().map(NodeId::as_str).collect();
        if !diff.removed_node_ids.is_empty() {
            let ids = diff
                .removed_node_ids
                .iter()
                .map(|id| format!("'{}'", esc(&id.as_str())))
                .collect::<Vec<_>>()
                .join(",");
            let mut rows = conn
                .query(&format!(
                    "MATCH (node:{nt}) WHERE node.id IN [{ids}] AND node.kind <> 'folder' \
                     RETURN node.id, node.name, node.kind, node.file, node.qualified_name"
                ))
                .map_err(|e| GitCortexError::Store(format!("capture removed defs: {e}")))?;
            for row in rows.by_ref() {
                before_defs.insert((
                    str_val(&row[0])?,
                    str_val(&row[1])?,
                    str_val(&row[2])?,
                    str_val(&row[3])?,
                    str_val(&row[4])?,
                ));
            }
        }
        let mut after_defs: HashSet<(String, String, String, String, String)> = HashSet::new();
        let mut added_non_folder_ids: HashSet<String> = HashSet::new();
        let mut added_qname_counts: HashMap<(String, String, String), usize> = HashMap::new();
        for node in &diff.added_nodes {
            if node.kind == NodeKind::Folder {
                continue;
            }
            let id = node.id.as_str();
            if !added_non_folder_ids.insert(id.clone()) {
                continue;
            }
            let file_str = node.file.to_string_lossy().into_owned();
            let kind_str = node.kind.to_string();
            *added_qname_counts
                .entry((
                    file_str.clone(),
                    node.qualified_name.clone(),
                    kind_str.clone(),
                ))
                .or_default() += 1;
            after_defs.insert((
                id,
                node.name.clone(),
                kind_str,
                file_str,
                node.qualified_name.clone(),
            ));
        }

        // Nodes in `replaced_files` whose stable NodeId still appears in
        // `diff.added_nodes` are updated in-place instead of deleted and
        // recreated. That keeps all incoming edges from unchanged files intact
        // in O(1) work instead of deleting and re-inserting thousands of hub edges.
        let surviving_ids: HashSet<String> = before_file_ids
            .iter()
            .filter(|id| added_non_folder_ids.contains(*id) && !explicit_removed_ids.contains(*id))
            .cloned()
            .collect();
        let removed_file_node_ids: HashSet<String> = before_file_ids
            .iter()
            .filter(|id| !surviving_ids.contains(*id))
            .cloned()
            .collect();
        let incoming_edges =
            incoming_edges_to_node_ids(&conn, &nt, &et, &removed_file_node_ids, &replaced_files)?;

        let mut changed_def_names: HashSet<String> = before_defs
            .symmetric_difference(&after_defs)
            .flat_map(|(_, name, _, file, qname)| reference_names(file, qname, name))
            .collect();
        // If any replaced file has duplicate (file, qualified_name, kind) nodes,
        // `restore_incoming_edges` skips them; include their names so reconciliation
        // re-evaluates unchanged callers from stored reference facts.
        for node in &diff.added_nodes {
            if node.kind == NodeKind::Folder {
                continue;
            }
            let key = (
                node.file.to_string_lossy().into_owned(),
                node.qualified_name.clone(),
                node.kind.to_string(),
            );
            if added_qname_counts.get(&key).copied().unwrap_or(0) > 1 {
                changed_def_names.extend(reference_names(&key.0, &node.qualified_name, &node.name));
            }
        }

        // Transaction 1: commit all deletes first.
        // KuzuDB has a quirk where DELETE + CREATE in the same transaction
        // can produce NULL for the last STRING column in newly created nodes.
        // Splitting into separate transactions avoids this.
        conn.query("BEGIN TRANSACTION")
            .map_err(|e| GitCortexError::Store(format!("begin delete transaction: {e}")))?;

        for chunk in replaced_files
            .iter()
            .collect::<Vec<_>>()
            .chunks(DEFERRED_CHUNK)
        {
            let files = chunk
                .iter()
                .map(|file| format!("'{}'", esc(file)))
                .collect::<Vec<_>>()
                .join(",");
            conn.query(&format!(
                "MATCH (ref:{rt}) WHERE ref.src_file IN [{files}] DELETE ref"
            ))
            .map_err(|e| GitCortexError::Store(format!("delete stale reference facts: {e}")))?;
        }
        for chunk in diff.removed_node_ids.chunks(DEFERRED_CHUNK) {
            let ids = chunk
                .iter()
                .map(|id| format!("'{}'", esc(&id.as_str())))
                .collect::<Vec<_>>()
                .join(",");
            conn.query(&format!(
                "MATCH (ref:{rt}) WHERE ref.src_id IN [{ids}] DELETE ref"
            ))
            .map_err(|e| GitCortexError::Store(format!("delete removed-source references: {e}")))?;
        }

        // 1. Delete outgoing edges emitted by replaced/deleted files so
        //    re-parsed edges and references start clean (this also clears
        //    intra-file edges and self-loops).
        for file in &replaced_files {
            let file_str = esc(file);
            conn.query(&format!(
                "MATCH (n:{nt})-[e:{et}]->(:{nt}) \
                 WHERE n.file = '{file_str}' AND n.kind <> 'folder' DELETE e"
            ))
            .map_err(|e| GitCortexError::Store(format!("delete file outgoing edges: {e}")))?;
        }

        // 2. Delete actually-removed nodes (deleted symbols/files plus explicit
        //    `removed_node_ids`). Delete incident edges explicitly before
        //    deleting the nodes to avoid KuzuDB 0.11.3's `DETACH DELETE`
        //    `deleted == reverseDeleted` assertion on dense graphs.
        let mut nodes_to_delete: Vec<String> = removed_file_node_ids
            .union(&explicit_removed_ids)
            .cloned()
            .collect();
        nodes_to_delete.sort();
        for chunk in nodes_to_delete.chunks(DEFERRED_CHUNK) {
            let ids = chunk
                .iter()
                .map(|id| format!("'{}'", esc(id)))
                .collect::<Vec<_>>()
                .join(",");
            conn.query(&format!(
                "MATCH (n:{nt})-[e:{et}]->(:{nt}) WHERE n.id IN [{ids}] DELETE e"
            ))
            .map_err(|e| GitCortexError::Store(format!("delete node outgoing edges: {e}")))?;
            conn.query(&format!(
                "MATCH (:{nt})-[e:{et}]->(n:{nt}) WHERE n.id IN [{ids}] DELETE e"
            ))
            .map_err(|e| GitCortexError::Store(format!("delete node incoming edges: {e}")))?;
            conn.query(&format!("MATCH (n:{nt}) WHERE n.id IN [{ids}] DELETE n"))
                .map_err(|e| GitCortexError::Store(format!("delete nodes: {e}")))?;
        }

        // 2b. Prune ancestor Folder nodes of removed files that have no remaining
        //     child file or live subfolder via Contains (bottom-up).
        let mut candidate_folders: Vec<String> = diff
            .removed_files
            .iter()
            .flat_map(|file| file.ancestors().skip(1))
            .filter(|dir| !dir.as_os_str().is_empty())
            .map(|dir| dir.to_string_lossy().into_owned())
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        candidate_folders.sort_by_key(|dir| std::cmp::Reverse(dir.len()));
        for dir in &candidate_folders {
            let dir_str = esc(dir);
            let mut rows = conn
                .query(&format!(
                    "MATCH (f:{nt}) WHERE f.file = '{dir_str}' AND f.kind = 'folder' \
                     AND NOT EXISTS {{ \
                         MATCH (f)-[:{et} {{kind: 'contains'}}]->(child:{nt}) \
                         WHERE child.kind = 'file' OR child.kind = 'folder' \
                     }} \
                     RETURN f.id"
                ))
                .map_err(|e| GitCortexError::Store(format!("find empty folder: {e}")))?;
            let mut empty_ids = Vec::new();
            for row in rows.by_ref() {
                empty_ids.push(str_val(&row[0])?);
            }
            for id in empty_ids {
                let id_str = esc(&id);
                conn.query(&format!(
                    "MATCH (f:{nt}) WHERE f.id = '{id_str}' DETACH DELETE f"
                ))
                .map_err(|e| GitCortexError::Store(format!("delete empty folder: {e}")))?;
            }
        }

        // 3. Remove explicit edges.
        for (src, dst, kind) in &diff.removed_edges {
            let s = esc(&src.as_str());
            let d = esc(&dst.as_str());
            let k = esc(&kind.to_string());
            conn.query(&format!(
                "MATCH (s:{nt})-[e:{et}]->(d:{nt}) \
                 WHERE s.id = '{s}' AND d.id = '{d}' AND e.kind = '{k}' \
                 DELETE e"
            ))
            .map_err(|e| GitCortexError::Store(format!("delete edge: {e}")))?;
        }

        conn.query("COMMIT")
            .map_err(|e| GitCortexError::Store(format!("commit deletes: {e}")))?;

        // Build a remap table: for each Folder node in the diff, if a folder at
        // that path already exists in the DB, reuse its ID so that existing
        // Contains edges to sibling files are preserved.
        // One batch query instead of one query per folder.
        let mut id_remap: HashMap<String, String> = HashMap::new();
        let folder_nodes: Vec<&Node> = diff
            .added_nodes
            .iter()
            .filter(|n| n.kind == NodeKind::Folder)
            .collect();
        if !folder_nodes.is_empty() {
            let path_list = folder_nodes
                .iter()
                .map(|n| format!("'{}'", esc(n.file.to_string_lossy().as_ref())))
                .collect::<Vec<_>>()
                .join(", ");
            let mut rows = conn
                .query(&format!(
                    "MATCH (n:{nt}) WHERE n.file IN [{path_list}] AND n.kind = 'folder' \
                     RETURN n.file, n.id"
                ))
                .map_err(|e| GitCortexError::Store(e.to_string()))?;
            let mut existing_by_path: HashMap<String, String> = HashMap::new();
            for row in rows.by_ref() {
                if let (Ok(file), Ok(id)) = (str_val(&row[0]), str_val(&row[1])) {
                    existing_by_path.insert(file, id);
                }
            }
            for node in &folder_nodes {
                let path_str = node.file.to_string_lossy().into_owned();
                if let Some(existing_id) = existing_by_path.get(&path_str) {
                    tracing::debug!("folder remap: {} → {}", node.file.display(), existing_id);
                    id_remap.insert(node.id.as_str().to_owned(), existing_id.clone());
                }
            }
        }

        // Transaction 2: insert genuinely new nodes and update surviving nodes
        // in-place. Deduplicate by ID first so a rename delta (or any other case
        // producing the same NodeId twice) never hits a PK violation.
        conn.query("BEGIN TRANSACTION")
            .map_err(|e| GitCortexError::Store(format!("begin node insert transaction: {e}")))?;

        let mut seen_node_ids: HashSet<String> = HashSet::new();
        let mut create_rows: Vec<String> = Vec::new();
        let mut update_rows: Vec<String> = Vec::new();
        for node in &diff.added_nodes {
            let id = node.id.as_str();
            if !seen_node_ids.insert(id.clone()) || id_remap.contains_key(&id) {
                continue;
            }
            if surviving_ids.contains(&id) {
                update_rows.push(node_struct_literal(node));
            } else {
                create_rows.push(node_struct_literal(node));
            }
        }

        for chunk in create_rows.chunks(NODE_INSERT_CHUNK) {
            let list = chunk.join(", ");
            conn.query(&format!(
                "UNWIND [{list}] AS r \
                 CREATE (:{nt} {{\
                    id: r.id, kind: r.kind, name: r.name, \
                    qualified_name: r.qualified_name, file: r.file, \
                    start_line: r.start_line, end_line: r.end_line, loc: r.loc, \
                    visibility: r.visibility, is_async: r.is_async, is_unsafe: r.is_unsafe, \
                    is_static: r.is_static, is_abstract: r.is_abstract, is_final: r.is_final, \
                    is_property: r.is_property, is_generator: r.is_generator, is_const: r.is_const, \
                    generic_bounds: r.generic_bounds, \
                    def_signature: r.def_signature, def_body: r.def_body, def_doc: r.def_doc, \
                    def_start_byte: r.def_start_byte, def_end_byte: r.def_end_byte, \
                    complexity: r.complexity, annotations: r.annotations\
                 }})"
            ))
            .map_err(|e| GitCortexError::Store(format!("batch insert nodes: {e}")))?;
        }

        for chunk in update_rows.chunks(NODE_INSERT_CHUNK) {
            let list = chunk.join(", ");
            conn.query(&format!(
                "UNWIND [{list}] AS r \
                 MATCH (n:{nt} {{id: r.id}}) \
                 SET n.kind = r.kind, n.name = r.name, \
                     n.qualified_name = r.qualified_name, n.file = r.file, \
                     n.start_line = r.start_line, n.end_line = r.end_line, n.loc = r.loc, \
                     n.visibility = r.visibility, n.is_async = r.is_async, n.is_unsafe = r.is_unsafe, \
                     n.is_static = r.is_static, n.is_abstract = r.is_abstract, n.is_final = r.is_final, \
                     n.is_property = r.is_property, n.is_generator = r.is_generator, n.is_const = r.is_const, \
                     n.generic_bounds = r.generic_bounds, \
                     n.def_signature = r.def_signature, n.def_body = r.def_body, n.def_doc = r.def_doc, \
                     n.def_start_byte = r.def_start_byte, n.def_end_byte = r.def_end_byte, \
                     n.complexity = r.complexity, n.annotations = r.annotations"
            ))
            .map_err(|e| GitCortexError::Store(format!("batch update nodes: {e}")))?;
        }

        // Commit node inserts/updates so the edge MATCH queries in step 3 see them.
        conn.query("COMMIT")
            .map_err(|e| GitCortexError::Store(format!("commit nodes: {e}")))?;

        // Transaction 3: insert edges and resolve deferred references.
        // All-or-nothing: a failure anywhere, reconciliation included, rolls the
        // whole step back.
        conn.query("BEGIN TRANSACTION")
            .map_err(|e| GitCortexError::Store(format!("begin edge transaction: {e}")))?;
        let write_edges = || -> Result<()> {
            persist_reference_facts(&conn, &rt, &new_reference_facts)?;
            let facts =
                incremental_reference_facts(&conn, &rt, &new_reference_facts, &changed_def_names)?;
            // KuzuDB 0.11.3 can miss edges created earlier in the same transaction
            // when `UNWIND … DELETE` clears several callers, so edges the
            // reconciliation below would clear are never inserted.
            let clears = ReferenceClears::new(&facts);
            let edge_targets = edge_target_definitions(&conn, &nt, diff, &facts)?;

            // 4. Insert new edges. Deduplicate by (src,dst,kind) to avoid creating
            //    parallel edges. Remap folder IDs to existing DB nodes where applicable.
            //    MATCH yields nothing for missing endpoints → skip silently.
            let mut seen_edges: HashSet<(String, String, String)> = HashSet::new();
            let stored_folder_edges = if id_remap.is_empty() && surviving_ids.is_empty() {
                HashSet::new()
            } else {
                folder_edges(&conn, &nt, &et, !id_remap.is_empty(), &surviving_ids)?
            };
            let resolved = |id: String| id_remap.get(&id).cloned().unwrap_or(id);
            let edge_rows: Vec<String> = diff
                .added_edges
                .iter()
                .filter(|e| {
                    // Folders outlive updates, so their edges to each other can too.
                    !stored_folder_edges.contains(&(
                        resolved(e.src.as_str()),
                        resolved(e.dst.as_str()),
                        e.kind.to_string(),
                    ))
                })
                .filter(|e| {
                    edge_targets.get(&e.dst.as_str()).map_or(true, |dst| {
                        !clears.clears(&EdgeView {
                            src_id: &e.src.as_str(),
                            kind: &e.kind,
                            dst_file: &dst.file,
                            dst_qualified_name: &dst.qualified_name,
                            dst_name: &dst.name,
                            line: e.line.map_or(-1, i64::from),
                            confidence: e.confidence,
                        })
                    })
                })
                .filter(|e| {
                    let key = (
                        e.src.as_str().to_owned(),
                        e.dst.as_str().to_owned(),
                        e.kind.to_string(),
                    );
                    if e.kind == EdgeKind::Calls {
                        seen_edges.insert(key);
                        true
                    } else {
                        seen_edges.insert(key)
                    }
                })
                .map(|edge| {
                    let src_raw = edge.src.as_str();
                    let dst_raw = edge.dst.as_str();
                    let s = esc(id_remap
                        .get(&src_raw)
                        .map(String::as_str)
                        .unwrap_or(&src_raw));
                    let d = esc(id_remap
                        .get(&dst_raw)
                        .map(String::as_str)
                        .unwrap_or(&dst_raw));
                    let k = esc(&edge.kind.to_string());
                    let line = edge.line.map(|l| l as i64).unwrap_or(-1);
                    let conf = esc(&edge.confidence.to_string());
                    format!("{{s:'{s}', d:'{d}', k:'{k}', ln:{line}, cf:'{conf}'}}")
                })
                .collect();

            // Batch edge inserts via `UNWIND … MATCH … CREATE`. Edge rows are tiny
            // (three ids), so a larger chunk than nodes is fine. Endpoints missing
            // from the store yield no MATCH row and are skipped silently — same
            // semantics as the per-edge version.
            for chunk in edge_rows.chunks(EDGE_INSERT_CHUNK) {
                let list = chunk.join(", ");
                conn.query(&format!(
                    "UNWIND [{list}] AS r \
                 MATCH (s:{nt} {{id: r.s}}), (d:{nt} {{id: r.d}}) \
                 CREATE (s)-[:{et} {{kind: r.k, line: r.ln, confidence: r.cf}}]->(d)"
                ))
                .map_err(|e| GitCortexError::Store(format!("batch insert edges: {e}")))?;
            }

            restore_incoming_edges(
                &conn,
                &nt,
                &et,
                &incoming_edges,
                &diff.added_nodes,
                &clears,
                &mut seen_edges,
            )?;

            reconcile_reference_facts(&conn, &nt, &et, facts)
        };
        if let Err(e) = write_edges() {
            if let Err(rollback) = conn.query("ROLLBACK") {
                tracing::warn!("rollback edge transaction: {rollback}");
            }
            return Err(e);
        }
        conn.query("COMMIT")
            .map_err(|e| GitCortexError::Store(format!("commit edges: {e}")))?;

        branch::bump_mutation_epoch(&self.repo_id, branch)?;

        Ok(())
    }

    // ── Read path ─────────────────────────────────────────────────────────────

    fn lookup_symbol(&self, branch: &str, name: &str, fuzzy: bool) -> Result<Vec<Node>> {
        self.ensure_branch(branch)?;
        let nt = db_schema::node_table(branch);
        let name_esc = esc(name);
        let conn = self.conn()?;

        let condition = if fuzzy {
            format!("contains(n.name, '{name_esc}')")
        } else {
            format!("n.name = '{name_esc}'")
        };

        let mut result = conn
            .query(&format!(
                "MATCH (n:{nt}) WHERE {condition} RETURN {NODE_COLS} ORDER BY {SYMBOL_RANK}"
            ))
            .map_err(|e| GitCortexError::Store(e.to_string()))?;

        rows_to_nodes(&mut result)
    }

    fn find_callers(&self, branch: &str, function_name: &str) -> Result<Vec<Node>> {
        self.ensure_branch(branch)?;
        let nt = db_schema::node_table(branch);
        let et = db_schema::edge_table(branch);
        let name_esc = esc(function_name);
        let conn = self.conn()?;

        let mut result = conn
            .query(&format!(
                "MATCH (n:{nt})-[:{et} {{kind: 'calls'}}]->(callee:{nt}) \
                 WHERE callee.name = '{name_esc}' \
                 RETURN DISTINCT {NODE_COLS}"
            ))
            .map_err(|e| GitCortexError::Store(e.to_string()))?;

        rows_to_nodes(&mut result)
    }

    fn find_callers_with_confidence(
        &self,
        branch: &str,
        function_name: &str,
    ) -> Result<Vec<(Node, EdgeConfidence)>> {
        self.ensure_branch(branch)?;
        let nt = db_schema::node_table(branch);
        let et = db_schema::edge_table(branch);
        let name_esc = esc(function_name);
        let conn = self.conn()?;

        let result = conn
            .query(&format!(
                "MATCH (n:{nt})-[e:{et} {{kind: 'calls'}}]->(callee:{nt}) \
                 WHERE callee.name = '{name_esc}' \
                 RETURN {NODE_COLS}, e.confidence"
            ))
            .map_err(|e| GitCortexError::Store(e.to_string()))?;

        let mut out = Vec::new();
        for row in result {
            if row.len() <= NODE_COL_COUNT {
                tracing::debug!(
                    "skipping short row ({} cols) in find_callers_with_confidence",
                    row.len()
                );
                continue;
            }
            let conf_str = str_val(&row[NODE_COL_COUNT]).unwrap_or_default();
            let confidence = EdgeConfidence::from_label(&conf_str);
            match row_to_node(row) {
                Ok(node) => out.push((node, confidence)),
                Err(e) => {
                    tracing::debug!("skipping malformed row in find_callers_with_confidence: {e}")
                }
            }
        }
        Ok(out)
    }

    fn find_callers_by_id_with_confidence(
        &self,
        branch: &str,
        target_id: &str,
    ) -> Result<Vec<(Node, EdgeConfidence)>> {
        self.ensure_branch(branch)?;
        let nt = db_schema::node_table(branch);
        let et = db_schema::edge_table(branch);
        let id_esc = esc(target_id);
        let conn = self.conn()?;

        let result = conn
            .query(&format!(
                "MATCH (n:{nt})-[e:{et} {{kind: 'calls'}}]->(callee:{nt}) \
                 WHERE callee.id = '{id_esc}' \
                 RETURN {NODE_COLS}, e.confidence"
            ))
            .map_err(|e| GitCortexError::Store(e.to_string()))?;

        let mut out = Vec::new();
        for row in result {
            if row.len() <= NODE_COL_COUNT {
                tracing::debug!(
                    "skipping short row ({} cols) in find_callers_by_id_with_confidence",
                    row.len()
                );
                continue;
            }
            let confidence =
                EdgeConfidence::from_label(&str_val(&row[NODE_COL_COUNT]).unwrap_or_default());
            match row_to_node(row) {
                Ok(node) => out.push((node, confidence)),
                Err(e) => tracing::debug!(
                    "skipping malformed row in find_callers_by_id_with_confidence: {e}"
                ),
            }
        }
        Ok(out)
    }

    fn find_callers_deep(
        &self,
        branch: &str,
        function_name: &str,
        depth: u8,
    ) -> Result<CallersDeep> {
        let depth = depth.min(5);
        let mut hops: Vec<Vec<Node>> = Vec::new();
        // Track seen node IDs to avoid cycles.
        let mut seen: HashSet<String> = HashSet::new();
        // The frontier holds the *names* of nodes whose callers we search next.
        let mut frontier: Vec<String> = vec![function_name.to_owned()];
        seen.insert(function_name.to_owned());

        for _ in 0..depth {
            if frontier.is_empty() {
                break;
            }
            let mut hop_nodes: Vec<Node> = Vec::new();
            let mut next_frontier: Vec<String> = Vec::new();
            for target in &frontier {
                for caller in self.find_callers(branch, target)? {
                    let id = caller.id.as_str().to_owned();
                    if seen.insert(id) {
                        next_frontier.push(caller.name.clone());
                        hop_nodes.push(caller);
                    }
                }
            }
            hops.push(hop_nodes);
            frontier = next_frontier;
        }

        let total_affected: usize = hops.iter().map(|h| h.len()).sum();
        let risk_level = match total_affected {
            0..=2 => "LOW",
            3..=10 => "MEDIUM",
            11..=30 => "HIGH",
            _ => "CRITICAL",
        };

        Ok(CallersDeep { hops, risk_level })
    }

    fn symbol_context(&self, branch: &str, name: &str) -> Result<SymbolContext> {
        self.ensure_branch(branch)?;
        let nt = db_schema::node_table(branch);
        let et = db_schema::edge_table(branch);
        let name_esc = esc(name);
        let conn = self.conn()?;

        // Definition — best match by kind priority (type decl > fn/method >
        // … > module/file), so `wiki Echo` resolves to `type Echo` not a
        // same-named method.
        let mut def_result = conn
            .query(&format!(
                "MATCH (n:{nt}) WHERE n.name = '{name_esc}' \
                 RETURN {NODE_COLS} ORDER BY {SYMBOL_RANK} LIMIT 1"
            ))
            .map_err(|e| GitCortexError::Store(e.to_string()))?;
        let mut defs = rows_to_nodes(&mut def_result)?;
        if defs.is_empty() {
            return Err(GitCortexError::Store(format!(
                "symbol '{name}' not found on branch '{branch}'"
            )));
        }
        let definition = defs.remove(0);

        // Scope callers/callees/used-by to THIS specific definition (by id),
        // not by name. Otherwise a Java `welcome` would pull in callees from
        // a Python `welcome` that happens to share the name. `find_callers`
        // as a standalone tool remains name-based — callers without a specific
        // definition node have no other handle.
        let def_id = esc(&definition.id.as_str());

        let mut caller_result = conn
            .query(&format!(
                "MATCH (n:{nt})-[:{et} {{kind: 'calls'}}]->(callee:{nt}) \
                 WHERE callee.id = '{def_id}' \
                 RETURN DISTINCT {NODE_COLS}"
            ))
            .map_err(|e| GitCortexError::Store(e.to_string()))?;
        let callers = rows_to_nodes(&mut caller_result)?;

        let mut callee_result = conn
            .query(&format!(
                "MATCH (caller:{nt})-[:{et} {{kind: 'calls'}}]->(n:{nt}) \
                 WHERE caller.id = '{def_id}' \
                 RETURN {NODE_COLS}"
            ))
            .map_err(|e| GitCortexError::Store(e.to_string()))?;
        let callees = rows_to_nodes(&mut callee_result)?;

        let mut used_result = conn
            .query(&format!(
                "MATCH (n:{nt})-[:{et} {{kind: 'uses'}}]->(ty:{nt}) \
                 WHERE ty.id = '{def_id}' \
                 RETURN {NODE_COLS}"
            ))
            .map_err(|e| GitCortexError::Store(e.to_string()))?;
        let used_by = rows_to_nodes(&mut used_result)?;

        Ok(SymbolContext {
            definition,
            callers,
            callees,
            used_by,
        })
    }

    fn list_definitions(&self, branch: &str, file: &Path) -> Result<Vec<Node>> {
        self.ensure_branch(branch)?;
        let nt = db_schema::node_table(branch);
        let file_esc = esc(file.to_string_lossy().as_ref());
        let conn = self.conn()?;

        let mut result = conn
            .query(&format!(
                "MATCH (n:{nt}) WHERE n.file = '{file_esc}' \
                 RETURN {NODE_COLS} ORDER BY n.start_line"
            ))
            .map_err(|e| GitCortexError::Store(e.to_string()))?;

        rows_to_nodes(&mut result)
    }

    fn branch_diff(&self, from: &str, to: &str) -> Result<GraphDiff> {
        self.ensure_branch(from)?;
        self.ensure_branch(to)?;

        let from_nt = db_schema::node_table(from);
        let to_nt = db_schema::node_table(to);
        let conn = self.conn()?;

        let read_nodes = |node_table: &str| -> Result<Vec<Node>> {
            let mut rows = conn
                .query(&format!("MATCH (n:{node_table}) RETURN {NODE_COLS}"))
                .map_err(|e| GitCortexError::Store(e.to_string()))?;
            rows_to_nodes(&mut rows)
        };
        let from_nodes = read_nodes(&from_nt)?;
        let to_nodes = read_nodes(&to_nt)?;
        let from_by_id = from_nodes
            .iter()
            .map(|node| (node.id.as_str(), node))
            .collect::<HashMap<_, _>>();
        let to_by_id = to_nodes
            .iter()
            .map(|node| (node.id.as_str(), node))
            .collect::<HashMap<_, _>>();

        let mut diff = GraphDiff::default();
        for (id, node) in &to_by_id {
            match from_by_id.get(id) {
                None => diff.added_nodes.push((*node).clone()),
                Some(previous) if *previous != *node => diff.modified_nodes.push((*node).clone()),
                Some(_) => {}
            }
        }
        for (id, node) in &from_by_id {
            if !to_by_id.contains_key(id) {
                diff.removed_node_ids.push(node.id.clone());
            }
        }

        let from_et = db_schema::edge_table(from);
        let to_et = db_schema::edge_table(to);
        let read_edges = |node_table: &str, edge_table: &str| -> Result<Vec<Edge>> {
            let result = conn
                .query(&format!(
                    "MATCH (s:{node_table})-[e:{edge_table}]->(d:{node_table}) \
                     RETURN s.id, d.id, e.kind, e.line, e.confidence"
                ))
                .map_err(|e| GitCortexError::Store(e.to_string()))?;
            rows_to_edges(result)
        };
        let from_edges = read_edges(&from_nt, &from_et)?;
        let to_edges = read_edges(&to_nt, &to_et)?;
        let edge_key = |edge: &Edge| (edge.src.as_str(), edge.dst.as_str(), edge.kind.clone());
        let from_by_key: HashMap<_, _> = from_edges
            .iter()
            .map(|edge| (edge_key(edge), edge))
            .collect();
        let to_by_key: HashMap<_, _> = to_edges.iter().map(|edge| (edge_key(edge), edge)).collect();

        for (key, edge) in &to_by_key {
            if from_by_key.get(key).map(|previous| *previous != *edge) != Some(false) {
                diff.added_edges.push((*edge).clone());
            }
        }
        for (key, edge) in &from_by_key {
            if to_by_key.get(key).map(|next| *next != *edge) != Some(false) {
                diff.removed_edges
                    .push((edge.src.clone(), edge.dst.clone(), edge.kind.clone()));
            }
        }

        Ok(diff)
    }

    fn list_all_nodes(&self, branch: &str) -> Result<Vec<Node>> {
        self.ensure_branch(branch)?;
        let nt = db_schema::node_table(branch);
        let conn = self.conn()?;
        let mut result = conn
            .query(&format!("MATCH (n:{nt}) RETURN {NODE_COLS}"))
            .map_err(|e| GitCortexError::Store(e.to_string()))?;
        rows_to_nodes(&mut result)
    }

    fn search_nodes(&self, branch: &str, query: &str, limit: usize) -> Result<Vec<Node>> {
        self.ensure_branch(branch)?;
        let nt = db_schema::node_table(branch);
        // Lowercase both sides for case-insensitive substring matching.
        let q = esc(&query.to_ascii_lowercase());
        let conn = self.conn()?;
        // Push substring filtering, stable ordering, and the caller's exact
        // bound into Kuzu so pagination cannot depend on storage row order.
        let cap = limit.clamp(1, 10_000);
        let mut result = conn
            .query(&format!(
                "MATCH (n:{nt}) \
                 WHERE contains(lower(n.name), '{q}') OR contains(lower(n.qualified_name), '{q}') \
                 RETURN {NODE_COLS} \
                 ORDER BY n.qualified_name, n.file, n.start_line, n.id \
                 LIMIT {cap}"
            ))
            .map_err(|e| GitCortexError::Store(e.to_string()))?;
        rows_to_nodes(&mut result)
    }

    fn search_nodes_filtered(
        &self,
        branch: &str,
        query: &str,
        kind: Option<&str>,
        file: Option<&str>,
        limit: usize,
    ) -> Result<Vec<Node>> {
        self.ensure_branch(branch)?;
        let nt = db_schema::node_table(branch);
        let mut predicates = Vec::new();
        if !query.is_empty() {
            let q = esc(&query.to_ascii_lowercase());
            predicates.push(format!(
                "(contains(lower(n.name), '{q}') OR contains(lower(n.qualified_name), '{q}'))"
            ));
        }
        if let Some(kind) = kind.map(str::trim).filter(|value| !value.is_empty()) {
            predicates.push(format!(
                "lower(n.kind) = '{}'",
                esc(&kind.to_ascii_lowercase())
            ));
        }
        if let Some(file) = file.map(str::trim).filter(|value| !value.is_empty()) {
            let file = file.strip_prefix("./").unwrap_or(file);
            predicates.push(format!("n.file = '{}'", esc(file)));
        }
        let cap = limit.clamp(1, 10_000);
        let where_clause = if predicates.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", predicates.join(" AND "))
        };
        let conn = self.conn()?;
        let mut result = conn
            .query(&format!(
                "MATCH (n:{nt}) \
                 {where_clause} \
                 RETURN {NODE_COLS} \
                 ORDER BY n.qualified_name, n.file, n.start_line, n.id \
                 LIMIT {cap}"
            ))
            .map_err(|e| GitCortexError::Store(e.to_string()))?;
        rows_to_nodes(&mut result)
    }

    fn get_nodes_by_ids(&self, branch: &str, ids: &[String]) -> Result<Vec<Node>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        self.ensure_branch(branch)?;
        let nt = db_schema::node_table(branch);
        let conn = self.conn()?;
        let id_list = ids
            .iter()
            .map(|id| format!("'{}'", esc(id)))
            .collect::<Vec<_>>()
            .join(", ");
        let mut result = conn
            .query(&format!(
                "MATCH (n:{nt}) WHERE n.id IN [{id_list}] RETURN {NODE_COLS}"
            ))
            .map_err(|e| GitCortexError::Store(e.to_string()))?;
        rows_to_nodes(&mut result)
    }

    fn list_all_edges(&self, branch: &str) -> Result<Vec<Edge>> {
        self.ensure_branch(branch)?;
        let nt = db_schema::node_table(branch);
        let et = db_schema::edge_table(branch);
        let conn = self.conn()?;
        let result = conn
            .query(&format!(
                "MATCH (s:{nt})-[e:{et}]->(d:{nt}) RETURN s.id, d.id, e.kind, e.line, e.confidence"
            ))
            .map_err(|e| GitCortexError::Store(e.to_string()))?;
        rows_to_edges(result)
    }

    fn list_nodes_page(&self, branch: &str, offset: usize, limit: usize) -> Result<Vec<Node>> {
        self.ensure_branch(branch)?;
        let nt = db_schema::node_table(branch);
        let conn = self.conn()?;
        let mut result = conn
            .query(&format!(
                "MATCH (n:{nt}) RETURN {NODE_COLS} ORDER BY n.id SKIP {offset} LIMIT {limit}"
            ))
            .map_err(|e| GitCortexError::Store(e.to_string()))?;
        rows_to_nodes(&mut result)
    }

    fn list_edges_page(&self, branch: &str, offset: usize, limit: usize) -> Result<Vec<Edge>> {
        self.ensure_branch(branch)?;
        let nt = db_schema::node_table(branch);
        let et = db_schema::edge_table(branch);
        let conn = self.conn()?;
        let result = conn
            .query(&format!(
                "MATCH (s:{nt})-[e:{et}]->(d:{nt}) \
                 RETURN s.id, d.id, e.kind, e.line, e.confidence \
                 ORDER BY s.id, d.id, e.kind, e.line SKIP {offset} LIMIT {limit}"
            ))
            .map_err(|e| GitCortexError::Store(e.to_string()))?;
        rows_to_edges(result)
    }

    fn search_by_attributes(
        &self,
        branch: &str,
        filter: &AttributeFilter,
        limit: usize,
    ) -> Result<Vec<Node>> {
        self.ensure_branch(branch)?;
        let nt = db_schema::node_table(branch);
        let conn = self.conn()?;

        // Build AND-joined WHERE clauses from the set predicates.
        let mut clauses: Vec<String> = Vec::new();
        if let Some(k) = &filter.kind {
            clauses.push(format!("n.kind = '{}'", esc(&k.to_string())));
        }
        if let Some(a) = filter.is_async {
            clauses.push(format!("n.is_async = {a}"));
        }
        if let Some(v) = &filter.visibility {
            clauses.push(format!("n.visibility = '{}'", esc(&vis_str(v))));
        }
        // complexity is stored as -1 when absent; a bound must also exclude -1.
        if let Some(min) = filter.min_complexity {
            clauses.push(format!("n.complexity >= {min} AND n.complexity >= 0"));
        }
        if let Some(max) = filter.max_complexity {
            clauses.push(format!("n.complexity <= {max} AND n.complexity >= 0"));
        }
        if let Some(sub) = &filter.name_contains {
            clauses.push(format!(
                "contains(lower(n.name), '{}')",
                esc(&sub.to_ascii_lowercase())
            ));
        }
        if let Some(ann) = &filter.annotation {
            // annotations stored pipe-joined; substring match finds the name.
            clauses.push(format!(
                "contains(lower(n.annotations), '{}')",
                esc(&ann.to_ascii_lowercase())
            ));
        }

        let where_clause = if clauses.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", clauses.join(" AND "))
        };

        let mut result = conn
            .query(&format!(
                "MATCH (n:{nt}) {where_clause} \
                 RETURN {NODE_COLS} ORDER BY {SYMBOL_RANK} LIMIT {limit}"
            ))
            .map_err(|e| GitCortexError::Store(e.to_string()))?;
        rows_to_nodes(&mut result)
    }

    fn graph_stats(&self, branch: &str) -> Result<GraphStats> {
        self.ensure_branch(branch)?;
        let nt = db_schema::node_table(branch);
        let et = db_schema::edge_table(branch);
        let conn = self.conn()?;

        // Per-kind counts pushed into Cypher so only aggregate rows cross FFI.
        let read_counts = |query: &str| -> Result<Vec<(String, u64)>> {
            let result = conn
                .query(query)
                .map_err(|e| GitCortexError::Store(e.to_string()))?;
            let mut pairs: Vec<(String, u64)> = Vec::new();
            for row in result {
                let kind = str_val(&row[0])?;
                let count = i64_val(&row[1])?.max(0) as u64;
                pairs.push((kind, count));
            }
            // Count desc, then kind asc — deterministic, matches trait default.
            pairs.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
            Ok(pairs)
        };

        let nodes_by_kind = read_counts(&format!("MATCH (n:{nt}) RETURN n.kind, count(*) AS c"))?;
        let edges_by_kind = read_counts(&format!(
            "MATCH (:{nt})-[e:{et}]->(:{nt}) RETURN e.kind, count(*) AS c"
        ))?;

        Ok(GraphStats {
            total_nodes: nodes_by_kind.iter().map(|(_, c)| c).sum(),
            total_edges: edges_by_kind.iter().map(|(_, c)| c).sum(),
            nodes_by_kind,
            edges_by_kind,
        })
    }

    fn find_callees(&self, branch: &str, function_name: &str, depth: u8) -> Result<CallersDeep> {
        let depth = depth.min(5);
        let mut hops: Vec<Vec<Node>> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        let initial_field = if function_name.contains("::") || function_name.contains('.') {
            "qualified_name"
        } else {
            "name"
        };
        let mut frontier: Vec<(String, &'static str)> =
            vec![(function_name.to_owned(), initial_field)];

        for _ in 0..depth {
            if frontier.is_empty() {
                break;
            }
            let mut hop_nodes: Vec<Node> = Vec::new();
            let mut next_frontier: Vec<(String, &'static str)> = Vec::new();
            for (caller_value, caller_field) in &frontier {
                let nt = db_schema::node_table(branch);
                let et = db_schema::edge_table(branch);
                let value_esc = esc(caller_value);
                let conn = self.conn()?;
                let mut result = conn
                    .query(&format!(
                        "MATCH (caller:{nt})-[:{et} {{kind: 'calls'}}]->(n:{nt}) \
                         WHERE caller.{caller_field} = '{value_esc}' \
                         RETURN {NODE_COLS}"
                    ))
                    .map_err(|e| GitCortexError::Store(e.to_string()))?;
                for node in rows_to_nodes(&mut result)? {
                    let id = node.id.as_str().to_owned();
                    if seen.insert(id.clone()) {
                        next_frontier.push((id, "id"));
                        hop_nodes.push(node);
                    }
                }
            }
            hops.push(hop_nodes);
            frontier = next_frontier;
        }

        let total: usize = hops.iter().map(|h| h.len()).sum();
        let risk_level = match total {
            0..=2 => "LOW",
            3..=10 => "MEDIUM",
            11..=30 => "HIGH",
            _ => "CRITICAL",
        };
        Ok(CallersDeep { hops, risk_level })
    }

    fn find_implementors(&self, branch: &str, trait_or_interface_name: &str) -> Result<Vec<Node>> {
        self.ensure_branch(branch)?;
        let nt = db_schema::node_table(branch);
        let et = db_schema::edge_table(branch);
        let name_esc = esc(trait_or_interface_name);
        let target_field =
            if trait_or_interface_name.contains("::") || trait_or_interface_name.contains('.') {
                "qualified_name"
            } else {
                "name"
            };
        let conn = self.conn()?;
        let mut result = conn
            .query(&format!(
                "MATCH (n:{nt})-[e:{et}]->(trait_node:{nt}) \
                 WHERE trait_node.{target_field} = '{name_esc}' \
                 AND (e.kind = 'implements' OR e.kind = 'inherits') \
                 RETURN DISTINCT {NODE_COLS} ORDER BY {SYMBOL_RANK}"
            ))
            .map_err(|e| GitCortexError::Store(e.to_string()))?;
        rows_to_nodes(&mut result)
    }

    fn find_type_usages(&self, branch: &str, type_name: &str) -> Result<Vec<Node>> {
        self.ensure_branch(branch)?;
        let nt = db_schema::node_table(branch);
        let et = db_schema::edge_table(branch);
        let name_esc = esc(type_name);
        let target_field = if type_name.contains("::") || type_name.contains('.') {
            "qualified_name"
        } else {
            "name"
        };
        let conn = self.conn()?;
        let mut result = conn
            .query(&format!(
                "MATCH (n:{nt})-[e:{et} {{kind: 'uses'}}]->(ty:{nt}) \
                 WHERE ty.{target_field} = '{name_esc}' \
                 RETURN DISTINCT {NODE_COLS} ORDER BY {SYMBOL_RANK}"
            ))
            .map_err(|e| GitCortexError::Store(e.to_string()))?;
        rows_to_nodes(&mut result)
    }

    fn find_call_sites(&self, branch: &str, function_name: &str) -> Result<Vec<CallSite>> {
        self.ensure_branch(branch)?;
        let nt = db_schema::node_table(branch);
        let et = db_schema::edge_table(branch);
        let name_esc = esc(function_name);
        let conn = self.conn()?;
        // Return the caller columns plus the call edge's line. Alias caller as
        // `n` so NODE_COLS maps positionally; append e.line as the last column.
        let mut result = conn
            .query(&format!(
                "MATCH (n:{nt})-[e:{et} {{kind: 'calls'}}]->(callee:{nt}) \
                 WHERE callee.name = '{name_esc}' \
                 RETURN {NODE_COLS}, e.line ORDER BY {SYMBOL_RANK}"
            ))
            .map_err(|e| GitCortexError::Store(e.to_string()))?;

        let mut sites = Vec::new();
        for row in result.by_ref() {
            // NODE_COLS is 25 columns; e.line is the 26th (index 25).
            let line = row.get(25).and_then(|v| match v {
                kuzu::Value::Int64(n) if *n >= 0 => Some(*n as u32),
                _ => None,
            });
            match queries::row_to_node(row) {
                Ok(caller) => sites.push(CallSite { caller, line }),
                Err(e) => tracing::debug!("skipping malformed call-site row: {e}"),
            }
        }
        Ok(sites)
    }

    fn find_importers(&self, branch: &str, symbol_name: &str) -> Result<Vec<Node>> {
        self.ensure_branch(branch)?;
        let nt = db_schema::node_table(branch);
        let et = db_schema::edge_table(branch);
        let name_esc = esc(symbol_name);
        let conn = self.conn()?;
        let mut result = conn
            .query(&format!(
                "MATCH (n:{nt})-[e:{et} {{kind: 'imports'}}]->(target:{nt}) \
                 WHERE target.name = '{name_esc}' \
                 RETURN DISTINCT {NODE_COLS} ORDER BY {SYMBOL_RANK}"
            ))
            .map_err(|e| GitCortexError::Store(e.to_string()))?;
        rows_to_nodes(&mut result)
    }

    fn type_hierarchy(&self, branch: &str, name: &str) -> Result<TypeHierarchy> {
        self.ensure_branch(branch)?;
        let nt = db_schema::node_table(branch);
        let et = db_schema::edge_table(branch);
        let name_esc = esc(name);
        let conn = self.conn()?;

        // Supertypes: types this type implements or extends (self → super).
        let mut super_result = conn
            .query(&format!(
                "MATCH (n:{nt})-[e:{et}]->(super:{nt}) \
                 WHERE n.name = '{name_esc}' \
                 AND (e.kind = 'implements' OR e.kind = 'inherits') \
                 RETURN DISTINCT {} ORDER BY {}",
                NODE_COLS.replace("n.", "super."),
                SYMBOL_RANK.replace("n.", "super.")
            ))
            .map_err(|e| GitCortexError::Store(e.to_string()))?;
        let supertypes = rows_to_nodes(&mut super_result)?;

        // Subtypes: types that implement or extend this type (sub → self).
        let mut sub_result = conn
            .query(&format!(
                "MATCH (sub:{nt})-[e:{et}]->(n:{nt}) \
                 WHERE n.name = '{name_esc}' \
                 AND (e.kind = 'implements' OR e.kind = 'inherits') \
                 RETURN DISTINCT {} ORDER BY {}",
                NODE_COLS.replace("n.", "sub."),
                SYMBOL_RANK.replace("n.", "sub.")
            ))
            .map_err(|e| GitCortexError::Store(e.to_string()))?;
        let subtypes = rows_to_nodes(&mut sub_result)?;

        Ok(TypeHierarchy {
            supertypes,
            subtypes,
        })
    }

    fn trace_path(&self, branch: &str, from: &str, to: &str) -> Result<Vec<Node>> {
        self.ensure_branch(branch)?;
        let nt = db_schema::node_table(branch);
        let et = db_schema::edge_table(branch);

        // BFS from `from` to `to` following Calls edges.
        let from_esc = esc(from);
        let conn = self.conn()?;
        let mut start_result = conn
            .query(&format!(
                "MATCH (n:{nt}) WHERE n.name = '{from_esc}' RETURN {NODE_COLS} LIMIT 1"
            ))
            .map_err(|e| GitCortexError::Store(e.to_string()))?;
        let start_nodes = rows_to_nodes(&mut start_result)?;
        if start_nodes.is_empty() {
            return Ok(Vec::new());
        }

        // BFS: queue of (current_name, path_so_far)
        let mut queue: std::collections::VecDeque<(String, Vec<String>)> =
            std::collections::VecDeque::new();
        queue.push_back((from.to_owned(), vec![from.to_owned()]));
        let mut visited: HashSet<String> = HashSet::new();
        visited.insert(from.to_owned());

        const MAX_HOPS: usize = 6;
        while let Some((current, path)) = queue.pop_front() {
            if path.len() > MAX_HOPS {
                continue;
            }
            let cur_esc = esc(&current);
            let conn2 = self.conn()?;
            let mut callee_result = conn2
                .query(&format!(
                    "MATCH (caller:{nt})-[:{et} {{kind: 'calls'}}]->(n:{nt}) \
                     WHERE caller.name = '{cur_esc}' \
                     RETURN {NODE_COLS}"
                ))
                .map_err(|e| GitCortexError::Store(e.to_string()))?;
            for node in rows_to_nodes(&mut callee_result)? {
                let node_name = node.name.clone();
                if node_name == to {
                    // Found — resolve full path names to nodes
                    let mut result_nodes = Vec::new();
                    for name in &path {
                        let conn3 = self.conn()?;
                        let n_esc = esc(name);
                        let mut r = conn3
                            .query(&format!(
                                "MATCH (n:{nt}) WHERE n.name = '{n_esc}' RETURN {NODE_COLS} LIMIT 1"
                            ))
                            .map_err(|e| GitCortexError::Store(e.to_string()))?;
                        result_nodes.extend(rows_to_nodes(&mut r)?);
                    }
                    result_nodes.push(node);
                    return Ok(result_nodes);
                }
                if visited.insert(node_name.clone()) {
                    let mut new_path = path.clone();
                    new_path.push(node_name.clone());
                    queue.push_back((node_name, new_path));
                }
            }
        }
        Ok(Vec::new())
    }

    fn list_symbols_in_range(
        &self,
        branch: &str,
        file: &Path,
        start_line: u32,
        end_line: u32,
    ) -> Result<Vec<Node>> {
        self.ensure_branch(branch)?;
        let nt = db_schema::node_table(branch);
        let file_esc = esc(file.to_string_lossy().as_ref());
        let conn = self.conn()?;

        let mut result = conn
            .query(&format!(
                "MATCH (n:{nt}) \
                 WHERE n.file = '{file_esc}' \
                 AND n.start_line <= {end_line} \
                 AND n.end_line >= {start_line} \
                 RETURN {NODE_COLS} ORDER BY n.start_line"
            ))
            .map_err(|e| GitCortexError::Store(e.to_string()))?;

        rows_to_nodes(&mut result)
    }

    fn find_unused_symbols(&self, branch: &str, kind: Option<NodeKind>) -> Result<Vec<Node>> {
        self.ensure_branch(branch)?;
        let nt = db_schema::node_table(branch);
        let et = db_schema::edge_table(branch);
        let conn = self.conn()?;

        let kind_filter = match &kind {
            Some(k) => format!("AND n.kind = '{k}'"),
            None => String::new(),
        };

        let mut result = conn
            .query(&format!(
                "MATCH (n:{nt}) \
                 WHERE NOT EXISTS {{ MATCH (:{nt})-[:{et} {{kind: 'calls'}}]->(n) }} \
                 AND NOT EXISTS {{ MATCH (:{nt})-[:{et} {{kind: 'uses'}}]->(n) }} \
                 AND n.kind <> 'file' AND n.kind <> 'folder' AND n.kind <> 'module' \
                 {kind_filter} \
                 RETURN {NODE_COLS} ORDER BY n.file, n.start_line"
            ))
            .map_err(|e| GitCortexError::Store(e.to_string()))?;

        rows_to_nodes(&mut result)
    }

    fn get_subgraph(
        &self,
        branch: &str,
        seed_name: &str,
        depth: u8,
        direction: &str,
    ) -> Result<SubGraph> {
        self.ensure_branch(branch)?;
        let depth = depth.min(5);
        let nt = db_schema::node_table(branch);
        let et = db_schema::edge_table(branch);

        let seed_esc = esc(seed_name);
        let conn = self.conn()?;
        // Prefer code nodes over Section nodes: a class named "Gson" should be
        // the seed, not the README heading with the same name. Try code nodes
        // first; fall back to any match (including Section) only if nothing
        // else exists with that name.
        let mut seed_result = conn
            .query(&format!(
                "MATCH (n:{nt}) WHERE n.name = '{seed_esc}' AND n.kind <> 'section' \
                 RETURN {NODE_COLS} LIMIT 1"
            ))
            .map_err(|e| GitCortexError::Store(e.to_string()))?;
        let mut seed_nodes = rows_to_nodes(&mut seed_result)?;
        if seed_nodes.is_empty() {
            // Fallback: accept any kind (covers seeds that are legitimately sections).
            let conn2 = self.conn()?;
            let mut fallback = conn2
                .query(&format!(
                    "MATCH (n:{nt}) WHERE n.name = '{seed_esc}' RETURN {NODE_COLS} LIMIT 1"
                ))
                .map_err(|e| GitCortexError::Store(e.to_string()))?;
            seed_nodes = rows_to_nodes(&mut fallback)?;
        }
        if seed_nodes.is_empty() {
            return Ok(SubGraph {
                nodes: Vec::new(),
                edges: Vec::new(),
            });
        }

        let mut all_node_ids: HashSet<String> = HashSet::new();
        let mut all_nodes: Vec<Node> = Vec::new();
        let mut frontier_names: Vec<String> = vec![seed_name.to_owned()];

        for node in seed_nodes {
            all_node_ids.insert(node.id.as_str().to_owned());
            all_nodes.push(node);
        }

        for _ in 0..depth {
            let mut next_frontier: Vec<String> = Vec::new();
            for name in &frontier_names {
                let name_esc = esc(name);
                // Outbound (callees): what this node calls
                if direction == "out" || direction == "both" {
                    let conn2 = self.conn()?;
                    let mut r = conn2
                        .query(&format!(
                            "MATCH (caller:{nt})-[:{et}]->(n:{nt}) \
                             WHERE caller.name = '{name_esc}' \
                             RETURN {NODE_COLS}"
                        ))
                        .map_err(|e| GitCortexError::Store(e.to_string()))?;
                    for node in rows_to_nodes(&mut r)? {
                        let id = node.id.as_str().to_owned();
                        if all_node_ids.insert(id) {
                            next_frontier.push(node.name.clone());
                            all_nodes.push(node);
                        }
                    }
                }
                // Inbound (callers): what calls this node
                if direction == "in" || direction == "both" {
                    let conn3 = self.conn()?;
                    let mut r = conn3
                        .query(&format!(
                            "MATCH (n:{nt})-[:{et}]->(target:{nt}) \
                             WHERE target.name = '{name_esc}' \
                             RETURN {NODE_COLS}"
                        ))
                        .map_err(|e| GitCortexError::Store(e.to_string()))?;
                    for node in rows_to_nodes(&mut r)? {
                        let id = node.id.as_str().to_owned();
                        if all_node_ids.insert(id) {
                            next_frontier.push(node.name.clone());
                            all_nodes.push(node);
                        }
                    }
                }
            }
            if next_frontier.is_empty() {
                break;
            }
            frontier_names = next_frontier;
        }

        // Collect edges between the nodes in the subgraph
        let ids_list: Vec<String> = all_node_ids
            .iter()
            .map(|id| format!("'{}'", esc(id)))
            .collect();
        let ids_str = ids_list.join(", ");
        let all_edges = if ids_list.is_empty() {
            Vec::new()
        } else {
            let conn4 = self.conn()?;
            let result = conn4
                .query(&format!(
                    "MATCH (s:{nt})-[e:{et}]->(d:{nt}) \
                     WHERE s.id IN [{ids_str}] AND d.id IN [{ids_str}] \
                     RETURN s.id, d.id, e.kind, e.line, e.confidence"
                ))
                .map_err(|e| GitCortexError::Store(e.to_string()))?;
            let mut edges = Vec::new();
            for row in result {
                let src_str = str_val(&row[0])?;
                let dst_str = str_val(&row[1])?;
                let kind_str = str_val(&row[2])?;
                let line = i64_val(&row[3]).ok().filter(|l| *l >= 0).map(|l| l as u32);
                let confidence = EdgeConfidence::from_label(&str_val(&row[4]).unwrap_or_default());
                edges.push(Edge {
                    src: NodeId::try_from(src_str.as_str())
                        .map_err(|e| GitCortexError::Store(format!("bad src id: {e}")))?,
                    dst: NodeId::try_from(dst_str.as_str())
                        .map_err(|e| GitCortexError::Store(format!("bad dst id: {e}")))?,
                    kind: edge_kind_from_str(&kind_str),
                    line,
                    confidence,
                });
            }
            edges
        };

        Ok(SubGraph {
            nodes: all_nodes,
            edges: all_edges,
        })
    }

    fn get_subgraph_by_id(
        &self,
        branch: &str,
        seed_id: &str,
        depth: u8,
        direction: &str,
    ) -> Result<SubGraph> {
        self.ensure_branch(branch)?;
        let depth = depth.min(5);
        let nt = db_schema::node_table(branch);
        let et = db_schema::edge_table(branch);
        let seed_esc = esc(seed_id);
        let conn = self.conn()?;
        let mut seed_result = conn
            .query(&format!(
                "MATCH (n:{nt}) WHERE n.id = '{seed_esc}' RETURN {NODE_COLS} LIMIT 1"
            ))
            .map_err(|e| GitCortexError::Store(e.to_string()))?;
        let seed_nodes = rows_to_nodes(&mut seed_result)?;
        if seed_nodes.is_empty() {
            return Ok(SubGraph {
                nodes: Vec::new(),
                edges: Vec::new(),
            });
        }

        let mut all_node_ids = HashSet::new();
        let mut all_nodes = Vec::new();
        for node in seed_nodes {
            all_node_ids.insert(node.id.as_str());
            all_nodes.push(node);
        }
        let mut frontier = vec![seed_id.to_owned()];

        for _ in 0..depth {
            let mut next = Vec::new();
            for id in &frontier {
                let id_esc = esc(id);
                if direction == "out" || direction == "both" {
                    let conn2 = self.conn()?;
                    let mut result = conn2
                        .query(&format!(
                            "MATCH (seed:{nt})-[:{et}]->(n:{nt}) \
                             WHERE seed.id = '{id_esc}' RETURN {NODE_COLS}"
                        ))
                        .map_err(|e| GitCortexError::Store(e.to_string()))?;
                    for node in rows_to_nodes(&mut result)? {
                        let node_id = node.id.as_str();
                        if all_node_ids.insert(node_id.clone()) {
                            next.push(node_id);
                            all_nodes.push(node);
                        }
                    }
                }
                if direction == "in" || direction == "both" {
                    let conn3 = self.conn()?;
                    let mut result = conn3
                        .query(&format!(
                            "MATCH (n:{nt})-[:{et}]->(seed:{nt}) \
                             WHERE seed.id = '{id_esc}' RETURN {NODE_COLS}"
                        ))
                        .map_err(|e| GitCortexError::Store(e.to_string()))?;
                    for node in rows_to_nodes(&mut result)? {
                        let node_id = node.id.as_str();
                        if all_node_ids.insert(node_id.clone()) {
                            next.push(node_id);
                            all_nodes.push(node);
                        }
                    }
                }
            }
            if next.is_empty() {
                break;
            }
            frontier = next;
        }

        let ids = all_node_ids
            .iter()
            .map(|id| format!("'{}'", esc(id)))
            .collect::<Vec<_>>()
            .join(", ");
        let conn4 = self.conn()?;
        let result = conn4
            .query(&format!(
                "MATCH (s:{nt})-[e:{et}]->(d:{nt}) \
                 WHERE s.id IN [{ids}] AND d.id IN [{ids}] \
                 RETURN s.id, d.id, e.kind, e.line, e.confidence"
            ))
            .map_err(|e| GitCortexError::Store(e.to_string()))?;
        let mut edges = Vec::new();
        for row in result {
            let src = str_val(&row[0])?;
            let dst = str_val(&row[1])?;
            let kind = str_val(&row[2])?;
            edges.push(Edge {
                src: NodeId::try_from(src.as_str())
                    .map_err(|e| GitCortexError::Store(format!("bad src id: {e}")))?,
                dst: NodeId::try_from(dst.as_str())
                    .map_err(|e| GitCortexError::Store(format!("bad dst id: {e}")))?,
                kind: edge_kind_from_str(&kind),
                line: i64_val(&row[3])
                    .ok()
                    .filter(|line| *line >= 0)
                    .map(|line| line as u32),
                confidence: EdgeConfidence::from_label(&str_val(&row[4]).unwrap_or_default()),
            });
        }

        Ok(SubGraph {
            nodes: all_nodes,
            edges,
        })
    }

    fn get_neighborhood_by_id(
        &self,
        branch: &str,
        seed_id: &str,
        direction: &str,
        limit: usize,
    ) -> Result<SubGraph> {
        self.ensure_branch(branch)?;
        let nt = db_schema::node_table(branch);
        let et = db_schema::edge_table(branch);
        let seed_esc = esc(seed_id);
        let condition = match direction {
            "in" => format!("d.id = '{seed_esc}'"),
            "out" => format!("s.id = '{seed_esc}'"),
            _ => format!("s.id = '{seed_esc}' OR d.id = '{seed_esc}'"),
        };
        let conn = self.conn()?;
        let result = conn
            .query(&format!(
                "MATCH (s:{nt})-[e:{et}]->(d:{nt}) WHERE {condition} \
                 RETURN s.id, d.id, e.kind, e.line, e.confidence \
                 ORDER BY e.kind, s.id, d.id, e.line LIMIT {limit}"
            ))
            .map_err(|e| GitCortexError::Store(e.to_string()))?;
        let edges = rows_to_edges(result)?;
        drop(conn);

        let mut ids = HashSet::from([seed_id.to_owned()]);
        for edge in &edges {
            ids.insert(edge.src.as_str());
            ids.insert(edge.dst.as_str());
        }
        let mut id_list: Vec<String> = ids.into_iter().collect();
        id_list.sort();
        let nodes = self.get_nodes_by_ids(branch, &id_list)?;
        Ok(SubGraph { nodes, edges })
    }

    // ── Indexing state ────────────────────────────────────────────────────────

    fn last_indexed_sha(&self, branch_name: &str) -> Result<Option<String>> {
        branch::read_last_sha(&self.repo_id, branch_name)
    }

    fn set_last_indexed_sha(&mut self, branch_name: &str, sha: &str) -> Result<()> {
        branch::write_last_sha(&self.repo_id, branch_name, sha)?;
        crate::meta::record_branch_indexed(&self.repo_id, branch_name)?;
        if let Ok(mut set) = self.registered_branches.write() {
            set.insert(branch::sanitize(branch_name));
        }
        Ok(())
    }

    fn working_tree_dirty(&self, branch_name: &str) -> Result<bool> {
        let path = branch::last_sha_path(&self.repo_id, branch_name).with_extension("dirty");
        match std::fs::read_to_string(path) {
            Ok(_) => Ok(true),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error.into()),
        }
    }

    fn set_working_tree_dirty(&mut self, branch_name: &str, dirty: bool) -> Result<()> {
        let path = branch::last_sha_path(&self.repo_id, branch_name).with_extension("dirty");
        if dirty {
            branch::write_atomic(&path, b"unverified working-tree overlay")?;
        } else if let Err(error) = std::fs::remove_file(path) {
            if error.kind() != std::io::ErrorKind::NotFound {
                return Err(error.into());
            }
        }
        Ok(())
    }

    fn mutation_epoch(&self, branch_name: &str) -> Result<u64> {
        branch::read_mutation_epoch(&self.repo_id, branch_name)
    }

    fn bump_mutation_epoch(&mut self, branch_name: &str) -> Result<u64> {
        branch::bump_mutation_epoch(&self.repo_id, branch_name)
    }
}
