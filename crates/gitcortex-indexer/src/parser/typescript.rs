/// Parser for TypeScript (.ts, .tsx) and JavaScript (.js, .jsx).
///
/// Both grammars share nearly identical AST node types. The TypeScript grammar
/// (a superset of JS) is used for all four extensions.
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};

use gitcortex_core::{
    error::{GitCortexError, Result},
    graph::{Edge, Node, NodeId, NodeMetadata, Span},
    schema::{EdgeConfidence, EdgeKind, NodeKind, Visibility},
};
use tree_sitter::{Node as TsNode, Parser};

use super::{
    capture_definition,
    nesting::{cursor_at, with_stack},
    LanguageParser, OwnedMethods, ParseResult,
};

// ── Public parser ─────────────────────────────────────────────────────────────

pub struct TypeScriptParser {
    language: tree_sitter::Language,
}

impl TypeScriptParser {
    pub fn new_ts() -> Self {
        Self {
            language: tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
        }
    }

    pub fn new_tsx() -> Self {
        Self {
            language: tree_sitter_typescript::LANGUAGE_TSX.into(),
        }
    }
}

pub struct JavaScriptParser {
    language: tree_sitter::Language,
}

impl JavaScriptParser {
    pub fn new() -> Self {
        Self {
            language: tree_sitter_javascript::LANGUAGE.into(),
        }
    }
}

impl Default for JavaScriptParser {
    fn default() -> Self {
        Self::new()
    }
}

impl LanguageParser for TypeScriptParser {
    fn extensions(&self) -> &[&str] {
        &["ts", "tsx"]
    }

    fn parse(&self, path: &Path, source: &str) -> Result<ParseResult> {
        parse_source(&self.language, path, source)
    }
}

impl LanguageParser for JavaScriptParser {
    fn extensions(&self) -> &[&str] {
        &["js", "jsx", "mjs", "cjs"]
    }

    fn parse(&self, path: &Path, source: &str) -> Result<ParseResult> {
        parse_source(&self.language, path, source)
    }
}

/// Cheap textual pre-check so `collect_routes`'s full-tree walk is skipped
/// for the common case of files with no Express-style route registrations.
/// Necessary condition, not sufficient: any real `<obj>.get('/x', ...)` call
/// must contain one of these `.<verb>(` substrings, so a miss here is safe.
fn might_have_routes(source: &str) -> bool {
    const VERB_PATTERNS: &[&str] = &[
        ".get(",
        ".post(",
        ".put(",
        ".delete(",
        ".patch(",
        ".head(",
        ".options(",
        ".all(",
    ];
    VERB_PATTERNS.iter().any(|p| source.contains(p))
}

fn parse_source(
    language: &tree_sitter::Language,
    path: &Path,
    source: &str,
) -> Result<ParseResult> {
    let mut parser = Parser::new();
    parser
        .set_language(language)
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
        let mut visitor = FileVisitor::new(path, source, tree.root_node());
        visitor.collect_names(tree.root_node());
        visitor.visit_program(tree.root_node(), &[]);
        visitor.resolve_receiver_calls();
        visitor.collect_imports(tree.root_node());
        if might_have_routes(source) {
            visitor.collect_routes(tree.root_node());
        }

        ParseResult {
            nodes: visitor.nodes,
            edges: visitor.edges,
            deferred_calls: visitor.deferred_calls,
            deferred_uses: visitor.deferred_uses,
            deferred_implements: visitor.deferred_implements,
            deferred_inherits: visitor.deferred_inherits,
            deferred_throws: Vec::new(),
            deferred_annotated: visitor.deferred_annotated,
            deferred_imports: visitor.deferred_imports,
            deferred_doc_refs: Vec::new(),
        }
    })
}

// ── Internal visitor ──────────────────────────────────────────────────────────

struct FileVisitor<'src> {
    source: &'src [u8],
    root: TsNode<'src>,
    file: PathBuf,
    /// NodeId of the file-level Module node (anchor for Imports edges).
    module_id: NodeId,
    nodes: Vec<Node>,
    edges: Vec<Edge>,
    /// class/interface/type name → NodeId
    type_index: HashMap<String, NodeId>,
    /// free function name → NodeId
    fn_index: HashMap<String, NodeId>,
    methods: OwnedMethods,
    /// Qualified class of the method whose body is being visited.
    method_owner: Option<String>,
    deferred_calls: Vec<(NodeId, String, u32)>,
    deferred_uses: Vec<(NodeId, String)>,
    deferred_implements: Vec<(NodeId, String)>,
    deferred_inherits: Vec<(NodeId, String)>,
    deferred_annotated: Vec<(NodeId, String)>,
    deferred_imports: Vec<(NodeId, String)>,
}

