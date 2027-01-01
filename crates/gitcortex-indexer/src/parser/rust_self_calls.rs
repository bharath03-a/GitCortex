//! Binds `self.m()` in an `impl` block to the type's own inherent method when
//! the file settles that rustc picks it. Everything else stays a deferred,
//! name-only call.

use std::collections::{HashMap, HashSet};

use gitcortex_core::graph::{Edge, NodeId};
use tree_sitter::Node as TsNode;

/// How a method takes `self`. Typed receivers (`self: Rc<Self>`) have none.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SelfMode {
    Value,
    Ref,
    Mut,
}

/// The impl block being visited. Texts are interned, since a file can repeat a
/// long one for every block and call.
#[derive(Clone, Copy)]
pub(super) struct ImplScope {
    owner: usize,
    /// Identity of the block within the file.
    block: usize,
    /// Type parameters, type and where clause, whitespace-normalized.
    header: usize,
    /// Type arguments written; a missing one means the parameter's default.
    arity: usize,
    /// Applies to every instance of the owner with `arity` sized arguments.
    unconditional: bool,
    /// Some type argument is or may be unsized.
    unsized_args: bool,
    cfg: bool,
    inherent: bool,
}

/// The method whose body is being visited.
#[derive(Clone, Copy)]
pub(super) struct SelfCaller {
    scope: ImplScope,
    mode: SelfMode,
}

struct InherentMethod {
    id: NodeId,
    scope: ImplScope,
    mode: Option<SelfMode>,
    cfg: bool,
}

struct SelfCall {
    caller_id: NodeId,
    caller: SelfCaller,
    name: String,
    line: u32,
}

#[derive(Default)]
pub(super) struct SelfCalls {
    texts: HashMap<String, usize>,
    /// Items under a `cfg` attribute, by node.
    cfg_items: HashSet<usize>,
    /// `(owner, name)` → inherent definitions.
    inherent: HashMap<(usize, String), Vec<InherentMethod>>,
    /// Method names of the traits declared and implemented in the file.
    trait_methods: HashSet<String>,
    calls: Vec<SelfCall>,
}

impl ImplScope {
    /// Whether a method of this block exists wherever `caller`'s block applies.
    fn covers(&self, caller: &Self) -> bool {
        self.block == caller.block
            || (!self.cfg
                && (self.header == caller.header
                    || (self.unconditional && self.arity == caller.arity && !caller.unsized_args)))
    }
}

impl SelfCalls {
    fn intern(&mut self, text: String) -> usize {
        let next = self.texts.len();
        *self.texts.entry(text).or_insert(next)
    }

