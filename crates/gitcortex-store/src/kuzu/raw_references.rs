//! Reads over stored raw references, which keep what call and type resolution
//! could not turn into an edge.
use std::collections::{HashMap, HashSet};

use gitcortex_core::{
    error::{GitCortexError, Result},
    graph::Node,
    resolution::{
        database_candidate_count_is_resolvable, qualified_call_falls_back_to_name,
        qualified_call_target_matches, split_rust_receiver_target, target_kind_is_valid,
        MAX_RESOLVE_FANOUT,
    },
    schema::{EdgeKind, NodeKind},
};

use super::{
    conv::language_extensions,
    db_schema, edge_kind_from_str, esc, kind_from_str, reference_from_row,
    values::{i64_val, str_val},
    KuzuGraphStore, RawReference,
};

struct Definition {
    id: String,
    name: String,
    qualified_name: String,
    file: String,
    kind: NodeKind,
}

impl Definition {
    fn of(node: &Node) -> Self {
        Self {
            id: node.id.as_str(),
            name: node.name.clone(),
            qualified_name: node.qualified_name.clone(),
            file: node.file.to_string_lossy().into_owned(),
            kind: node.kind.clone(),
        }
    }

    /// Same leaf name, language family and a kind the reference can target.
    fn in_scope_of(&self, fact: &RawReference) -> bool {
        self.name == fact.target().1
            && target_kind_is_valid(&fact.kind, &self.kind)
            && language_extensions(&fact.src_file)
                .is_none_or(|exts| exts.iter().any(|ext| self.file.ends_with(ext)))
    }

    fn matches_qualifier(&self, fact: &RawReference) -> bool {
        fact.target().0.is_none_or(|qualifier| {
            qualified_call_target_matches(
                &fact.src_file,
                &self.file,
                &self.qualified_name,
                &self.name,
                &self.kind,
                qualifier,
            )
        })
    }

    /// A re-export can rename the module in a qualifier, but not the type that
    /// owns a method. A method called on a value need not belong to its type.
    fn may_be_reexported_as(&self, fact: &RawReference) -> bool {
        let Some(qualifier) = fact.target().0 else {
            return false;
        };
        let last = |path: &str| path.rsplit([':', '.']).next().map(str::to_owned);
        let owner = self
            .qualified_name
            .strip_suffix(self.name.as_str())
            .and_then(|path| last(path.trim_end_matches([':', '.'])));
        qualified_call_falls_back_to_name(&fact.src_file)
            && (self.kind != NodeKind::Method
                || last(qualifier) == owner
                || (fact.src_file.ends_with(".rs")
                    && split_rust_receiver_target(&fact.target_name).is_some()))
    }
}

fn str_list(items: impl IntoIterator<Item = impl AsRef<str>>) -> String {
    items
        .into_iter()
        .map(|item| format!("'{}'", esc(item.as_ref())))
        .collect::<Vec<_>>()
        .join(", ")
}

impl KuzuGraphStore {
    /// Calls whose target ends in `name`.
    fn calls_by_leaf(&self, branch: &str, name: &str) -> Result<Vec<RawReference>> {
        let rt = db_schema::reference_table(branch);
        let (calls, name) = (EdgeKind::Calls, esc(name));
        let conn = self.conn()?;
        let mut rows = conn
            .query(&format!(
                "MATCH (ref:{rt}) WHERE ref.kind = '{calls}' \
                 AND (ref.target_name = '{name}' \
                   OR ends_with(ref.target_name, '.{name}') \
                   OR ends_with(ref.target_name, ':{name}')) \
                 RETURN ref.id, ref.src_id, ref.src_file, ref.target_name, ref.kind, ref.line"
            ))
            .map_err(|e| GitCortexError::Store(format!("calls by name: {e}")))?;
        rows.by_ref().map(|row| reference_from_row(&row)).collect()
    }

    /// Distinct call and type references to one of `names`, without their
    /// source node and line.
    fn references_to(&self, branch: &str, names: &HashSet<&str>) -> Result<Vec<RawReference>> {
        if names.is_empty() {
            return Ok(Vec::new());
        }
        let rt = db_schema::reference_table(branch);
        let (calls, uses) = (EdgeKind::Calls, EdgeKind::Uses);
        let conn = self.conn()?;
        let rows = conn
            .query(&format!(
                "MATCH (ref:{rt}) WHERE (ref.kind IN ['{calls}', '{uses}']) = true \
                 RETURN DISTINCT ref.src_file, ref.target_name, ref.kind"
            ))
            .map_err(|e| GitCortexError::Store(format!("references: {e}")))?;
        let mut facts = Vec::new();
        for row in rows {
            let fact = RawReference {
                id: String::new(),
                src_id: String::new(),
                src_file: str_val(&row[0])?,
                target_name: str_val(&row[1])?,
                kind: edge_kind_from_str(&str_val(&row[2])?),
                line: -1,
            };
            if names.contains(fact.target().1) {
                facts.push(fact);
            }
        }
        Ok(facts)
    }

