use std::{
    collections::{HashMap, HashSet},
    path::Path,
};

use gitcortex_core::{
    error::Result,
    graph::{Edge, Node, NodeId},
};

mod complexity;
mod deftext;
pub mod go;
pub mod java;
pub mod markdown;
mod nesting;
pub mod python;
pub mod rust;
mod rust_self_calls;
pub mod typescript;

#[cfg(test)]
mod method_identity_tests;
#[cfg(test)]
mod self_calls_tests;

pub(crate) use complexity::cyclomatic_complexity;

pub(crate) use deftext::capture as capture_definition;
pub use deftext::MAX_BODY_BYTES;

/// Result of parsing a single source file.
pub struct ParseResult {
    pub nodes: Vec<Node>,
    pub edges: Vec<Edge>,
    /// Unresolved call sites — resolved cross-file by the indexer. Go calls
    /// through an import are `<import path>.<Name>`.
    pub deferred_calls: Vec<(NodeId, String, u32)>,
    /// Unresolved parameter/return-type references: (fn_id, type_name).
    pub deferred_uses: Vec<(NodeId, String)>,
    /// Unresolved trait implementations: (struct_id, trait_name).
    pub deferred_implements: Vec<(NodeId, String)>,
    /// Unresolved class extends / structural inheritance: (subtype_id, supertype_name).
    pub deferred_inherits: Vec<(NodeId, String)>,
    /// Unresolved exception throws: (method_id, exception_type_name).
    pub deferred_throws: Vec<(NodeId, String)>,
    /// Unresolved decorator/annotation references: (target_id, annotation_name).
    pub deferred_annotated: Vec<(NodeId, String)>,
    /// Unresolved use-declaration imports: (src_node_id, imported_leaf_name).
    pub deferred_imports: Vec<(NodeId, String)>,
    /// Unresolved Markdown doc→code symbol references: (section_or_file_id, symbol_name).
    /// Intentionally cross-language — see `EdgeKind::References`.
    pub deferred_doc_refs: Vec<(NodeId, String)>,
}

/// Contract every language parser must satisfy.
///
/// Implementations are stateless — a parser value is cheap to create and safe
/// to reuse across files. Parsing is purely functional: source text in, graph
/// nodes + edges out. Cross-file edges are resolved by the indexer after all
/// files in the diff have been parsed.
pub trait LanguageParser: Send + Sync {
    /// File extensions this parser handles (lower-case, without the dot).
    fn extensions(&self) -> &[&str];

    /// Parse `source` (content of `path`) and return all nodes, edges, and
    /// unresolved call references found in that file.
    fn parse(&self, path: &Path, source: &str) -> Result<ParseResult>;
}

/// Return the appropriate parser for `path`, keyed on file extension.
/// Returns `None` when the extension is unsupported.
pub fn parser_for_path(path: &Path) -> Option<Box<dyn LanguageParser>> {
    let ext = path.extension()?.to_str()?;
    match ext {
        "rs" => Some(Box::new(rust::RustParser::new())),
        "py" => Some(Box::new(python::PythonParser::new())),
        "ts" => Some(Box::new(typescript::TypeScriptParser::new_ts())),
        "tsx" => Some(Box::new(typescript::TypeScriptParser::new_tsx())),
        "js" | "mjs" | "cjs" => Some(Box::new(typescript::JavaScriptParser::new())),
        "jsx" => Some(Box::new(typescript::JavaScriptParser::new())),
        "go" => Some(Box::new(go::GoParser::new())),
        "java" => Some(Box::new(java::JavaParser::new())),
        "md" | "markdown" => Some(Box::new(markdown::MarkdownParser::new())),
        _ => None,
    }
}

