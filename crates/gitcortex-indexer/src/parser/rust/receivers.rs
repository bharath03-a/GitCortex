//! Types that the source states for the receiver of a method call. A call on
//! one becomes a path target, which the resolver confirms only when exactly one
//! definition has that path. Everything else stays a name-only call.

use std::{
    collections::{HashMap, HashSet},
    ops::Range,
};

use gitcortex_core::{graph::NodeId, resolution::rust_receiver_target};
use tree_sitter::Node as TsNode;

use super::{
    super::{nesting::with_stack, rust_self_calls::is_std_trait_method},
    FileVisitor, RustScopeImports,
};

/// Every call repeats the path of its receiver's type.
pub(crate) const MAX_PATH_BYTES: usize = 256;
const MAX_FIELDS: usize = 4;

#[derive(Clone, Copy, PartialEq, Eq)]
enum TypeArgs {
    /// None but lifetimes.
    None,
    /// Not written, as in `T { .. }`.
    Omitted,
    Given,
}

#[derive(Clone, Copy)]
pub(super) struct TypeRef {
    /// Interned canonical path.
    path: usize,
    args: TypeArgs,
}

struct StructDef<'src> {
    generic: bool,
    /// `None` for a field without a usable type or with several declarations.
    fields: HashMap<&'src str, Option<TypeRef>>,
}

struct ReceiverCall<'src> {
    caller_id: NodeId,
    base: TypeRef,
    fields: Vec<&'src str>,
    method: &'src str,
    line: u32,
}

#[derive(Default)]
pub(super) struct Receivers<'src> {
    paths: HashMap<String, usize>,
    /// `None` when the path is declared more than once.
    structs: HashMap<usize, Option<StructDef<'src>>>,
    traits: HashSet<usize>,
    /// Macros that this file defines.
    macros: HashSet<&'src str>,
    /// Methods of the impls in this file, with the path of their type.
    methods: HashSet<(usize, &'src str)>,
    /// Methods with a default body: a type has them without defining them.
    trait_defaults: HashSet<&'src str>,
    calls: Vec<ReceiverCall<'src>>,
    /// Type of the impl block being visited.
    self_type: Option<TypeRef>,
    /// Type parameters of the impl or trait being visited.
    outer_generics: HashSet<&'src str>,
    /// Variables of the function being visited, with the bytes they reach.
    variables: Variables<'src>,
}

pub(super) type Variables<'src> = HashMap<&'src str, (TypeRef, Range<usize>)>;

/// What `self` and the type parameters meant outside an impl or trait.
pub(super) type OuterTypes<'src> = (Option<TypeRef>, HashSet<&'src str>);

struct TypedLet<'src, 'tree> {
    name: &'src str,
    ty: TsNode<'tree>,
    args_written: bool,
    scope: Range<usize>,
}

#[derive(Default)]
struct Bindings<'src, 'tree> {
    count: HashMap<&'src str, usize>,
    parameters: Vec<(&'src str, TsNode<'tree>)>,
    lets: Vec<TypedLet<'src, 'tree>>,
    /// Names that the body declares or imports.
    body_names: HashSet<&'src str>,
    body_glob: bool,
}

