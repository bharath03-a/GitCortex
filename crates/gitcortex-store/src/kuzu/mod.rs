use std::{
    collections::{HashMap, HashSet},
    path::Path,
};

use gitcortex_core::{
    error::{GitCortexError, Result},
    graph::{Edge, GraphDiff, Node, NodeId, UnindexedFile},
    resolution::{
        arity_fits, database_candidate_count_is_resolvable, is_java_receiver_type,
        is_open_receiver_call, java_arity, java_receiver_type_name, may_run_override,
        qualified_call_falls_back_to_name, qualified_call_target_matches, qualified_call_targets,
        qualifier_match_is_proven, split_call_target, target_kind_labels,
    },
    schema::{EdgeConfidence, EdgeKind, NodeKind, SCHEMA_VERSION},
    store::{
        count_unverified, AttributeFilter, CallSite, CallersDeep, GraphStats, GraphStore, SubGraph,
        SymbolContext, TypeHierarchy,
    },
};
use kuzu::{Connection, Database, LogicalType, SystemConfig, Value};

use crate::{branch, schema as db_schema};

mod bulk;
mod clears;
mod compact;
mod conv;
mod escape;
#[cfg(test)]
mod in_list_tests;
#[cfg(test)]
mod lifecycle_tests;
mod queries;
mod raw_references;
mod reclaim;
#[cfg(test)]
mod reconcile_fault_tests;
mod recovery;
#[cfg(test)]
mod recovery_tests;
#[cfg(test)]
mod schema_cache_tests;
mod values;
mod writer;

pub(crate) use compact::verify_live_matches_backup;
pub use compact::{CompactPhase, CompactReport};
pub use reclaim::{ReclaimOutcome, ReclaimSkip};

use clears::{EdgeView, ReferenceClears};
use conv::{edge_kind_from_str, kind_from_str, lang_scope_clause, vis_str};
use escape::esc;
use queries::{row_to_node, rows_to_nodes, NODE_COLS, NODE_COL_COUNT, SYMBOL_RANK};
use values::{i64_val, str_val};
use writer::{s, str_list, struct_rows, Writer, WriterCell};

// Batch sizes for `UNWIND $rows` writes. Nodes carry a (≤16 KB) def_body, so
// their chunk is kept small to bound parameter size; edges are three ids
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
    w: &Writer,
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
        // Kuzu can look up a primary-key equality directly.
        let (target_filter, param) = if let [id] = chunk {
            ("dst.id = $id", ("id", s(id.as_str())))
        } else {
            (
                "(dst.id IN $ids) = true",
                ("ids", str_list(chunk.iter().map(|id| id.as_str()))),
            )
        };
        let mut rows = w.execute(
            &format!(
                "MATCH (src:{nt})-[e:{et}]->(dst:{nt}) \
                 WHERE {target_filter} AND dst.kind <> 'folder' \
                 RETURN src.id, src.file, dst.file, dst.qualified_name, dst.kind, \
                        e.kind, e.line, e.confidence"
            ),
            vec![param],
            "capture incoming edges",
        )?;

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
    w: &Writer,
    nt: &str,
    et: &str,
    include_folder_to_folder: bool,
    surviving_ids: &HashSet<String>,
) -> Result<HashSet<(String, String, String)>> {
    let mut edges = HashSet::new();
    if include_folder_to_folder {
        let mut rows = w.execute(
            &format!(
                "MATCH (s:{nt})-[e:{et}]->(d:{nt}) \
                 WHERE s.kind = 'folder' AND d.kind = 'folder' \
                 RETURN s.id, d.id, e.kind"
            ),
            Vec::new(),
            "read folder edges",
        )?;
        for row in rows.by_ref() {
            edges.insert((str_val(&row[0])?, str_val(&row[1])?, str_val(&row[2])?));
        }
    }
    if !surviving_ids.is_empty() {
        let all_ids: Vec<&String> = surviving_ids.iter().collect();
        for chunk in all_ids.chunks(DEFERRED_CHUNK) {
            let ids = str_list(chunk.iter().map(|id| id.as_str()));
            let mut rows = w.execute(
                &format!(
                    "MATCH (s:{nt})-[e:{et}]->(d:{nt}) \
                     WHERE s.kind = 'folder' AND (d.id IN $ids) = true \
                     RETURN s.id, d.id, e.kind"
                ),
                vec![("ids", ids)],
                "read surviving folder edges",
            )?;
            for row in rows.by_ref() {
                edges.insert((str_val(&row[0])?, str_val(&row[1])?, str_val(&row[2])?));
            }
        }
    }
    Ok(edges)
}

fn restore_incoming_edges(
    w: &Writer,
    nt: &str,
    et: &str,
    incoming: &[IncomingEdgeFact],
    added_nodes: &[Node],
    clears: &ReferenceClears<'_>,
    seen_edges: &mut HashSet<(String, String, String)>,
) -> Result<()> {
    if incoming.is_empty() {
        return Ok(());
    }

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
        let facts: Vec<Vec<Value>> = chunk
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
                Some(vec![
                    s(&fact.src_id),
                    s(target_id),
                    s(&fact.edge_kind),
                    Value::Int64(fact.line),
                    s(&fact.confidence),
                ])
            })
            .collect();
        if facts.is_empty() {
            continue;
        }
        let rows = struct_rows(
            &[
                ("s", LogicalType::String),
                ("d", LogicalType::String),
                ("ek", LogicalType::String),
                ("ln", LogicalType::Int64),
                ("cf", LogicalType::String),
            ],
            facts,
        );
        w.execute(
            &format!(
                "UNWIND $rows AS r \
                 MATCH (src:{nt} {{id: r.s}}), (dst:{nt} {{id: r.d}}) \
                 CREATE (src)-[:{et} {{kind: r.ek, line: r.ln, confidence: r.cf}}]->(dst)"
            ),
            vec![("rows", rows)],
            "restore incoming edges",
        )?;
    }
    Ok(())
}

const NODE_ROW_FIELDS: [(&str, LogicalType); 25] = [
    ("id", LogicalType::String),
    ("kind", LogicalType::String),
    ("name", LogicalType::String),
    ("qualified_name", LogicalType::String),
    ("file", LogicalType::String),
    ("start_line", LogicalType::Int64),
    ("end_line", LogicalType::Int64),
    ("loc", LogicalType::Int64),
    ("visibility", LogicalType::String),
    ("is_async", LogicalType::Bool),
    ("is_unsafe", LogicalType::Bool),
    ("is_static", LogicalType::Bool),
    ("is_abstract", LogicalType::Bool),
    ("is_final", LogicalType::Bool),
    ("is_property", LogicalType::Bool),
    ("is_generator", LogicalType::Bool),
    ("is_const", LogicalType::Bool),
    ("generic_bounds", LogicalType::String),
    ("def_signature", LogicalType::String),
    ("def_body", LogicalType::String),
    ("def_doc", LogicalType::String),
    ("def_start_byte", LogicalType::Int64),
    ("def_end_byte", LogicalType::Int64),
    ("complexity", LogicalType::Int64),
    ("annotations", LogicalType::String),
];

/// One `UNWIND $rows` struct row for a node, in [`NODE_ROW_FIELDS`] order.
fn node_row(node: &Node) -> Vec<Value> {
    let m = &node.metadata;
    vec![
        s(node.id.as_str()),
        s(node.kind.to_string()),
        s(&node.name),
        s(&node.qualified_name),
        s(node.file.to_string_lossy()),
        Value::Int64(node.span.start_line as i64),
        Value::Int64(node.span.end_line as i64),
        Value::Int64(m.loc as i64),
        s(vis_str(&m.visibility)),
        Value::Bool(m.is_async),
        Value::Bool(m.is_unsafe),
        Value::Bool(m.is_static),
        Value::Bool(m.is_abstract),
        Value::Bool(m.is_final),
        Value::Bool(m.is_property),
        Value::Bool(m.is_generator),
        Value::Bool(m.is_const),
        s(m.generic_bounds.join("|")),
        s(&m.definition.signature),
        s(&m.definition.body),
        s(m.definition.doc_comment.as_deref().unwrap_or("")),
        Value::Int64(m.definition.start_byte as i64),
        Value::Int64(m.definition.end_byte as i64),
        Value::Int64(m.lld.complexity.map(|c| c as i64).unwrap_or(-1)),
        s(m.annotations.join("|")),
    ]
}

/// True when the branch's node table has zero rows (fresh / never indexed).
fn node_table_is_empty(w: &Writer, nt: &str) -> Result<bool> {
    let mut r = w.execute(
        &format!("MATCH (n:{nt}) RETURN count(n) AS c LIMIT 1"),
        Vec::new(),
        "count nodes",
    )?;
    match r.by_ref().next() {
        Some(row) => match &row[0] {
            kuzu::Value::Int64(n) => Ok(*n == 0),
            _ => Ok(false),
        },
        None => Ok(true),
    }
}

/// True when the branch's reference-fact table has zero rows.
fn reference_table_is_empty(w: &Writer, rt: &str) -> Result<bool> {
    let mut r = w.execute(
        &format!("MATCH (ref:{rt}) RETURN count(ref) AS c LIMIT 1"),
        Vec::new(),
        "count refs",
    )?;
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
#[allow(clippy::too_many_arguments)]
fn bulk_apply(
    conn: &Connection,
    nt: &str,
    et: &str,
    rt: &str,
    nodes: &[Node],
    edges: &[Edge],
    refs: &[RawReference],
    written: &std::sync::atomic::AtomicBool,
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
            written,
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
    w: &Writer,
    nt: &str,
    names: &HashSet<String>,
    edge_kind: &EdgeKind,
    scope_clause: &str,
) -> Result<HashMap<String, Vec<String>>> {
    let mut by_name: HashMap<String, Vec<String>> =
        target_candidates(w, nt, names, edge_kind, scope_clause, false)?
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
    /// Only for Java, see [`arity_fits`].
    signature: String,
}

/// Column with the signature of `var`, whose parameter count can change what
/// Java calls mean. Reading it is slow, so it is empty unless `is_needed`.
fn signature_column(var: &str, is_needed: bool) -> String {
    if is_needed {
        format!("{var}.def_signature")
    } else {
        "''".to_owned()
    }
}

/// Every definition named in `names`, before fan-out limits.
fn target_candidates(
    w: &Writer,
    nt: &str,
    names: &HashSet<String>,
    edge_kind: &EdgeKind,
    scope_clause: &str,
    with_signature: bool,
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
        let names = str_list(chunk.iter().map(|name| name.as_str()));
        let mut rows = w.execute(
            &format!(
                "MATCH (tgt:{nt}) \
                 WHERE (tgt.name IN $names) = true{kind_and}{scope_clause} \
                 RETURN tgt.name, tgt.id, tgt.file, tgt.qualified_name, tgt.kind, {}",
                signature_column("tgt", with_signature)
            ),
            vec![("names", names)],
            "resolve deferred candidates",
        )?;
        for row in rows.by_ref() {
            by_name
                .entry(str_val(&row[0])?)
                .or_default()
                .push(Candidate {
                    id: str_val(&row[1])?,
                    file: str_val(&row[2])?,
                    qualified_name: str_val(&row[3])?,
                    kind: kind_from_str(&str_val(&row[4])?),
                    signature: str_val(&row[5])?,
                });
        }
    }
    Ok(by_name)
}