    /// Note which of these siblings an outer attribute can remove or rewrite.
    /// Walking back from each item instead is quadratic.
    pub(super) fn note_cfg(&mut self, siblings: &[TsNode<'_>], source: &[u8]) {
        let mut gated = false;
        for sibling in siblings {
            match sibling.kind() {
                "attribute_item" => {
                    gated |= sibling
                        .utf8_text(source)
                        .is_ok_and(|text| text.contains("cfg"));
                }
                "line_comment" | "block_comment" => {}
                _ => {
                    if std::mem::take(&mut gated) {
                        self.cfg_items.insert(sibling.id());
                    }
                }
            }
        }
    }

    /// `None` when the impl is not for one named type, e.g. `impl Tr for &T`
    /// or `impl<T> Tr for T`.
    pub(super) fn impl_scope(
        &mut self,
        impl_item: TsNode<'_>,
        module: &[String],
        source: &[u8],
    ) -> Option<ImplScope> {
        let text = |node: TsNode<'_>| node.utf8_text(source).unwrap_or_default();
        let ty = impl_item.child_by_field_name("type")?;
        let (path, args) = match ty.kind() {
            "generic_type" => (
                ty.child_by_field_name("type")?,
                ty.child_by_field_name("type_arguments"),
            ),
            _ => (ty, None),
        };
        if !matches!(path.kind(), "type_identifier" | "scoped_type_identifier") {
            return None;
        }
        let params = impl_item.child_by_field_name("type_parameters");
        let plain_params = params.map(|params| plain_parameters(params, source));
        let (names, bounded) = plain_params.unwrap_or_default();
        if names.contains(text(path)) {
            return None;
        }
        let mut cursor = impl_item.walk();
        let where_clause = impl_item
            .named_children(&mut cursor)
            .find(|child| child.kind() == "where_clause");
        let header = [params, Some(ty), where_clause]
            .into_iter()
            .flatten()
            .flat_map(|part| text(part).split_whitespace())
            .collect::<Vec<_>>()
            .join(" ");
        let unsized_args =
            args.is_some_and(|args| has_unsized(args, source)) || header.contains("Sized");
        Some(ImplScope {
            owner: self.intern(format!("{}::{}", module.join("::"), text(path))),
            block: impl_item.id(),
            arity: args.map_or(0, |args| args.named_child_count()),
            unconditional: !bounded
                && where_clause.is_none()
                && args.is_none_or(|args| arguments_are_free(args, &names, source)),
            unsized_args,
            header: self.intern(header),
            cfg: self.cfg_items.contains(&impl_item.id()),
            inherent: impl_item.child_by_field_name("trait").is_none(),
        })
    }

    /// Record a method of `scope` and return what its body needs to bind calls.
    pub(super) fn define(
        &mut self,
        scope: Option<ImplScope>,
        method: TsNode<'_>,
        name: &str,
        id: &NodeId,
        source: &[u8],
    ) -> Option<SelfCaller> {
        let scope = scope?;
        let mode = self_mode(method, source);
        if scope.inherent {
            self.inherent
                .entry((scope.owner, name.to_owned()))
                .or_default()
                .push(InherentMethod {
                    id: id.clone(),
                    scope,
                    mode,
                    cfg: self.cfg_items.contains(&method.id()),
                });
        }
        Some(SelfCaller { scope, mode: mode? })
    }

    /// Record the names a trait declaration or trait impl gives to methods.
    pub(super) fn trait_body(&mut self, body: TsNode<'_>, source: &[u8]) {
        let mut cursor = body.walk();
        let names = body
            .named_children(&mut cursor)
            .filter(|item| matches!(item.kind(), "function_item" | "function_signature_item"))
            .filter_map(|item| item.child_by_field_name("name"))
            .filter_map(|name| name.utf8_text(source).ok())
            .map(str::to_owned);
        self.trait_methods.extend(names);
    }

    pub(super) fn call(&mut self, caller_id: NodeId, caller: SelfCaller, name: String, line: u32) {
        self.calls.push(SelfCall {
            caller_id,
            caller,
            name,
            line,
        });
    }

    pub(super) fn resolve_into(
        mut self,
        edges: &mut Vec<Edge>,
        deferred_calls: &mut Vec<(NodeId, String, u32)>,
    ) {
        for call in std::mem::take(&mut self.calls) {
            match self.target(&call) {
                Some(callee) => edges.push(Edge::call(call.caller_id, callee.clone(), call.line)),
                None => deferred_calls.push((call.caller_id, call.name, call.line)),
            }
        }
    }

    fn target(&self, call: &SelfCall) -> Option<&NodeId> {
        let key = (call.caller.scope.owner, call.name.clone());
        let [method] = self.inherent.get(&key)?.as_slice() else {
            return None;
        };
        if method.cfg || !method.scope.covers(&call.caller.scope) {
            return None;
        }
        let settled = match (call.caller.mode, method.mode?) {
            // Probed first, and before every trait method.
            (caller, callee) if caller == callee => true,
            // Only a trait method could be meant, or a `Copy` type is needed.
            (SelfMode::Ref, _) | (SelfMode::Mut, SelfMode::Value) => false,
            // A trait method taking `self` the caller's way would be probed
            // before the inherent one.
            _ => !self.trait_methods.contains(&call.name) && !is_std_trait_method(&call.name),
        };
        settled.then_some(&method.id)
    }
}

/// Names declared by `<...>`, and whether any of them carries a condition.
fn plain_parameters<'s>(params: TsNode<'_>, source: &'s [u8]) -> (HashSet<&'s str>, bool) {
    let mut names = HashSet::new();
    let mut bounded = false;
    let mut cursor = params.walk();
    for param in params.named_children(&mut cursor) {
        let name = param.child_by_field_name("name").unwrap_or(param);
        names.insert(name.utf8_text(source).unwrap_or_default());
        bounded |= param.child_by_field_name("bounds").is_some();
    }
    (names, bounded)
}

/// Whether type arguments are distinct parameters of the impl, so that it is
/// written for every instance of the type.
fn arguments_are_free(args: TsNode<'_>, params: &HashSet<&str>, source: &[u8]) -> bool {
    let mut seen = HashSet::new();
    let mut cursor = args.walk();
    let free = args.named_children(&mut cursor).all(|arg| {
        let text = arg.utf8_text(source).unwrap_or_default();
        text == "'_" || (params.contains(text) && seen.insert(text))
    });
    free
}