/// Owner-scoped method identity. Every method definition gets a fresh ID, so
/// same-name methods on different types (or overloads) never share one;
/// `stabilize_parse_result` would otherwise route all their edges to the last
/// definition. Receiver calls (`self.m()`, `this.m()`) bind to the caller's
/// own type once the whole file has been visited, so forward references work.
#[derive(Default)]
pub(crate) struct OwnedMethods {
    /// `(owner, name)` → every definition with its fixed arity (`None` when
    /// unknown or variadic).
    defs: HashMap<(String, String), Vec<MethodDef>>,
    receiver_calls: Vec<ReceiverCall>,
    /// Owners that inherit nothing but `Object`'s methods.
    without_supertype: HashSet<String>,
}

type MethodDef = (NodeId, Option<usize>);

struct ReceiverCall {
    caller: NodeId,
    owner: String,
    name: String,
    arity: Option<usize>,
    line: u32,
}

/// Matters only to calls with an argument count, which only Java records.
fn is_java_object_method(name: &str) -> bool {
    matches!(
        name,
        "clone"
            | "equals"
            | "finalize"
            | "getClass"
            | "hashCode"
            | "notify"
            | "notifyAll"
            | "toString"
            | "wait"
    )
}

impl OwnedMethods {
    pub(crate) fn define(&mut self, owner: Option<&str>, name: &str) -> NodeId {
        self.define_with_arity(owner, name, None)
    }

    pub(crate) fn define_with_arity(
        &mut self,
        owner: Option<&str>,
        name: &str,
        arity: Option<usize>,
    ) -> NodeId {
        let id = NodeId::new();
        if let Some(owner) = owner.filter(|owner| !owner.is_empty()) {
            self.defs
                .entry((owner.to_owned(), name.to_owned()))
                .or_default()
                .push((id.clone(), arity));
        }
        id
    }

    pub(crate) fn has_no_supertype(&mut self, owner: &str) {
        self.without_supertype.insert(owner.to_owned());
    }

    pub(crate) fn receiver_call(&mut self, caller: NodeId, owner: &str, name: String, line: u32) {
        self.receiver_call_with_arity(caller, owner, name, None, line);
    }

    pub(crate) fn receiver_call_with_arity(
        &mut self,
        caller: NodeId,
        owner: &str,
        name: String,
        arity: Option<usize>,
        line: u32,
    ) {
        self.receiver_calls.push(ReceiverCall {
            caller,
            owner: owner.to_owned(),
            name,
            arity,
            line,
        });
    }

    /// Bind receiver calls to the owner's method. A sole definition binds
    /// when the argument count is unknown, or when it is variadic and the owner
    /// inherits nothing; otherwise the count must pick exactly one of only
    /// fixed-arity definitions; everything else (ambiguous, inherited, dynamic) stays
    /// deferred rather than becoming an Extracted edge to a guessed target.
    pub(crate) fn resolve_into(
        self,
        edges: &mut Vec<Edge>,
        deferred_calls: &mut Vec<(NodeId, String, u32)>,
    ) {
        for call in self.receiver_calls {
            let inherits =
                !self.without_supertype.contains(&call.owner) || is_java_object_method(&call.name);
            let defs = self
                .defs
                .get(&(call.owner, call.name.clone()))
                .map(Vec::as_slice)
                .unwrap_or_default();
            match Self::pick(defs, call.arity, inherits) {
                Some(callee) => edges.push(Edge::call(call.caller, callee.clone(), call.line)),
                None => deferred_calls.push((call.caller, call.name, call.line)),
            }
        }
    }

    fn pick(defs: &[MethodDef], arity: Option<usize>, inherits: bool) -> Option<&NodeId> {
        // An inherited overload can fit better than a sole definition.
        if let [(only, fixed)] = defs {
            if arity.is_none() || (fixed.is_none() && !inherits) {
                return Some(only);
            }
        }
        let arity = arity?;
        if defs.iter().any(|(_, fixed)| fixed.is_none()) {
            return None;
        }
        let mut matching = defs.iter().filter(|(_, fixed)| *fixed == Some(arity));
        match (matching.next(), matching.next()) {
            (Some((id, _)), None) => Some(id),
            _ => None,
        }
    }
}