impl<'src> Receivers<'src> {
    pub(super) fn new(source: &'src str) -> Self {
        let name = |rest: &'src str| {
            let rest = rest.trim_start();
            let end = rest.find(|c: char| !c.is_alphanumeric() && c != '_');
            &rest[..end.unwrap_or(rest.len())]
        };
        Self {
            macros: source.split("macro_rules!").skip(1).map(name).collect(),
            ..Self::default()
        }
    }

    fn intern(&mut self, path: String) -> usize {
        let next = self.paths.len();
        *self.paths.entry(path).or_insert(next)
    }

    /// An item inside a body does not see the variables around it.
    pub(super) fn take_variables(&mut self) -> Variables<'src> {
        std::mem::take(&mut self.variables)
    }

    pub(super) fn restore_variables(&mut self, variables: Variables<'src>) {
        self.variables = variables;
    }

    fn type_of(&self, call: &ReceiverCall<'src>) -> Option<usize> {
        if self.trait_defaults.contains(call.method) {
            return None;
        }
        let field = |ty: TypeRef, name: &&'src str| {
            let def = self.structs.get(&ty.path)?.as_ref()?;
            *def.fields.get(name)?
        };
        let ty = call.fields.iter().try_fold(call.base, field)?;
        let declared = self.structs.get(&ty.path);
        // Another file with the type's path then holds another type: a
        // package's library and binary crates share one directory.
        if declared.is_some() && !self.methods.contains(&(ty.path, call.method)) {
            return None;
        }
        let generic = match declared {
            Some(Some(def)) => def.generic,
            Some(None) => true,
            None => ty.args == TypeArgs::Omitted,
        };
        (ty.args != TypeArgs::Given && !generic && !self.traits.contains(&ty.path))
            .then_some(ty.path)
    }

    /// `imported` holds names that this file imports. The resolver confirms a
    /// unique method of such a name without a type, so those stay as they are.
    pub(super) fn resolve_into(
        mut self,
        imported: &[(NodeId, String)],
        deferred_calls: &mut Vec<(NodeId, String, u32)>,
    ) {
        let imported: HashSet<&str> = imported.iter().map(|(_, name)| name.as_str()).collect();
        let calls = std::mem::take(&mut self.calls);
        let mut paths = vec![""; self.paths.len()];
        for (path, index) in &self.paths {
            paths[*index] = path;
        }
        deferred_calls.extend(calls.into_iter().map(|call| {
            let target = match self
                .type_of(&call)
                .filter(|_| !imported.contains(call.method))
            {
                Some(path) => rust_receiver_target(paths[path], call.method),
                None => call.method.to_owned(),
            };
            (call.caller_id, target, call.line)
        }));
    }
}

impl<'src> FileVisitor<'src> {
    /// Record `receiver.m()` when the receiver may have a stated type.
    pub(super) fn receiver_call(
        &mut self,
        call_expr: TsNode<'_>,
        caller_id: &NodeId,
        line: u32,
    ) -> bool {
        let Some((base, fields, method)) = self.receiver(call_expr) else {
            return false;
        };
        self.receivers.calls.push(ReceiverCall {
            caller_id: caller_id.clone(),
            base,
            fields,
            method,
            line,
        });
        true
    }

    fn receiver(&self, call_expr: TsNode<'_>) -> Option<(TypeRef, Vec<&'src str>, &'src str)> {
        let mut function = call_expr.child_by_field_name("function")?;
        if function.kind() == "generic_function" {
            function = function.child_by_field_name("function")?;
        }
        if function.kind() != "field_expression" {
            return None;
        }
        let method = self.text(function.child_by_field_name("field")?);
        if is_std_trait_method(method) {
            return None;
        }
        let mut fields = Vec::new();
        let mut value = function.child_by_field_name("value")?;
        while value.kind() == "field_expression" {
            if fields.len() == MAX_FIELDS {
                return None;
            }
            fields.push(self.text(value.child_by_field_name("field")?));
            value = value.child_by_field_name("value")?;
        }
        fields.reverse();
        let base = match value.kind() {
            "identifier" => {
                let (ty, scope) = self.receivers.variables.get(self.plain_name(value))?;
                scope.contains(&value.start_byte()).then_some(*ty)?
            }
            "self" => self.self_caller.and(self.receivers.self_type)?,
            _ => return None,
        };
        Some((base, fields, method))
    }