fn imported_target_names_by_file(
    w: &Writer,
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
        let files = str_list(chunk.iter().map(|file| file.as_str()));
        let mut rows = w.execute(
            &format!(
                "MATCH (imp:{nt})-[:{et} {{kind:'imports'}}]->(tgt:{nt}) \
                 WHERE (imp.file IN $files) = true \
                 RETURN DISTINCT imp.file, tgt.name"
            ),
            vec![("files", files)],
            "load file imports",
        )?;
        for row in rows.by_ref() {
            by_file
                .entry(str_val(&row[0])?)
                .or_default()
                .insert(str_val(&row[1])?);
        }
    }
    Ok(by_file)
}

/// Split owned rows into `size`-row batches without cloning them.
fn chunked<T>(rows: Vec<T>, size: usize) -> impl Iterator<Item = Vec<T>> {
    let mut rows = rows.into_iter().peekable();
    std::iter::from_fn(move || {
        rows.peek()?;
        Some(rows.by_ref().take(size).collect())
    })
}

/// Resolve a batch of deferred cross-file edges via bounded lookup queries and
/// primary-key edge inserts instead of quadratic Cypher name/import joins.
fn resolve_deferred_batch(
    w: &Writer,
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
        let targets = resolvable_target_ids(w, nt, &names, &edge_kind, scope_clause)?;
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
                rows.push(vec![s(src), s(tgt_id), s(conf)]);
            }
        }
        let ctx = format!("batch deferred {edge_label}");
        let query = format!(
            "UNWIND $rows AS r \
             MATCH (src:{nt} {{id: r.s}}), (tgt:{nt} {{id: r.t}}) \
             CREATE (src)-[:{et} {{kind: '{edge_label}', line: -1, confidence: r.cf}}]->(tgt)"
        );
        let fields = [
            ("s", LogicalType::String),
            ("t", LogicalType::String),
            ("cf", LogicalType::String),
        ];
        for chunk in chunked(rows, EDGE_INSERT_CHUNK) {
            w.execute(&query, vec![("rows", struct_rows(&fields, chunk))], &ctx)?;
        }
    }
    Ok(())
}

