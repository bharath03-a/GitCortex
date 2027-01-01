//! Types of method call receivers that the source states: `x.m()` and
//! `this.x.m()` where `x` is a parameter, a local variable, a field of the
//! class, or a record component. Everything unclear gets no type.
use std::{
    collections::{HashMap, HashSet},
    rc::Rc,
};

use gitcortex_core::resolution::java_receiver_target;
use tree_sitter::Node as TsNode;

/// Longer type paths are not used: each call repeats its path.
const MAX_PATH_BYTES: usize = 256;

/// Package directory and type, like `com/x/Outer.Inner`. `None` for a name
/// that is known, but not as one named type.
type TypePath = Option<Rc<str>>;

/// Call targets by the ID of their `method_invocation` node.
pub(super) type Targets = HashMap<usize, String>;

/// Names declared in one class, method or block.
#[derive(Default)]
struct Scope<'src> {
    variables: HashMap<&'src str, TypePath>,
    types: HashMap<&'src str, TypePath>,
    class: Option<Class>,
}

struct Class {
    path: TypePath,
    /// A supertype may have a field that hides a variable further out.
    has_supertype: bool,
}

struct Receivers<'src> {
    source: &'src [u8],
    /// Package directory with a `/` behind it, empty for the default package.
    package: String,
    imports: HashMap<&'src str, TypePath>,
    /// Names bound by patterns. Such a variable can hide a field, or a variable
    /// outside a local class, even behind its statement
    /// (`if (!(o instanceof T x)) return;`).
    pattern_names: HashSet<&'src str>,
    scopes: Vec<Scope<'src>>,
    targets: Targets,
}

pub(super) fn targets(program: TsNode<'_>, source: &[u8]) -> Targets {
    let mut receivers = Receivers {
        source,
        package: String::new(),
        imports: HashMap::new(),
        pattern_names: HashSet::new(),
        scopes: Vec::new(),
        targets: HashMap::new(),
    };
    for child in children(program) {
        match child.kind() {
            "package_declaration" => receivers.note_package(child),
            "import_declaration" => receivers.note_import(child),
            _ => {}
        }
    }
    receivers.note_pattern_names(program);
    receivers.visit_children(program);
    receivers.targets
}

fn children(node: TsNode<'_>) -> Vec<TsNode<'_>> {
    let mut cursor = node.walk();
    node.named_children(&mut cursor).collect()
}

fn child_of_kind<'t>(node: TsNode<'t>, kinds: &[&str]) -> Option<TsNode<'t>> {
    children(node)
        .into_iter()
        .find(|child| kinds.contains(&child.kind()))
}

fn is_type_declaration(node: TsNode<'_>) -> bool {
    matches!(
        node.kind(),
        "class_declaration"
            | "interface_declaration"
            | "enum_declaration"
            | "record_declaration"
            | "annotation_type_declaration"
    )
}

fn is_type_name(segment: &str) -> bool {
    segment.chars().next().is_some_and(char::is_uppercase)
}

/// Path for the full name of a type. Packages are told from types by their
/// lower-case names, as in any Java code style.
fn full_type_path(segments: &[&str]) -> TypePath {
    let (last, _) = segments.split_last()?;
    let first_type = segments
        .iter()
        .position(|segment| is_type_name(segment))
        .unwrap_or(segments.len() - 1);
    let (package, types) = segments.split_at(first_type);
    if last.is_empty() {
        return None;
    }
    let slash = if package.is_empty() { "" } else { "/" };
    short_path(format!("{}{slash}{}", package.join("/"), types.join(".")))
}

fn short_path(path: String) -> TypePath {
    (path.len() <= MAX_PATH_BYTES).then(|| Rc::from(path))
}

