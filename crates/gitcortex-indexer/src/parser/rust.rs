use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
};

use gitcortex_core::{
    error::{GitCortexError, Result},
    graph::{Edge, Node, NodeId, NodeMetadata, Span},
    resolution::rust_file_module_segments,
    schema::{EdgeConfidence, EdgeKind, NodeKind, Visibility},
};
use tree_sitter::{Node as TsNode, Parser};

use super::{
    capture_definition,
    nesting::with_stack,
    rust_self_calls::{ImplScope, SelfCaller, SelfCalls},
    LanguageParser, ParseResult,
};

mod receivers;

pub(crate) use receivers::{crate_exports, MAX_PATH_BYTES};
use receivers::{owned, Receivers};

// ── Public parser ─────────────────────────────────────────────────────────────

pub struct RustParser {
    language: tree_sitter::Language,
}

impl RustParser {
    pub fn new() -> Self {
        Self {
            language: tree_sitter_rust::LANGUAGE.into(),
        }
    }
}

impl Default for RustParser {
    fn default() -> Self {
        Self::new()
    }
}

impl LanguageParser for RustParser {
    fn extensions(&self) -> &[&str] {
        &["rs"]
    }

    fn parse(&self, path: &Path, source: &str) -> Result<ParseResult> {
        let mut parser = Parser::new();
        parser
            .set_language(&self.language)
            .map_err(|e| GitCortexError::Parse {
                file: path.to_owned(),
                message: e.to_string(),
            })?;

        let tree = parser
            .parse(source, None)
            .ok_or_else(|| GitCortexError::Parse {
                file: path.to_owned(),
                message: "tree-sitter returned no parse tree".into(),
            })?;

        with_stack(path, tree.root_node(), || {
            let mut visitor = FileVisitor::new(path, source);
            let root_scope = visitor.file_scope.clone();
            // Pass 1 — pre-allocate NodeIds for all named items so forward
            // references (impl blocks, call sites) can resolve correctly.
            visitor.collect_names(tree.root_node(), &root_scope);
            // Pass 2 — collect use declarations before walking function bodies so
            // imported calls carry their module qualifiers.
            visitor.collect_imports(tree.root_node());
            visitor.current_imports =
                visitor.collect_scope_imports(tree.root_node(), &root_scope, None);
            visitor.mod_scope = root_scope.clone();
            // Pass 3 — full walk: create nodes and edges.
            visitor.visit_items(tree.root_node(), &root_scope, None);
            std::mem::take(&mut visitor.self_calls)
                .resolve_into(&mut visitor.edges, &mut visitor.deferred_calls);
            std::mem::take(&mut visitor.receivers)
                .resolve_into(&visitor.deferred_imports, &mut visitor.deferred_calls);

            ParseResult {
                nodes: visitor.nodes,
                edges: visitor.edges,
                deferred_calls: visitor.deferred_calls,
                deferred_uses: visitor.deferred_uses,
                deferred_implements: visitor.deferred_implements,
                deferred_imports: visitor.deferred_imports,
                deferred_inherits: Vec::new(),
                deferred_throws: Vec::new(),
                deferred_annotated: visitor.deferred_annotated,
                deferred_doc_refs: Vec::new(),
            }
        })
    }
}

// ── Internal visitor ──────────────────────────────────────────────────────────

#[derive(Clone, Default)]
struct RustScopeImports {
    /// Local binding name → canonical path segments (e.g. `validate` →
    /// `["crate", "auth", "validate"]`, `a` → `["crate", "auth"]`).
    bindings: HashMap<String, Vec<String>>,
    /// Modules and types declared directly in this module. They shadow external
    /// crate names, so paths through them start at this module.
    local_items: HashSet<String>,
    /// Names bound to different paths, e.g. under opposite `cfg`s.
    conflicts: HashSet<String>,
}

impl RustScopeImports {
    fn bind(&mut self, name: String, path: Vec<String>) {
        if self
            .bindings
            .insert(name.clone(), path.clone())
            .is_some_and(|known| known != path)
        {
            self.conflicts.insert(name);
        }
    }
}

struct FreeFunction {
    id: NodeId,
    // A unique, un-attributed declaration can be reached through an inline
    // child's glob. The AST identity keeps this lookup in the immediate parent.
    glob_parent: Option<usize>,
}

struct ParentGlob {
    parent: usize,
    local_values: HashSet<String>,
}

struct FileVisitor<'src> {
    source: &'src [u8],
    file: PathBuf,
    /// File-derived module path segments (`src/auth.rs` → `["auth"]`,
    /// `src/lib.rs` → `[]`).
    file_scope: Vec<String>,
    /// Enclosing module segments while walking items (includes inline `mod`).
    mod_scope: Vec<String>,
    /// File-level module node id — the `src` for this file's `Imports` edges,
    /// mirroring the Python/Go/Java/TypeScript parsers.
    module_id: NodeId,
    nodes: Vec<Node>,
    edges: Vec<Edge>,
    type_index: HashMap<String, NodeId>,
    /// Qualified free-function name → declaration and graph identity.
    fn_index: HashMap<String, FreeFunction>,
    /// Active `use` bindings and child `mod` declarations for the current scope.
    current_imports: RustScopeImports,
    /// Direct parent functions stay separate from inherited import bindings.
    parent_glob: Option<ParentGlob>,
    parent_glob_safe_in_module: bool,
    parent_glob_safe_in_body: bool,
    /// Local value bindings inside the current function (shadow bare calls).
    local_names: HashSet<String>,
    self_calls: SelfCalls,
    receivers: Receivers<'src>,
    /// Impl block whose methods are being visited.
    impl_scope: Option<ImplScope>,
    /// Method that `self` belongs to in the body being walked.
    self_caller: Option<SelfCaller>,
    deferred_calls: Vec<(NodeId, String, u32)>,
    deferred_uses: Vec<(NodeId, String)>,
    deferred_implements: Vec<(NodeId, String)>,
    deferred_imports: Vec<(NodeId, String)>,
    deferred_annotated: Vec<(NodeId, String)>,
}

impl<'src> FileVisitor<'src> {
    fn new(file: &Path, source: &'src str) -> Self {
        // File-level module node — derive the name from the file stem
        // (e.g. "auth" from "auth.rs"). Imports attach to this node.
        // `file_scope` is resolution input only: node identity stays
        // file-independent so stored `NodeId`s are unchanged.
        let file_scope = rust_file_module_segments(file);
        let module_id = NodeId::new();
        let module_name = file
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("crate")
            .to_owned();
        let module_node = Node {
            id: module_id.clone(),
            qualified_name: module_name.clone(),
            kind: NodeKind::Module,
            name: module_name,
            file: file.to_owned(),
            span: Span {
                start_line: 1,
                end_line: 1,
            },
            metadata: NodeMetadata {
                loc: source.lines().count() as u32,
                visibility: Visibility::Pub,
                ..Default::default()
            },
        };
        Self {
            source: source.as_bytes(),
            file: file.to_owned(),
            file_scope,
            mod_scope: Vec::new(),
            module_id,
            nodes: vec![module_node],
            edges: Vec::new(),
            type_index: HashMap::new(),
            fn_index: HashMap::new(),
            current_imports: RustScopeImports::default(),
            parent_glob: None,
            parent_glob_safe_in_module: true,
            parent_glob_safe_in_body: false,
            local_names: HashSet::new(),
            self_calls: SelfCalls::default(),
            receivers: Receivers::new(source),
            impl_scope: None,
            self_caller: None,
            deferred_calls: Vec::new(),
            deferred_uses: Vec::new(),
            deferred_implements: Vec::new(),
            deferred_imports: Vec::new(),
            deferred_annotated: Vec::new(),
        }
    }

    // ── Helpers ───────────────────────────────────────────────────────────────