/// Like [`resolve_deferred_batch`] but for `Calls` edges, carrying each call's
/// source line onto the created edge. Tuples are `(caller_id, callee_name, line)`.
fn resolve_calls_batch(
    w: &Writer,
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
        let needs_arity = group.iter().any(|(src, name, _)| {
            caller_file
                .get(src)
                .is_some_and(|file| may_run_override(file, name))
        });
        let candidates =
            target_candidates(w, nt, &names, &EdgeKind::Calls, scope_clause, needs_arity)?;
        if candidates.is_empty() {
            continue;
        }
        let receiver_types: HashSet<String> = group
            .iter()
            .filter_map(|(src, name, _)| java_receiver_type_name(caller_file.get(src)?, name))
            .map(str::to_owned)
            .collect();
        let types =
            target_candidates(w, nt, &receiver_types, &EdgeKind::Uses, scope_clause, false)?;
        let has_copies = |src_file: &str, target: &str| {
            java_receiver_type_name(src_file, target)
                .and_then(|name| types.get(name))
                .is_some_and(|found| {
                    let is_copy = |ty: &&Candidate| {
                        is_java_receiver_type(src_file, target, &ty.file, &ty.qualified_name)
                    };
                    found.iter().filter(is_copy).count() > 1
                })
        };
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
            let mut targets: Vec<&Candidate> = found
                .iter()
                .filter(|candidate| {
                    qualifier.as_deref().is_none_or(|q| {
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
            if is_open_receiver_call(
                src_file,
                tgt_name,
                targets.len(),
                found.iter().map(|c| c.qualified_name.as_str()),
            ) || targets
                .iter()
                .any(|c| !arity_fits(src_file, tgt_name, &c.signature))
                || (!targets.is_empty() && has_copies(src_file, tgt_name))
            {
                targets.clear();
            }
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
            if may_run_override(src_file, tgt_name)
                && database_candidate_count_is_resolvable(found.len() as i64)
            {
                fallbacks.extend(
                    found
                        .iter()
                        .map(|candidate| (src.as_str(), candidate.id.as_str(), *line)),
                );
            }
            for candidate in targets {
                let tgt_id = candidate.id.as_str();
                placed.insert((src.as_str(), tgt_id, *line));
                rows.push(vec![
                    s(src.as_str()),
                    s(tgt_id),
                    Value::Int64(i64::from(*line)),
                    s(conf),
                ]);
            }
        }
        for (src, tgt_id, line) in fallbacks {
            if placed.insert((src, tgt_id, line)) {
                rows.push(vec![
                    s(src),
                    s(tgt_id),
                    Value::Int64(i64::from(line)),
                    s("inferred"),
                ]);
            }
        }
        let fields = [
            ("s", LogicalType::String),
            ("t", LogicalType::String),
            ("ln", LogicalType::Int64),
            ("cf", LogicalType::String),
        ];
        for chunk in chunked(rows, EDGE_INSERT_CHUNK) {
            if let [row] = chunk.as_slice() {
                // Scalar IDs let Kuzu use primary-key lookups.
                let params = fields
                    .iter()
                    .map(|(name, _)| *name)
                    .zip(row.iter().cloned())
                    .collect();
                w.execute(
                    &format!(
                        "MATCH (src:{nt} {{id: $s}}), (tgt:{nt} {{id: $t}}) \
                         CREATE (src)-[:{et} {{kind: 'calls', line: $ln, confidence: $cf}}]->(tgt)"
                    ),
                    params,
                    "batch calls",
                )?;
            } else {
                w.execute(
                    &format!(
                        "UNWIND $rows AS r \
                         MATCH (src:{nt} {{id: r.s}}), (tgt:{nt} {{id: r.t}}) \
                         CREATE (src)-[:{et} {{kind: 'calls', line: r.ln, confidence: r.cf}}]->(tgt)"
                    ),
                    vec![("rows", struct_rows(&fields, chunk))],
                    "batch calls",
                )?;
            }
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
    /// See [`is_open_receiver_call`].
    fn is_open_receiver<'a>(
        &self,
        matches: usize,
        same_name: impl Iterator<Item = &'a str>,
    ) -> bool {
        self.kind == EdgeKind::Calls
            && is_open_receiver_call(&self.src_file, &self.target_name, matches, same_name)
    }

    /// See [`arity_fits`].
    fn arity_fits(&self, signature: &str) -> bool {
        self.kind != EdgeKind::Calls || arity_fits(&self.src_file, &self.target_name, signature)
    }

    /// See [`may_run_override`].
    fn may_run_override(&self) -> bool {
        self.kind == EdgeKind::Calls && may_run_override(&self.src_file, &self.target_name)
    }

    /// `(qualifier, name)` this reference resolves against.
    pub(super) fn target(&self) -> (Option<&str>, &str) {
        if self.kind == EdgeKind::Calls {
            split_call_target(&self.src_file, &self.target_name)
        } else {
            (None, &self.target_name)
        }
    }
}

/// Kind and, for Java, parameter count: a definition with another shape can
/// change what unchanged callers reach.
fn definition_shape(file: &str, kind: &str, name: &str, signature: &str) -> String {
    let is_java = file.ends_with(".java");
    match is_java.then(|| java_arity(signature, name)).flatten() {
        Some(arity) => format!("{kind}/{arity}"),
        None => kind.to_owned(),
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

fn persist_reference_facts(w: &Writer, rt: &str, facts: &[RawReference]) -> Result<()> {
    let mut seen = HashSet::new();
    let unique = facts
        .iter()
        .filter(|fact| seen.insert(fact.id.clone()))
        .collect::<Vec<_>>();
    let fields = [
        ("id", LogicalType::String),
        ("s", LogicalType::String),
        ("f", LogicalType::String),
        ("t", LogicalType::String),
        ("k", LogicalType::String),
        ("ln", LogicalType::Int64),
    ];
    for chunk in unique.chunks(EDGE_INSERT_CHUNK) {
        let ids = str_list(chunk.iter().map(|fact| fact.id.as_str()));
        w.execute(
            &format!("MATCH (ref:{rt}) WHERE (ref.id IN $ids) = true DELETE ref"),
            vec![("ids", ids)],
            "replace reference facts",
        )?;
        let rows = chunk
            .iter()
            .map(|fact| {
                vec![
                    s(&fact.id),
                    s(&fact.src_id),
                    s(&fact.src_file),
                    s(&fact.target_name),
                    s(fact.kind.to_string()),
                    Value::Int64(fact.line),
                ]
            })
            .collect();
        w.execute(
            &format!(
                "UNWIND $rows AS r CREATE (:{rt} {{\
                 id:r.id, src_id:r.s, src_file:r.f, target_name:r.t, kind:r.k, line:r.ln}})"
            ),
            vec![("rows", struct_rows(&fields, rows))],
            "insert reference facts",
        )?;
    }
    Ok(())
}

fn load_reference_facts(
    w: &Writer,
    rt: &str,
    names: &HashSet<String>,
) -> Result<Vec<RawReference>> {
    if names.is_empty() {
        return Ok(Vec::new());
    }
    let mut rows = w.execute(
        &format!(
            "MATCH (ref:{rt}) WHERE (ref.target_name IN $names) = true \
             RETURN ref.id, ref.src_id, ref.src_file, ref.target_name, ref.kind, ref.line"
        ),
        vec![("names", str_list(names.iter().map(String::as_str)))],
        "load reference facts",
    )?;
    let mut facts = Vec::new();
    for row in rows.by_ref() {
        facts.push(reference_from_row(&row)?);
    }
    let seen: HashSet<String> = facts.iter().map(|fact| fact.id.clone()).collect();
    facts.extend(
        qualified_facts_by_leaf(w, rt, names)?
            .into_iter()
            .filter(|fact| !seen.contains(&fact.id)),
    );
    with_call_siblings(w, rt, facts)
}

/// Rust, Python and Java qualified calls whose leaf name is in `names`, and Java
/// calls on a receiver whose type is. Their
/// name-only fallback targets definitions the qualifier does not spell, so an
/// exact target-name lookup misses them.
fn qualified_facts_by_leaf(
    w: &Writer,
    rt: &str,
    names: &HashSet<String>,
) -> Result<Vec<RawReference>> {
    let calls = esc(&EdgeKind::Calls.to_string());
    // The leaf is compared here: a regular expression per row in Kuzu took
    // most of the time of a commit hook.
    let rows = w.execute(
        &format!(
            "MATCH (ref:{rt}) WHERE ref.kind = '{calls}' \
             AND (((ref.src_file ENDS WITH '.rs' OR ref.src_file ENDS WITH '.java') \
                  AND ref.target_name CONTAINS '::') \
               OR (ref.src_file ENDS WITH '.py' AND ref.target_name CONTAINS '.')) \
             RETURN ref.id, ref.src_id, ref.src_file, ref.target_name, ref.kind, ref.line"
        ),
        Vec::new(),
        "load qualified reference facts",
    )?;
    let mut facts = Vec::new();
    for row in rows {
        let is_wanted = match (&row[2], &row[3]) {
            (Value::String(file), Value::String(target)) => {
                let leaf = target.rsplit(['.', ':']).next();
                leaf.is_some_and(|leaf| names.contains(leaf))
                    || java_receiver_type_name(file, target).is_some_and(|ty| names.contains(ty))
            }
            _ => true, // reference_from_row reports it
        };
        if is_wanted {
            facts.push(reference_from_row(&row)?);
        }
    }
    Ok(facts)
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
    w: &Writer,
    rt: &str,
    mut facts: Vec<RawReference>,
) -> Result<Vec<RawReference>> {
    let leaves: HashSet<(String, String)> = facts
        .iter()
        .filter(|fact| fact.kind == EdgeKind::Calls)
        .map(|fact| (fact.src_id.clone(), fact.target().1.to_owned()))
        .collect();
    let sources: Vec<&str> = leaves
        .iter()
        .map(|(src, _)| src.as_str())
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let mut seen: HashSet<String> = facts.iter().map(|fact| fact.id.clone()).collect();
    let calls = esc(&EdgeKind::Calls.to_string());
    for chunk in sources.chunks(DEFERRED_CHUNK) {
        let mut rows = w.execute(
            &format!(
                "MATCH (ref:{rt}) WHERE (ref.src_id IN $ids) = true AND ref.kind = '{calls}' \
                 RETURN ref.id, ref.src_id, ref.src_file, ref.target_name, ref.kind, ref.line"
            ),
            vec![("ids", str_list(chunk.iter().copied()))],
            "load sibling reference facts",
        )?;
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
    w: &Writer,
    nt: &str,
    et: &str,
    rt: &str,
    names: &HashSet<String>,
) -> Result<()> {
    let facts = load_reference_facts(w, rt, names)?;
    reconcile_reference_facts(w, nt, et, facts, &HashSet::new())
}

/// Facts to reconcile: only references emitted by updated files plus stored
/// references targeting symbols whose definition set `(id, kind, file)`
/// actually changed. Unchanged callers targeting unchanged definitions are
/// invariant and do not need global re-reconciliation.
fn incremental_reference_facts(
    w: &Writer,
    rt: &str,
    new_facts: &[RawReference],
    changed_def_names: &HashSet<String>,
) -> Result<Vec<RawReference>> {
    let mut facts = load_reference_facts(w, rt, changed_def_names)?;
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
    w: &Writer,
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
    let stored: Vec<String> = diff
        .added_edges
        .iter()
        .filter(|edge| sources.contains(edge.src.as_str().as_str()))
        .map(|edge| edge.dst.as_str())
        .filter(|id| !targets.contains_key(id))
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    for chunk in stored.chunks(DEFERRED_CHUNK) {
        let mut rows = w.execute(
            &format!(
                "MATCH (n:{nt}) WHERE (n.id IN $ids) = true \
                 RETURN n.id, n.file, n.qualified_name, n.name"
            ),
            vec![("ids", str_list(chunk.iter().map(String::as_str)))],
            "load edge targets",
        )?;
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

/// Stored edges of one (source, target name, kind).
#[derive(Default)]
struct FoundEdges {
    cleared: Vec<Vec<Value>>,
    has_kept: bool,
}

/// Delete stored edges a fact set will re-resolve; see [`ReferenceClears`].
fn clear_resolved_references(w: &Writer, nt: &str, et: &str, facts: &[RawReference]) -> Result<()> {
    let clears = ReferenceClears::new(facts);
    let mut by_name: HashSet<(String, String, String)> = HashSet::new();
    let mut by_package: HashSet<(String, String, String)> = HashSet::new();
    for fact in facts {
        let (package, name) = fact.target();
        let key = (fact.src_id.clone(), name.to_owned(), fact.kind.to_string());
        if package.is_some() {
            by_package.insert(key);
        } else {
            by_name.insert(key);
        }
    }
    let to_row = |(src, name, kind): &(String, String, String)| vec![s(src), s(name), s(kind)];
    // Where both fact types share a leaf, use the full ownership predicate so
    // the qualified fact still gets to clear the edges in its own scope.
    let by_name: Vec<Vec<Value>> = by_name.difference(&by_package).map(to_row).collect();
    let by_package: Vec<Vec<Value>> = by_package.iter().map(to_row).collect();
    let key_fields = [
        ("s", LogicalType::String),
        ("t", LogicalType::String),
        ("k", LogicalType::String),
    ];
    let owned_by_bare_name = "(r.k <> 'calls' \
         OR coalesce(src.file, '') = '' \
         OR coalesce(src.file, '') <> coalesce(dst.file, '') \
         OR (coalesce(e.confidence, '') IN ['resolved', 'inferred']) = true)";
    for chunk in chunked(by_name, EDGE_INSERT_CHUNK) {
        if let [row] = chunk.as_slice() {
            // Scalar IDs let Kuzu use primary-key lookups.
            let params = key_fields
                .iter()
                .map(|(name, _)| *name)
                .zip(row.iter().cloned())
                .collect();
            let predicate = owned_by_bare_name.replace("r.k", "$k");
            w.execute(
                &format!(
                    "MATCH (src:{nt} {{id: $s}})-[e:{et}]->(dst:{nt}) \
                     WHERE dst.name = $t AND e.kind = $k AND {predicate} DELETE e"
                ),
                params,
                "clear resolved references",
            )?;
        } else {
            w.execute(
                &format!(
                    "UNWIND $rows AS r \
                     MATCH (src:{nt} {{id: r.s}})-[e:{et}]->(dst:{nt}) \
                     WHERE dst.name = r.t AND e.kind = r.k AND {owned_by_bare_name} DELETE e"
                ),
                vec![("rows", struct_rows(&key_fields, chunk))],
                "clear resolved references",
            )?;
        }
    }
    let mut found_by_key: HashMap<(String, String, String), FoundEdges> = HashMap::new();
    for chunk in chunked(by_package, EDGE_INSERT_CHUNK) {
        let mut found = w.execute(
            &format!(
                "UNWIND $rows AS r \
                 MATCH (src:{nt} {{id: r.s}})-[e:{et}]->(dst:{nt}) \
                 WHERE dst.name = r.t AND e.kind = r.k \
                 RETURN DISTINCT src.id, dst.id, e.kind, dst.file, dst.qualified_name, \
                                 dst.name, coalesce(e.line, -1), coalesce(e.confidence, '')"
            ),
            vec![("rows", struct_rows(&key_fields, chunk))],
            "find qualified references",
        )?;
        for row in found.by_ref() {
            let src_id = str_val(&row[0])?;
            let kind = str_val(&row[2])?;
            let line = i64_val(&row[6])?;
            let confidence = str_val(&row[7])?;
            let dst_name = str_val(&row[5])?;
            let is_cleared = clears.clears(&EdgeView {
                src_id: &src_id,
                kind: &edge_kind_from_str(&kind),
                dst_file: &str_val(&row[3])?,
                dst_qualified_name: &str_val(&row[4])?,
                dst_name: &dst_name,
                line,
                confidence: EdgeConfidence::from_label(&confidence),
            });
            let found = found_by_key
                .entry((src_id.clone(), dst_name, kind.clone()))
                .or_default();
            if is_cleared {
                found.cleared.push(vec![
                    s(src_id),
                    s(str_val(&row[1])?),
                    s(kind),
                    Value::Int64(line),
                    s(confidence),
                ]);
            } else {
                found.has_kept = true;
            }
        }
    }
    // Kuzu deletes edges one by one much slower than all edges of a key, which
    // is the usual case.
    let (whole, partial): (Vec<_>, Vec<_>) = found_by_key
        .into_iter()
        .partition(|(_, found)| !found.has_kept);
    let whole: Vec<Vec<Value>> = whole.iter().map(|(key, _)| to_row(key)).collect();
    for chunk in chunked(whole, EDGE_INSERT_CHUNK) {
        w.execute(
            &format!(
                "UNWIND $rows AS r \
                 MATCH (src:{nt} {{id: r.s}})-[e:{et}]->(dst:{nt}) \
                 WHERE dst.name = r.t AND e.kind = r.k DELETE e"
            ),
            vec![("rows", struct_rows(&key_fields, chunk))],
            "clear whole qualified references",
        )?;
    }
    let doomed: Vec<Vec<Value>> = partial
        .into_iter()
        .flat_map(|(_, found)| found.cleared)
        .collect();
    let doomed_fields = [
        ("s", LogicalType::String),
        ("d", LogicalType::String),
        ("k", LogicalType::String),
        ("ln", LogicalType::Int64),
        ("cf", LogicalType::String),
    ];
    for chunk in chunked(doomed, EDGE_INSERT_CHUNK) {
        w.execute(
            &format!(
                "UNWIND $rows AS r \
                 MATCH (src:{nt} {{id: r.s}})-[e:{et}]->(dst:{nt} {{id: r.d}}) \
                 WHERE e.kind = r.k AND coalesce(e.line, -1) = r.ln \
                   AND coalesce(e.confidence, '') = r.cf DELETE e"
            ),
            vec![("rows", struct_rows(&doomed_fields, chunk))],
            "clear qualified references",
        )?;
    }
    Ok(())
}

#[cfg(test)]
thread_local! {
    static FAIL_RECONCILE_AFTER_CLEAR: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static FAULT_POINT: std::cell::Cell<Option<&'static str>> = const { std::cell::Cell::new(None) };
}

#[cfg(test)]
fn injected_fault(point: &str) -> Result<()> {
    if FAULT_POINT.with(std::cell::Cell::get) == Some(point) {
        return Err(GitCortexError::Store(format!("injected fault at {point}")));
    }
    Ok(())
}

/// `cleared_sources` have no stored edges that `facts` re-resolve, so they are
/// not looked up. Besides the time, Kuzu 0.11.3 can read past the end of the
/// edge table when such a lookup starts at a node that no checkpoint wrote yet.
fn reconcile_reference_facts(
    w: &Writer,
    nt: &str,
    et: &str,
    facts: Vec<RawReference>,
    cleared_sources: &HashSet<String>,
) -> Result<()> {
    if facts.is_empty() {
        return Ok(());
    }

    let to_clear: Vec<RawReference> = facts
        .iter()
        .filter(|fact| !cleared_sources.contains(&fact.src_id))
        .cloned()
        .collect();
    clear_resolved_references(w, nt, et, &to_clear)?;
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
    let mut imported_by_file = imported_target_names_by_file(w, nt, et, &caller_files)?;

    // Imports must exist before other relationships are classified as
    // import-verified (`Resolved`). Newly resolved imports are merged into
    // `imported_by_file` in memory so subsequent lookups do not rely on
    // intra-transaction edge visibility.
    if let Some(imports) = by_kind.remove(&EdgeKind::Imports) {
        resolve_deferred_batch(
            w,
            nt,
            et,
            &imports,
            &caller_file,
            EdgeKind::Imports,
            &mut imported_by_file,
        )?;
    }
    resolve_calls_batch(w, nt, et, &calls, &caller_file, &imported_by_file)?;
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
            resolve_deferred_batch(w, nt, et, &pairs, &caller_file, kind, &mut imported_by_file)?;
        }
    }
    Ok(())
}

/// `n.id` filter for one chunk: a scalar equality keeps Kuzu's primary-key
/// lookup for the common single-id case.
fn id_filter<'a>(
    mut ids: impl ExactSizeIterator<Item = &'a str>,
) -> (&'static str, (&'static str, Value)) {
    if ids.len() == 1 {
        if let Some(id) = ids.next() {
            return ("n.id = $id", ("id", s(id)));
        }
    }
    ("(n.id IN $ids) = true", ("ids", str_list(ids)))
}

/// Incremental `apply_diff` against a non-empty branch, on the persistent
/// writer. Callers must call [`Writer::recover_after_error`] on failure.
fn apply_incremental(
    w: &Writer,
    tables: bulk::BranchTables<'_>,
    diff: &GraphDiff,
    skip_reference_work: bool,
    new_reference_facts: &[RawReference],
) -> Result<()> {
    let bulk::BranchTables {
        nodes: nt,
        edges: et,
        refs: rt,
        written,
    } = tables;
    let replaced_files: HashSet<String> = diff
        .removed_files
        .iter()
        .map(|file| file.to_string_lossy().into_owned())
        .collect();
    let mut before_defs: HashSet<(String, String, String, String, String)> = HashSet::new();
    let mut before_file_ids: HashSet<String> = HashSet::new();
    if !replaced_files.is_empty() {
        let has_java = replaced_files.iter().any(|file| file.ends_with(".java"));
        let mut rows = w.execute(
            &format!(
                "MATCH (node:{nt}) WHERE (node.file IN $files) = true AND node.kind <> 'folder' \
                 RETURN node.id, node.name, node.kind, node.file, node.qualified_name, {}",
                signature_column("node", has_java)
            ),
            vec![("files", str_list(replaced_files.iter().map(String::as_str)))],
            "capture replaced defs",
        )?;
        for row in rows.by_ref() {
            let id = str_val(&row[0])?;
            before_file_ids.insert(id.clone());
            let name = str_val(&row[1])?;
            let file = str_val(&row[3])?;
            let shape = definition_shape(&file, &str_val(&row[2])?, &name, &str_val(&row[5])?);
            before_defs.insert((id, name, shape, file, str_val(&row[4])?));
        }
    }
    let explicit_removed_ids: HashSet<String> =
        diff.removed_node_ids.iter().map(NodeId::as_str).collect();
    if !skip_reference_work && !diff.removed_node_ids.is_empty() {
        let mut rows = w.execute(
            &format!(
                "MATCH (node:{nt}) WHERE (node.id IN $ids) = true AND node.kind <> 'folder' \
                 RETURN node.id, node.name, node.kind, node.file, node.qualified_name"
            ),
            vec![(
                "ids",
                str_list(diff.removed_node_ids.iter().map(NodeId::as_str)),
            )],
            "capture removed defs",
        )?;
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
        let signature = &node.metadata.definition.signature;
        after_defs.insert((
            id,
            node.name.clone(),
            definition_shape(&file_str, &kind_str, &node.name, signature),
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
        incoming_edges_to_node_ids(w, nt, et, &removed_file_node_ids, &replaced_files)?;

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
    w.begin("begin delete transaction")?;
    #[cfg(test)]
    injected_fault("after_tx1_begin")?;

    if !skip_reference_work {
        for chunk in replaced_files
            .iter()
            .collect::<Vec<_>>()
            .chunks(DEFERRED_CHUNK)
        {
            w.execute(
                &format!("MATCH (ref:{rt}) WHERE (ref.src_file IN $files) = true DELETE ref"),
                vec![("files", str_list(chunk.iter().map(|file| file.as_str())))],
                "delete stale reference facts",
            )?;
        }
        for chunk in diff.removed_node_ids.chunks(DEFERRED_CHUNK) {
            w.execute(
                &format!("MATCH (ref:{rt}) WHERE (ref.src_id IN $ids) = true DELETE ref"),
                vec![("ids", str_list(chunk.iter().map(NodeId::as_str)))],
                "delete removed-source references",
            )?;
        }
    }

    // 1. Every non-folder source in a replaced file was captured above.
    // Delete its outgoing edges together with those of explicitly
    // removed nodes so we visit each source only once.
    let mut outgoing_ids: Vec<_> = before_file_ids.union(&explicit_removed_ids).collect();
    outgoing_ids.sort_unstable();
    for chunk in outgoing_ids.chunks(DEFERRED_CHUNK) {
        let (source_filter, param) = id_filter(chunk.iter().map(|id| id.as_str()));
        w.execute(
            &format!("MATCH (n:{nt})-[e:{et}]->(:{nt}) WHERE {source_filter} DELETE e"),
            vec![param],
            "delete outgoing edges",
        )?;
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
        let (target_filter, param) = id_filter(chunk.iter().map(String::as_str));
        w.execute(
            &format!("MATCH (:{nt})-[e:{et}]->(n:{nt}) WHERE {target_filter} DELETE e"),
            vec![param.clone()],
            "delete node incoming edges",
        )?;
        w.execute(
            &format!("MATCH (n:{nt}) WHERE {target_filter} DELETE n"),
            vec![param],
            "delete nodes",
        )?;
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
    // Resolve candidate paths to folder IDs once; nothing in this loop
    // creates folders, so the set can only shrink as pruning proceeds.
    let mut folder_ids_by_path: HashMap<String, Vec<String>> = HashMap::new();
    for chunk in candidate_folders.chunks(DEFERRED_CHUNK) {
        let mut rows = w.execute(
            &format!(
                "MATCH (f:{nt}) WHERE (f.file IN $paths) = true AND f.kind = 'folder' \
                 RETURN f.file, f.id"
            ),
            vec![("paths", str_list(chunk.iter().map(String::as_str)))],
            "find candidate folders",
        )?;
        for row in rows.by_ref() {
            folder_ids_by_path
                .entry(str_val(&row[0])?)
                .or_default()
                .push(str_val(&row[1])?);
        }
    }
    for dir in &candidate_folders {
        let Some(ids) = folder_ids_by_path.get(dir) else {
            continue;
        };
        // Snapshot emptiness for every ID at this path before deleting any,
        // so same-path Contains edges can't cascade within one iteration.
        let mut empty_ids = Vec::new();
        for id in ids {
            let mut rows = w.execute(
                &format!(
                    "MATCH (f:{nt})-[e:{et}]->(child:{nt}) \
                     WHERE f.id = $id AND e.kind = 'contains' \
                     AND (child.kind = 'file' OR child.kind = 'folder') \
                     RETURN 1 LIMIT 1"
                ),
                vec![("id", s(id.as_str()))],
                "find empty folder",
            )?;
            if rows.next().is_none() {
                empty_ids.push(id.clone());
            }
        }
        for id in empty_ids {
            w.execute(
                &format!("MATCH (f:{nt}) WHERE f.id = $id DETACH DELETE f"),
                vec![("id", s(id))],
                "delete empty folder",
            )?;
        }
    }

    // 3. Remove explicit edges.
    for (src, dst, kind) in &diff.removed_edges {
        w.execute(
            &format!(
                "MATCH (s:{nt})-[e:{et}]->(d:{nt}) \
                 WHERE s.id = $s AND d.id = $d AND e.kind = $k \
                 DELETE e"
            ),
            vec![
                ("s", s(src.as_str())),
                ("d", s(dst.as_str())),
                ("k", s(kind.to_string())),
            ],
            "delete edge",
        )?;
    }

    written.store(true, std::sync::atomic::Ordering::SeqCst);
    w.commit("commit deletes")?;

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
        let paths = str_list(folder_nodes.iter().map(|n| n.file.to_string_lossy()));
        let mut rows = w.execute(
            &format!(
                "MATCH (n:{nt}) WHERE (n.file IN $paths) = true AND n.kind = 'folder' \
                 RETURN n.file, n.id"
            ),
            vec![("paths", paths)],
            "find existing folders",
        )?;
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
    w.begin("begin node insert transaction")?;

    let mut seen_node_ids: HashSet<String> = HashSet::new();
    let mut create_rows: Vec<Vec<Value>> = Vec::new();
    let mut update_rows: Vec<Vec<Value>> = Vec::new();
    for node in &diff.added_nodes {
        let id = node.id.as_str();
        if !seen_node_ids.insert(id.clone()) || id_remap.contains_key(&id) {
            continue;
        }
        if surviving_ids.contains(&id) {
            update_rows.push(node_row(node));
        } else {
            create_rows.push(node_row(node));
        }
    }

    let insert_nodes = format!(
        "UNWIND $rows AS r \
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
    );
    for chunk in chunked(create_rows, NODE_INSERT_CHUNK) {
        w.execute(
            &insert_nodes,
            vec![("rows", struct_rows(&NODE_ROW_FIELDS, chunk))],
            "batch insert nodes",
        )?;
    }

    let update_nodes = format!(
            "UNWIND $rows AS r \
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
        );
    for chunk in chunked(update_rows, NODE_INSERT_CHUNK) {
        w.execute(
            &update_nodes,
            vec![("rows", struct_rows(&NODE_ROW_FIELDS, chunk))],
            "batch update nodes",
        )?;
    }

    // Commit node inserts/updates so the edge MATCH queries in step 3 see them.
    w.commit("commit nodes")?;

    // Transaction 3: insert edges and resolve deferred references.
    w.begin("begin edge transaction")?;

    // Persist raw name references and gather references emitted by the
    // updated files plus unchanged callers whose target definitions changed.
    let facts = if skip_reference_work {
        Vec::new()
    } else {
        persist_reference_facts(w, rt, new_reference_facts)?;
        incremental_reference_facts(w, rt, new_reference_facts, &changed_def_names)?
    };
    // KuzuDB 0.11.3 can miss edges created earlier in the same transaction
    // when `UNWIND … DELETE` clears several callers, so edges the
    // reconciliation below would clear are never inserted.
    let clears = ReferenceClears::new(&facts);
    let edge_targets = if facts.is_empty() {
        HashMap::new()
    } else {
        edge_target_definitions(w, nt, diff, &facts)?
    };

    // 4. Insert new edges. Deduplicate by (src,dst,kind) to avoid creating
    //    parallel edges. Remap folder IDs to existing DB nodes where applicable.
    //    MATCH yields nothing for missing endpoints → skip silently.
    let mut seen_edges: HashSet<(String, String, String)> = HashSet::new();
    let needs_surviving_folder_edges = !surviving_ids.is_empty()
        && diff.added_edges.iter().any(|edge| {
            surviving_ids.contains(&edge.dst.as_str())
                // With no folder writes, a source just written by this batch
                // cannot have the folder kind read by folder_edges.
                && (!folder_nodes.is_empty() || !seen_node_ids.contains(&edge.src.as_str()))
        });
    let stored_folder_edges = if !id_remap.is_empty() || needs_surviving_folder_edges {
        folder_edges(w, nt, et, !id_remap.is_empty(), &surviving_ids)?
    } else {
        HashSet::new()
    };
    let resolved = |id: String| id_remap.get(&id).cloned().unwrap_or(id);
    let edge_rows = diff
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
            edge_targets.get(&e.dst.as_str()).is_none_or(|dst| {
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
            let line = edge.line.map(|l| l as i64).unwrap_or(-1);
            vec![
                s(resolved(edge.src.as_str())),
                s(resolved(edge.dst.as_str())),
                s(edge.kind.to_string()),
                Value::Int64(line),
                s(edge.confidence.to_string()),
            ]
        })
        .collect::<Vec<_>>();

    let edge_fields = [
        ("s", LogicalType::String),
        ("d", LogicalType::String),
        ("k", LogicalType::String),
        ("ln", LogicalType::Int64),
        ("cf", LogicalType::String),
    ];
    if let [row] = edge_rows.as_slice() {
        // Scalar IDs let Kuzu use primary-key lookups for both endpoints.
        let params = edge_fields
            .iter()
            .map(|(name, _)| *name)
            .zip(row.iter().cloned())
            .collect();
        w.execute(
            &format!(
                "MATCH (s:{nt} {{id: $s}}), (d:{nt} {{id: $d}}) \
                 CREATE (s)-[:{et} {{kind: $k, line: $ln, confidence: $cf}}]->(d)"
            ),
            params,
            "insert edge",
        )?;
    } else {
        // Both forms skip edges if either endpoint produces no MATCH row.
        let query = format!(
            "UNWIND $rows AS r \
             MATCH (s:{nt} {{id: r.s}}), (d:{nt} {{id: r.d}}) \
             CREATE (s)-[:{et} {{kind: r.k, line: r.ln, confidence: r.cf}}]->(d)"
        );
        for chunk in chunked(edge_rows, EDGE_INSERT_CHUNK) {
            w.execute(
                &query,
                vec![("rows", struct_rows(&edge_fields, chunk))],
                "batch insert edges",
            )?;
        }
    }

    restore_incoming_edges(
        w,
        nt,
        et,
        &incoming_edges,
        &diff.added_nodes,
        &clears,
        &mut seen_edges,
    )?;

    // Sources written by this diff lost their stored edges above, and `clears`
    // kept the ones to re-resolve out of the new edges.
    let mut cleared_sources = before_file_ids;
    cleared_sources.extend(explicit_removed_ids);
    cleared_sources.extend(seen_node_ids);
    reconcile_reference_facts(w, nt, et, facts, &cleared_sources)?;

    w.commit("commit edges")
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
/// inside it. Reads open a fresh `Connection` per operation; incremental writes
/// reuse one persistent `Writer` so its prepared statements survive between
/// `apply_diff` calls.
/// Replaying the WAL costs each open up to about 0.1 s at this size.
const CHECKPOINT_WAL_BYTES: i64 = 1024 * 1024;
const DEFAULT_TRACE_MAX_VISITED: usize = 20_000;
const DEFAULT_TRACE_MAX_ENDPOINTS: usize = 25;

pub struct KuzuGraphStore {
    db: WriterCell,
    repo_id: String,
    /// Cache of sanitized branch keys already persisted in `branches.json` so
    /// read queries do not rewrite the registry on every `ensure_branch` call.
    registered_branches: std::sync::RwLock<HashSet<String>>,
    /// Lowercased branch keys whose tables this handle has created or verified
    /// (Kuzu table names are case-insensitive). The repository lock makes this
    /// handle the only writer, so only its own drops can invalidate an entry.
    schema_ensured: std::sync::RwLock<HashSet<String>>,
    /// Whether a reference table is proven empty on this exclusive store handle.
    /// A false entry means facts may exist and lookups must go to Kuzu.
    reference_tables_empty: HashMap<String, bool>,
    /// Traversal bounds for call-path search; hitting one is reported, never
    /// returned as a plain "no path".
    trace_max_visited: usize,
    trace_max_endpoints: usize,
    /// Bounds for multi-hop caller search: seed definitions and total nodes.
    deep_max_seeds: usize,
    deep_max_nodes: usize,
    /// Held for the store's lifetime so every in-process Kuzu owner participates
    /// in the same cross-process exclusion protocol.
    _repository_lock: branch::RepositoryLock,
    created_graph: bool,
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
        Self::open_with_schema_policy(repo_root, false, lock)
    }

    /// Open the graph as the shared local MCP owner.
    pub fn open_for_daemon(repo_root: &Path) -> Result<Self> {
        let lock = acquire_repository_lock(repo_root, "repository daemon")?;
        Self::open_with_schema_policy(repo_root, false, lock)
    }

    /// Open the graph for `gcx viz`, recording the `viz` owner so contending
    /// CLI readers report actionable Ctrl-C recovery guidance.
    pub fn open_for_viz(repo_root: &Path) -> Result<Self> {
        let lock = acquire_repository_lock(repo_root, "viz")?;
        Self::open_with_schema_policy(repo_root, false, lock)
    }

    /// Open the graph for an explicit initialization operation, rebuilding an
    /// incompatible store only while exclusive repository ownership is held.
    pub fn open_for_init(repo_root: &Path) -> Result<Self> {
        let lock = acquire_repository_lock(repo_root, "initialization")?;
        Self::open_with_schema_policy(repo_root, true, lock)
    }

    /// Whether opening this store created its graph file.
    pub fn created_graph(&self) -> bool {
        self.created_graph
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
        Self::open_with_schema_policy(repo_root, false, lock).map(Some)
    }

    /// List sanitized branch keys currently present as tables in the Kuzu DB.
    pub fn list_branch_tables(&self) -> Result<Vec<String>> {
        let conn = self.conn()?;
        db_schema::list_branch_table_keys(&conn)
    }

    /// Check the complete set of branch tables without creating missing ones.
    /// Compare exact physical names, including the branch sanitization suffix.
    pub fn has_branch_tables(&self, branch: &str) -> Result<bool> {
        self.check_graph_readable(branch)?;
        let tables = compact::list_all_table_names(&self.conn()?)?;
        Ok(tables.contains(&db_schema::node_table(branch))
            && tables.contains(&db_schema::edge_table(branch))
            && tables.contains(&db_schema::reference_table(branch)))
    }

    /// Read the source paths represented in an existing graph without creating
    /// tables or loading definition bodies into memory.
    pub fn indexed_source_paths(&self, branch: &str) -> Result<Vec<std::path::PathBuf>> {
        self.check_graph_readable(branch)?;
        let nt = db_schema::node_table(branch);
        let conn = self.conn()?;
        let mut rows = conn
            .query(&format!(
                "MATCH (n:{nt}) WHERE n.kind <> 'folder' RETURN DISTINCT n.file"
            ))
            .map_err(|e| GitCortexError::Store(format!("list indexed files: {e}")))?;
        rows.by_ref()
            .map(|row| match row.first() {
                Some(kuzu::Value::String(path)) => Ok(std::path::PathBuf::from(path)),
                _ => Err(GitCortexError::Store(
                    "invalid indexed file path".to_owned(),
                )),
            })
            .collect()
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
            if entry.kind == branch::BranchKind::Commit
                || keep(entry)
                || self.mutation_interrupted(&entry.name)?
            {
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
        // A fresh writer frees Kuzu's prepared statements for dropped tables and
        // replaces a writer left broken by a failed rollback before any DDL.
        self.db.with_dependent_mut(|db, writer| -> Result<()> {
            *writer = Writer::persistent(db)?;
            Ok(())
        })?;
        let registered_keys: HashSet<&str> = entries.iter().map(|e| e.key.as_str()).collect();
        let mut conn = self.conn()?;
        let table_keys = db_schema::list_branch_table_keys(&conn)?;
        let unregistered = table_keys
            .into_iter()
            .filter(|k| !registered_keys.contains(k.as_str()))
            .collect();

        let dir = branch::data_dir(&self.repo_id);
        let mut registry = entries.clone();
        let mut kept = 0;
        let mut dropped = Vec::new();
        let mut dropped_reference_tables = Vec::new();

        // Interrupted graphs require explicit recovery.
        for entry in entries {
            if entry.kind == branch::BranchKind::Commit
                || keep(&entry)
                || self.mutation_interrupted(&entry.name)?
            {
                kept += 1;
                continue;
            }
            branch::begin_graph_mutation(&self.repo_id, &entry.name, false)?;
            remove_if_exists(&dir.join(format!("{}.sha", entry.key)))?;
            if let Ok(mut set) = self.schema_ensured.write() {
                set.remove(&entry.key.to_ascii_lowercase());
            }
            db_schema::drop_branch(&mut conn, &entry.key)?;
            dropped_reference_tables
                .push(db_schema::reference_table(&entry.key).to_ascii_lowercase());
            for sidecar in [
                dir.join(format!("{}.dirty", entry.key)),
                dir.join(format!("{}.overlay", entry.key)),
                dir.join(format!("{}.ignore", entry.key)),
                dir.join(format!("{}.epoch", entry.key)),
                dir.join(format!("{}.derivation", entry.key)),
                dir.join(format!("{}.rebuild", entry.key)),
                dir.join(format!("{}.unindexed", entry.key)),
                dir.join(format!("embeddings_{}.bin", entry.key)),
            ] {
                remove_if_exists(&sidecar)?;
            }
            branch::finish_graph_mutation(&self.repo_id, &entry.name)?;
            registry.retain(|e| e.key != entry.key);
            crate::meta::write_branch_registry(&self.repo_id, &registry)?;
            if let Ok(mut set) = self.registered_branches.write() {
                set.remove(&entry.key);
            }
            dropped.push(entry.name);
        }

        drop(conn);
        for table in dropped_reference_tables {
            self.reference_tables_empty.remove(&table);
        }

        Ok(BranchGcReport {
            dropped,
            kept,
            unregistered,
        })
    }

    fn open_with_schema_policy(
        repo_root: &Path,
        allow_rebuild: bool,
        repository_lock: branch::RepositoryLock,
    ) -> Result<Self> {
        let repo_id = repository_lock.repo_id().to_owned();
        recovery::recover(&repo_id)?.require_usable()?;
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

        let created_graph = !db_path.exists();
        let config = SystemConfig::default().checkpoint_threshold(CHECKPOINT_WAL_BYTES);
        let db = Database::new(&db_path, config).map_err(|error| {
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

        // Kuzu never reuses the pages a checkpoint replaces, so checkpointing on
        // every close would grow the file with each commit.
        Connection::new(&db)
            .and_then(|conn| {
                conn.query("CALL force_checkpoint_on_close=false")
                    .map(|_| ())
            })
            .map_err(|e| GitCortexError::Store(format!("configure db: {e}")))?;

        crate::meta::record_repo_open(&repo_id, repo_root)?;
        let registered = crate::meta::read_branch_registry(&repo_id)
            .unwrap_or_default()
            .into_iter()
            .map(|entry| entry.key)
            .collect();

        let db = WriterCell::try_new(db, |db| Writer::persistent(db))?;
        Ok(Self {
            db,
            repo_id,
            registered_branches: std::sync::RwLock::new(registered),
            schema_ensured: std::sync::RwLock::new(HashSet::new()),
            reference_tables_empty: HashMap::new(),
            trace_max_visited: DEFAULT_TRACE_MAX_VISITED,
            trace_max_endpoints: DEFAULT_TRACE_MAX_ENDPOINTS,
            deep_max_seeds: 1_000,
            deep_max_nodes: 50_000,
            created_graph,
            _repository_lock: repository_lock,
        })
    }

    /// Override the call-path traversal bounds (visited nodes, name-matched
    /// endpoints). Mainly for tests that need to exercise truncation.
    pub fn with_trace_limits(mut self, max_visited: usize, max_endpoints: usize) -> Self {
        self.trace_max_visited = max_visited;
        self.trace_max_endpoints = max_endpoints;
        self
    }

    /// Override the multi-hop caller bounds (seed definitions, total nodes).
    pub fn with_deep_limits(mut self, max_seeds: usize, max_nodes: usize) -> Self {
        self.deep_max_seeds = max_seeds;
        self.deep_max_nodes = max_nodes;
        self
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

    fn replace_broken_writer(&mut self) -> Result<()> {
        if self.db.with_dependent(|_, writer| writer.is_broken()) {
            self.db.with_dependent_mut(|db, writer| -> Result<()> {
                *writer = Writer::persistent(db)?;
                Ok(())
            })?;
        }
        Ok(())
    }

    fn conn(&self) -> Result<Connection<'_>> {
        Connection::new(self.db.borrow_owner())
            .map_err(|e| GitCortexError::Store(format!("open connection: {e}")))
    }

    /// Whether the graph of `branch` needs a rebuild after an interrupted write.
    /// Fails once [`branch::MAX_AUTOMATIC_REPAIRS`] rebuilds have not finished.
    pub fn claim_repair(&self, branch: &str) -> Result<bool> {
        branch::claim_repair(&self.repo_id, branch)
    }

    /// Refuse access to a graph with an unfinished mutation.
    pub fn check_graph_readable(&self, branch: &str) -> Result<()> {
        if self.mutation_interrupted(branch)? {
            return Err(branch::interrupted_mutation_error(branch));
        }
        Ok(())
    }

    fn ensure_branch(&self, branch: &str) -> Result<()> {
        self.check_graph_readable(branch)?;
        self.ensure_branch_tables(branch)
    }

    fn ensure_branch_tables(&self, branch: &str) -> Result<()> {
        let key = branch::sanitize(branch);
        let schema_key = key.to_ascii_lowercase();
        let ensured = self
            .schema_ensured
            .read()
            .map(|set| set.contains(&schema_key))
            .unwrap_or(false);
        if !ensured {
            let mut conn = self.conn()?;
            db_schema::ensure_branch(&mut conn, branch)?;
            if let Ok(mut set) = self.schema_ensured.write() {
                set.insert(schema_key);
            }
        }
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

    /// `written` is raised before the first statement that can persist rows; a
    /// failure while it is still false leaves the graph untouched.
    fn apply_diff_inner(
        &mut self,
        branch: &str,
        diff: &GraphDiff,
        written: &std::sync::atomic::AtomicBool,
    ) -> Result<()> {
        // A broken writer may still hold Kuzu's single write transaction, which
        // would block the DDL in ensure_branch_tables.
        self.replace_broken_writer()?;
        self.ensure_branch_tables(branch)?;
        #[cfg(test)]
        injected_fault("before_write")?;
        let nt = db_schema::node_table(branch);
        let et = db_schema::edge_table(branch);
        let rt = db_schema::reference_table(branch);
        let caller_file: HashMap<String, String> = diff
            .added_nodes
            .iter()
            .map(|node| (node.id.as_str(), node.file.to_string_lossy().into_owned()))
            .collect();
        let new_reference_facts = reference_facts(diff, &caller_file);
        let has_new_facts = !new_reference_facts.is_empty();
        // Kuzu's catalog compares table names case-insensitively. A write
        // through any spelling must invalidate the same proof before it starts.
        let reference_table_key = rt.to_ascii_lowercase();
        let known_empty = self
            .reference_tables_empty
            .get(&reference_table_key)
            .copied();
        if has_new_facts && known_empty != Some(false) {
            self.reference_tables_empty
                .insert(reference_table_key.clone(), false);
        }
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
        let (empty, refs_empty) = self.db.with_dependent(|_, writer| -> Result<_> {
            let empty = node_table_is_empty(writer, &nt)?;
            let refs_empty = if empty || (!has_new_facts && known_empty.is_none()) {
                reference_table_is_empty(writer, &rt)?
            } else {
                !has_new_facts && known_empty == Some(true)
            };
            Ok((empty, refs_empty))
        })?;
        if empty {
            // The bulk path keeps a fresh multi-threaded connection.
            let fresh = Writer::new(self.conn()?);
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
                    fresh.conn(),
                    &nt,
                    &et,
                    &rt,
                    &diff.added_nodes,
                    &reconciled_edges,
                    &unique_refs,
                    written,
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
                    fresh.conn(),
                    &nt,
                    &et,
                    &rt,
                    &diff.added_nodes,
                    &diff.added_edges,
                    &[],
                    written,
                )?;
                persist_reference_facts(&fresh, &rt, &new_reference_facts)?;
                reconcile_reference_names(&fresh, &nt, &et, &rt, &affected_names)?;
            }
            drop(fresh);
            self.reference_tables_empty
                .insert(reference_table_key, refs_empty && !has_new_facts);
            return Ok(());
        }

        let skip_reference_work = refs_empty && !has_new_facts;
        let applied = self.db.with_dependent(|_, writer| {
            let guard = RecoverOnUnwind(writer);
            let result = apply_incremental(
                writer,
                bulk::BranchTables {
                    nodes: &nt,
                    edges: &et,
                    refs: &rt,
                    written,
                },
                diff,
                skip_reference_work,
                &new_reference_facts,
            );
            std::mem::forget(guard);
            if result.is_err() {
                writer.recover_after_error();
            }
            result
        });
        if applied.is_err() {
            if self.db.with_dependent(|_, writer| writer.is_broken()) {
                written.store(true, std::sync::atomic::Ordering::SeqCst);
            }
            self.replace_broken_writer()?;
        }
        applied?;

        if known_empty.is_none() && !has_new_facts {
            self.reference_tables_empty
                .insert(reference_table_key, refs_empty);
        }

        Ok(())
    }
}

/// Rolls back the writer if `apply_incremental` unwinds mid-transaction.
struct RecoverOnUnwind<'a, 'db>(&'a Writer<'db>);

impl Drop for RecoverOnUnwind<'_, '_> {
    fn drop(&mut self) {
        self.0.recover_after_error();
    }
}

// ── GraphStore impl ───────────────────────────────────────────────────────────

impl KuzuGraphStore {
    /// IDs of nodes named `name` (short) or whose qualified name equals it
    /// (when it contains `::` or `.`), capped at `limit`.
    fn node_ids_matching(
        &self,
        branch: &str,
        name: &str,
        limit: Option<usize>,
    ) -> Result<Vec<String>> {
        self.ensure_branch(branch)?;
        let nt = db_schema::node_table(branch);
        let field = if name.contains("::") || name.contains('.') {
            "qualified_name"
        } else {
            "name"
        };
        let name_esc = esc(name);
        let limit = limit.map(|n| format!(" LIMIT {n}")).unwrap_or_default();
        let conn = self.conn()?;
        let result = conn
            .query(&format!(
                "MATCH (n:{nt}) WHERE n.{field} = '{name_esc}' \
                 AND n.kind <> 'file' AND n.kind <> 'folder' AND n.kind <> 'module' \
                 AND n.kind <> 'section' \
                 RETURN n.id ORDER BY n.file, n.start_line{limit}"
            ))
            .map_err(|e| GitCortexError::Store(e.to_string()))?;
        Ok(result
            .filter_map(|row| row.first().and_then(|v| str_val(v).ok()))
            .collect())
    }

    /// Callers of many exact node IDs in one query, with edge confidence.
    /// At most `limit` edge rows are read; the flag is true when the limit was
    /// reached, meaning more rows may exist.
    fn callers_of_ids_with_confidence(
        &self,
        branch: &str,
        target_ids: &[String],
        limit: usize,
    ) -> Result<(Vec<(Node, EdgeConfidence)>, bool)> {
        if target_ids.is_empty() {
            return Ok((Vec::new(), false));
        }
        self.ensure_branch(branch)?;
        let nt = db_schema::node_table(branch);
        let et = db_schema::edge_table(branch);
        let ids = target_ids
            .iter()
            .map(|id| format!("'{}'", esc(id)))
            .collect::<Vec<_>>()
            .join(", ");
        let conn = self.conn()?;
        let result = conn
            .query(&format!(
                "MATCH (n:{nt})-[e:{et} {{kind: 'calls'}}]->(callee:{nt}) \
                 WHERE (callee.id IN [{ids}]) = true \
                 RETURN {NODE_COLS}, e.confidence LIMIT {limit}"
            ))
            .map_err(|e| GitCortexError::Store(e.to_string()))?;
        let mut out = Vec::new();
        let mut rows = 0usize;
        for row in result {
            rows += 1;
            if row.len() <= NODE_COL_COUNT {
                continue;
            }
            let confidence =
                EdgeConfidence::from_label(&str_val(&row[NODE_COL_COUNT]).unwrap_or_default());
            match row_to_node(row) {
                Ok(node) => out.push((node, confidence)),
                Err(e) => tracing::debug!("skipping malformed row in callers_of_ids: {e}"),
            }
        }
        Ok((out, rows >= limit))
    }

    /// Direct callee IDs of one exact node ID with edge confidence, verified
    /// edges first. IDs only: traversal never needs node bodies.
    fn callee_ids_with_confidence(
        &self,
        branch: &str,
        caller_id: &str,
    ) -> Result<Vec<(String, EdgeConfidence)>> {
        self.ensure_branch(branch)?;
        let nt = db_schema::node_table(branch);
        let et = db_schema::edge_table(branch);
        let id_esc = esc(caller_id);
        let conn = self.conn()?;
        let result = conn
            .query(&format!(
                "MATCH (caller:{nt})-[e:{et} {{kind: 'calls'}}]->(n:{nt}) \
                 WHERE caller.id = '{id_esc}' \
                 RETURN n.id, e.confidence"
            ))
            .map_err(|e| GitCortexError::Store(e.to_string()))?;
        let mut out: Vec<(String, EdgeConfidence)> = result
            .filter_map(|row| {
                let id = str_val(row.first()?).ok()?;
                let conf = EdgeConfidence::from_label(&str_val(row.get(1)?).unwrap_or_default());
                Some((id, conf))
            })
            .collect();
        out.sort_by_key(|(_, conf)| *conf == EdgeConfidence::Inferred);
        Ok(out)
    }
}

impl KuzuGraphStore {
    /// Breadth-first walk from one node ID. Also returns the IDs whose edges
    /// were followed. `verified_only` never reads across a name-only edge.
    fn walk_subgraph(
        &self,
        branch: &str,
        seed_id: &str,
        depth: u8,
        direction: &str,
        verified_only: bool,
    ) -> Result<(SubGraph, Vec<String>)> {
        // A missing confidence reads as extracted (`EdgeConfidence::from_label`).
        let verified = if verified_only {
            " AND (e.confidence IS NULL OR e.confidence <> 'inferred')"
        } else {
            ""
        };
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
            let empty = SubGraph {
                nodes: Vec::new(),
                edges: Vec::new(),
            };
            return Ok((empty, Vec::new()));
        }

        let mut all_node_ids = HashSet::new();
        let mut all_nodes = Vec::new();
        for node in seed_nodes {
            all_node_ids.insert(node.id.as_str());
            all_nodes.push(node);
        }
        let mut frontier = vec![seed_id.to_owned()];
        let mut expanded = Vec::new();

        for _ in 0..depth {
            let mut next = Vec::new();
            for id in &frontier {
                let id_esc = esc(id);
                if direction == "out" || direction == "both" {
                    let conn2 = self.conn()?;
                    let mut result = conn2
                        .query(&format!(
                            "MATCH (seed:{nt})-[e:{et}]->(n:{nt}) \
                             WHERE seed.id = '{id_esc}'{verified} RETURN {NODE_COLS}"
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
                            "MATCH (n:{nt})-[e:{et}]->(seed:{nt}) \
                             WHERE seed.id = '{id_esc}'{verified} RETURN {NODE_COLS}"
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
            expanded.append(&mut frontier);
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
        let edges = self.query_edges(
            branch,
            &format!("(s.id IN [{ids}]) = true AND (d.id IN [{ids}]) = true{verified}"),
        )?;
        let graph = SubGraph {
            nodes: all_nodes,
            edges,
        };
        Ok((graph, expanded))
    }

    /// Edges `(s)-[e]->(d)` matching a trusted Cypher `filter`.
    fn query_edges(&self, branch: &str, filter: &str) -> Result<Vec<Edge>> {
        let nt = db_schema::node_table(branch);
        let et = db_schema::edge_table(branch);
        let conn = self.conn()?;
        let result = conn
            .query(&format!(
                "MATCH (s:{nt})-[e:{et}]->(d:{nt}) WHERE {filter} \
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
        Ok(edges)
    }
}

impl GraphStore for KuzuGraphStore {
    // ── Write path ────────────────────────────────────────────────────────────

    fn apply_diff(&mut self, branch: &str, diff: &GraphDiff) -> Result<()> {
        if diff.is_empty() {
            return self.check_graph_readable(branch);
        }
        branch::begin_graph_mutation(&self.repo_id, branch, false)?;
        let written = std::sync::atomic::AtomicBool::new(false);
        if let Err(error) = self.apply_diff_inner(branch, diff, &written) {
            // Only an untouched graph may be released; otherwise it stays
            // marked until a rebuild.
            if !written.load(std::sync::atomic::Ordering::SeqCst) {
                if let Err(clear) = branch::finish_graph_mutation(&self.repo_id, branch) {
                    tracing::warn!("could not clear mutation marker: {clear}");
                }
            }
            return Err(error);
        }
        branch::finish_graph_mutation(&self.repo_id, branch)?;
        branch::bump_mutation_epoch(&self.repo_id, branch)?;
        Ok(())
    }

    fn rebuild_interrupted_graph(&mut self, branch: &str, diff: &GraphDiff) -> Result<()> {
        branch::begin_graph_mutation(&self.repo_id, branch, true)?;
        // Replace the prepared writer before dropping its tables.
        self.db.with_dependent_mut(|db, writer| -> Result<()> {
            *writer = Writer::persistent(db)?;
            Ok(())
        })?;
        let key = branch::sanitize(branch).to_ascii_lowercase();
        if let Ok(mut set) = self.schema_ensured.write() {
            set.remove(&key);
        }
        self.reference_tables_empty
            .remove(&db_schema::reference_table(branch).to_ascii_lowercase());
        db_schema::drop_branch(&mut self.conn()?, branch)?;
        if diff.is_empty() {
            self.ensure_branch_tables(branch)?;
        } else {
            let written = std::sync::atomic::AtomicBool::new(true);
            self.apply_diff_inner(branch, diff, &written)?;
        }
        branch::finish_graph_mutation(&self.repo_id, branch)?;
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

    fn find_callers_of_removed(&self, branch: &str, removed: &Node) -> Result<Vec<Node>> {
        self.ensure_branch(branch)?;
        let ids = self.callers_naming(branch, removed)?;
        let mut callers = self.get_nodes_by_ids(branch, &ids)?;
        callers.sort_by(|a, b| {
            (&a.file, a.span.start_line, &a.name).cmp(&(&b.file, b.span.start_line, &b.name))
        });
        Ok(callers)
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

    fn find_callees_by_id_with_confidence(
        &self,
        branch: &str,
        caller_id: &str,
    ) -> Result<Vec<(Node, EdgeConfidence)>> {
        self.ensure_branch(branch)?;
        let nt = db_schema::node_table(branch);
        let et = db_schema::edge_table(branch);
        let id_esc = esc(caller_id);
        let conn = self.conn()?;
        let result = conn
            .query(&format!(
                "MATCH (caller:{nt})-[e:{et} {{kind: 'calls'}}]->(n:{nt}) \
                 WHERE caller.id = '{id_esc}' \
                 RETURN {NODE_COLS}, e.confidence"
            ))
            .map_err(|e| GitCortexError::Store(e.to_string()))?;
        let mut out = Vec::new();
        for row in result {
            if row.len() <= NODE_COL_COUNT {
                continue;
            }
            let confidence =
                EdgeConfidence::from_label(&str_val(&row[NODE_COL_COUNT]).unwrap_or_default());
            match row_to_node(row) {
                Ok(node) => out.push((node, confidence)),
                Err(e) => tracing::debug!("skipping malformed row in find_callees_by_id: {e}"),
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
        self.ensure_branch(branch)?;
        const BATCH: usize = 200;
        let rank = |c: &EdgeConfidence| match c {
            EdgeConfidence::Extracted => 0u8,
            EdgeConfidence::Resolved => 1,
            EdgeConfidence::Inferred => 2,
        };
        let depth = depth.min(5);
        let mut hops: Vec<Vec<Node>> = Vec::new();
        let mut truncated = false;
        let mut frontier: Vec<String> = self.node_ids_matching(
            branch,
            function_name,
            Some(self.deep_max_seeds.saturating_add(1)),
        )?;
        if frontier.len() > self.deep_max_seeds {
            frontier.truncate(self.deep_max_seeds);
            truncated = true;
        }
        // Seeds are the target, never their own callers.
        let mut seen: HashSet<String> = frontier.iter().cloned().collect();
        let mut buffered = 0usize;

        for _ in 0..depth {
            if frontier.is_empty() {
                break;
            }
            // Strongest edge per caller, deduplicated as results arrive so the
            // buffer is bounded by distinct callers, not by edges.
            let mut best: HashMap<String, (Node, EdgeConfidence)> = HashMap::new();
            let mut node_budget_hit = false;
            for chunk in frontier.chunks(BATCH) {
                let room = self.deep_max_nodes.saturating_sub(buffered + best.len());
                // Edge rows can repeat a caller; twice the room plus one keeps
                // the read bounded while leaving headroom for duplicates.
                let limit = room.saturating_mul(2).saturating_add(1);
                let (pairs, hit_limit) =
                    self.callers_of_ids_with_confidence(branch, chunk, limit)?;
                for (node, conf) in pairs {
                    let id = node.id.as_str();
                    if seen.contains(&id) {
                        continue;
                    }
                    let keep_old = best
                        .get(&id)
                        .is_some_and(|(_, old)| rank(old) <= rank(&conf));
                    if !keep_old {
                        best.insert(id, (node, conf));
                    }
                }
                if hit_limit || buffered + best.len() > self.deep_max_nodes {
                    node_budget_hit = true;
                    break;
                }
            }
            let mut pairs: Vec<(Node, EdgeConfidence)> = best.into_values().collect();
            pairs.sort_by(|(a, ac), (b, bc)| {
                rank(ac)
                    .cmp(&rank(bc))
                    .then_with(|| a.file.cmp(&b.file))
                    .then_with(|| a.qualified_name.cmp(&b.qualified_name))
            });
            let room = self.deep_max_nodes.saturating_sub(buffered);
            if pairs.len() > room {
                pairs.truncate(room);
                node_budget_hit = true;
            }
            buffered += pairs.len();
            for (node, _) in &pairs {
                seen.insert(node.id.as_str());
            }
            frontier = pairs.iter().map(|(n, _)| n.id.as_str()).collect();
            hops.push(pairs.into_iter().map(|(n, _)| n).collect());
            if node_budget_hit {
                truncated = true;
                break;
            }
        }

        let total_affected: usize = hops.iter().map(|h| h.len()).sum();
        let risk_level = match total_affected {
            0..=2 => "LOW",
            3..=10 => "MEDIUM",
            11..=30 => "HIGH",
            _ => "CRITICAL",
        };
        // An incomplete search must never read as safe.
        let risk_level = if truncated { "UNKNOWN" } else { risk_level };

        Ok(CallersDeep {
            hops,
            risk_level,
            truncated,
        })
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
        self.ensure_branch(branch)?;
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let nt = db_schema::node_table(branch);
        let conn = self.conn()?;
        let id_list = ids
            .iter()
            .map(|id| format!("'{}'", esc(id)))
            .collect::<Vec<_>>()
            .join(", ");
        let mut result = conn
            .query(&format!(
                "MATCH (n:{nt}) WHERE (n.id IN [{id_list}]) = true RETURN {NODE_COLS}"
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
        self.ensure_branch(branch)?;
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
        Ok(CallersDeep {
            hops,
            risk_level,
            truncated: false,
        })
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
        let cap = self.trace_max_endpoints;
        let endpoints = |name: &str| -> Result<Vec<String>> {
            let ids = self.node_ids_matching(branch, name, Some(cap + 1))?;
            if ids.len() > cap {
                return Err(GitCortexError::Store(format!(
                    "endpoint '{name}' matches more than {cap} definitions; trace by node id instead of by name"
                )));
            }
            Ok(ids)
        };
        let sources = endpoints(from)?;
        let targets = endpoints(to)?;
        let mut best: Vec<Node> = Vec::new();
        for src in &sources {
            for dst in &targets {
                let outcome = self.trace_path_by_id(branch, src, dst, false)?;
                if outcome.truncated {
                    return Err(GitCortexError::Store(
                        "call-path search is incomplete: traversal bound reached".to_owned(),
                    ));
                }
                let path = outcome.path;
                if !path.is_empty() && (best.is_empty() || path.len() < best.len()) {
                    best = path.into_iter().map(|(n, _)| n).collect();
                }
            }
        }
        Ok(best)
    }

    fn trace_path_by_id(
        &self,
        branch: &str,
        from_id: &str,
        to_id: &str,
        include_inferred: bool,
    ) -> Result<gitcortex_core::store::TracePathOutcome> {
        use gitcortex_core::store::{TracePathOutcome, TRACE_PATH_MAX_HOPS};
        self.ensure_branch(branch)?;
        let passes: &[bool] = if include_inferred {
            &[false, true]
        } else {
            &[false]
        };
        for &allow_inferred in passes {
            let mut parent: HashMap<String, (String, EdgeConfidence)> = HashMap::new();
            let mut seen: HashSet<String> = HashSet::from([from_id.to_owned()]);
            let mut level = vec![from_id.to_owned()];
            let mut found = false;
            'bfs: for _ in 0..TRACE_PATH_MAX_HOPS {
                let mut next = Vec::new();
                for cur in &level {
                    for (callee, conf) in self.callee_ids_with_confidence(branch, cur)? {
                        if conf == EdgeConfidence::Inferred && !allow_inferred {
                            continue;
                        }
                        // A recursive call reaches `to_id == from_id` once.
                        if callee == to_id && !parent.contains_key(to_id) {
                            parent.insert(callee.clone(), (cur.clone(), conf));
                            found = true;
                            break 'bfs;
                        }
                        if seen.insert(callee.clone()) {
                            parent.insert(callee.clone(), (cur.clone(), conf));
                            next.push(callee);
                        }
                    }
                    // Stop issuing queries the moment the bound is hit: an
                    // incomplete search must say so, not look like "no path".
                    if seen.len() >= self.trace_max_visited {
                        return Ok(TracePathOutcome {
                            path: Vec::new(),
                            truncated: true,
                        });
                    }
                }
                if next.is_empty() {
                    break;
                }
                level = next;
            }
            if found {
                let mut ids = vec![(to_id.to_owned(), EdgeConfidence::Extracted)];
                let mut cur = to_id.to_owned();
                if let Some((prev, conf)) = parent.get(&cur) {
                    ids[0].1 = *conf;
                    cur = prev.clone();
                }
                while cur != from_id {
                    let Some((prev, conf)) = parent.get(&cur) else {
                        break;
                    };
                    ids.push((cur.clone(), *conf));
                    cur = prev.clone();
                }
                ids.push((from_id.to_owned(), EdgeConfidence::Extracted));
                ids.reverse();
                let wanted: Vec<String> = ids.iter().map(|(id, _)| id.clone()).collect();
                let by_id: HashMap<String, Node> = self
                    .get_nodes_by_ids(branch, &wanted)?
                    .into_iter()
                    .map(|n| (n.id.as_str(), n))
                    .collect();
                return Ok(TracePathOutcome {
                    path: ids
                        .into_iter()
                        .filter_map(|(id, conf)| by_id.get(&id).map(|n| (n.clone(), conf)))
                        .collect(),
                    truncated: false,
                });
            }
        }
        Ok(TracePathOutcome::default())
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

        let nodes = rows_to_nodes(&mut result)?;
        let referenced = self.referenced_above_cap(branch, &nodes)?;
        Ok(nodes
            .into_iter()
            .filter(|node| !referenced.contains(&node.id.as_str()))
            .collect())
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
                     WHERE (s.id IN [{ids_str}]) = true AND (d.id IN [{ids_str}]) = true \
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
        Ok(self
            .walk_subgraph(branch, seed_id, depth, direction, false)?
            .0)
    }

    fn verified_subgraph_by_id(
        &self,
        branch: &str,
        seed_id: &str,
        depth: u8,
        direction: &str,
    ) -> Result<(SubGraph, usize)> {
        let (graph, expanded) = self.walk_subgraph(branch, seed_id, depth, direction, true)?;
        if expanded.is_empty() {
            return Ok((graph, 0));
        }
        let list = |ids: &[String]| {
            ids.iter()
                .map(|id| format!("'{}'", esc(id)))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let reached: Vec<String> = graph.nodes.iter().map(|node| node.id.as_str()).collect();
        let (expanded, reached) = (list(&expanded), list(&reached));
        let mut touching = vec![format!(
            "((s.id IN [{reached}]) = true AND (d.id IN [{reached}]) = true)"
        )];
        if direction != "in" {
            touching.push(format!("(s.id IN [{expanded}]) = true"));
        }
        if direction != "out" {
            touching.push(format!("(d.id IN [{expanded}]) = true"));
        }
        let non_code = NodeKind::NON_CODE
            .map(|kind| format!("'{kind}'"))
            .join(", ");
        let hidden = self.query_edges(
            branch,
            &format!(
                "e.confidence = 'inferred' AND (s.kind IN [{non_code}]) = false \
                 AND (d.kind IN [{non_code}]) = false AND ({})",
                touching.join(" OR ")
            ),
        )?;
        let omitted = count_unverified(hidden, &graph.edges);
        Ok((graph, omitted))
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

    fn mutation_interrupted(&self, branch: &str) -> Result<bool> {
        match std::fs::symlink_metadata(branch::mutation_marker_path(&self.repo_id, branch)) {
            Ok(_) => Ok(true),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error.into()),
        }
    }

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

    fn index_derivation_version(&self, branch_name: &str) -> Result<Option<u32>> {
        branch::read_derivation_version(&self.repo_id, branch_name)
    }

    fn set_index_derivation_version(&mut self, branch_name: &str, version: u32) -> Result<()> {
        branch::write_derivation_version(&self.repo_id, branch_name, version)
    }

    fn unindexed_files(&self, branch_name: &str) -> Result<Vec<UnindexedFile>> {
        branch::read_unindexed_files(&self.repo_id, branch_name)
    }

    fn set_unindexed_files(&mut self, branch_name: &str, files: &[UnindexedFile]) -> Result<()> {
        branch::write_unindexed_files(&self.repo_id, branch_name, files)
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

fn remove_if_exists(path: &Path) -> Result<()> {
    match std::fs::remove_file(path) {
        Err(err) if err.kind() != std::io::ErrorKind::NotFound => Err(GitCortexError::Io(err)),
        _ => Ok(()),
    }
}