impl<'src> FileVisitor<'src> {
    fn new(file: &Path, source: &'src str, root: TsNode<'src>) -> Self {
        let module_id = NodeId::new();
        let module_name = file
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("index")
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
                is_async: false,
                is_unsafe: false,
                ..Default::default()
            },
        };
        let nodes = vec![module_node];
        Self {
            source: source.as_bytes(),
            root,
            file: file.to_owned(),
            module_id,
            nodes,
            edges: Vec::new(),
            type_index: HashMap::new(),
            fn_index: HashMap::new(),
            methods: OwnedMethods::default(),
            method_owner: None,
            deferred_calls: Vec::new(),
            deferred_uses: Vec::new(),
            deferred_implements: Vec::new(),
            deferred_inherits: Vec::new(),
            deferred_annotated: Vec::new(),
            deferred_imports: Vec::new(),
        }
    }

    fn text<'t>(&self, node: TsNode<'t>) -> &'src str {
        node.utf8_text(self.source).unwrap_or("")
    }

    fn span(node: TsNode<'_>) -> Span {
        Span {
            start_line: node.start_position().row as u32 + 1,
            end_line: node.end_position().row as u32 + 1,
        }
    }

    fn visibility(&self, node: TsNode<'_>, source: &[u8]) -> Visibility {
        // 1. Explicit member modifier wins (class fields/methods).
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            if child.kind() == "accessibility_modifier" {
                let t = child.utf8_text(source).unwrap_or("");
                return match t {
                    "public" => Visibility::Pub,
                    "protected" => Visibility::PubCrate,
                    _ => Visibility::Private,
                };
            }
        }
        // 2. Class/interface members without a modifier are public by default
        //    in TypeScript.
        if self.is_type_member(node) {
            return Visibility::Pub;
        }
        // 3. Top-level declarations: exported → public, otherwise
        //    module-private. (Previously everything defaulted to `pub`, which
        //    made the visibility field meaningless for TS.)
        if self.is_exported(node) {
            Visibility::Pub
        } else {
            Visibility::Private
        }
    }

    /// True when `node`'s nearest structural ancestor is a class/interface/
    /// object-type body (i.e. it's a member declaration), before reaching the
    /// program root or an `export_statement`.
    fn is_type_member(&self, node: TsNode<'_>) -> bool {
        let Some(mut cursor) = cursor_at(self.root, node) else {
            return false;
        };
        while cursor.goto_parent() {
            match cursor.node().kind() {
                "class_body" | "interface_body" | "object_type" | "enum_body" => return true,
                "program" | "export_statement" => return false,
                _ => {}
            }
        }
        false
    }

    /// True when `node` is (directly or via a wrapping declaration) the subject
    /// of an `export` — i.e. an ancestor up the chain is an `export_statement`,
    /// stopping at the first statement/program boundary.
    fn is_exported(&self, node: TsNode<'_>) -> bool {
        let Some(mut cursor) = cursor_at(self.root, node) else {
            return false;
        };
        for _ in 0..5 {
            if !cursor.goto_parent() {
                return false;
            }
            match cursor.node().kind() {
                "export_statement" => return true,
                "program" => return false,
                _ => {}
            }
        }
        false
    }

    fn is_async(node: TsNode<'_>) -> bool {
        let mut cursor = node.walk();
        let result = node.children(&mut cursor).any(|c| c.kind() == "async");
        result
    }

    fn qualified(scope: &[String], name: &str) -> String {
        if scope.is_empty() {
            name.to_owned()
        } else {
            format!("{}.{name}", scope.join("."))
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
            qualified_name: Self::qualified(scope, &name),
            kind,
            name,
            file: self.file.clone(),
            span: Self::span(ts_node),
            metadata: NodeMetadata {
                loc: (ts_node.end_position().row - ts_node.start_position().row + 1) as u32,
                visibility: self.visibility(ts_node, self.source),
                is_async: Self::is_async(ts_node),
                is_unsafe: false,
                definition: capture_definition(self.source, ts_node),
                ..Default::default()
            },
        }
    }

    // ── Pass 1: pre-allocate NodeIds ──────────────────────────────────────────

    fn collect_names(&mut self, node: TsNode<'_>) {
        let mut cursor = node.walk();
        let children: Vec<TsNode<'_>> = node.named_children(&mut cursor).collect();
        for child in children {
            let actual = self.unwrap_export(child);
            match actual.kind() {
                "class_declaration" | "abstract_class_declaration" => {
                    if let Some(name_node) = actual.child_by_field_name("name") {
                        let name = self.text(name_node).to_owned();
                        self.type_index.entry(name).or_default();
                    }
                }
                "interface_declaration" | "type_alias_declaration" => {
                    if let Some(name_node) = actual.child_by_field_name("name") {
                        let name = self.text(name_node).to_owned();
                        self.type_index.entry(name).or_default();
                    }
                }
                "function_declaration" | "generator_function_declaration" => {
                    if let Some(name_node) = actual.child_by_field_name("name") {
                        let name = self.text(name_node).to_owned();
                        self.fn_index.entry(name).or_default();
                    }
                }
                "lexical_declaration" | "variable_declaration" => {
                    self.collect_names_from_var_decl(actual);
                }
                _ => {}
            }
        }
    }

    fn collect_names_from_var_decl(&mut self, node: TsNode<'_>) {
        let mut cursor = node.walk();
        for declarator in node.named_children(&mut cursor) {
            if declarator.kind() != "variable_declarator" {
                continue;
            }
            let Some(name_node) = declarator.child_by_field_name("name") else {
                continue;
            };
            let Some(value) = declarator.child_by_field_name("value") else {
                continue;
            };
            if matches!(
                value.kind(),
                "arrow_function" | "function" | "function_expression"
            ) {
                let name = self.text(name_node).to_owned();
                self.fn_index.entry(name).or_default();
            }
        }
    }

    /// Strip export wrapper if present, returning the inner declaration.
    fn unwrap_export<'a>(&self, node: TsNode<'a>) -> TsNode<'a> {
        if node.kind() == "export_statement" {
            let mut cursor = node.walk();
            for child in node.named_children(&mut cursor) {
                match child.kind() {
                    "class_declaration"
                    | "abstract_class_declaration"
                    | "function_declaration"
                    | "generator_function_declaration"
                    | "interface_declaration"
                    | "type_alias_declaration"
                    | "lexical_declaration"
                    | "variable_declaration"
                    | "enum_declaration" => return child,
                    _ => {}
                }
            }
        }
        node
    }

    // ── Pass 2: full walk ─────────────────────────────────────────────────────

    fn visit_program(&mut self, node: TsNode<'_>, scope: &[String]) {
        let mut cursor = node.walk();
        let children: Vec<TsNode<'_>> = node.named_children(&mut cursor).collect();
        for child in children {
            let actual = self.unwrap_export(child);
            self.visit_statement(actual, scope, None);
        }
    }

    fn visit_statement(
        &mut self,
        node: TsNode<'_>,
        scope: &[String],
        container_id: Option<NodeId>,
    ) {
        match node.kind() {
            "function_declaration" | "generator_function_declaration" => {
                self.visit_function(node, scope, container_id, NodeKind::Function);
            }
            "class_declaration" | "abstract_class_declaration" => {
                self.visit_class(node, scope);
            }
            "interface_declaration" => {
                self.visit_interface(node, scope);
            }
            "type_alias_declaration" => {
                self.visit_type_alias(node, scope);
            }
            "enum_declaration" => {
                self.visit_enum(node, scope);
            }
            "internal_module" | "module" => {
                self.visit_namespace(node, scope);
            }
            "lexical_declaration" | "variable_declaration" => {
                self.visit_var_decl(node, scope);
            }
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
        let Some(name_node) = node.child_by_field_name("name") else {
            return;
        };
        let name = self.text(name_node).to_owned();
        let own_name = name.clone();
        let id = self.free_function_id(scope, &name);
        let mut graph_node = self.make_node(id.clone(), kind, name, scope, node);
        if node.kind() == "generator_function_declaration" {
            graph_node.metadata.is_generator = true;
        }

        if let Some(body) = node.child_by_field_name("body") {
            graph_node.metadata.lld.complexity = Some(super::cyclomatic_complexity(
                body,
                &super::complexity::typescript_decision,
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
        self.nodes.push(graph_node);

        self.extract_param_types(node, &id);
        self.extract_return_type_annotation(node, &id);
        self.extract_generic_constraints(node, &id);
        self.extract_decorator_annotated(node, &id);

        if let Some(body) = node.child_by_field_name("body") {
            self.collect_calls(body, &id);
            let mut inner_scope = scope.to_vec();
            inner_scope.push(own_name);
            self.visit_nested_functions(body, &inner_scope, &id);
        }
    }

    /// Index `function` declarations nested inside a function body.
    ///
    /// Program traversal only reaches top-level statements, so a helper declared
    /// inside another function is otherwise invisible to the graph — hono's
    /// `compose.ts` declares `dispatch` inside a returned arrow function.
    /// Recursion stops at each declaration found, because `visit_function`
    /// descends into its own body in turn.
    fn visit_nested_functions(&mut self, node: TsNode<'_>, scope: &[String], parent_id: &NodeId) {
        let mut cursor = node.walk();
        let children: Vec<TsNode<'_>> = node.named_children(&mut cursor).collect();
        for child in children {
            match child.kind() {
                "function_declaration" | "generator_function_declaration" => {
                    self.visit_function(child, scope, Some(parent_id.clone()), NodeKind::Function);
                }
                _ => self.visit_nested_functions(child, scope, parent_id),
            }
        }
    }

    fn visit_class(&mut self, node: TsNode<'_>, scope: &[String]) {
        let Some(name_node) = node.child_by_field_name("name") else {
            return;
        };
        let name = self.text(name_node).to_owned();
        let id = self
            .type_index
            .get(&name)
            .cloned()
            .unwrap_or_else(NodeId::new);
        let mut graph_node =
            self.make_node(id.clone(), NodeKind::Struct, name.clone(), scope, node);
        if node.kind() == "abstract_class_declaration" {
            graph_node.metadata.is_abstract = true;
        }
        self.nodes.push(graph_node);

        // extends → Inherits edges; implements → Implements edges
        self.extract_heritage(node, &id);
        // generic constraints → Uses edges
        self.extract_generic_constraints(node, &id);
        // class-level decorators (@Injectable, @Component, etc.) → Annotated edges
        self.extract_decorator_annotated(node, &id);

        let mut class_scope = scope.to_vec();
        class_scope.push(name);

        if let Some(body) = node.child_by_field_name("body") {
            let mut cursor = body.walk();
            let children: Vec<TsNode<'_>> = body.named_children(&mut cursor).collect();
            for child in children {
                match child.kind() {
                    "method_definition" | "abstract_method_signature" => {
                        self.visit_method(child, &class_scope, id.clone(), true);
                    }
                    "public_field_definition" => {}
                    _ => {}
                }
            }
        }
    }

    fn visit_method(
        &mut self,
        node: TsNode<'_>,
        scope: &[String],
        class_id: NodeId,
        in_class: bool,
    ) {
        let Some(name_node) = node.child_by_field_name("name") else {
            return;
        };
        let name = self.text(name_node).to_owned();
        // Interface signatures have no body to call into and their scope omits
        // the interface name, so they are never receiver-call targets.
        let owner = in_class.then(|| {
            // `this` is the class itself in a static method.
            let mut cursor = node.walk();
            let is_static = node.children(&mut cursor).any(|c| c.kind() == "static");
            let side = if is_static { "static " } else { "" };
            format!("{side}{}", scope.join("."))
        });
        let id = self.methods.define(owner.as_deref(), &name);
        let mut graph_node = self.make_node(id.clone(), NodeKind::Method, name, scope, node);
        if let Some(body) = node.child_by_field_name("body") {
            graph_node.metadata.lld.complexity = Some(super::cyclomatic_complexity(
                body,
                &super::complexity::typescript_decision,
            ));
        }
        self.edges.push(Edge {
            src: class_id,
            dst: id.clone(),
            kind: EdgeKind::Contains,
            line: None,
            confidence: EdgeConfidence::Extracted,
        });
        self.nodes.push(graph_node);

        self.extract_param_types(node, &id);
        self.extract_return_type_annotation(node, &id);
        self.extract_decorator_uses(node, &id);

        if let Some(body) = node.child_by_field_name("body") {
            let saved_owner = std::mem::replace(&mut self.method_owner, owner);
            self.collect_calls(body, &id);
            self.method_owner = saved_owner;
        }
    }

    fn resolve_receiver_calls(&mut self) {
        std::mem::take(&mut self.methods).resolve_into(&mut self.edges, &mut self.deferred_calls);
    }

    fn visit_interface(&mut self, node: TsNode<'_>, scope: &[String]) {
        let Some(name_node) = node.child_by_field_name("name") else {
            return;
        };
        let name = self.text(name_node).to_owned();
        let id = self
            .type_index
            .get(&name)
            .cloned()
            .unwrap_or_else(NodeId::new);
        let graph_node = self.make_node(id.clone(), NodeKind::Interface, name, scope, node);
        self.nodes.push(graph_node);

        // Interface extends other interfaces → Implements edges
        self.extract_heritage(node, &id);

        // Capture method signatures defined inside the interface body
        if let Some(body) = node.child_by_field_name("body") {
            let mut cursor = body.walk();
            let children: Vec<TsNode<'_>> = body.named_children(&mut cursor).collect();
            for child in children {
                if matches!(
                    child.kind(),
                    "method_signature" | "call_signature" | "construct_signature"
                ) {
                    self.visit_method(child, scope, id.clone(), false);
                }
            }
        }
    }

    fn visit_type_alias(&mut self, node: TsNode<'_>, scope: &[String]) {
        let Some(name_node) = node.child_by_field_name("name") else {
            return;
        };
        let name = self.text(name_node).to_owned();
        let id = self
            .type_index
            .get(&name)
            .cloned()
            .unwrap_or_else(NodeId::new);
        let graph_node = self.make_node(id, NodeKind::TypeAlias, name, scope, node);
        self.nodes.push(graph_node);
    }

    fn visit_enum(&mut self, node: TsNode<'_>, scope: &[String]) {
        let Some(name_node) = node.child_by_field_name("name") else {
            return;
        };
        let name = self.text(name_node).to_owned();
        let enum_id = NodeId::new();
        let graph_node = self.make_node(enum_id.clone(), NodeKind::Enum, name.clone(), scope, node);
        self.nodes.push(graph_node);

        // Emit EnumMember nodes for each variant
        let member_scope: Vec<String> =
            scope.iter().cloned().chain(std::iter::once(name)).collect();
        if let Some(body) = node.child_by_field_name("body") {
            let mut cursor = body.walk();
            for member in body.named_children(&mut cursor) {
                if member.kind() != "enum_assignment" && member.kind() != "property_identifier" {
                    continue;
                }
                let member_name_node = if member.kind() == "enum_assignment" {
                    member
                        .child_by_field_name("name")
                        .or_else(|| member.named_child(0))
                } else {
                    Some(member)
                };
                if let Some(mn) = member_name_node {
                    let mname = self.text(mn).to_owned();
                    let mid = NodeId::new();
                    let mnode = self.make_node(
                        mid.clone(),
                        NodeKind::EnumMember,
                        mname,
                        &member_scope,
                        member,
                    );
                    self.nodes.push(mnode);
                    self.edges.push(Edge {
                        src: enum_id.clone(),
                        dst: mid,
                        kind: EdgeKind::Contains,
                        line: None,
                        confidence: EdgeConfidence::Extracted,
                    });
                }
            }
        }
    }

    fn visit_namespace(&mut self, node: TsNode<'_>, scope: &[String]) {
        let Some(name_node) = node.child_by_field_name("name") else {
            return;
        };
        let name = self.text(name_node).to_owned();
        let ns_id = NodeId::new();
        let graph_node = self.make_node(ns_id.clone(), NodeKind::Module, name.clone(), scope, node);
        self.nodes.push(graph_node);
        self.edges.push(Edge {
            src: self.module_id.clone(),
            dst: ns_id.clone(),
            kind: EdgeKind::Contains,
            line: None,
            confidence: EdgeConfidence::Extracted,
        });

        // Visit namespace body
        if let Some(body) = node.child_by_field_name("body") {
            let child_scope: Vec<String> =
                scope.iter().cloned().chain(std::iter::once(name)).collect();
            let mut cursor = body.walk();
            let children: Vec<TsNode<'_>> = body.named_children(&mut cursor).collect();
            for child in children {
                let actual = self.unwrap_export(child);
                self.visit_statement(actual, &child_scope, Some(ns_id.clone()));
            }
        }
    }

    fn visit_var_decl(&mut self, node: TsNode<'_>, scope: &[String]) {
        let mut cursor = node.walk();
        for declarator in node.named_children(&mut cursor) {
            if declarator.kind() != "variable_declarator" {
                continue;
            }
            let Some(name_node) = declarator.child_by_field_name("name") else {
                continue;
            };
            let Some(value) = declarator.child_by_field_name("value") else {
                continue;
            };
            let name = self.text(name_node).to_owned();

            match value.kind() {
                "arrow_function" | "function" | "function_expression" => {
                    let id = self.free_function_id(scope, &name);
                    let own_name = name.clone();
                    let graph_node =
                        self.make_node(id.clone(), NodeKind::Function, name, scope, value);
                    self.nodes.push(graph_node);
                    self.extract_param_types(value, &id);
                    self.extract_return_type_annotation(value, &id);
                    if let Some(body) = value.child_by_field_name("body") {
                        self.collect_calls(body, &id);
                        let mut inner_scope = scope.to_vec();
                        inner_scope.push(own_name);
                        self.visit_nested_functions(body, &inner_scope, &id);
                    }
                }
                _ => {
                    let is_const_style = node.kind() == "lexical_declaration" && {
                        let mut c = node.walk();
                        let r = node.children(&mut c).any(|ch| ch.kind() == "const");
                        r
                    };
                    if is_const_style
                        && name
                            .chars()
                            .next()
                            .map(|c| c.is_uppercase())
                            .unwrap_or(false)
                    {
                        let id = NodeId::new();
                        let graph_node =
                            self.make_node(id, NodeKind::Constant, name, scope, declarator);
                        self.nodes.push(graph_node);
                    }
                }
            }
        }
    }

    // ── Pass 3: collect import statements ────────────────────────────────────

    fn collect_imports(&mut self, node: TsNode<'_>) {
        let mut cursor = node.walk();
        let children: Vec<TsNode<'_>> = node.named_children(&mut cursor).collect();
        for stmt in children {
            if stmt.kind() != "import_statement" {
                continue;
            }
            // import_clause is a named child of import_statement (not a field)
            let mut c = stmt.walk();
            let clause_children: Vec<TsNode<'_>> = stmt.named_children(&mut c).collect();
            let Some(import_clause) = clause_children
                .iter()
                .find(|n| n.kind() == "import_clause")
                .copied()
            else {
                continue;
            };

            // import_clause contains: identifier (default), namespace_import, named_imports
            let mut cc = import_clause.walk();
            let clause_members: Vec<TsNode<'_>> = import_clause.named_children(&mut cc).collect();
            for member in clause_members {
                match member.kind() {
                    "identifier" => {
                        // import DefaultExport from 'module'
                        let name = self.text(member).to_owned();
                        self.deferred_imports.push((self.module_id.clone(), name));
                    }
                    "namespace_import" => {
                        // import * as x from 'module' — binding is the identifier
                        let mut c2 = member.walk();
                        let idents: Vec<TsNode<'_>> = member.named_children(&mut c2).collect();
                        if let Some(ident) =
                            idents.iter().find(|n| n.kind() == "identifier").copied()
                        {
                            let name = self.text(ident).to_owned();
                            self.deferred_imports.push((self.module_id.clone(), name));
                        }
                    }
                    "named_imports" => {
                        // import { foo, bar as baz } from 'module'
                        let mut c2 = member.walk();
                        let specifiers: Vec<TsNode<'_>> = member.named_children(&mut c2).collect();
                        for specifier in specifiers {
                            if specifier.kind() == "import_specifier" {
                                let orig =
                                    specifier.child_by_field_name("name").unwrap_or(specifier);
                                let name = self.text(orig).to_owned();
                                self.deferred_imports.push((self.module_id.clone(), name));
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    // ── Type annotation helpers ───────────────────────────────────────────────

    /// Extract Uses edges from function/method parameter type annotations.
    /// Emit Uses edges for generic type constraints: `function foo<T extends Bar>()` → Uses Bar.
    fn extract_generic_constraints(&mut self, node: TsNode<'_>, id: &NodeId) {
        let Some(type_params) = node.child_by_field_name("type_parameters") else {
            return;
        };
        let mut cursor = type_params.walk();
        for param in type_params.named_children(&mut cursor) {
            if param.kind() != "type_parameter" {
                continue;
            }
            if let Some(constraint) = param.child_by_field_name("constraint") {
                for name in self.collect_type_names(constraint) {
                    self.deferred_uses.push((id.clone(), name));
                }
            }
        }
    }

    fn extract_param_types(&mut self, fn_node: TsNode<'_>, fn_id: &NodeId) {
        let Some(params) = fn_node.child_by_field_name("parameters") else {
            return;
        };
        let mut c = params.walk();
        for param in params.named_children(&mut c) {
            // required_parameter, optional_parameter, rest_parameter all have a `type` field
            if let Some(type_ann) = param.child_by_field_name("type") {
                for name in self.collect_type_names(type_ann) {
                    self.deferred_uses.push((fn_id.clone(), name));
                }
            }
        }
    }

    /// Extract a Uses edge from the return type annotation.
    fn extract_return_type_annotation(&mut self, fn_node: TsNode<'_>, fn_id: &NodeId) {
        if let Some(ret) = fn_node.child_by_field_name("return_type") {
            for name in self.collect_type_names(ret) {
                self.deferred_uses.push((fn_id.clone(), name));
            }
        }
    }

    /// Extract Implements edges from `extends_clause` and `implements_clause`.
    /// Handles both the class case (`class_heritage` wrapper) and the interface
    /// case (direct `extends_clause` child).
    fn extract_heritage(&mut self, node: TsNode<'_>, node_id: &NodeId) {
        let mut c = node.walk();
        let top: Vec<TsNode<'_>> = node.named_children(&mut c).collect();
        for child in top {
            match child.kind() {
                "extends_clause" => self.collect_extends_names(child, node_id),
                "implements_clause" => self.collect_implements_names(child, node_id),
                "class_heritage" => {
                    let mut cc = child.walk();
                    let heritage: Vec<TsNode<'_>> = child.named_children(&mut cc).collect();
                    for hc in heritage {
                        match hc.kind() {
                            "extends_clause" => self.collect_extends_names(hc, node_id),
                            "implements_clause" => self.collect_implements_names(hc, node_id),
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
        }
    }

    fn collect_extends_names(&mut self, extends_clause: TsNode<'_>, node_id: &NodeId) {
        let mut c = extends_clause.walk();
        let children: Vec<TsNode<'_>> = extends_clause.named_children(&mut c).collect();
        for ext in children {
            let type_name = match ext.kind() {
                "identifier" | "type_identifier" => Some(self.text(ext).to_owned()),
                "generic_type" => ext
                    .child_by_field_name("name")
                    .map(|n| self.text(n).to_owned()),
                "member_expression" => ext
                    .child_by_field_name("property")
                    .map(|n| self.text(n).to_owned()),
                _ => None,
            };
            if let Some(name) = type_name {
                // `extends` is always inheritance (is-a): class→class or interface→interface.
                self.deferred_inherits.push((node_id.clone(), name));
            }
        }
    }

    fn collect_implements_names(&mut self, implements_clause: TsNode<'_>, node_id: &NodeId) {
        let mut c = implements_clause.walk();
        let children: Vec<TsNode<'_>> = implements_clause.named_children(&mut c).collect();
        for iface in children {
            let type_name = match iface.kind() {
                "type_identifier" | "identifier" => Some(self.text(iface).to_owned()),
                "generic_type" => iface
                    .child_by_field_name("name")
                    .map(|n| self.text(n).to_owned()),
                _ => None,
            };
            if let Some(name) = type_name {
                self.deferred_implements.push((node_id.clone(), name));
            }
        }
    }

    /// Emit `deferred_annotated` entries for each decorator on a node.
    fn extract_decorator_annotated(&mut self, node: TsNode<'_>, node_id: &NodeId) {
        let mut c = node.walk();
        for child in node.named_children(&mut c) {
            if child.kind() == "decorator" {
                if let Some(name) = self.decorator_name(child) {
                    self.deferred_annotated.push((node_id.clone(), name));
                }
            }
        }
    }

    /// Extract Uses edges from decorator nodes on a class, method, or function.
    fn extract_decorator_uses(&mut self, node: TsNode<'_>, node_id: &NodeId) {
        let mut c = node.walk();
        for child in node.named_children(&mut c) {
            if child.kind() == "decorator" {
                if let Some(name) = self.decorator_name(child) {
                    self.deferred_uses.push((node_id.clone(), name));
                }
            }
        }
    }

    /// Extract the callable name from a `decorator` node.
    fn decorator_name(&self, decorator: TsNode<'_>) -> Option<String> {
        let mut c = decorator.walk();
        let child = decorator.named_children(&mut c).next()?;
        match child.kind() {
            "identifier" => Some(self.text(child).to_owned()),
            "member_expression" => child
                .child_by_field_name("property")
                .map(|n| self.text(n).to_owned()),
            "call_expression" => {
                child
                    .child_by_field_name("function")
                    .and_then(|f| match f.kind() {
                        "identifier" => Some(self.text(f).to_owned()),
                        "member_expression" => f
                            .child_by_field_name("property")
                            .map(|n| self.text(n).to_owned()),
                        _ => None,
                    })
            }
            _ => None,
        }
    }

    /// Walk a type expression and collect non-builtin type identifiers.
    fn collect_type_names(&self, node: TsNode<'_>) -> Vec<String> {
        let mut names = Vec::new();
        self.walk_type_names(node, &mut names);
        names
    }

    fn walk_type_names(&self, node: TsNode<'_>, out: &mut Vec<String>) {
        match node.kind() {
            "type_identifier" => {
                let name = self.text(node).to_owned();
                if !is_builtin_ts_type(&name) {
                    out.push(name);
                }
            }
            // Skip predefined types (string, number, boolean, void, etc.)
            "predefined_type" => {}
            _ => {
                let mut c = node.walk();
                for child in node.named_children(&mut c) {
                    self.walk_type_names(child, out);
                }
            }
        }
    }

    // ── Call collection ───────────────────────────────────────────────────────

    fn collect_calls(&mut self, node: TsNode<'_>, caller_id: &NodeId) {
        let mut cursor = node.walk();
        let children: Vec<TsNode<'_>> = node.named_children(&mut cursor).collect();
        for child in children {
            match child.kind() {
                "call_expression" | "new_expression" => {
                    if let Some(callee) = self.callee_name(child) {
                        let line = child.start_position().row as u32 + 1;
                        let func = child.child_by_field_name("function");
                        let on_this = func
                            .filter(|func| func.kind() == "member_expression")
                            .and_then(|func| func.child_by_field_name("object"))
                            .is_some_and(|object| object.kind() == "this");
                        match self.method_owner.clone().filter(|_| on_this) {
                            Some(owner) => {
                                self.methods
                                    .receiver_call(caller_id.clone(), &owner, callee, line)
                            }
                            None => {
                                let bare = func.is_some_and(|func| func.kind() == "identifier");
                                self.record_call(caller_id.clone(), callee, line, bare);
                            }
                        }
                    }
                    if let Some(args) = child.child_by_field_name("arguments") {
                        self.collect_calls(args, caller_id);
                    }
                }
                // Non-arrow functions and classes rebind `this`.
                "function_declaration"
                | "function_expression"
                | "function"
                | "generator_function"
                | "generator_function_declaration"
                | "method_definition"
                | "class"
                | "class_declaration" => {
                    let saved_owner = self.method_owner.take();
                    self.collect_calls(child, caller_id);
                    self.method_owner = saved_owner;
                }
                _ => self.collect_calls(child, caller_id),
            }
        }
    }

    /// `fn_index` holds module-level functions only; nested or namespaced
    /// functions get fresh IDs so they never share one with a top-level name.
    fn free_function_id(&self, scope: &[String], name: &str) -> NodeId {
        scope
            .is_empty()
            .then(|| self.fn_index.get(name).cloned())
            .flatten()
            .unwrap_or_default()
    }

    fn callee_name(&self, call_expr: TsNode<'_>) -> Option<String> {
        let func = call_expr.child_by_field_name("function")?;
        match func.kind() {
            "identifier" => Some(self.text(func).to_owned()),
            "member_expression" => func
                .child_by_field_name("property")
                .map(|n| self.text(n).to_owned()),
            _ => None,
        }
    }

    fn record_call(&mut self, caller_id: NodeId, callee_name: String, line: u32, bare: bool) {
        if callee_name.is_empty() {
            return;
        }
        // Member calls (`x.m()`) never bind by bare name to a free function.
        let local = bare
            .then(|| self.fn_index.get(&callee_name).cloned())
            .flatten();
        if let Some(callee_id) = local {
            self.edges.push(Edge::call(caller_id, callee_id, line));
        } else {
            self.deferred_calls.push((caller_id, callee_name, line));
        }
    }

    // ── Route detection (Express.js) ──────────────────────────────────────────

    const HTTP_METHODS: &'static [&'static str] = &[
        "get", "post", "put", "delete", "patch", "head", "options", "all",
    ];

    /// Walk the whole file for Express-style route registrations
    /// (`app.get('/path', handler)`, `router.post('/path', mw, handler)`).
    /// Route setup is typically top-level code rather than inside an already
    /// visited function body, so this mirrors `collect_calls`'s recursive-
    /// descent shape (walk everything, inspect each `call_expression`) rather
    /// than piggy-backing on `collect_calls`'s caller-tracking traversal.
    fn collect_routes(&mut self, node: TsNode<'_>) {
        let mut cursor = node.walk();
        let children: Vec<TsNode<'_>> = node.named_children(&mut cursor).collect();
        for child in children {
            if child.kind() == "call_expression" {
                self.try_route(child);
            }
            self.collect_routes(child);
        }
    }

    /// If `call_expr` matches `<obj>.<verb>('<path>', ...handlers)` for an
    /// HTTP-verb method name, emit a `Route` node plus a `HandledBy` edge to
    /// the resolved handler (last argument).
    fn try_route(&mut self, call_expr: TsNode<'_>) {
        let Some(func) = call_expr.child_by_field_name("function") else {
            return;
        };
        if func.kind() != "member_expression" {
            return;
        }
        let Some(method_node) = func.child_by_field_name("property") else {
            return;
        };
        let method = self.text(method_node).to_ascii_lowercase();
        if !Self::HTTP_METHODS.contains(&method.as_str()) {
            return;
        }
        let Some(args) = call_expr.child_by_field_name("arguments") else {
            return;
        };
        let mut cursor = args.walk();
        let arg_nodes: Vec<TsNode<'_>> = args.named_children(&mut cursor).collect();
        // Need at least a path and a handler.
        if arg_nodes.len() < 2 {
            return;
        }
        let path_node = arg_nodes[0];
        if path_node.kind() != "string" {
            // Only string-literal paths are modeled; template/regex routes are out of scope.
            return;
        }
        let path = self.string_literal_value(path_node);
        let handler_node = *arg_nodes.last().expect("len checked above");

        let route_id = NodeId::new();
        let route_name = format!("{} {}", method.to_ascii_uppercase(), path);
        let route_node = self.make_node(
            route_id.clone(),
            NodeKind::Route,
            route_name,
            &[],
            call_expr,
        );
        self.nodes.push(route_node);

        if let Some(handler_id) = self.resolve_handler(handler_node) {
            self.edges.push(Edge {
                src: route_id,
                dst: handler_id,
                kind: EdgeKind::HandledBy,
                line: None,
                confidence: EdgeConfidence::Extracted,
            });
        }
    }

    /// Resolve a route handler argument to a `NodeId`. Named handlers
    /// (`app.get('/x', listUsers)`, `router.get('/x', ctrl.list)`) resolve
    /// against `fn_index`, which `collect_names` has already fully populated
    /// by the time this pass 3 runs. Inline handlers
    /// (`app.get('/x', (req, res) => {...})`) get a synthetic anonymous
    /// `Function` node so the `HandledBy` edge always lands on a real symbol.
    fn resolve_handler(&mut self, handler: TsNode<'_>) -> Option<NodeId> {
        match handler.kind() {
            "identifier" => {
                let name = self.text(handler).to_owned();
                self.fn_index.get(&name).cloned()
            }
            "member_expression" => {
                let name = handler
                    .child_by_field_name("property")
                    .map(|n| self.text(n).to_owned())?;
                self.fn_index.get(&name).cloned()
            }
            "arrow_function" | "function_expression" | "function" => {
                let id = NodeId::new();
                let node = self.make_node(
                    id.clone(),
                    NodeKind::Function,
                    "<route handler>".to_owned(),
                    &[],
                    handler,
                );
                self.nodes.push(node);
                if let Some(body) = handler.child_by_field_name("body") {
                    // If this inline handler sits inside an already-visited
                    // named function, that function's own collect_calls pass
                    // doesn't stop at nested function boundaries and already
                    // misattributed calls in this body to itself. Drop those
                    // before re-collecting them under the handler's own scope.
                    let start = handler.start_position().row as u32 + 1;
                    let end = handler.end_position().row as u32 + 1;
                    self.edges
                        .retain(|e| e.line.is_none_or(|l| !(start..=end).contains(&l)));
                    self.collect_calls(body, &id);
                }
                Some(id)
            }
            _ => None,
        }
    }

    /// Extract the literal text of a `string` node, stripping the surrounding
    /// quote characters.
    fn string_literal_value(&self, node: TsNode<'_>) -> String {
        let raw = self.text(node);
        raw.trim_matches(|c| c == '\'' || c == '"' || c == '`')
            .to_owned()
    }
}

/// Returns true for TypeScript/JavaScript built-in type names.
fn is_builtin_ts_type(name: &str) -> bool {
    matches!(
        name,
        "string"
            | "number"
            | "boolean"
            | "void"
            | "any"
            | "unknown"
            | "never"
            | "null"
            | "undefined"
            | "object"
            | "symbol"
            | "bigint"
            | "Array"
            | "Object"
            | "Function"
            | "Promise"
            | "ReadonlyArray"
            | "Readonly"
            | "Partial"
            | "Required"
            | "Record"
            | "Pick"
            | "Omit"
            | "Exclude"
            | "Extract"
            | "NonNullable"
            | "ReturnType"
            | "InstanceType"
            | "Parameters"
            | "ConstructorParameters"
            | "ThisType"
            | "Map"
            | "Set"
            | "WeakMap"
            | "WeakSet"
            | "Iterator"
            | "IterableIterator"
            | "Generator"
            | "AsyncGenerator"
    )
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::{JavaScriptParser, TypeScriptParser};
    use crate::parser::LanguageParser;
    use gitcortex_core::schema::{EdgeKind, NodeKind};
    use std::path::Path;

    fn parse_ts(
        src: &str,
    ) -> (
        Vec<gitcortex_core::graph::Node>,
        Vec<gitcortex_core::graph::Edge>,
    ) {
        let r = TypeScriptParser::new_ts()
            .parse(Path::new("test.ts"), src)
            .unwrap();
        (r.nodes, r.edges)
    }

    #[allow(clippy::type_complexity)]
    fn parse_ts_full(
        src: &str,
    ) -> (
        Vec<gitcortex_core::graph::Node>,
        Vec<gitcortex_core::graph::Edge>,
        Vec<(gitcortex_core::graph::NodeId, String, u32)>,
        Vec<(gitcortex_core::graph::NodeId, String)>,
        Vec<(gitcortex_core::graph::NodeId, String)>,
        Vec<(gitcortex_core::graph::NodeId, String)>,
        Vec<(gitcortex_core::graph::NodeId, String)>,
    ) {
        let r = TypeScriptParser::new_ts()
            .parse(Path::new("test.ts"), src)
            .unwrap();
        (
            r.nodes,
            r.edges,
            r.deferred_calls,
            r.deferred_uses,
            r.deferred_implements,
            r.deferred_imports,
            r.deferred_inherits,
        )
    }

    fn parse_js(
        src: &str,
    ) -> (
        Vec<gitcortex_core::graph::Node>,
        Vec<gitcortex_core::graph::Edge>,
    ) {
        let r = JavaScriptParser::new()
            .parse(Path::new("test.js"), src)
            .unwrap();
        (r.nodes, r.edges)
    }

    #[test]
    fn parses_ts_function() {
        let (nodes, _) = parse_ts("function greet(name: string): string { return name; }");
        // Module node + Function node
        let fns: Vec<_> = nodes
            .iter()
            .filter(|n| n.kind == NodeKind::Function)
            .collect();
        assert_eq!(fns.len(), 1);
        assert_eq!(fns[0].name, "greet");
    }

    #[test]
    fn parses_ts_class_and_method() {
        let src = "class Person { greet(): string { return 'hi'; } }";
        let (nodes, edges) = parse_ts(src);
        let classes: Vec<_> = nodes
            .iter()
            .filter(|n| n.kind == NodeKind::Struct)
            .collect();
        let methods: Vec<_> = nodes
            .iter()
            .filter(|n| n.kind == NodeKind::Method)
            .collect();
        assert_eq!(classes.len(), 1);
        assert_eq!(methods.len(), 1);
        let contains: Vec<_> = edges
            .iter()
            .filter(|e| e.kind == EdgeKind::Contains)
            .collect();
        assert!(!contains.is_empty());
    }

    #[test]
    fn parses_ts_interface() {
        let (nodes, _) = parse_ts("interface Greeter { greet(): void; }");
        let ifaces: Vec<_> = nodes
            .iter()
            .filter(|n| n.kind == NodeKind::Interface)
            .collect();
        assert_eq!(ifaces.len(), 1);
        assert_eq!(ifaces[0].name, "Greeter");
    }

    #[test]
    fn parses_js_arrow_function() {
        let (nodes, _) = parse_js("const greet = (name) => name;");
        let fns: Vec<_> = nodes
            .iter()
            .filter(|n| n.kind == NodeKind::Function)
            .collect();
        assert_eq!(fns.len(), 1);
        assert_eq!(fns[0].name, "greet");
    }

    #[test]
    fn parses_function_nested_in_a_function_body() {
        // hono's compose.ts declares `async function dispatch` inside the body
        // of a returned arrow function; it was never indexed, so search and
        // find_callers could not see it at all.
        let src = "export const compose = () => {\n\
                   \x20 return (context) => {\n\
                   \x20   return dispatch(0)\n\
                   \x20   async function dispatch(i) { return i }\n\
                   \x20 }\n\
                   }";
        let (nodes, _) = parse_ts(src);
        let names: Vec<&str> = nodes.iter().map(|n| n.name.as_str()).collect();
        assert!(
            names.contains(&"dispatch"),
            "nested function declaration must be indexed, got {names:?}"
        );
    }

    #[test]
    fn nested_function_is_contained_by_its_parent() {
        let src = "function outer() { function inner() {} }";
        let (nodes, edges) = parse_ts(src);
        let outer = nodes.iter().find(|n| n.name == "outer").expect("outer");
        let inner = nodes.iter().find(|n| n.name == "inner").expect("inner");
        assert!(
            edges
                .iter()
                .any(|e| e.kind == EdgeKind::Contains && e.src == outer.id && e.dst == inner.id),
            "expected outer to contain inner"
        );
    }

    #[test]
    fn nested_function_qualified_name_includes_its_parent() {
        let src = "function outer() { function inner() {} }";
        let (nodes, _) = parse_ts(src);
        let inner = nodes.iter().find(|n| n.name == "inner").expect("inner");
        assert!(
            inner.qualified_name.contains("outer"),
            "nested function should be qualified by its parent, got {}",
            inner.qualified_name
        );
    }

    #[test]
    fn detects_ts_call_edges() {
        let src = "function caller() { callee(); }\nfunction callee() {}";
        let (_, edges) = parse_ts(src);
        let calls: Vec<_> = edges.iter().filter(|e| e.kind == EdgeKind::Calls).collect();
        assert_eq!(calls.len(), 1);
    }

    #[test]
    fn detects_ts_extends_implements() {
        let src = "interface Base {}\nclass Foo extends Base implements Base {}";
        let (_, _, _, _, implements, _, inherits) = parse_ts_full(src);
        let impl_bases: Vec<_> = implements.iter().filter(|(_, n)| n == "Base").collect();
        let inh_bases: Vec<_> = inherits.iter().filter(|(_, n)| n == "Base").collect();
        assert!(
            impl_bases.len() + inh_bases.len() >= 2,
            "expected extends (inherits) + implements edges to Base, implements={implements:?} inherits={inherits:?}"
        );
    }

    #[test]
    fn detects_ts_type_annotation_uses() {
        let src = "class MyService {}\nfunction process(svc: MyService): MyService { return svc; }";
        let (_, _, _, uses, ..) = parse_ts_full(src);
        let svc_uses: Vec<_> = uses.iter().filter(|(_, n)| n == "MyService").collect();
        assert!(
            svc_uses.len() >= 2,
            "expected Uses edges to MyService (param + return), got: {uses:?}"
        );
    }

    #[test]
    fn detects_ts_named_imports() {
        let src = "import { Component, Injectable } from '@angular/core';\nfunction foo() {}";
        let (_, _, _, _, _, imports, ..) = parse_ts_full(src);
        assert!(
            imports.iter().any(|(_, n)| n == "Component"),
            "expected import 'Component', got: {imports:?}"
        );
        assert!(
            imports.iter().any(|(_, n)| n == "Injectable"),
            "expected import 'Injectable', got: {imports:?}"
        );
    }

    #[test]
    fn module_node_is_emitted() {
        let (nodes, _) = parse_ts("const x = 1;");
        let modules: Vec<_> = nodes
            .iter()
            .filter(|n| n.kind == NodeKind::Module)
            .collect();
        assert_eq!(modules.len(), 1);
        assert_eq!(modules[0].name, "test");
    }

    #[test]
    fn detects_express_routes_with_named_handlers() {
        let src = "\
            const express = require('express');\n\
            const app = express();\n\
            function listUsers(req, res) { res.send([]); }\n\
            function createUser(req, res) { res.send({}); }\n\
            function getUser(req, res) { res.send({}); }\n\
            app.get('/users', listUsers);\n\
            app.post('/users', createUser);\n\
            app.get('/users/:id', getUser);\n\
            ";
        let (nodes, edges) = parse_js(src);

        let routes: Vec<_> = nodes.iter().filter(|n| n.kind == NodeKind::Route).collect();
        assert_eq!(routes.len(), 3, "expected 3 routes, got {routes:?}");
        assert!(routes.iter().any(|r| r.name == "GET /users"));
        assert!(routes.iter().any(|r| r.name == "POST /users"));
        assert!(routes.iter().any(|r| r.name == "GET /users/:id"));

        let handled_by: Vec<_> = edges
            .iter()
            .filter(|e| e.kind == EdgeKind::HandledBy)
            .collect();
        assert_eq!(
            handled_by.len(),
            3,
            "expected each route linked to its handler, got {handled_by:?}"
        );

        let list_users = nodes
            .iter()
            .find(|n| n.name == "listUsers")
            .expect("listUsers fn node");
        let get_users_route = routes
            .iter()
            .find(|r| r.name == "GET /users")
            .expect("GET /users route");
        assert!(
            handled_by
                .iter()
                .any(|e| e.src == get_users_route.id && e.dst == list_users.id),
            "expected GET /users route HandledBy listUsers"
        );
    }

    #[test]
    fn detects_express_router_with_middleware_and_inline_handler() {
        let src = "\
            const router = require('express').Router();\n\
            function auth(req, res, next) { next(); }\n\
            router.put('/users/:id', auth, (req, res) => { res.send({}); });\n\
            ";
        let (nodes, edges) = parse_js(src);

        let routes: Vec<_> = nodes.iter().filter(|n| n.kind == NodeKind::Route).collect();
        assert_eq!(routes.len(), 1, "expected 1 route, got {routes:?}");
        assert_eq!(routes[0].name, "PUT /users/:id");

        // Middleware args are ignored; the last argument (inline arrow) is the
        // handler and gets a synthetic Function node linked via HandledBy.
        let handled = edges
            .iter()
            .find(|e| e.kind == EdgeKind::HandledBy && e.src == routes[0].id)
            .expect("route linked to a handler");
        let handler_node = nodes
            .iter()
            .find(|n| n.id == handled.dst)
            .expect("handler node exists");
        assert_eq!(handler_node.kind, NodeKind::Function);
    }
}