    /// The named type behind any references, if the source settles its path.
    fn type_ref(&mut self, node: TsNode<'_>, generics: &HashSet<&'src str>) -> Option<TypeRef> {
        let mut node = node;
        while node.kind() == "reference_type" {
            node = node.child_by_field_name("type")?;
        }
        let mut args = TypeArgs::None;
        if node.kind() == "generic_type" {
            let mut cursor = node.walk();
            let only_lifetimes = node
                .child_by_field_name("type_arguments")?
                .named_children(&mut cursor)
                .all(|arg| arg.kind() == "lifetime");
            if !only_lifetimes {
                args = TypeArgs::Given;
            }
            node = node.child_by_field_name("type")?;
        }
        let path = match node.kind() {
            "type_identifier" => match self.text(node) {
                "Self" => return self.receivers.self_type,
                name => vec![name.to_owned()],
            },
            "scoped_type_identifier" | "scoped_identifier" => {
                if self.text(node).starts_with("::") {
                    return None;
                }
                let mut path = self.extract_scoped_path(node.child_by_field_name("path")?)?;
                path.push(self.text(node.child_by_field_name("name")?).to_owned());
                path
            }
            _ => return None,
        };
        let first = path.first()?.as_str();
        if first == "Self"
            || generics.contains(first)
            || self.receivers.outer_generics.contains(first)
        {
            return None;
        }
        let path = self.canonical_type_path(path)?.join("::");
        (path.len() <= MAX_PATH_BYTES).then(|| TypeRef {
            path: self.receivers.intern(path),
            args,
        })
    }

    fn canonical_type_path(&self, path: Vec<String>) -> Option<Vec<String>> {
        let imports = &self.current_imports;
        let first = path.first()?;
        let imported_and_declared =
            imports.bindings.contains_key(first) && imports.local_items.contains(first);
        if imported_and_declared || imports.conflicts.contains(first) {
            return None;
        }
        if let Some(bound) = imports.bindings.get(first) {
            let rest = path.into_iter().skip(1);
            return Some(bound.iter().cloned().chain(rest).collect());
        }
        let known = path.len() > 1 || imports.local_items.contains(first);
        known
            .then(|| self.normalize_rust_path(path, &self.mod_scope, &imports.local_items))
            .flatten()
    }