    /// Definitions whose name exceeds the fan-out cap, among `names`.
    fn definitions_above_cap(
        &self,
        branch: &str,
        names: &HashSet<&str>,
    ) -> Result<HashMap<String, Vec<Definition>>> {
        let nt = db_schema::node_table(branch);
        let conn = self.conn()?;
        let counts = conn
            .query(&format!(
                "MATCH (n:{nt}) WITH n.name AS name, count(*) AS definitions \
                 WHERE definitions > {MAX_RESOLVE_FANOUT} RETURN name"
            ))
            .map_err(|e| GitCortexError::Store(format!("definitions per name: {e}")))?;
        let mut capped = Vec::new();
        for row in counts {
            let name = str_val(&row[0])?;
            if names.contains(name.as_str()) {
                capped.push(name);
            }
        }
        let mut by_name: HashMap<String, Vec<Definition>> = HashMap::new();
        if capped.is_empty() {
            return Ok(by_name);
        }
        let rows = conn
            .query(&format!(
                "MATCH (n:{nt}) WHERE (n.name IN [{}]) = true \
                 RETURN n.id, n.name, n.qualified_name, n.file, n.kind",
                str_list(&capped)
            ))
            .map_err(|e| GitCortexError::Store(format!("same-name definitions: {e}")))?;
        for row in rows {
            let name = str_val(&row[1])?;
            by_name.entry(name.clone()).or_default().push(Definition {
                id: str_val(&row[0])?,
                name,
                qualified_name: str_val(&row[2])?,
                file: str_val(&row[3])?,
                kind: kind_from_str(&str_val(&row[4])?),
            });
        }
        Ok(by_name)
    }

    /// Nodes among `candidates` that a call or type reference may target but
    /// that got no edge because the name has too many definitions.
    pub(super) fn referenced_above_cap(
        &self,
        branch: &str,
        candidates: &[Node],
    ) -> Result<HashSet<String>> {
        let names = candidates.iter().map(|node| node.name.as_str()).collect();
        let definitions = self.definitions_above_cap(branch, &names)?;
        let capped = definitions.keys().map(String::as_str).collect();
        let candidate_ids: HashSet<String> = candidates.iter().map(|n| n.id.as_str()).collect();
        let mut referenced: HashSet<String> = HashSet::new();
        let mut seen = HashSet::new();
        for fact in self.references_to(branch, &capped)? {
            // Without a qualifier only the caller's language matters.
            let scope = match fact.target().0 {
                Some(_) => fact.src_file.clone(),
                None => fact
                    .src_file
                    .rsplit('.')
                    .next()
                    .unwrap_or_default()
                    .to_owned(),
            };
            if !seen.insert((fact.kind.clone(), fact.target_name.clone(), scope)) {
                continue;
            }
            let Some(same_name) = definitions.get(fact.target().1) else {
                continue;
            };
            let settled =
                |d: &Definition| referenced.contains(&d.id) || !candidate_ids.contains(&d.id);
            if same_name.iter().all(settled) {
                continue;
            }
            let in_scope: Vec<_> = same_name.iter().filter(|d| d.in_scope_of(&fact)).collect();
            let mut targets: Vec<_> = in_scope
                .iter()
                .copied()
                .filter(|d| d.matches_qualifier(&fact))
                .collect();
            let open = fact.is_open_receiver(targets.len(), || {
                in_scope.iter().map(|d| d.qualified_name.as_str())
            });
            if (targets.is_empty() || open) && qualified_call_falls_back_to_name(&fact.src_file) {
                targets = in_scope;
            }
            if !database_candidate_count_is_resolvable(targets.len() as i64) {
                referenced.extend(targets.into_iter().map(|d| d.id.clone()));
            }
        }
        Ok(referenced)
    }

    /// Callers whose stored calls name `removed`, except calls proven to reach
    /// another definition.
    pub(super) fn callers_naming(&self, branch: &str, removed: &Node) -> Result<Vec<String>> {
        if !target_kind_is_valid(&EdgeKind::Calls, &removed.kind) {
            return Ok(Vec::new());
        }
        let definition = Definition::of(removed);
        let elsewhere = self.verified_call_sites(branch, &removed.name)?;
        let callers: HashSet<String> = self
            .calls_by_leaf(branch, &removed.name)?
            .into_iter()
            .filter(|fact| {
                definition.in_scope_of(fact)
                    && (definition.matches_qualifier(fact) || definition.may_be_reexported_as(fact))
                    && !elsewhere.contains(&(fact.src_id.clone(), fact.line))
            })
            .map(|fact| fact.src_id)
            .collect();
        Ok(callers.into_iter().collect())
    }

    /// `(caller id, line)` of non-inferred calls to any definition of `name`.
    fn verified_call_sites(&self, branch: &str, name: &str) -> Result<HashSet<(String, i64)>> {
        let nt = db_schema::node_table(branch);
        let et = db_schema::edge_table(branch);
        let conn = self.conn()?;
        let rows = conn
            .query(&format!(
                "MATCH (n:{nt})-[e:{et} {{kind: 'calls'}}]->(callee:{nt}) \
                 WHERE callee.name = '{}' AND e.confidence <> 'inferred' \
                 RETURN n.id, e.line",
                esc(name)
            ))
            .map_err(|e| GitCortexError::Store(format!("verified call sites: {e}")))?;
        rows.map(|row| Ok((str_val(&row[0])?, i64_val(&row[1])?)))
            .collect()
    }
}