/// Whether a type argument is written as an unsized type.
fn has_unsized(args: TsNode<'_>, source: &[u8]) -> bool {
    let mut cursor = args.walk();
    let found = args
        .named_children(&mut cursor)
        .any(|arg| match arg.kind() {
            "dynamic_type" => true,
            "array_type" => arg.child_by_field_name("length").is_none(),
            _ => arg.utf8_text(source).is_ok_and(|text| text == "str"),
        });
    found
}

fn self_mode(method: TsNode<'_>, source: &[u8]) -> Option<SelfMode> {
    let params = method.child_by_field_name("parameters")?;
    let mut cursor = params.walk();
    let receiver = params
        .named_children(&mut cursor)
        .find(|param| param.kind() == "self_parameter")?;
    let text = receiver.utf8_text(source).ok()?;
    let mut cursor = receiver.walk();
    let mutable = receiver
        .named_children(&mut cursor)
        .any(|child| child.kind() == "mutable_specifier");
    Some(match (text.starts_with('&'), mutable) {
        (false, _) => SelfMode::Value,
        (true, false) => SelfMode::Ref,
        (true, true) => SelfMode::Mut,
    })
}

/// Methods of std traits that std implements for references or for every type.
/// Such a trait can apply to `&mut T` or `T` without any impl in the file.
pub(super) fn is_std_trait_method(name: &str) -> bool {
    matches!(
        name,
        // Any, Borrow, BorrowMut, AsRef, AsMut, Deref, DerefMut
        "type_id" | "borrow" | "borrow_mut" | "as_ref" | "as_mut" | "deref" | "deref_mut"
        // Clone, ToOwned, ToString, Into, TryInto, Default, Drop
        | "clone" | "clone_from" | "to_owned" | "clone_into" | "to_string" | "into"
        | "try_into" | "drop"
        // PartialEq, PartialOrd, Ord, Hash, Hasher
        | "eq" | "ne" | "partial_cmp" | "lt" | "le" | "gt" | "ge" | "cmp" | "max" | "min"
        | "clamp" | "hash" | "finish" | "write_u8" | "write_u16" | "write_u32" | "write_u64"
        | "write_u128" | "write_usize" | "write_i8" | "write_i16" | "write_i32" | "write_i64"
        | "write_i128" | "write_isize"
        // Debug, Display and the other fmt traits, fmt::Write
        | "fmt" | "write_str" | "write_char" | "write_fmt"
        // io::Read, Write, BufRead, Seek
        | "read" | "read_vectored" | "read_to_end" | "read_to_string" | "read_exact"
        | "read_buf" | "read_buf_exact" | "by_ref" | "bytes" | "chain" | "take" | "write"
        | "write_vectored" | "flush" | "write_all" | "write_all_vectored" | "fill_buf"
        | "consume" | "has_data_left" | "read_until" | "skip_until" | "read_line" | "split"
        | "lines" | "seek" | "rewind" | "stream_len" | "stream_position" | "seek_relative"
        // Future, IntoFuture, Fn*
        | "poll" | "into_future" | "call" | "call_mut" | "call_once"
        // Iterator, IntoIterator, DoubleEndedIterator, ExactSizeIterator
        | "into_iter" | "next" | "size_hint" | "count" | "last" | "advance_by" | "nth"
        | "step_by" | "zip" | "intersperse" | "map" | "for_each" | "filter" | "filter_map"
        | "enumerate" | "peekable" | "skip_while" | "take_while" | "map_while" | "skip"
        | "scan" | "flat_map" | "flatten" | "map_windows" | "fuse" | "inspect" | "collect"
        | "collect_into" | "partition" | "is_partitioned" | "try_fold" | "try_for_each"
        | "fold" | "reduce" | "try_reduce" | "all" | "any" | "find" | "find_map"
        | "try_find" | "position" | "rposition" | "max_by_key" | "max_by" | "min_by_key"
        | "min_by" | "rev" | "unzip" | "copied" | "cloned" | "cycle" | "array_chunks"
        | "sum" | "product" | "cmp_by" | "partial_cmp_by" | "eq_by" | "is_sorted"
        | "is_sorted_by" | "is_sorted_by_key" | "next_back" | "advance_back_by"
        | "nth_back" | "try_rfold" | "rfold" | "rfind" | "len" | "is_empty"
    )
}

#[cfg(test)]
mod tests {
    /// One is kept per call and method, so it may not own any text.
    #[test]
    fn a_recorded_call_does_not_copy_the_impl_header() {
        fn plain_data<T: Copy>() -> usize {
            std::mem::size_of::<T>()
        }
        assert!(plain_data::<super::SelfCaller>() <= 64);
    }
}