    fn type_parameters(&self, item: TsNode<'_>) -> HashSet<&'src str> {
        let Some(params) = item.child_by_field_name("type_parameters") else {
            return HashSet::new();
        };
        let mut cursor = params.walk();
        params
            .named_children(&mut cursor)
            .filter(|param| param.kind() != "lifetime_parameter")
            .map(|param| self.plain_name(param.child_by_field_name("name").unwrap_or(param)))
            .collect()
    }

    /// Enter an impl (or a trait, whose `Self` is not one type).
    pub(super) fn enter_types(&mut self, item: TsNode<'_>) -> OuterTypes<'src> {
        let generics = self.type_parameters(item);
        let outer_generics = std::mem::replace(&mut self.receivers.outer_generics, generics);
        let outer_self = self.receivers.self_type.take();
        self.receivers.self_type = item
            .child_by_field_name("type")
            .and_then(|ty| self.type_ref(ty, &HashSet::new()));
        (outer_self, outer_generics)
    }

    pub(super) fn leave_types(&mut self, (self_type, generics): OuterTypes<'src>) {
        self.receivers.self_type = self_type;
        self.receivers.outer_generics = generics;
    }

    fn declared_path(&mut self, name: &str) -> usize {
        let path = Self::qualified(&self.mod_scope, name);
        self.receivers.intern(path)
    }

    pub(super) fn declare_method(&mut self, type_name: &str, function: TsNode<'_>) {
        let path = self.declared_path(type_name);
        if let Some(name) = function.child_by_field_name("name") {
            self.receivers.methods.insert((path, self.text(name)));
        }
    }

    pub(super) fn declare_trait(&mut self, body: TsNode<'_>, name: &str) {
        let path = self.declared_path(name);
        self.receivers.traits.insert(path);
        let mut cursor = body.walk();
        for method in body.named_children(&mut cursor) {
            if let ("function_item", Some(name)) =
                (method.kind(), method.child_by_field_name("name"))
            {
                self.receivers.trait_defaults.insert(self.text(name));
            }
        }
    }

    pub(super) fn declare_struct(&mut self, item: TsNode<'_>, name: &str) {
        let generics = self.type_parameters(item);
        let path = self.declared_path(name);
        let mut fields = HashMap::new();
        if let Some(body) = item.child_by_field_name("body") {
            let mut cursor = body.walk();
            for field in body.named_children(&mut cursor) {
                if field.kind() != "field_declaration" {
                    continue;
                }
                let (Some(name), Some(ty)) = (
                    field.child_by_field_name("name"),
                    field.child_by_field_name("type"),
                ) else {
                    continue;
                };
                let ty = self.type_ref(ty, &generics);
                fields
                    .entry(self.text(name))
                    .and_modify(|known| *known = None)
                    .or_insert(ty);
            }
        }
        let def = StructDef {
            generic: !generics.is_empty(),
            fields,
        };
        self.receivers
            .structs
            .entry(path)
            .and_modify(|known| *known = None)
            .or_insert(Some(def));
    }

    /// Find the variables of `function` that have one binding with a stated
    /// type. Must run before the body's imports are added.
    pub(super) fn enter_variables(&mut self, function: TsNode<'_>) {
        let bindings = self.bindings(function);
        let generics = self.type_parameters(function);
        let once = |name: &str| bindings.count.get(name) == Some(&1);
        let mut variables = HashMap::new();
        for (name, ty) in &bindings.parameters {
            if once(name) {
                let ty = self.type_ref(*ty, &generics);
                variables.extend(ty.map(|ty| (*name, (ty, function.byte_range()))));
            }
        }
        for TypedLet {
            name,
            ty,
            args_written,
            scope,
        } in bindings.lets
        {
            let shadowed = bindings.body_glob
                || self
                    .leading_name(ty)
                    .is_none_or(|first| bindings.body_names.contains(first));
            if !once(name) || shadowed {
                continue;
            }
            variables.extend(self.type_ref(ty, &generics).map(|ty| {
                let args = match ty.args {
                    TypeArgs::None if !args_written => TypeArgs::Omitted,
                    args => args,
                };
                (name, (TypeRef { args, ..ty }, scope))
            }));
        }
        self.receivers.variables = variables;
    }

    /// First segment of a type's path, behind references.
    fn leading_name(&self, ty: TsNode<'_>) -> Option<&'src str> {
        let mut node = ty;
        loop {
            node = match node.kind() {
                "reference_type" | "generic_type" => node.child_by_field_name("type")?,
                "scoped_type_identifier" | "scoped_identifier" => {
                    node.child_by_field_name("path")?
                }
                _ => return Some(self.text(node)),
            };
        }
    }

    fn bindings<'tree>(&self, function: TsNode<'tree>) -> Bindings<'src, 'tree> {
        let mut found = Bindings::default();
        // With whether the node is inside a nested item.
        let mut stack = vec![(function, false)];
        while let Some((node, nested)) = stack.pop() {
            let is_root = node.id() == function.id();
            match node.kind() {
                "parameter" | "let_declaration" | "for_expression" | "let_condition" => {
                    if let Some(pattern) = node.child_by_field_name("pattern") {
                        self.bind_all(pattern, &mut found.count);
                        if node.kind() == "let_declaration" && !nested {
                            found.lets.extend(self.typed_let(node, pattern));
                        }
                    }
                }
                "closure_parameters" => {
                    let mut cursor = node.walk();
                    for pattern in node.named_children(&mut cursor) {
                        // Visited on its own, without its type.
                        if pattern.kind() != "parameter" {
                            self.bind_all(pattern, &mut found.count);
                        }
                    }
                }
                "match_arm" => {
                    if let Some(pattern) = node.child_by_field_name("pattern") {
                        let guard = pattern.child_by_field_name("condition").map(|c| c.id());
                        let mut cursor = pattern.walk();
                        for part in pattern.named_children(&mut cursor) {
                            if Some(part.id()) != guard {
                                self.bind_all(part, &mut found.count);
                            }
                        }
                    }
                }
                // A macro in statement position can expand to a `let`.
                "block" | "expression_statement" => {
                    let mut cursor = node.walk();
                    for child in node.named_children(&mut cursor) {
                        if child.kind() == "macro_invocation" && !self.is_expression_macro(child) {
                            self.bind_all(child, &mut found.count);
                        }
                    }
                }
                "use_declaration" => {
                    found.body_glob |= Self::contains_wildcard(node);
                    self.collect_names_into(node, &mut found.body_names);
                }
                "function_item" if is_root => found.parameters = self.typed_parameters(node),
                "function_item" | "const_item" | "static_item" | "struct_item" | "enum_item"
                | "union_item" | "trait_item" | "type_item" | "mod_item" => {
                    if let Some(name) = node.child_by_field_name("name") {
                        found.body_names.insert(self.plain_name(name));
                        *found.count.entry(self.plain_name(name)).or_default() += 1;
                    }
                }
                _ => {}
            }
            let inside_item = nested || (!is_root && node.kind().ends_with("_item"));
            let mut cursor = node.walk();
            stack.extend(
                node.named_children(&mut cursor)
                    .map(|child| (child, inside_item)),
            );
        }
        found
    }

    fn typed_parameters<'tree>(&self, function: TsNode<'tree>) -> Vec<(&'src str, TsNode<'tree>)> {
        let Some(parameters) = function.child_by_field_name("parameters") else {
            return Vec::new();
        };
        let mut cursor = parameters.walk();
        parameters
            .named_children(&mut cursor)
            .filter(|parameter| parameter.kind() == "parameter")
            .filter_map(|parameter| {
                let pattern = parameter.child_by_field_name("pattern")?;
                let ty = parameter.child_by_field_name("type")?;
                (pattern.kind() == "identifier").then(|| (self.plain_name(pattern), ty))
            })
            .collect()
    }

    fn typed_let<'tree>(
        &self,
        declaration: TsNode<'tree>,
        pattern: TsNode<'_>,
    ) -> Option<TypedLet<'src, 'tree>> {
        if pattern.kind() != "identifier" {
            return None;
        }
        let (ty, args_written) = match declaration.child_by_field_name("type") {
            Some(ty) => (ty, true),
            None => {
                let value = declaration
                    .child_by_field_name("value")
                    .filter(|value| value.kind() == "struct_expression")?;
                (value.child_by_field_name("name")?, false)
            }
        };
        Some(TypedLet {
            name: self.plain_name(pattern),
            ty,
            args_written,
            scope: declaration.end_byte()..declaration.parent()?.end_byte(),
        })
    }

