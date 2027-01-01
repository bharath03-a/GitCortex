use std::collections::HashMap;

use gitcortex_core::{
    resolution::{name_fallback_owns_edge, split_rust_receiver_target, target_matches_qualifier},
    schema::{EdgeConfidence, EdgeKind},
};

use super::RawReference;

/// An edge seen from its source, as far as reference ownership needs it.
pub(super) struct EdgeView<'a> {
    pub(super) src_id: &'a str,
    pub(super) kind: &'a EdgeKind,
    pub(super) dst_file: &'a str,
    pub(super) dst_qualified_name: &'a str,
    pub(super) dst_name: &'a str,
    pub(super) line: i64,
    pub(super) confidence: EdgeConfidence,
}

struct Owner<'a> {
    qualifier: Option<&'a str>,
    src_file: &'a str,
    line: i64,
    on_receiver: bool,
}

/// The edges a set of reference facts re-resolves, and so must clear first:
/// same source, kind and target name. A bare call preserves extracted edges
/// within the source file. A qualified call owns targets in its qualifier's
/// scope plus its own name-only fallback, but a method call on a receiver
/// preserves extracted edges like a bare one: they are calls on `self`.
pub(super) struct ReferenceClears<'a> {
    owners: HashMap<(&'a str, &'a str, &'a EdgeKind), Vec<Owner<'a>>>,
}

impl<'a> ReferenceClears<'a> {
    pub(super) fn new(facts: &'a [RawReference]) -> Self {
        let mut owners: HashMap<_, Vec<Owner<'a>>> = HashMap::new();
        for fact in facts {
            let (qualifier, name) = fact.target();
            owners
                .entry((fact.src_id.as_str(), name, &fact.kind))
                .or_default()
                .push(Owner {
                    qualifier,
                    src_file: &fact.src_file,
                    line: fact.line,
                    on_receiver: qualifier.is_some()
                        && fact.src_file.ends_with(".rs")
                        && split_rust_receiver_target(&fact.target_name).is_some(),
                });
        }
        Self { owners }
    }

    pub(super) fn clears(&self, edge: &EdgeView<'_>) -> bool {
        self.owners
            .get(&(edge.src_id, edge.dst_name, edge.kind))
            .is_some_and(|owners| {
                owners.iter().any(|owner| match owner.qualifier {
                    Some(_)
                        if owner.on_receiver
                            && edge.confidence == EdgeConfidence::Extracted
                            && owner.src_file == edge.dst_file =>
                    {
                        false
                    }
                    Some(qualifier) => {
                        target_matches_qualifier(
                            owner.src_file,
                            edge.dst_file,
                            edge.dst_qualified_name,
                            edge.dst_name,
                            qualifier,
                        ) || name_fallback_owns_edge(
                            owner.src_file,
                            owner.line,
                            edge.line,
                            edge.confidence == EdgeConfidence::Inferred,
                        )
                    }
                    None => {
                        *edge.kind != EdgeKind::Calls
                            || edge.confidence != EdgeConfidence::Extracted
                            || owner.src_file.is_empty()
                            || owner.src_file != edge.dst_file
                    }
                })
            })
    }
}