    fn text<'t>(&self, node: TsNode<'t>) -> &'src str {
        node.utf8_text(self.source).unwrap_or("")
    }

    fn field_text(&self, node: TsNode<'_>, field: &str) -> Option<String> {
        node.child_by_field_name(field)
            .and_then(|n| n.utf8_text(self.source).ok())
            .map(str::to_owned)
    }

    fn span(node: TsNode<'_>) -> Span {
        Span {
            start_line: node.start_position().row as u32 + 1,
            end_line: node.end_position().row as u32 + 1,
        }
    }

    fn visibility(&self, node: TsNode<'_>) -> Visibility {
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            if child.kind() == "visibility_modifier" {
                let t = self.text(child);
                return if t.contains("crate") {
                    Visibility::PubCrate
                } else {
                    Visibility::Pub
                };
            }
        }
        Visibility::Private
    }

    fn is_async(&self, node: TsNode<'_>) -> bool {
        let mut cursor = node.walk();
        let result = node.children(&mut cursor).any(|c| c.kind() == "async");
        result
    }

    fn is_unsafe(&self, node: TsNode<'_>) -> bool {
        let mut cursor = node.walk();
        let result = node.children(&mut cursor).any(|c| c.kind() == "unsafe");
        result
    }

    fn is_const(&self, node: TsNode<'_>) -> bool {
        let mut cursor = node.walk();
        let result = node.children(&mut cursor).any(|c| c.kind() == "const");
        result
    }

    /// Extract generic parameter bounds from a `type_parameters` child node.
    /// Returns strings like `"T: Send + Sync"` for each constrained parameter.
    fn collect_generic_bounds(&self, node: TsNode<'_>) -> Vec<String> {
        let Some(type_params) = node.child_by_field_name("type_parameters") else {
            return Vec::new();
        };
        let mut bounds = Vec::new();
        let mut cursor = type_params.walk();
        for child in type_params.named_children(&mut cursor) {
            if child.kind() == "constrained_type_parameter" {
                let bound_text = self.text(child).to_owned();
                if !bound_text.is_empty() {
                    bounds.push(bound_text);
                }
            }
        }
        bounds
    }

    /// Collect attribute names from outer `attribute_item` nodes that precede
    /// `node` as siblings. Returns simple attribute names like `"derive"`,
    /// `"tokio::main"`, `"test"`.
    fn collect_attributes(&self, node: TsNode<'_>) -> Vec<String> {
        // Attributes are not children of the item node in tree-sitter-rust;
        // they are preceding named siblings at the same level.
        let mut attrs: Vec<String> =
            std::iter::successors(node.prev_named_sibling(), TsNode::prev_named_sibling)
                .take_while(|sibling| sibling.kind() == "attribute_item")
                .filter_map(|sibling| self.extract_attribute_name(sibling))
                .collect();
        attrs.reverse();
        attrs
    }

    /// Extract the printable name from an `attribute_item` node.
    /// `#[derive(Debug)]` → `"derive"`, `#[tokio::main]` → `"tokio::main"`,
    /// `#[test]` → `"test"`.
    fn extract_attribute_name(&self, attr_item: TsNode<'_>) -> Option<String> {
        // attribute_item → "#[" … "]"
        // The inner node is typically an `attribute` which contains an
        // identifier or scoped_identifier for the path.
        let mut cursor = attr_item.walk();
        for child in attr_item.named_children(&mut cursor) {
            if child.kind() == "attribute" {
                // First named child of attribute is the path.
                let mut inner = child.walk();
                let path_node = child.named_children(&mut inner).next();
                if let Some(p) = path_node {
                    return Some(self.text(p).to_owned());
                }
            }
        }
        None
    }

    fn qualified(scope: &[String], name: &str) -> String {
        if scope.is_empty() {
            format!("crate::{name}")
        } else {
            format!("crate::{}::{name}", scope.join("::"))
        }
    }

    fn make_node(
        &self,
        id: NodeId,
        kind: NodeKind,
        name: String,
        scope: &[String],
        ts_node: TsNode<'_>,
    ) -> Node {
        Node {
            id,
            qualified_name: Self::qualified(
                scope
                    .strip_prefix(self.file_scope.as_slice())
                    .unwrap_or(scope),
                &name,
            ),
            kind,
            name,
            file: self.file.clone(),
            span: Self::span(ts_node),
            metadata: NodeMetadata {
                loc: (ts_node.end_position().row - ts_node.start_position().row + 1) as u32,
                visibility: self.visibility(ts_node),
                is_async: self.is_async(ts_node),
                is_unsafe: self.is_unsafe(ts_node),
                is_const: self.is_const(ts_node),
                generic_bounds: self.collect_generic_bounds(ts_node),
                definition: capture_definition(self.source, ts_node),
                ..Default::default()
            },
        }
    }

    fn type_name(&self, node: TsNode<'_>) -> Option<String> {
        match node.kind() {
            "type_identifier" => Some(self.text(node).to_owned()),
            "generic_type" => node
                .child_by_field_name("type")
                .map(|n| self.text(n).to_owned()),
            "scoped_type_identifier" => node
                .child_by_field_name("name")
                .map(|n| self.text(n).to_owned()),
            "reference_type" => node
                .child_by_field_name("type")
                .and_then(|n| self.type_name(n)),
            "mutable_specifier" => None,
            _ => Some(self.text(node).to_owned()),
        }
    }

    // ── Pass 1: pre-allocate NodeIds for all named items ─────────────────────

    fn collect_names(&mut self, node: TsNode<'_>, scope: &[String]) {
        let mut cursor = node.walk();
        let children: Vec<TsNode<'_>> = node.named_children(&mut cursor).collect();
        for child in children {
            match child.kind() {
                "struct_item" | "enum_item" | "trait_item" => {
                    if let Some(name) = self.field_text(child, "name") {
                        self.type_index.entry(name).or_default();
                    }
                }
                "function_item" => {
                    if let Some(name) = self.field_text(child, "name") {
                        let glob_parent = (!Self::has_outer_attribute(child)).then_some(node.id());
                        self.fn_index
                            .entry(Self::qualified(scope, &name))
                            .and_modify(|function| function.glob_parent = None)
                            .or_insert_with(|| FreeFunction {
                                id: NodeId::new(),
                                glob_parent,
                            });
                    }
                }
                "impl_item" => {
                    // Methods are not pre-allocated — they can share names across
                    // multiple impl blocks (e.g. fmt in Display and Debug).
                    // Methods are never targets of bare call_expression resolution.
                }
                "mod_item" => {
                    if let (Some(mod_name), Some(body)) = (
                        self.field_text(child, "name"),
                        child.child_by_field_name("body"),
                    ) {
                        let mut child_scope = scope.to_vec();
                        child_scope.push(mod_name);
                        self.collect_names(body, &child_scope);
                    }
                }
                _ => {}
            }
        }
    }

    // ── Pass 2: full AST walk ─────────────────────────────────────────────────

    fn visit_items(&mut self, parent: TsNode<'_>, scope: &[String], container_id: Option<NodeId>) {
        let mut cursor = parent.walk();
        let children: Vec<TsNode<'_>> = parent.named_children(&mut cursor).collect();
        self.self_calls.note_cfg(&children, self.source);
        for child in children {
            self.visit_item(child, scope, container_id.clone());
        }
    }

    fn visit_item(&mut self, node: TsNode<'_>, scope: &[String], container_id: Option<NodeId>) {
        match node.kind() {
            "function_item" => self.visit_function(node, scope, container_id, NodeKind::Function),
            "struct_item" => self.visit_type_item(node, scope, container_id, NodeKind::Struct),
            "enum_item" => self.visit_type_item(node, scope, container_id, NodeKind::Enum),
            "trait_item" => self.visit_trait(node, scope, container_id),
            "impl_item" => self.visit_impl(node, scope),
            "mod_item" => self.visit_mod(node, scope, container_id),
            "const_item" | "static_item" => self.visit_const(node, scope, container_id),
            "type_item" => self.visit_type_alias(node, scope, container_id),
            "macro_definition" => self.visit_macro_def(node, scope, container_id),
            _ => {}
        }
    }

    fn visit_function(
        &mut self,
        node: TsNode<'_>,
        scope: &[String],
        container_id: Option<NodeId>,
        kind: NodeKind,
    ) {
        let Some(name) = self.field_text(node, "name") else {
            return;
        };
        // Methods always get a fresh ID — same method name can appear in multiple
        // impl blocks (e.g. `fmt` in Display and Debug) and bare-name call resolution
        // doesn't apply to methods. Free functions use the fn_index for deferred calls.
        let id = if kind == NodeKind::Method {
            NodeId::new()
        } else {
            self.fn_index
                .get(&Self::qualified(scope, &name))
                .map(|function| function.id.clone())
                .unwrap_or_default()
        };
        let self_caller = self
            .self_calls
            .define(self.impl_scope, node, &name, &id, self.source);
        let mut graph_node = self.make_node(id.clone(), kind, name, scope, node);

        if let Some(body) = node.child_by_field_name("body") {
            graph_node.metadata.lld.complexity = Some(super::cyclomatic_complexity(
                body,
                &super::complexity::rust_decision,
            ));
        }

        if let Some(cid) = container_id {
            self.edges.push(Edge {
                src: cid,
                dst: id.clone(),
                kind: EdgeKind::Contains,
                line: None,
                confidence: EdgeConfidence::Extracted,
            });
        }

        // Uses edges: parameter types and return type referencing same-file types.
        self.collect_uses_edges(node, &id);

        // Attribute annotations → deferred_annotated.
        for attr_name in self.collect_attributes(node) {
            self.deferred_annotated.push((id.clone(), attr_name));
        }

        self.nodes.push(graph_node);

        // Walk the function body for call sites.
        if let Some(body) = node.child_by_field_name("body") {
            let (locals, glob_safe) = self.function_scope(node);
            let saved_locals = std::mem::replace(&mut self.local_names, locals);
            let saved_glob_safe = std::mem::replace(&mut self.parent_glob_safe_in_body, glob_safe);
            self.enter_variables(node);
            let saved_imports = self.current_imports.clone();
            self.collect_body_imports(body);
            let saved_caller = std::mem::replace(&mut self.self_caller, self_caller);
            self.collect_calls(body, &id, scope);
            self.self_caller = saved_caller;
            self.current_imports = saved_imports;
            self.local_names = saved_locals;
            self.parent_glob_safe_in_body = saved_glob_safe;
        }
    }

    /// Create `Uses` edges for each parameter/return type. Intra-file types
    /// resolve immediately; cross-file types go into `deferred_uses`.
    fn collect_uses_edges(&mut self, fn_node: TsNode<'_>, fn_id: &NodeId) {
        let mut type_names: Vec<String> = Vec::new();

        if let Some(params) = fn_node.child_by_field_name("parameters") {
            let mut cursor = params.walk();
            for param in params.named_children(&mut cursor) {
                if param.kind() == "parameter" {
                    if let Some(type_node) = param.child_by_field_name("type") {
                        if let Some(tname) = self.type_name(type_node) {
                            type_names.push(tname);
                        }
                    }
                }
            }
        }

        if let Some(ret_type) = fn_node.child_by_field_name("return_type") {
            if let Some(tname) = self.type_name(ret_type) {
                type_names.push(tname);
            }
        }

        for tname in type_names {
            if let Some(tid) = self.type_index.get(&tname).cloned() {
                self.edges.push(Edge {
                    src: fn_id.clone(),
                    dst: tid,
                    kind: EdgeKind::Uses,
                    line: None,
                    confidence: EdgeConfidence::Extracted,
                });
            } else if !tname.is_empty()
                && !is_primitive(&tname)
                && !self
                    .deferred_uses
                    .iter()
                    .any(|(id, n)| id == fn_id && n == &tname)
            {
                self.deferred_uses.push((fn_id.clone(), tname));
            }
        }
    }

    /// Recursively walk an expression node collecting call sites.
    ///
    /// Called both on container nodes (blocks, statements) and directly on
    /// call/method-call nodes when recursing into chained receivers. We match
    /// on `node.kind()` first so the node itself is never silently skipped.
    fn collect_calls(&mut self, node: TsNode<'_>, caller_id: &NodeId, item_scope: &[String]) {
        match node.kind() {
            "call_expression" => {
                if let Some((callee, is_field_call)) = self.callee_name(node, item_scope) {
                    let line = Self::span(node).start_line;
                    match self.self_caller.filter(|_| Self::is_on_self(node)) {
                        Some(caller) => {
                            self.self_calls
                                .call(caller_id.clone(), caller, callee, line)
                        }
                        None if is_field_call && self.receiver_call(node, caller_id, line) => {}
                        None => self.record_call(caller_id.clone(), callee, line, is_field_call),
                    }
                }
                if let Some(args) = node.child_by_field_name("arguments") {
                    self.collect_calls(args, caller_id, item_scope);
                }
                // For chained calls like `store.apply_diff(...).context("x")`,
                // tree-sitter represents .context as a call_expression whose
                // `function` is a field_expression whose `value` is the inner
                // call_expression for .apply_diff. Recurse into that value.
                if let Some(func) = node.child_by_field_name("function") {
                    if let Some(value) = func.child_by_field_name("value") {
                        self.collect_calls(value, caller_id, item_scope);
                    }
                }
            }
            "method_call_expression" => {
                // tree-sitter-rust uses call_expression for dot-call syntax,
                // but method_call_expression may appear for other constructs.
                if let Some(name_node) = node.child_by_field_name("name") {
                    let method = self.text(name_node).to_owned();
                    self.record_call(caller_id.clone(), method, Self::span(node).start_line, true);
                }
                if let Some(args) = node.child_by_field_name("arguments") {
                    self.collect_calls(args, caller_id, item_scope);
                }
                if let Some(recv) = node.child_by_field_name("receiver") {
                    self.collect_calls(recv, caller_id, item_scope);
                }
            }
            _ => {
                // An item inside the body has its own `self`.
                let own_self = matches!(node.kind(), "function_item" | "impl_item" | "trait_item");
                if node.kind() == "trait_item" || node.child_by_field_name("trait").is_some() {
                    if let Some(body) = node.child_by_field_name("body") {
                        self.self_calls.trait_body(body, self.source);
                    }
                }
                let saved_caller = own_self.then(|| self.self_caller.take());
                let is_item = node.kind().ends_with("_item");
                let saved_variables = is_item.then(|| self.receivers.take_variables());
                let mut cursor = node.walk();
                let children: Vec<TsNode<'_>> = node.named_children(&mut cursor).collect();
                for child in children {
                    self.collect_calls(child, caller_id, item_scope);
                }
                if let Some(saved) = saved_caller {
                    self.self_caller = saved;
                }
                if let Some(saved) = saved_variables {
                    self.receivers.restore_variables(saved);
                }
            }
        }
    }

    /// Whether a call is `self.m()`, with or without type arguments.
    fn is_on_self(call_expr: TsNode<'_>) -> bool {
        let function =
            call_expr
                .child_by_field_name("function")
                .and_then(|func| match func.kind() {
                    "generic_function" => func.child_by_field_name("function"),
                    _ => Some(func),
                });
        function
            .filter(|func| func.kind() == "field_expression")
            .and_then(|func| func.child_by_field_name("value"))
            .is_some_and(|value| value.kind() == "self")
    }

    /// Extract `(callee_name, is_field_call)` from a `call_expression` function field.
    /// Imported or path-qualified calls keep their canonical module qualifier
    /// (e.g. `crate::auth::validate` or `auth::validate`) so resolution stays
    /// within that module.
    fn callee_name(&self, call_expr: TsNode<'_>, item_scope: &[String]) -> Option<(String, bool)> {
        let mut func = call_expr.child_by_field_name("function")?;
        if func.kind() == "generic_function" {
            func = func.child_by_field_name("function")?;
        }
        match func.kind() {
            "identifier" => {
                let name = self.text(func);
                if !self.local_names.contains(name)
                    && !self
                        .fn_index
                        .contains_key(&Self::qualified(&self.mod_scope, name))
                {
                    if let Some(path) = self.current_imports.bindings.get(name) {
                        return Some((path.join("::"), false));
                    }
                    if let Some(path) = self.direct_parent_function(name) {
                        return Some((path, false));
                    }
                }
                Some((name.to_owned(), false))
            }
            "scoped_identifier" => {
                if let Some(segs) = self.extract_scoped_path(func) {
                    if segs.len() >= 2 {
                        let resolved = match segs[0].as_str() {
                            "crate" => Some(segs),
                            "self" => {
                                let mut out = vec!["crate".to_owned()];
                                out.extend(self.mod_scope.iter().cloned());
                                out.extend(segs.into_iter().skip(1));
                                Some(out)
                            }
                            "super" => {
                                let ups = segs.iter().take_while(|s| s.as_str() == "super").count();
                                if ups <= self.mod_scope.len() {
                                    let mut out = vec!["crate".to_owned()];
                                    out.extend(
                                        self.mod_scope[..self.mod_scope.len() - ups]
                                            .iter()
                                            .cloned(),
                                    );
                                    out.extend(segs.into_iter().skip(ups));
                                    Some(out)
                                } else {
                                    None
                                }
                            }
                            "Self" => {
                                if item_scope.len() > self.mod_scope.len() {
                                    let mut out = vec!["crate".to_owned()];
                                    out.extend(item_scope.iter().cloned());
                                    out.extend(segs.into_iter().skip(1));
                                    Some(out)
                                } else {
                                    None
                                }
                            }
                            first => {
                                if let Some(bound) = self.current_imports.bindings.get(first) {
                                    let mut out = bound.clone();
                                    out.extend(segs.into_iter().skip(1));
                                    Some(out)
                                } else if self.current_imports.local_items.contains(first) {
                                    let mut out = vec!["crate".to_owned()];
                                    out.extend(self.mod_scope.iter().cloned());
                                    out.extend(segs);
                                    Some(out)
                                } else {
                                    Some(segs)
                                }
                            }
                        };
                        if let Some(path) = resolved {
                            return Some((path.join("::"), false));
                        }
                    }
                }
                func.child_by_field_name("name")
                    .and_then(|n| n.utf8_text(self.source).ok())
                    .map(|s| (s.to_owned(), false))
            }
            "field_expression" => func
                .child_by_field_name("field")
                .and_then(|n| n.utf8_text(self.source).ok())
                .map(|s| (s.to_owned(), true)),
            _ => None,
        }
    }

    fn direct_parent_function(&self, name: &str) -> Option<String> {
        let glob = self.parent_glob.as_ref()?;
        if !self.parent_glob_safe_in_body
            || !name.is_ascii()
            || name.starts_with("r#")
            || glob.local_values.contains(name)
            || self.current_imports.local_items.contains(name)
        {
            return None;
        }
        // Rust binds `name` and `r#name` in the same namespace. The legacy
        // maps keep source spelling, so check the other spelling before adding
        // an extracted edge through the glob.
        let raw_name = format!("r#{name}");
        if self.local_names.contains(&raw_name)
            || self.current_imports.bindings.contains_key(&raw_name)
            || self.current_imports.local_items.contains(&raw_name)
            || self
                .fn_index
                .contains_key(&Self::qualified(&self.mod_scope, &raw_name))
        {
            return None;
        }
        let (_, parent_scope) = self.mod_scope.split_last()?;
        let path = Self::qualified(parent_scope, name);
        self.fn_index
            .get(&path)
            .filter(|function| function.glob_parent == Some(glob.parent))?;
        Some(path)
    }

    /// Resolve a call: create an intra-file edge or push to deferred list.
    /// `line` is the 1-indexed source line of the call expression.
    fn record_call(
        &mut self,
        caller_id: NodeId,
        callee_name: String,
        line: u32,
        is_field_call: bool,
    ) {
        if callee_name.is_empty() {
            return;
        }
        if callee_name.contains("::") {
            if let Some(function) = self.fn_index.get(&callee_name) {
                self.edges
                    .push(Edge::call(caller_id, function.id.clone(), line));
            } else {
                self.deferred_calls.push((caller_id, callee_name, line));
            }
        } else if !is_field_call {
            let local_qname = Self::qualified(&self.mod_scope, &callee_name);
            if let Some(function) = self.fn_index.get(&local_qname) {
                self.edges
                    .push(Edge::call(caller_id, function.id.clone(), line));
            } else {
                self.deferred_calls.push((caller_id, callee_name, line));
            }
        } else {
            self.deferred_calls.push((caller_id, callee_name, line));
        }
    }

    fn visit_type_item(
        &mut self,
        node: TsNode<'_>,
        scope: &[String],
        container_id: Option<NodeId>,
        kind: NodeKind,
    ) {
        let Some(name) = self.field_text(node, "name") else {
            return;
        };
        let id = self
            .type_index
            .get(&name)
            .cloned()
            .unwrap_or_else(NodeId::new);
        if matches!(kind, NodeKind::Struct | NodeKind::Enum) {
            self.declare_struct(node, &name);
        }
        let graph_node = self.make_node(id.clone(), kind, name, scope, node);
        if let Some(cid) = container_id {
            self.edges.push(Edge {
                src: cid,
                dst: id.clone(),
                kind: EdgeKind::Contains,
                line: None,
                confidence: EdgeConfidence::Extracted,
            });
        }
        for attr_name in self.collect_attributes(node) {
            self.deferred_annotated.push((id.clone(), attr_name));
        }
        self.nodes.push(graph_node);
    }

    fn visit_trait(&mut self, node: TsNode<'_>, scope: &[String], container_id: Option<NodeId>) {
        let Some(name) = self.field_text(node, "name") else {
            return;
        };
        let id = self
            .type_index
            .get(&name)
            .cloned()
            .unwrap_or_else(NodeId::new);
        let graph_node = self.make_node(id.clone(), NodeKind::Trait, name.clone(), scope, node);
        if let Some(cid) = container_id {
            self.edges.push(Edge {
                src: cid,
                dst: id.clone(),
                kind: EdgeKind::Contains,
                line: None,
                confidence: EdgeConfidence::Extracted,
            });
        }
        for attr_name in self.collect_attributes(node) {
            self.deferred_annotated.push((id.clone(), attr_name));
        }
        self.nodes.push(graph_node);

        if let Some(body) = node.child_by_field_name("body") {
            self.self_calls.trait_body(body, self.source);
            self.declare_trait(body, &name);
            let mut new_scope = scope.to_vec();
            new_scope.push(name);
            let outer = self.enter_types(node);
            self.visit_items(body, &new_scope, Some(id));
            self.leave_types(outer);
        }
    }

    fn visit_impl(&mut self, node: TsNode<'_>, scope: &[String]) {
        let type_node = node.child_by_field_name("type");
        let type_name = type_node.and_then(|n| self.type_name(n));
        let Some(type_name) = type_name else { return };
        let type_id = self.type_index.get(&type_name).cloned();

        if let Some(trait_node) = node.child_by_field_name("trait") {
            if let Some(trait_name) = self.type_name(trait_node) {
                let trait_id = self.type_index.get(&trait_name).cloned();
                match (type_id.clone(), trait_id) {
                    (Some(tid), Some(trid)) => {
                        self.edges.push(Edge {
                            src: tid,
                            dst: trid,
                            kind: EdgeKind::Implements,
                            line: None,
                            confidence: EdgeConfidence::Extracted,
                        });
                    }
                    (Some(tid), None)
                        if !is_primitive(&trait_name)
                            && !self
                                .deferred_implements
                                .iter()
                                .any(|(id, n)| id == &tid && n == &trait_name) =>
                    {
                        self.deferred_implements.push((tid, trait_name));
                    }
                    _ => {}
                }
            }
        }

        if let Some(body) = node.child_by_field_name("body") {
            let mut cursor = body.walk();
            let children: Vec<TsNode<'_>> = body.named_children(&mut cursor).collect();
            let mut impl_scope = scope.to_vec();
            for child in &children {
                if child.kind() == "function_item" {
                    self.declare_method(&type_name, *child);
                }
            }
            impl_scope.push(type_name);
            if node.child_by_field_name("trait").is_some() {
                self.self_calls.trait_body(body, self.source);
            }

            self.self_calls.note_cfg(&children, self.source);
            self.impl_scope = self.self_calls.impl_scope(node, scope, self.source);
            let outer = self.enter_types(node);
            for child in children {
                if child.kind() == "function_item" {
                    self.visit_function(child, &impl_scope, type_id.clone(), NodeKind::Method);
                }
            }
            self.leave_types(outer);
            self.impl_scope = None;
        }
    }

    fn visit_mod(&mut self, node: TsNode<'_>, scope: &[String], container_id: Option<NodeId>) {
        let Some(name) = self.field_text(node, "name") else {
            return;
        };
        let id = NodeId::new();
        let graph_node = self.make_node(id.clone(), NodeKind::Module, name.clone(), scope, node);
        if let Some(cid) = container_id {
            self.edges.push(Edge {
                src: cid,
                dst: id.clone(),
                kind: EdgeKind::Contains,
                line: None,
                confidence: EdgeConfidence::Extracted,
            });
        }
        self.nodes.push(graph_node);

        if let Some(body) = node.child_by_field_name("body") {
            let mut new_scope = scope.to_vec();
            new_scope.push(name);
            let saved_mod_scope = std::mem::replace(&mut self.mod_scope, new_scope.clone());
            let child_imports =
                self.collect_scope_imports(body, &new_scope, Some(&self.current_imports));
            let saved_imports = std::mem::replace(&mut self.current_imports, child_imports);
            let saved_glob_safe = self.parent_glob_safe_in_module;
            self.parent_glob_safe_in_module = saved_glob_safe
                && Self::outer_attributes(node).all(|attr| self.glob_safe_attribute(attr));
            let child_glob = self.collect_parent_glob(node, body);
            let saved_glob = std::mem::replace(&mut self.parent_glob, child_glob);
            self.visit_items(body, &new_scope, Some(id));
            self.parent_glob = saved_glob;
            self.parent_glob_safe_in_module = saved_glob_safe;
            self.current_imports = saved_imports;
            self.mod_scope = saved_mod_scope;
        }
    }

    fn collect_parent_glob(&self, module: TsNode<'_>, body: TsNode<'_>) -> Option<ParentGlob> {
        if !self.parent_glob_safe_in_module {
            return None;
        }
        let parent = module.parent()?.id();
        let mut direct_glob = false;
        let mut local_values = HashSet::new();
        let mut cursor = body.walk();
        for item in body.named_children(&mut cursor) {
            // NFC can equate a non-ASCII spelling with an ASCII one (K and K).
            // Preserve source spelling in the existing parser maps.
            if item
                .child_by_field_name("name")
                .is_some_and(|name| !self.text(name).is_ascii())
            {
                return None;
            }
            match item.kind() {
                "use_declaration" => {
                    let arg = item.child_by_field_name("argument")?;
                    if !self.text(arg).is_ascii() {
                        return None;
                    }
                    let parent_wildcard = arg.kind() == "use_wildcard"
                        && arg
                            .named_child(0)
                            .is_some_and(|path| path.kind() == "super");
                    if parent_wildcard && !Self::has_outer_attribute(item) {
                        direct_glob = true;
                    } else if Self::contains_wildcard(arg) {
                        // Without resolving competing globs we cannot prove the target.
                        return None;
                    }
                }
                "const_item" | "static_item" => {
                    let name = self.field_text(item, "name")?;
                    local_values.insert(name.strip_prefix("r#").unwrap_or(&name).to_owned());
                }
                "attribute_item" | "inner_attribute_item" if !self.glob_safe_attribute(item) => {
                    return None;
                }
                // These can introduce a value binding absent from the syntax index.
                "macro_invocation" | "expression_statement" | "foreign_mod_item" | "ERROR" => {
                    return None;
                }
                _ => {}
            }
        }
        direct_glob.then_some(ParentGlob {
            parent,
            local_values,
        })
    }

    fn contains_wildcard(node: TsNode<'_>) -> bool {
        let mut cursor = node.walk();
        let found = node.kind() == "use_wildcard"
            || node
                .named_children(&mut cursor)
                .any(Self::contains_wildcard);
        found
    }

    fn glob_safe_attribute(&self, item: TsNode<'_>) -> bool {
        // Other attributes may expand into declarations or rewrite a module.
        matches!(
            self.extract_attribute_name(item).as_deref(),
            Some("cfg" | "test" | "doc" | "allow" | "warn" | "deny" | "forbid")
        )
    }

    fn has_outer_attribute(item: TsNode<'_>) -> bool {
        Self::outer_attributes(item).next().is_some()
    }

    fn outer_attributes(item: TsNode<'_>) -> impl Iterator<Item = TsNode<'_>> {
        std::iter::successors(item.prev_named_sibling(), TsNode::prev_named_sibling)
            .take_while(|sibling| {
                matches!(
                    sibling.kind(),
                    "attribute_item" | "line_comment" | "block_comment"
                )
            })
            .filter(|sibling| sibling.kind() == "attribute_item")
    }

    fn visit_const(&mut self, node: TsNode<'_>, scope: &[String], container_id: Option<NodeId>) {
        let Some(name) = self.field_text(node, "name") else {
            return;
        };
        let id = NodeId::new();
        let graph_node = self.make_node(id.clone(), NodeKind::Constant, name, scope, node);
        if let Some(cid) = container_id {
            self.edges.push(Edge {
                src: cid,
                dst: id.clone(),
                kind: EdgeKind::Contains,
                line: None,
                confidence: EdgeConfidence::Extracted,
            });
        }
        self.nodes.push(graph_node);
    }

    fn visit_type_alias(
        &mut self,
        node: TsNode<'_>,
        scope: &[String],
        container_id: Option<NodeId>,
    ) {
        let Some(name) = self.field_text(node, "name") else {
            return;
        };
        let id = NodeId::new();
        let graph_node = self.make_node(id.clone(), NodeKind::TypeAlias, name, scope, node);
        if let Some(cid) = container_id {
            self.edges.push(Edge {
                src: cid,
                dst: id.clone(),
                kind: EdgeKind::Contains,
                line: None,
                confidence: EdgeConfidence::Extracted,
            });
        }
        self.nodes.push(graph_node);
    }

    fn visit_macro_def(
        &mut self,
        node: TsNode<'_>,
        scope: &[String],
        container_id: Option<NodeId>,
    ) {
        let Some(name) = self.field_text(node, "name") else {
            return;
        };
        let id = NodeId::new();
        let graph_node = self.make_node(id.clone(), NodeKind::Macro, name, scope, node);
        if let Some(cid) = container_id {
            self.edges.push(Edge {
                src: cid,
                dst: id.clone(),
                kind: EdgeKind::Contains,
                line: None,
                confidence: EdgeConfidence::Extracted,
            });
        }
        self.nodes.push(graph_node);
    }

    /// Walk `use_declaration` nodes in the AST root and record deferred imports.
    /// We emit one Imports edge per leaf identifier that is not a primitive.
    fn collect_imports(&mut self, root: TsNode<'_>) {
        let mut cursor = root.walk();
        for child in root.named_children(&mut cursor) {
            if child.kind() == "use_declaration" {
                // Find the use_as_clause or use_list or scoped_identifier etc.
                if let Some(arg) = child.child_by_field_name("argument") {
                    self.collect_import_leaves(arg);
                }
            } else if child.kind() == "mod_item" {
                if let Some(body) = child.child_by_field_name("body") {
                    self.collect_imports(body);
                }
            }
        }
    }

    fn collect_import_leaves(&mut self, node: TsNode<'_>) {
        match node.kind() {
            "identifier" | "type_identifier" => {
                let name = self.text(node).to_owned();
                if !name.is_empty()
                    && !is_primitive(&name)
                    && name != "self"
                    && name != "super"
                    && name != "crate"
                {
                    // Attach the import to the file-level module node so the
                    // edge has a real `src` that survives the store's load.
                    self.deferred_imports.push((self.module_id.clone(), name));
                }
            }
            "use_list" => {
                let mut cursor = node.walk();
                for child in node.named_children(&mut cursor) {
                    self.collect_import_leaves(child);
                }
            }
            "scoped_identifier" | "scoped_use_list" => {
                // Recurse to get the leaf name.
                let mut cursor = node.walk();
                for child in node.named_children(&mut cursor) {
                    self.collect_import_leaves(child);
                }
            }
            "use_as_clause" => {
                // `use foo as bar` — record bar (the alias).
                if let Some(alias) = node.child_by_field_name("alias") {
                    self.collect_import_leaves(alias);
                }
            }
            _ => {}
        }
    }

    fn collect_scope_imports(
        &self,
        parent: TsNode<'_>,
        mod_scope: &[String],
        parent_imports: Option<&RustScopeImports>,
    ) -> RustScopeImports {
        let mut cursor = parent.walk();
        let children: Vec<TsNode<'_>> = parent.named_children(&mut cursor).collect();
        let mut out = RustScopeImports {
            conflicts: owned(self.unclear_names(&children)),
            ..RustScopeImports::default()
        };
        for child in &children {
            if matches!(
                child.kind(),
                "mod_item"
                    | "struct_item"
                    | "enum_item"
                    | "union_item"
                    | "trait_item"
                    | "type_item"
            ) {
                if let Some(name) = self.field_text(*child, "name") {
                    out.local_items.insert(name);
                }
            }
        }
        for child in &children {
            if child.kind() == "use_declaration" {
                if let Some(arg) = child.child_by_field_name("argument") {
                    self.collect_use_bindings(arg, &[], mod_scope, parent_imports, &mut out);
                }
            }
        }
        out
    }

    fn collect_body_imports(&mut self, body: TsNode<'_>) {
        let mod_scope = self.mod_scope.clone();
        let mut stack = vec![body];
        while let Some(current) = stack.pop() {
            match current.kind() {
                "use_declaration" => {
                    if let Some(arg) = current.child_by_field_name("argument") {
                        let mut extra = RustScopeImports {
                            local_items: self.current_imports.local_items.clone(),
                            ..RustScopeImports::default()
                        };
                        self.collect_use_bindings(arg, &[], &mod_scope, None, &mut extra);
                        self.current_imports.bindings.extend(extra.bindings);
                    }
                }
                "function_item" | "mod_item" | "closure_expression" => {}
                _ => {
                    let mut cursor = current.walk();
                    stack.extend(current.named_children(&mut cursor));
                }
            }
        }
    }

    fn collect_use_bindings(
        &self,
        node: TsNode<'_>,
        prefix: &[String],
        mod_scope: &[String],
        parent_imports: Option<&RustScopeImports>,
        out: &mut RustScopeImports,
    ) {
        match node.kind() {
            "identifier" | "type_identifier" => {
                let seg = self.text(node);
                if !seg.is_empty() && seg != "_" {
                    let mut raw = prefix.to_vec();
                    raw.push(seg.to_owned());
                    if let Some(norm) = self.normalize_rust_path(raw, mod_scope, &out.local_items) {
                        out.bind(seg.to_owned(), norm);
                    }
                }
            }
            "self" => {
                if let Some(last) = prefix.last().cloned() {
                    if let Some(norm) =
                        self.normalize_rust_path(prefix.to_vec(), mod_scope, &out.local_items)
                    {
                        out.bind(last, norm);
                    }
                }
            }
            "scoped_identifier" => {
                if let Some(segs) = self.extract_scoped_path(node) {
                    let mut raw = prefix.to_vec();
                    raw.extend(segs);
                    if let Some(local) = raw.last().cloned() {
                        if let Some(norm) =
                            self.normalize_rust_path(raw, mod_scope, &out.local_items)
                        {
                            out.bind(local, norm);
                        }
                    }
                }
            }
            "scoped_use_list" => {
                let mut next_prefix = prefix.to_vec();
                if let Some(path_node) = node.child_by_field_name("path") {
                    if let Some(segs) = self.extract_scoped_path(path_node) {
                        next_prefix.extend(segs);
                    } else {
                        return;
                    }
                }
                if let Some(list) = node.child_by_field_name("list") {
                    self.collect_use_bindings(list, &next_prefix, mod_scope, parent_imports, out);
                }
            }
            "use_list" => {
                let mut cursor = node.walk();
                for child in node.named_children(&mut cursor) {
                    self.collect_use_bindings(child, prefix, mod_scope, parent_imports, out);
                }
            }
            "use_as_clause" => {
                let Some(alias) = node
                    .child_by_field_name("alias")
                    .map(|n| self.text(n))
                    .filter(|a| !a.is_empty() && *a != "_")
                else {
                    return;
                };
                let Some(path_node) = node.child_by_field_name("path") else {
                    return;
                };
                let raw = if path_node.kind() == "self" {
                    prefix.to_vec()
                } else if let Some(segs) = self.extract_scoped_path(path_node) {
                    let mut r = prefix.to_vec();
                    r.extend(segs);
                    r
                } else {
                    return;
                };
                if let Some(norm) = self.normalize_rust_path(raw, mod_scope, &out.local_items) {
                    out.bind(alias.to_owned(), norm);
                }
            }
            "use_wildcard" => {
                // `use super::*;` inside an inline module (e.g. `mod tests`)
                // inherits the parent module's bindings and items.
                let is_super_glob = prefix.is_empty()
                    && node
                        .named_child(0)
                        .is_some_and(|c| c.kind() == "super" || self.text(c) == "super");
                if is_super_glob {
                    if let Some(parent) = parent_imports {
                        for (k, v) in &parent.bindings {
                            out.bindings.entry(k.clone()).or_insert_with(|| v.clone());
                        }
                        let parent_scope = &mod_scope[..mod_scope.len().saturating_sub(1)];
                        out.conflicts.extend(parent.conflicts.iter().cloned());
                        for item in &parent.local_items {
                            if parent.bindings.contains_key(item) {
                                out.conflicts.insert(item.clone());
                            }
                            if !out.local_items.contains(item) {
                                let mut path = vec!["crate".to_owned()];
                                path.extend(parent_scope.iter().cloned());
                                path.push(item.clone());
                                out.bindings.entry(item.clone()).or_insert(path);
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }

    fn extract_scoped_path(&self, node: TsNode<'_>) -> Option<Vec<String>> {
        match node.kind() {
            "identifier" | "type_identifier" | "crate" | "self" | "super" => {
                let t = self.text(node);
                (!t.is_empty()).then(|| vec![t.to_owned()])
            }
            "scoped_identifier" => {
                let name = self.text(node.child_by_field_name("name")?);
                if name.is_empty() {
                    return None;
                }
                let mut segs = match node.child_by_field_name("path") {
                    Some(path) => self.extract_scoped_path(path)?,
                    None => Vec::new(),
                };
                segs.push(name.to_owned());
                Some(segs)
            }
            _ => None,
        }
    }

    fn normalize_rust_path(
        &self,
        raw: Vec<String>,
        mod_scope: &[String],
        local_items: &HashSet<String>,
    ) -> Option<Vec<String>> {
        let first = raw.first()?.as_str();
        match first {
            "crate" => Some(raw),
            "self" => {
                let mut out = vec!["crate".to_owned()];
                out.extend(mod_scope.iter().cloned());
                out.extend(raw.into_iter().skip(1));
                Some(out)
            }
            "super" => {
                let ups = raw.iter().take_while(|s| s.as_str() == "super").count();
                if ups > mod_scope.len() {
                    return None;
                }
                let mut out = vec!["crate".to_owned()];
                out.extend(mod_scope[..mod_scope.len() - ups].iter().cloned());
                out.extend(raw.into_iter().skip(ups));
                Some(out)
            }
            seg if local_items.contains(seg) => {
                let mut out = vec!["crate".to_owned()];
                out.extend(mod_scope.iter().cloned());
                out.extend(raw);
                Some(out)
            }
            _ => Some(raw),
        }
    }

    /// Every local value identifier declared in a function (parameters, `let`,
    /// `for`, `if let`/`while let`, closures, nested functions/consts), at any
    /// depth. Function-wide on purpose: a block-scoped shadow suppresses bare
    /// import qualification elsewhere in the function so calls stay inferred
    /// rather than linked to the wrong module.
    fn function_scope(&self, fn_node: TsNode<'_>) -> (HashSet<String>, bool) {
        let mut names = HashSet::new();
        let mut glob_safe = self.parent_glob.is_some()
            && Self::outer_attributes(fn_node).all(|attr| self.glob_safe_attribute(attr));
        let root_id = fn_node.id();
        let mut stack = vec![fn_node];
        while let Some(current) = stack.pop() {
            match current.kind() {
                "parameter" | "let_declaration" | "for_expression" | "let_condition" => {
                    if let Some(pat) = current.child_by_field_name("pattern") {
                        self.collect_pattern_identifiers(pat, &mut names);
                    }
                }
                "closure_parameters" => {
                    let mut c = current.walk();
                    for child in current.named_children(&mut c) {
                        self.collect_pattern_identifiers(child, &mut names);
                    }
                }
                "function_item" | "const_item" | "static_item" if current.id() != root_id => {
                    if let Some(name) = current.child_by_field_name("name") {
                        names.insert(self.text(name).to_owned());
                    }
                }
                // A nested import (including inside a closure), a generated
                // local, or unfamiliar binding pattern can shadow a glob.
                "use_declaration" | "macro_invocation" | "match_arm" | "struct_item"
                | "mod_item" | "foreign_mod_item" | "ERROR" => glob_safe = false,
                "attribute_item" | "inner_attribute_item" => {
                    glob_safe = glob_safe && self.glob_safe_attribute(current);
                }
                _ => {}
            }
            let mut cursor = current.walk();
            stack.extend(current.named_children(&mut cursor));
        }
        glob_safe = glob_safe && names.iter().all(|name| name.is_ascii());
        (names, glob_safe)
    }

    fn collect_pattern_identifiers(&self, node: TsNode<'_>, out: &mut HashSet<String>) {
        match node.kind() {
            "identifier" | "shorthand_field_identifier" => {
                let name = self.text(node);
                if !name.is_empty() && name != "_" {
                    out.insert(name.to_owned());
                }
            }
            "field_pattern" => {
                if let Some(pat) = node.child_by_field_name("pattern") {
                    self.collect_pattern_identifiers(pat, out);
                } else if let Some(name) = node.child_by_field_name("name") {
                    self.collect_pattern_identifiers(name, out);
                }
            }
            "mut_pattern"
            | "ref_pattern"
            | "reference_pattern"
            | "tuple_pattern"
            | "slice_pattern"
            | "captured_pattern"
            | "or_pattern"
            | "struct_pattern"
            | "tuple_struct_pattern" => {
                let mut c = node.walk();
                for child in node.named_children(&mut c) {
                    // Skip the type path of struct/tuple-struct patterns.
                    if matches!(node.kind(), "struct_pattern" | "tuple_struct_pattern")
                        && node
                            .child_by_field_name("type")
                            .is_some_and(|t| t.id() == child.id())
                    {
                        continue;
                    }
                    self.collect_pattern_identifiers(child, out);
                }
            }
            _ => {}
        }
    }
}

fn is_primitive(name: &str) -> bool {
    matches!(
        name,
        "bool"
            | "char"
            | "str"
            | "i8"
            | "i16"
            | "i32"
            | "i64"
            | "i128"
            | "isize"
            | "u8"
            | "u16"
            | "u32"
            | "u64"
            | "u128"
            | "usize"
            | "f32"
            | "f64"
            | "String"
            | "Vec"
            | "Option"
            | "Result"
            | "Box"
            | "Rc"
            | "Arc"
            | "Cell"
            | "RefCell"
            | "Cow"
            | "HashMap"
            | "HashSet"
            | "BTreeMap"
            | "BTreeSet"
            | "PathBuf"
            | "Path"
            | "OsString"
            | "OsStr"
            | "Send"
            | "Sync"
            | "Sized"
            | "Clone"
            | "Copy"
            | "Debug"
            | "Display"
            | "Default"
            | "PartialEq"
            | "Eq"
            | "PartialOrd"
            | "Ord"
            | "Hash"
            | "Iterator"
            | "Into"
            | "From"
            | "AsRef"
            | "AsMut"
            | "Deref"
            | "DerefMut"
            | "Error"
            | "Write"
            | "Read"
            | "Seek"
            | "Self"
            | "()"
            | "_"
    )
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use std::path::Path;

    use gitcortex_core::{
        graph::{Edge, Node},
        schema::{EdgeKind, NodeKind},
    };

    use super::RustParser;
    use crate::parser::LanguageParser;

    fn parse(src: &str) -> (Vec<Node>, Vec<Edge>) {
        let r = RustParser::new().parse(Path::new("test.rs"), src).unwrap();
        (r.nodes, r.edges)
    }

    #[test]
    fn parses_free_function() {
        let (nodes, _) = parse("pub fn greet(name: &str) -> String { name.into() }");
        // Nodes: the file-level module node + the function.
        let fns: Vec<_> = nodes
            .iter()
            .filter(|n| n.kind == NodeKind::Function)
            .collect();
        assert_eq!(fns.len(), 1);
        assert_eq!(fns[0].name, "greet");
    }

    #[test]
    fn parses_struct() {
        let (nodes, _) = parse("pub struct Person { pub name: String }");
        let structs: Vec<_> = nodes
            .iter()
            .filter(|n| n.kind == NodeKind::Struct)
            .collect();
        assert_eq!(structs.len(), 1);
        assert_eq!(structs[0].name, "Person");
    }

    #[test]
    fn parses_trait_impl_and_method() {
        let src = r#"
pub trait Greet { fn greet(&self) -> String; }
pub struct Person { pub name: String }
impl Greet for Person {
    fn greet(&self) -> String { self.name.clone() }
}
"#;
        let (nodes, edges) = parse(src);

        let traits: Vec<_> = nodes.iter().filter(|n| n.kind == NodeKind::Trait).collect();
        let structs: Vec<_> = nodes
            .iter()
            .filter(|n| n.kind == NodeKind::Struct)
            .collect();
        let methods: Vec<_> = nodes
            .iter()
            .filter(|n| n.kind == NodeKind::Method)
            .collect();
        let impl_edges: Vec<_> = edges
            .iter()
            .filter(|e| e.kind == EdgeKind::Implements)
            .collect();

        assert_eq!(traits.len(), 1, "expected Greet trait");
        assert_eq!(structs.len(), 1, "expected Person struct");
        assert_eq!(methods.len(), 1, "expected greet method");
        assert_eq!(impl_edges.len(), 1, "expected Implements edge");
    }

    #[test]
    fn parses_module_with_items() {
        let src = r#"
pub mod utils {
    pub fn helper() {}
    pub struct Config {}
}
"#;
        let (nodes, edges) = parse(src);

        let mods: Vec<_> = nodes
            .iter()
            .filter(|n| n.kind == NodeKind::Module)
            .collect();
        let fns: Vec<_> = nodes
            .iter()
            .filter(|n| n.kind == NodeKind::Function)
            .collect();
        let contains: Vec<_> = edges
            .iter()
            .filter(|e| e.kind == EdgeKind::Contains)
            .collect();

        // Two modules now: the file-level module node + the `utils` module.
        assert!(
            mods.iter().any(|n| n.name == "utils"),
            "expected utils module"
        );
        assert_eq!(fns.len(), 1, "expected helper function");
        assert!(!contains.is_empty(), "expected Contains edges");
    }

    #[test]
    fn qualified_name_includes_module_path() {
        let src = r#"
pub mod inner {
    pub fn foo() {}
}
"#;
        let (nodes, _) = parse(src);
        let foo = nodes.iter().find(|n| n.name == "foo").unwrap();
        assert_eq!(foo.qualified_name, "crate::inner::foo");

        let lib_nodes = RustParser::new()
            .parse(Path::new("src/lib.rs"), src)
            .unwrap()
            .nodes;
        let lib_foo = lib_nodes.iter().find(|n| n.name == "foo").unwrap();
        assert_eq!(lib_foo.qualified_name, "crate::inner::foo");
    }

    #[test]
    fn detects_intra_file_calls() {
        let src = r#"
pub fn caller() { callee(); }
pub fn callee() {}
"#;
        let (_, edges) = parse(src);
        let calls: Vec<_> = edges.iter().filter(|e| e.kind == EdgeKind::Calls).collect();
        assert_eq!(calls.len(), 1, "expected one Calls edge");
    }

    #[test]
    fn detects_uses_edges_for_param_types() {
        let src = r#"
pub struct Config {}
pub fn run(cfg: Config) {}
"#;
        let (_, edges) = parse(src);
        let uses: Vec<_> = edges.iter().filter(|e| e.kind == EdgeKind::Uses).collect();
        assert_eq!(uses.len(), 1, "expected one Uses edge from run to Config");
    }

    #[test]
    fn deferred_calls_capture_unknown_callees() {
        let src = r#"
pub fn caller() { external_fn(); }
"#;
        let result = RustParser::new().parse(Path::new("test.rs"), src).unwrap();
        assert_eq!(result.deferred_calls.len(), 1);
        assert_eq!(result.deferred_calls[0].1, "external_fn");
    }

    fn call_targets_at(path: &str, src: &str) -> Vec<String> {
        let r = RustParser::new().parse(Path::new(path), src).unwrap();
        r.deferred_calls
            .into_iter()
            .map(|(_, name, _)| name)
            .collect()
    }

    #[test]
    fn file_module_scope_never_changes_node_identity() {
        let src = "pub fn validate() {}\nmod inner { pub fn check() {} }\n";
        let names = |path: &str| {
            let r = RustParser::new().parse(Path::new(path), src).unwrap();
            let mut out: Vec<(String, String)> = r
                .nodes
                .into_iter()
                .map(|n| (n.name, n.qualified_name))
                .collect();
            out.sort();
            out
        };
        assert_eq!(
            names("src/auth/tokens.rs"),
            [
                ("check".to_owned(), "crate::inner::check".to_owned()),
                ("inner".to_owned(), "crate::inner".to_owned()),
                ("tokens".to_owned(), "tokens".to_owned()),
                ("validate".to_owned(), "crate::validate".to_owned()),
            ]
        );
        let mod_rs = names("src/auth/mod.rs");
        assert!(mod_rs.contains(&("mod".to_owned(), "mod".to_owned())));
        assert!(mod_rs.contains(&("validate".to_owned(), "crate::validate".to_owned())));
    }

    #[test]
    fn calls_carry_the_file_module_scope_for_resolution() {
        let src = "\
pub fn run() {
    self::helper();
    super::sibling::check();
    inner::deep();
}
mod inner { pub fn deep() {} }
";
        assert_eq!(
            call_targets_at("src/auth/tokens.rs", src),
            ["crate::auth::tokens::helper", "crate::auth::sibling::check"]
        );
    }

    #[test]
    fn use_item_qualifies_direct_call() {
        let src = "use crate::auth::validate;\npub fn login() { validate(); }\n";
        assert_eq!(
            call_targets_at("src/login.rs", src),
            ["crate::auth::validate"]
        );
    }

    #[test]
    fn use_item_alias_qualifies_direct_call() {
        let src = "use crate::auth::validate as check;\npub fn login() { check(); }\n";
        assert_eq!(
            call_targets_at("src/login.rs", src),
            ["crate::auth::validate"]
        );
    }

    #[test]
    fn use_module_qualifies_scoped_call() {
        let src = "use crate::auth;\npub fn login() { auth::validate(); }\n";
        assert_eq!(
            call_targets_at("src/login.rs", src),
            ["crate::auth::validate"]
        );
    }

    #[test]
    fn use_module_alias_and_group_qualify_calls() {
        let src = "\
use crate::auth as a;
use crate::billing::{self, validate as bill_validate};
pub fn run() {
    a::validate();
    billing::validate();
    bill_validate();
}
";
        assert_eq!(
            call_targets_at("src/handler.rs", src),
            [
                "crate::auth::validate",
                "crate::billing::validate",
                "crate::billing::validate",
            ]
        );
    }

    #[test]
    fn mod_decl_and_path_calls_qualify_calls() {
        let src = "\
mod auth;
pub fn run() {
    auth::validate();
    crate::billing::validate();
}
";
        assert_eq!(
            call_targets_at("src/lib.rs", src),
            ["crate::auth::validate", "crate::billing::validate"]
        );
    }

    #[test]
    fn super_and_unimported_scoped_calls_keep_module_qualifier() {
        let src = "\
pub fn run() {
    super::auth::validate();
    auth::validate();
}
";
        assert_eq!(
            call_targets_at("src/handler.rs", src),
            ["crate::auth::validate", "auth::validate"]
        );
    }

    #[test]
    fn local_shadowing_and_method_calls_stay_unqualified() {
        let src = "\
use crate::auth::validate;
pub fn a(validate: fn()) { validate(); }
pub fn b() { let validate = || {}; validate(); }
pub fn c(svc: Svc) { svc.validate(); }
pub fn d() { validate(); }
";
        assert_eq!(
            call_targets_at("src/handler.rs", src),
            ["validate", "validate", "validate", "crate::auth::validate"]
        );
    }

    #[test]
    fn module_qualified_call_does_not_bind_to_same_named_local_function() {
        let src = "\
use crate::billing;
pub fn validate() {}
pub fn check() {
    billing::validate();
    validate();
}
";
        let r = RustParser::new()
            .parse(Path::new("src/auth.rs"), src)
            .unwrap();
        let local_calls = r.edges.iter().filter(|e| e.kind == EdgeKind::Calls).count();
        assert_eq!(local_calls, 1);
        let deferred: Vec<_> = r.deferred_calls.into_iter().map(|(_, n, _)| n).collect();
        assert_eq!(deferred, ["crate::billing::validate"]);
    }

    #[test]
    fn direct_super_glob_resolves_only_functions_declared_in_the_parent() {
        let src = r#"
fn target() {}
mod child {
    use super::*;
    fn positive() { target(); }
    mod transitive {
        use super::*;
        fn ambiguous() { target(); }
    }
    mod nearer {
        use super::*;
        fn target() {}
        mod nested {
            use super::*;
            fn positive() { target(); }
        }
    }
}
mod other {
    pub fn target() {}
}
mod explicit {
    use super::*;
    use crate::other::target;
    fn positive() { target(); }
}
"#;
        let result = RustParser::new()
            .parse(Path::new("src/lib.rs"), src)
            .unwrap();
        let calls: Vec<_> = result
            .edges
            .iter()
            .filter(|edge| edge.kind == EdgeKind::Calls)
            .map(|edge| {
                let name = |id| {
                    result
                        .nodes
                        .iter()
                        .find(|node| &node.id == id)
                        .unwrap()
                        .qualified_name
                        .as_str()
                };
                (name(&edge.src), name(&edge.dst))
            })
            .collect();
        assert_eq!(
            calls,
            [
                ("crate::child::positive", "crate::target"),
                (
                    "crate::child::nearer::nested::positive",
                    "crate::child::nearer::target"
                ),
                ("crate::explicit::positive", "crate::other::target"),
            ]
        );
        assert_eq!(result.deferred_calls.len(), 1);
        assert_eq!(result.deferred_calls[0].1, "target");
    }

    #[test]
    fn ambiguous_super_glob_cases_do_not_extract_a_parent_call() {
        let src = r#"
fn target() {}
mod shadowed {
    use super::*;
    fn replacement() {}
    static target: fn() = replacement;
    fn call() { target(); }
}
mod closure_import {
    use super::*;
    fn call() {
        let run = || {
            use crate::other::target;
            target();
        };
        run();
    }
}
mod other {
    pub fn target() {}
}
mod unrelated {
    pub fn extra() {}
}
mod competing_glob {
    use super::*;
    use crate::unrelated::{*};
    fn call() { target(); }
}
#[cfg(any())]
// A comment between the cfg attribute and its item still gates the function.
fn drop<T>(_: T) {}
mod disabled_target {
    use super::*;
    fn call() { drop(1); }
}
mod disabled_glob {
    fn drop<T>(_: T) {}
    mod nested {
        #[cfg(any())]
        use super::*;
        fn call() { drop(1); }
    }
}
"#;
        let (_, edges) = parse(src);
        assert!(!edges.iter().any(|edge| edge.kind == EdgeKind::Calls));
    }

    #[test]
    fn raw_identifier_shadows_prevent_extracting_a_parent_glob_call() {
        let src = r#"
fn probe() -> u8 { 1 }
mod raw_function {
    use super::*;
    fn r#probe() -> u8 { 2 }
    pub fn call() -> u8 { probe() }
}
mod raw_static {
    use super::*;
    fn replacement() -> u8 { 3 }
    static r#probe: fn() -> u8 = replacement;
    pub fn call() -> u8 { probe() }
}
mod raw_local {
    use super::*;
    pub fn call() -> u8 {
        let r#probe = || 4;
        probe()
    }
}
mod other {
    pub fn probe() -> u8 { 5 }
}
mod raw_import {
    use super::*;
    use crate::other::r#probe;
    pub fn call() -> u8 { probe() }
}
"#;
        let (_, edges) = parse(src);
        assert!(!edges.iter().any(|edge| edge.kind == EdgeKind::Calls));
    }

    #[test]
    fn normalized_identifiers_and_enclosing_attributes_stay_conservative() {
        // Rust normalizes the two spellings, while tree-sitter preserves them.
        let src = r#"
fn café() -> u8 { 1 }
mod child {
    use super::*;
    fn café() -> u8 { 2 }
    pub fn call() -> u8 { café() }
}
fn K() -> u8 { 1 }
mod kelvin_item {
    use super::*;
    fn K() -> u8 { 2 }
    pub fn call() -> u8 { K() }
}
mod kelvin_local {
    use super::*;
    pub fn call() -> u8 {
        let K = || 2;
        K()
    }
}
mod kelvin_source {
    pub fn K() -> u8 { 2 }
}
mod kelvin_import {
    use super::*;
    use crate::kelvin_source::K as K;
    pub fn call() -> u8 { K() }
}
#[cfg_attr(any(), unknown_attribute)]
mod opaque_parent {
    fn probe() -> u8 { 3 }
    mod nested {
        use super::*;
        pub fn call() -> u8 { probe() }
    }
}
fn target() -> u8 { 3 }
mod opaque_method {
    use super::*;
    struct Tool;
    impl Tool {
        #[cfg_attr(any(), unknown_attribute)]
        fn call() -> u8 { target() }
    }
}
mod opaque_local_item {
    use super::*;
    fn call() -> u8 {
        #[cfg_attr(any(), unknown_attribute)]
        fn unrelated() {}
        target()
    }
}
"#;
        let (_, edges) = parse(src);
        assert!(!edges.iter().any(|edge| edge.kind == EdgeKind::Calls));
    }
}