impl<'src> Receivers<'src> {
    fn text(&self, node: TsNode<'_>) -> &'src str {
        node.utf8_text(self.source).unwrap_or_default()
    }

    /// `a.b.C` without comments and white space between the names.
    fn dotted_name(&self, node: TsNode<'_>) -> Vec<&'src str> {
        match node.kind() {
            "identifier" | "type_identifier" => vec![self.text(node)],
            "scoped_identifier" | "scoped_type_identifier" | "generic_type" => children(node)
                .into_iter()
                .flat_map(|child| self.dotted_name(child))
                .collect(),
            _ => Vec::new(),
        }
    }

    fn note_package(&mut self, declaration: TsNode<'_>) {
        if let Some(name) = child_of_kind(declaration, &["identifier", "scoped_identifier"]) {
            self.package = self.dotted_name(name).join("/") + "/";
        }
    }

    fn note_import(&mut self, declaration: TsNode<'_>) {
        let Some(name) = child_of_kind(declaration, &["identifier", "scoped_identifier"]) else {
            return;
        };
        if child_of_kind(declaration, &["asterisk"]).is_some() {
            return;
        }
        let segments = self.dotted_name(name);
        let Some(last) = segments.last().copied() else {
            return;
        };
        let mut cursor = declaration.walk();
        let is_static = declaration
            .children(&mut cursor)
            .any(|child| child.kind() == "static");
        // A static import may name a method or field next to a type.
        let path = (!is_static).then(|| full_type_path(&segments)).flatten();
        self.imports
            .entry(last)
            .and_modify(|known| {
                if *known != path {
                    *known = None;
                }
            })
            .or_insert(path);
    }

    fn note_pattern_names(&mut self, node: TsNode<'_>) {
        if node.kind() == "instanceof_expression" {
            if let Some(name) = node.child_by_field_name("name") {
                let name = self.text(name);
                self.pattern_names.insert(name);
            }
        }
        let is_pattern = matches!(
            node.kind(),
            "type_pattern" | "record_pattern" | "record_pattern_component"
        );
        for child in children(node) {
            if is_pattern && child.kind() == "identifier" {
                let name = self.text(child);
                self.pattern_names.insert(name);
            }
            self.note_pattern_names(child);
        }
    }

    // ── Names in scope ────────────────────────────────────────────────────────

    fn bind(&mut self, name: Option<TsNode<'_>>, path: TypePath) {
        let Some(name) = name.map(|name| self.text(name)) else {
            return;
        };
        if let Some(scope) = self.scopes.last_mut() {
            scope.variables.insert(name, path);
        }
    }

    /// Bind the variables one by one, each behind its own initializer when
    /// `visit_values` is set.
    fn bind_declarators(&mut self, declaration: TsNode<'_>, visit_values: bool) {
        let path = self.type_path(declaration.child_by_field_name("type"));
        for declarator in children(declaration) {
            if declarator.kind() == "variable_declarator" {
                if visit_values {
                    self.visit_children(declarator);
                }
                self.bind_declared(declarator, path.clone());
            }
        }
    }

    /// Bind the `name` of a declaration, which is an array with `dimensions`.
    fn bind_declared(&mut self, declaration: TsNode<'_>, path: TypePath) {
        let is_array = declaration.child_by_field_name("dimensions").is_some();
        self.bind(
            declaration.child_by_field_name("name"),
            path.filter(|_| !is_array),
        );
    }

    fn bind_parameters(&mut self, parameters: TsNode<'_>) {
        if parameters.kind() == "identifier" {
            return self.bind(Some(parameters), None);
        }
        for parameter in children(parameters) {
            match parameter.kind() {
                "identifier" => self.bind(Some(parameter), None),
                "formal_parameter" => {
                    let path = self.type_path(parameter.child_by_field_name("type"));
                    self.bind_declared(parameter, path);
                }
                "spread_parameter" => {
                    if let Some(name) = child_of_kind(parameter, &["variable_declarator"]) {
                        self.bind_declared(name, None);
                    }
                }
                _ => {}
            }
        }
    }

    fn bind_type_parameters(&mut self, declaration: TsNode<'_>) {
        let Some(parameters) = declaration.child_by_field_name("type_parameters") else {
            return;
        };
        for parameter in children(parameters) {
            if let Some(name) = child_of_kind(parameter, &["type_identifier", "identifier"]) {
                let name = self.text(name);
                if let Some(scope) = self.scopes.last_mut() {
                    scope.types.insert(name, None);
                }
            }
        }
    }

    fn type_path(&self, node: Option<TsNode<'_>>) -> TypePath {
        let node = node?;
        if node.kind() == "annotated_type" {
            return self.type_path(children(node).into_iter().last());
        }
        let segments = self.dotted_name(node);
        let (first, rest) = segments.split_first()?;
        let in_scope = self.scopes.iter().rev().find_map(|s| s.types.get(first));
        let base = match in_scope.or_else(|| self.imports.get(first)) {
            Some(known) => known.clone()?,
            None if *first == "var" => return None,
            None if rest.is_empty() || is_type_name(first) => {
                short_path(format!("{}{first}", self.package))?
            }
            None => return full_type_path(&segments),
        };
        if rest.is_empty() {
            return Some(base);
        }
        short_path(format!("{base}.{}", rest.join(".")))
    }

    fn variable(&self, name: &str) -> TypePath {
        let mut is_local = true;
        for scope in self.scopes.iter().rev() {
            is_local &= scope.class.is_none();
            if let Some(path) = scope.variables.get(name) {
                let is_hidden = !is_local && self.pattern_names.contains(name);
                return path.clone().filter(|_| !is_hidden);
            }
            if scope.class.as_ref().is_some_and(|c| c.has_supertype) {
                return None;
            }
        }
        None
    }

    fn own_field(&self, name: &str) -> TypePath {
        let class = self.scopes.iter().rev().find(|s| s.class.is_some())?;
        class.variables.get(name)?.clone()
    }

    // ── Walk ──────────────────────────────────────────────────────────────────

    fn visit_children(&mut self, node: TsNode<'_>) {
        for child in children(node) {
            self.visit(child);
        }
    }

    fn visit_field(&mut self, node: TsNode<'_>, field: &str) {
        if let Some(child) = node.child_by_field_name(field) {
            self.visit(child);
        }
    }

    fn in_scope(&mut self, visit: impl FnOnce(&mut Self)) {
        self.scopes.push(Scope::default());
        visit(self);
        self.scopes.pop();
    }

    fn visit(&mut self, node: TsNode<'_>) {
        match node.kind() {
            _ if is_type_declaration(node) => self.visit_type(node),
            // Of an anonymous class or an enum constant.
            "class_body" => self.visit_class_body(node, None, true, None),
            "method_declaration" | "constructor_declaration" | "lambda_expression" => {
                self.in_scope(|this| {
                    this.bind_type_parameters(node);
                    if let Some(parameters) = node.child_by_field_name("parameters") {
                        this.bind_parameters(parameters);
                    }
                    this.visit_field(node, "body");
                });
            }
            "block" | "constructor_body" | "for_statement" | "switch_block" => {
                self.in_scope(|this| this.visit_children(node));
            }
            "enhanced_for_statement" => {
                self.visit_field(node, "value");
                self.in_scope(|this| {
                    let path = this.type_path(node.child_by_field_name("type"));
                    this.bind_declared(node, path);
                    this.visit_field(node, "body");
                });
            }
            "try_with_resources_statement" => {
                self.in_scope(|this| {
                    this.visit_field(node, "resources");
                    this.visit_field(node, "body");
                });
                for child in children(node) {
                    if matches!(child.kind(), "catch_clause" | "finally_clause") {
                        self.visit(child);
                    }
                }
            }
            "resource" => {
                self.visit_children(node);
                let path = self.type_path(node.child_by_field_name("type"));
                self.bind_declared(node, path);
            }
            "catch_clause" => self.visit_catch(node),
            "local_variable_declaration" => self.bind_declarators(node, true),
            "method_invocation" => {
                if let Some(target) = self.target(node) {
                    self.targets.insert(node.id(), target);
                }
                self.visit_children(node);
            }
            _ => self.visit_children(node),
        }
    }

    fn visit_catch(&mut self, node: TsNode<'_>) {
        self.in_scope(|this| {
            if let Some(parameter) = child_of_kind(node, &["catch_formal_parameter"]) {
                let types = child_of_kind(parameter, &["catch_type"]).map(children);
                let path = match types.as_deref() {
                    Some([only]) => this.type_path(Some(*only)),
                    _ => None,
                };
                this.bind_declared(parameter, path);
            }
            this.visit_field(node, "body");
        });
    }

    fn visit_type(&mut self, node: TsNode<'_>) {
        let Some(name) = node.child_by_field_name("name").map(|n| self.text(n)) else {
            return;
        };
        let path = match self.scopes.last_mut() {
            None => short_path(format!("{}{name}", self.package)),
            Some(Scope {
                class: Some(class), ..
            }) => class
                .path
                .as_ref()
                .and_then(|outer| short_path(format!("{outer}.{name}"))),
            // A class in a method cannot be named in a target.
            Some(block) => {
                block.types.insert(name, None);
                None
            }
        };
        let supertypes = ["superclass", "super_interfaces", "extends_interfaces"];
        let has_supertype = child_of_kind(node, &supertypes).is_some();
        if let Some(body) = node.child_by_field_name("body") {
            self.visit_class_body(body, path, has_supertype, Some(node));
        }
    }

    fn visit_class_body(
        &mut self,
        body: TsNode<'_>,
        path: TypePath,
        has_supertype: bool,
        declaration: Option<TsNode<'_>>,
    ) {
        // The members of an enum follow its constants, one level down.
        let members: Vec<TsNode<'_>> = children(body)
            .into_iter()
            .flat_map(|child| match child.kind() {
                "enum_body_declarations" => children(child),
                _ => vec![child],
            })
            .collect();
        let types = members
            .iter()
            .filter(|member| is_type_declaration(**member))
            .filter_map(|member| member.child_by_field_name("name"))
            .map(|name| {
                let name = self.text(name);
                let outer = path.as_ref();
                let member = outer.and_then(|outer| short_path(format!("{outer}.{name}")));
                (name, member)
            })
            .collect();
        self.scopes.push(Scope {
            variables: HashMap::new(),
            types,
            class: Some(Class {
                path,
                has_supertype,
            }),
        });
        if let Some(declaration) = declaration {
            self.bind_type_parameters(declaration);
            if let Some(components) = declaration.child_by_field_name("parameters") {
                self.bind_parameters(components);
            }
        }
        for member in &members {
            match member.kind() {
                "field_declaration" | "constant_declaration" => {
                    self.bind_declarators(*member, false)
                }
                "enum_constant" => self.bind(member.child_by_field_name("name"), None),
                _ => {}
            }
        }
        for member in members {
            self.visit(member);
        }
        self.scopes.pop();
    }

    fn target(&self, call: TsNode<'_>) -> Option<String> {
        let object = call.child_by_field_name("object")?;
        let path = match object.kind() {
            "identifier" => self.variable(self.text(object))?,
            "field_access" if object.child_by_field_name("object")?.kind() == "this" => {
                self.own_field(self.text(object.child_by_field_name("field")?))?
            }
            _ => return None,
        };
        let method = self.text(call.child_by_field_name("name")?);
        let arguments = children(call.child_by_field_name("arguments")?);
        let arity = arguments
            .iter()
            .filter(|argument| !argument.kind().ends_with("comment"))
            .count();
        Some(java_receiver_target(&path, arity, method))
    }
}