    /// `r#a` and `a` are one name.
    fn plain_name(&self, node: TsNode<'_>) -> &'src str {
        let text = self.text(node);
        text.strip_prefix("r#").unwrap_or(text)
    }

    /// Names in one scope that a `cfg` may hand over to a glob import, or that
    /// a leading `::` takes from another crate than this module's item.
    pub(super) fn unclear_names(&self, items: &[TsNode<'_>]) -> HashSet<&'src str> {
        let mut unclear = HashSet::new();
        let is_use = |item: &TsNode<'_>| item.kind() == "use_declaration";
        let glob = items
            .iter()
            .any(|item| is_use(item) && Self::contains_wildcard(*item));
        for item in items {
            let under_cfg = glob && Self::outer_attributes(*item).any(|a| self.is_cfg(a));
            if is_use(item) {
                let argument = item.child_by_field_name("argument");
                if under_cfg || argument.is_some_and(|a| self.text(a).starts_with("::")) {
                    self.collect_names_into(*item, &mut unclear);
                }
            } else if under_cfg {
                let name = item.child_by_field_name("name");
                unclear.extend(name.map(|name| self.text(name)));
            }
        }
        unclear
    }

    fn is_cfg(&self, attribute: TsNode<'_>) -> bool {
        let text = self.text(attribute);
        text.trim_start_matches(['#', '[', ' ']).starts_with("cfg")
    }

    /// Count every identifier below `node`: more than its bindings, never less.
    fn bind_all(&self, node: TsNode<'_>, count: &mut HashMap<&'src str, usize>) {
        let mut stack = vec![node];
        while let Some(node) = stack.pop() {
            if matches!(node.kind(), "identifier" | "shorthand_field_identifier") {
                *count.entry(self.plain_name(node)).or_default() += 1;
            }
            let mut cursor = node.walk();
            stack.extend(node.named_children(&mut cursor));
        }
    }

    fn collect_names_into(&self, node: TsNode<'_>, names: &mut HashSet<&'src str>) {
        let mut found = HashMap::new();
        self.bind_all(node, &mut found);
        names.extend(found.into_keys());
    }

    /// Macros of std, `log` and `tracing` that only evaluate their arguments.
    fn is_expression_macro(&self, invocation: TsNode<'_>) -> bool {
        let Some(name) = invocation.child_by_field_name("macro") else {
            return false;
        };
        let (path, name) = self
            .text(name)
            .rsplit_once("::")
            .unwrap_or(("", self.text(name)));
        let is_local = |path: &str| matches!(path, "crate" | "self" | "super");
        let imported = self.current_imports.bindings.get(name);
        if self.receivers.macros.contains(name)
            || is_local(path.split("::").next().unwrap_or_default())
            || imported.is_some_and(|path| path.first().is_some_and(|first| is_local(first)))
        {
            return false;
        }
        matches!(
            name,
            "assert"
                | "assert_eq"
                | "assert_ne"
                | "debug_assert"
                | "debug_assert_eq"
                | "debug_assert_ne"
                | "print"
                | "println"
                | "eprint"
                | "eprintln"
                | "write"
                | "writeln"
                | "format"
                | "format_args"
                | "panic"
                | "todo"
                | "unimplemented"
                | "unreachable"
                | "vec"
                | "matches"
                | "dbg"
                | "trace"
                | "debug"
                | "info"
                | "warn"
                | "error"
                | "log"
        )
    }
}

/// Names that a library's root module exports from elsewhere, with their paths.
/// A name that is also declared there, or exported twice, is left out.
pub(crate) fn crate_exports(source: &str) -> HashMap<String, Vec<String>> {
    let mut parser = tree_sitter::Parser::new();
    let language = tree_sitter_rust::LANGUAGE.into();
    let Some(tree) = parser
        .set_language(&language)
        .ok()
        .and_then(|()| parser.parse(source, None))
    else {
        return HashMap::new();
    };
    let root = tree.root_node();
    let path = std::path::Path::new("src/lib.rs");
    with_stack(path, root, || exports_of(root, path, source)).unwrap_or_default()
}

pub(super) fn owned(names: HashSet<&str>) -> HashSet<String> {
    names.into_iter().map(str::to_owned).collect()
}

fn exports_of(
    root: TsNode<'_>,
    path: &std::path::Path,
    source: &str,
) -> HashMap<String, Vec<String>> {
    let visitor = FileVisitor::new(path, source);
    let mut found = visitor.collect_scope_imports(root, &[], None);
    let imported = std::mem::take(&mut found.bindings);
    let mut cursor = root.walk();
    let items: Vec<_> = root.named_children(&mut cursor).collect();
    found.conflicts = owned(visitor.unclear_names(&items));
    for item in items {
        let mut children = item.walk();
        let public = item
            .named_children(&mut children)
            .any(|c| c.kind() == "visibility_modifier" && visitor.text(c) == "pub");
        if !public {
            continue;
        }
        if let Some(argument) = item.child_by_field_name("argument") {
            visitor.collect_use_bindings(argument, &[], &[], None, &mut found);
        } else if item.kind() == "extern_crate_declaration" {
            if let (Some(name), Some(alias)) = (
                item.child_by_field_name("name"),
                item.child_by_field_name("alias"),
            ) {
                let path = vec![visitor.text(name).to_owned()];
                found.bind(visitor.text(alias).to_owned(), path);
            }
        }
    }
    let RustScopeImports {
        mut bindings,
        local_items,
        conflicts,
    } = found;
    bindings.retain(|name, path| {
        !local_items.contains(name)
            && !conflicts.contains(name)
            && !path
                .first()
                .is_some_and(|first| imported.contains_key(first))
            && path.iter().map(|segment| segment.len() + 2).sum::<usize>() <= MAX_PATH_BYTES
    });
    bindings
}
