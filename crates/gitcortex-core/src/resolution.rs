/// Maximum number of same-language candidates that name-based resolution may
/// connect to. Larger candidate sets are too ambiguous to produce useful graph
/// edges and must be left unresolved.
pub const MAX_RESOLVE_FANOUT: usize = 8;

use std::path::{Component, Path, PathBuf};

use crate::schema::{EdgeKind, NodeKind};

/// Whether a name-only candidate set is precise enough to resolve.
pub fn candidate_count_is_resolvable(count: usize) -> bool {
    count <= MAX_RESOLVE_FANOUT
}

/// Store-side variant for database aggregate counts. Negative or excessively
/// large values are never resolvable and require no lossy integer conversion.
pub fn database_candidate_count_is_resolvable(count: i64) -> bool {
    count >= 0 && count <= MAX_RESOLVE_FANOUT as i64
}

/// Whether `target` is a semantically valid destination for `edge` during
/// name-based resolution. `None`-filtered relationship kinds accept any node.
pub fn target_kind_is_valid(edge: &EdgeKind, target: &NodeKind) -> bool {
    match edge {
        EdgeKind::Calls | EdgeKind::HandledBy => {
            matches!(target, NodeKind::Function | NodeKind::Method)
        }
        EdgeKind::Uses => matches!(
            target,
            NodeKind::Struct
                | NodeKind::Enum
                | NodeKind::Trait
                | NodeKind::Interface
                | NodeKind::TypeAlias
        ),
        EdgeKind::Implements => {
            matches!(
                target,
                NodeKind::Struct | NodeKind::Trait | NodeKind::Interface
            )
        }
        EdgeKind::Inherits => matches!(
            target,
            NodeKind::Struct | NodeKind::Trait | NodeKind::Interface
        ),
        EdgeKind::Annotated => matches!(
            target,
            NodeKind::Annotation | NodeKind::Macro | NodeKind::Function
        ),
        EdgeKind::Contains | EdgeKind::Imports | EdgeKind::Throws | EdgeKind::References => true,
    }
}

/// On-disk labels accepted by [`target_kind_is_valid`]. `None` means no kind
/// predicate is required by the store query.
pub fn target_kind_labels(edge: &EdgeKind) -> Option<&'static [&'static str]> {
    match edge {
        EdgeKind::Calls | EdgeKind::HandledBy => Some(&["function", "method"]),
        EdgeKind::Uses => Some(&["struct", "enum", "trait", "interface", "type_alias"]),
        EdgeKind::Implements => Some(&["struct", "trait", "interface"]),
        EdgeKind::Inherits => Some(&["struct", "trait", "interface"]),
        EdgeKind::Annotated => Some(&["annotation", "macro", "function"]),
        EdgeKind::Contains | EdgeKind::Imports | EdgeKind::Throws | EdgeKind::References => None,
    }
}

/// Marks a Go call target whose import maps to one repository directory.
const GO_PACKAGE: &str = "//";

/// Call target for `name` in the Go package at repository directory `dir`
/// (empty for the root).
pub fn go_package_target(dir: &str, name: &str) -> String {
    format!("{GO_PACKAGE}{dir}.{name}")
}

/// Marks a method call on a receiver of a stated type.
const RECEIVER: char = '.';

/// Call target for `method` on a receiver of the type at `type_path`: a Rust
/// path, or package directory and type for Java (`com/x/Outer.Inner`). The
/// method may also come from a trait, through `Deref` or from a base class.
pub fn receiver_target(type_path: &str, method: &str) -> String {
    format!("{RECEIVER}{type_path}::{method}")
}

/// `(type path, method)` of a target made by [`receiver_target`].
pub fn split_receiver_target(target: &str) -> Option<(&str, &str)> {
    target.strip_prefix(RECEIVER)?.rsplit_once("::")
}

/// Separates the argument count of a Java call from the receiver's type.
const ARITY: char = '#';

/// Like [`receiver_target`], for a Java call with `arity` arguments.
pub fn java_receiver_target(type_path: &str, arity: usize, method: &str) -> String {
    receiver_target(&format!("{type_path}{ARITY}{arity}"), method)
}

/// Whether the method with `signature` takes as many arguments as the call
/// passes. If not, a Java call means an overload from a base class. Always
/// true for targets without an argument count.
pub fn arity_fits(caller_file: &str, target: &str, signature: &str) -> bool {
    if !may_run_override(caller_file, target) {
        return true;
    }
    split_receiver_target(target).is_some_and(|(ty, method)| {
        ty.rsplit_once(ARITY)
            .and_then(|(_, arity)| arity.parse().ok())
            .is_some_and(|arity: usize| java_arity(signature, method) == Some(arity))
    })
}

/// Parameter count of the Java method `name`, or `None` when it is variadic or
/// `signature` does not hold the whole parameter list.
pub fn java_arity(signature: &str, name: &str) -> Option<usize> {
    let parameters = signature.match_indices(name).find_map(|(start, _)| {
        let before = signature[..start].chars().next_back();
        let is_name = before.is_none_or(|c| c.is_whitespace() || c == '>' || c == ']');
        let rest = signature[start + name.len()..].trim_start();
        rest.strip_prefix('(').filter(|_| is_name)
    })?;
    let (mut depth, mut count, mut is_empty) = (0usize, 0, true);
    for (at, c) in parameters.char_indices() {
        match c {
            ')' if depth == 0 => return Some(if is_empty { 0 } else { count + 1 }),
            '(' | '<' | '[' | '{' => depth += 1,
            ')' | '>' | ']' | '}' => depth = depth.checked_sub(1)?,
            ',' if depth == 0 => count += 1,
            '.' if parameters[at..].starts_with("...") => return None,
            _ => {}
        }
        is_empty &= c.is_whitespace();
    }
    None
}

/// Whether `target` of a call in `caller_file` was made by [`receiver_target`].
pub fn is_receiver_call(caller_file: &str, target: &str) -> bool {
    (caller_file.ends_with(".rs") || caller_file.ends_with(".java"))
        && split_receiver_target(target).is_some()
}

/// Whether a call may run another method than the one its target names exactly:
/// an override in a Java subclass. The other methods of that name then stay
/// possible matches.
pub fn may_run_override(caller_file: &str, target: &str) -> bool {
    caller_file.ends_with(".java") && is_receiver_call(caller_file, target)
}

/// Whether a receiver call stays open although `matches` definitions have the
/// exact path in its target. `same_name` holds the qualified names of all
/// methods with the called name in the caller's language.
///
/// - Rust: another type of the same name has the method, which may come from
///   another impl of the receiver's type.
/// - Java: overloads, several copies of the type, or a member type of the same
///   name, which the caller's class may inherit.
pub fn is_open_receiver_call<'a>(
    caller_file: &str,
    target: &str,
    matches: usize,
    same_name: impl Iterator<Item = &'a str>,
) -> bool {
    let Some((ty, _)) = split_receiver_target(target) else {
        return false;
    };
    if caller_file.ends_with(".java") {
        let (_, ty) = split_java_type(ty);
        return matches > 1
            || (matches == 1 && !ty.contains('.') && has_member_type(ty, same_name));
    }
    fn owner(path: &str) -> &str {
        path.rsplit_once("::").map_or(path, |(_, name)| name)
    }
    matches == 1
        && caller_file.ends_with(".rs")
        && same_name
            .filter_map(|name| name.rsplit_once("::"))
            .filter(|(scope, _)| owner(scope) == owner(ty))
            .nth(1)
            .is_some()
}

/// `(package directory, type)` of the type in a Java receiver target.
fn split_java_type(path: &str) -> (&str, &str) {
    let path = path.rsplit_once(ARITY).map_or(path, |(path, _)| path);
    path.rsplit_once('/').unwrap_or(("", path))
}

/// Simple name of the receiver's type in the target of a Java call.
pub fn java_receiver_type_name<'a>(caller_file: &str, target: &'a str) -> Option<&'a str> {
    let (path, _) = split_receiver_target(target).filter(|_| caller_file.ends_with(".java"))?;
    split_java_type(path).1.rsplit('.').next()
}

/// Whether the type `qualified_name` in `file` is the one that the target of a
/// Java call names. With several copies of it, one may inherit the method, so
/// the call stays open.
pub fn is_java_receiver_type(
    caller_file: &str,
    target: &str,
    file: &str,
    qualified_name: &str,
) -> bool {
    split_receiver_target(target).is_some_and(|(path, _)| {
        let (package, ty) = split_java_type(path);
        ty == qualified_name
            && file.ends_with(".java")
            && is_java_package_dir(caller_file, file, package)
    })
}

/// Whether one of the Java `methods` belongs to a member type named `ty`.
fn has_member_type<'a>(ty: &str, mut methods: impl Iterator<Item = &'a str>) -> bool {
    methods.any(|name| {
        name.rsplit_once('.')
            .and_then(|(scope, _)| scope.rsplit_once('.'))
            .is_some_and(|(_, member)| member == ty)
    })
}

/// Returns `(qualifier, name)` for Go targets encoded by [`go_package_target`],
/// Python module paths, Rust module paths, and Java receiver types. Other
/// targets are unqualified.
pub fn split_call_target<'a>(caller_file: &str, target: &'a str) -> (Option<&'a str>, &'a str) {
    let split = if (caller_file.ends_with(".go") && target.starts_with(GO_PACKAGE))
        || caller_file.ends_with(".py")
    {
        target.rsplit_once('.')
    } else if caller_file.ends_with(".rs") {
        split_receiver_target(target).or_else(|| target.rsplit_once("::"))
    } else if caller_file.ends_with(".java") {
        split_receiver_target(target)
    } else {
        None
    };
    match split {
        Some((qualifier, name)) if !qualifier.is_empty() && !name.is_empty() => {
            (Some(qualifier), name)
        }
        _ => (None, target),
    }
}

/// Whether `file` belongs to the Go `package` of [`split_call_target`].
pub fn file_in_package_dir(file: &str, package: &str) -> bool {
    package.strip_prefix(GO_PACKAGE) == Some(go_package_dir(file))
}

fn go_package_dir(file: &str) -> &str {
    file.rsplit_once('/').map_or("", |(dir, _)| dir)
}

/// Whether a candidate can be what a call through `package` names. Methods are
/// never reached through a package name.
pub fn is_package_call_target(file: &str, kind: &NodeKind, package: &str) -> bool {
    *kind == NodeKind::Function && file_in_package_dir(file, package)
}

/// Go module major-version path element such as `v2`.
pub fn is_major_version(segment: &str) -> bool {
    segment
        .strip_prefix('v')
        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

/// The qualified call target under which other Go files reach `name` in `file`.
pub fn package_call_target(file: &str, name: &str) -> Option<String> {
    file.ends_with(".go")
        .then(|| go_package_target(go_package_dir(file), name))
}

/// Where a Rust file sits in its crate, derived from the path alone. Used only
/// as resolution input: node identity (`qualified_name`, `NodeId`) never
/// includes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RustModuleScope {
    /// The Cargo target the file belongs to (`src` for the library and main
    /// binary, `src/bin/x.rs`, `tests/it.rs`, `build.rs`, ...). `None` when
    /// the path does not identify one, so two such files are never assumed to
    /// share a crate.
    pub crate_root: Option<PathBuf>,
    /// Module path below the crate root (`src/auth/tokens.rs` → `auth::tokens`).
    pub segments: Vec<String>,
}

/// Directories whose top-level `.rs` files are each a separate Cargo target.
const RUST_TARGET_DIRS: [&str; 3] = ["tests", "examples", "benches"];

/// Whether `file` is the file `name` directly in a `src` directory.
fn is_src_file(file: &str, name: &str) -> bool {
    let mut parts = file.rsplit('/');
    parts.next() == Some(name) && parts.next() == Some("src")
}

/// `src/lib.rs` and `src/main.rs` of one package are separate crates.
fn are_two_crate_roots(one: &str, other: &str) -> bool {
    let is_pair =
        |lib: &str, main: &str| is_src_file(lib, "lib.rs") && is_src_file(main, "main.rs");
    is_pair(one, other) || is_pair(other, one)
}

/// [`RustModuleScope`] for `file`, following Cargo's default target layout.
/// `#[path]` attributes and non-default `[[bin]]`/`[lib]` paths are not
/// visible from the path and are not modelled.
pub fn rust_module_scope(file: &Path) -> RustModuleScope {
    let stem = file
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or_default();
    let dirs: Vec<&str> = file
        .parent()
        .map(|parent| {
            parent
                .components()
                .filter_map(|c| match c {
                    Component::Normal(seg) => seg.to_str(),
                    _ => None,
                })
                .collect()
        })
        .unwrap_or_default();
    let join = |parts: &[&str]| parts.iter().collect::<PathBuf>();
    let module = |below_root: &[&str], is_root_file: bool| -> Vec<String> {
        let mut segments: Vec<String> = below_root.iter().map(|s| (*s).to_owned()).collect();
        if !is_root_file && stem != "mod" {
            segments.push(stem.to_owned());
        }
        segments
    };

    if let Some(src) = dirs.iter().rposition(|seg| *seg == "src") {
        let below = &dirs[src + 1..];
        if below.first() == Some(&"bin") {
            return match below.get(1) {
                None => RustModuleScope {
                    crate_root: Some(file.to_path_buf()),
                    segments: Vec::new(),
                },
                Some(_) => RustModuleScope {
                    crate_root: Some(join(&dirs[..src + 3])),
                    segments: module(&below[2..], below.len() == 2 && stem == "main"),
                },
            };
        }
        return RustModuleScope {
            crate_root: Some(join(&dirs[..=src])),
            segments: module(below, below.is_empty() && (stem == "lib" || stem == "main")),
        };
    }
    if let Some(target) = dirs.iter().rposition(|seg| RUST_TARGET_DIRS.contains(seg)) {
        let below = &dirs[target + 1..];
        return match below.len() {
            0 => RustModuleScope {
                crate_root: Some(file.to_path_buf()),
                segments: Vec::new(),
            },
            1 if stem == "main" => RustModuleScope {
                crate_root: Some(join(&dirs[..target + 2])),
                segments: Vec::new(),
            },
            _ => RustModuleScope {
                crate_root: None,
                segments: module(below, false),
            },
        };
    }
    if stem == "build" {
        return RustModuleScope {
            crate_root: Some(file.to_path_buf()),
            segments: Vec::new(),
        };
    }
    RustModuleScope {
        crate_root: None,
        segments: module(&dirs, dirs.is_empty() && (stem == "lib" || stem == "main")),
    }
}

/// File-derived module path segments for a Rust source file.
///
/// - `src/lib.rs`, `src/main.rs`, `src/bin/x.rs`, `tests/it.rs` → `[]`
/// - `src/auth.rs`, `src/auth/mod.rs`, `crates/foo/src/auth.rs` → `["auth"]`
/// - `src/auth/tokens.rs`, `src/auth/tokens/mod.rs` → `["auth", "tokens"]`
pub fn rust_file_module_segments(file: &Path) -> Vec<String> {
    rust_module_scope(file).segments
}

/// Module path segments for a Python source file (`__init__.py` maps to its
/// enclosing package directory).
pub fn python_file_module_segments(file: &Path) -> Vec<String> {
    let mut segments: Vec<String> = file
        .parent()
        .map(|parent| {
            parent
                .components()
                .filter_map(|c| match c {
                    Component::Normal(seg) => seg.to_str().map(str::to_owned),
                    _ => None,
                })
                .collect()
        })
        .unwrap_or_default();
    if let Some(stem) = file.file_stem().and_then(|s| s.to_str()) {
        if stem != "__init__" {
            segments.push(stem.to_owned());
        }
    }
    segments
}

/// Python scope of a definition: its file's module path plus the enclosing
/// classes from its qualified name (`Service.validate` → `[..., "Service"]`).
fn python_full_scope_segments(file: &str, qualified_name: &str, name: &str) -> Vec<String> {
    let mut segments = python_file_module_segments(Path::new(file));
    if !qualified_name.contains("::") {
        if let Some(prefix) = qualified_name
            .strip_suffix(name)
            .and_then(|s| s.strip_suffix('.'))
        {
            segments.extend(
                prefix
                    .split('.')
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned),
            );
        }
    }
    segments
}

/// Rust scope of a definition below `crate`: its file's module path plus the
/// inline modules and types from its qualified name (`crate::inner::f` in
/// `src/auth.rs` → `["auth", "inner"]`).
fn rust_full_scope(file: &str, qualified_name: &str, name: &str) -> Option<RustModuleScope> {
    let inner = qualified_name
        .strip_suffix(name)
        .and_then(|s| s.strip_suffix("::"))?;
    let inner = inner
        .strip_prefix("crate::")
        .unwrap_or(if inner == "crate" { "" } else { inner });
    let mut scope = rust_module_scope(Path::new(file));
    scope.segments.extend(
        inner
            .split("::")
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
    );
    Some(scope)
}

fn ends_with_segments(scope: &[String], qualifier: &[&str]) -> bool {
    !qualifier.is_empty()
        && scope.len() >= qualifier.len()
        && scope[scope.len() - qualifier.len()..]
            .iter()
            .map(String::as_str)
            .eq(qualifier.iter().copied())
}

/// Whether candidate `(dst_file, dst_qname, dst_name)` belongs to the module or
/// package named by `qualifier` for a call originating in `caller_file`.
pub fn target_matches_qualifier(
    caller_file: &str,
    dst_file: &str,
    dst_qname: &str,
    dst_name: &str,
    qualifier: &str,
) -> bool {
    if caller_file.ends_with(".go") {
        file_in_package_dir(dst_file, qualifier)
    } else if caller_file.ends_with(".py") {
        if !dst_file.ends_with(".py") {
            return false;
        }
        let q_segs: Vec<&str> = qualifier.split('.').filter(|s| !s.is_empty()).collect();
        ends_with_segments(
            &python_full_scope_segments(dst_file, dst_qname, dst_name),
            &q_segs,
        )
    } else if caller_file.ends_with(".rs") {
        if !dst_file.ends_with(".rs") {
            return false;
        }
        let Some(dst) = rust_full_scope(dst_file, dst_qname, dst_name) else {
            return false;
        };
        if qualifier == "crate" || qualifier.starts_with("crate::") {
            let caller_root = rust_module_scope(Path::new(caller_file)).crate_root;
            let same_crate = caller_root.is_some()
                && caller_root == dst.crate_root
                && !are_two_crate_roots(caller_file, dst_file);
            let path: Vec<&str> = qualifier
                .split("::")
                .skip(1)
                .filter(|s| !s.is_empty())
                .collect();
            same_crate && dst.segments.iter().map(String::as_str).eq(path)
        } else {
            let q_segs: Vec<&str> = qualifier.split("::").filter(|s| !s.is_empty()).collect();
            ends_with_segments(&dst.segments, &q_segs)
                || names_workspace_crate(dst_file, &dst, &q_segs)
        }
    } else if caller_file.ends_with(".java") {
        let (package, ty) = split_java_type(qualifier);
        dst_file.ends_with(".java")
            && dst_qname
                .strip_suffix(dst_name)
                .and_then(|scope| scope.strip_suffix('.'))
                == Some(ty)
            && is_java_package_dir(caller_file, dst_file, package)
    } else {
        true
    }
}

/// Names of directories that hold the top-level packages of a Java project.
const JAVA_SOURCE_ROOTS: [&str; 6] = ["java", "javatests", "main", "src", "test", "tests"];

/// Whether `file` is in the Java package at `package` (`com/x`, empty for the
/// default package). A directory that only ends like the package may belong to
/// a longer one, so what is left must be a source root, unless the caller is
/// in the same directory.
fn is_java_package_dir(caller_file: &str, file: &str, package: &str) -> bool {
    fn dir_of(file: &str) -> &str {
        file.rsplit_once('/').map_or("", |(dir, _)| dir)
    }
    let dir = dir_of(file);
    let is_callers = dir == dir_of(caller_file);
    if package.is_empty() {
        return is_callers;
    }
    dir.strip_suffix(package).is_some_and(|root| {
        let root = root.strip_suffix('/');
        root.is_none_or(|root| {
            let name = root.rsplit('/').next().unwrap_or_default();
            // `java/util` below `src/main` is the package `util`.
            let is_below_java =
                ["main", "test"].contains(&name) && package.split('/').next() == Some("java");
            is_callers || (JAVA_SOURCE_ROOTS.contains(&name) && !is_below_java)
        }) && (root.is_some() || dir == package)
    })
}

/// Whether a qualified call can resolve to a candidate definition. Go package
/// calls target functions. Edge cleanup uses the broader qualifier scope to
/// remove stale edges left by earlier resolution rules.
pub fn qualified_call_target_matches(
    caller_file: &str,
    dst_file: &str,
    dst_qname: &str,
    dst_name: &str,
    dst_kind: &NodeKind,
    qualifier: &str,
) -> bool {
    if caller_file.ends_with(".go") {
        is_package_call_target(dst_file, dst_kind, qualifier)
    } else {
        target_matches_qualifier(caller_file, dst_file, dst_qname, dst_name, qualifier)
    }
}

/// Whether `qualifier` spells the exact path of a definition in a library
/// crate of this repository: `core_lib::auth` for `crates/core-lib/src/auth.rs`.
/// The crate name is taken from its directory, as manifests are not consulted.
fn names_workspace_crate(dst_file: &str, dst: &RustModuleScope, qualifier: &[&str]) -> bool {
    if is_src_file(dst_file, "main.rs") {
        return false;
    }
    let Some((krate, path)) = qualifier.split_first() else {
        return false;
    };
    let Some(root) = dst.crate_root.as_deref() else {
        return false;
    };
    root.file_name().is_some_and(|dir| dir == "src")
        && root
            .parent()
            .and_then(Path::file_name)
            .and_then(|dir| dir.to_str())
            .is_some_and(|dir| dir.replace('-', "_") == *krate)
        && dst
            .segments
            .iter()
            .map(String::as_str)
            .eq(path.iter().copied())
}

/// Whether a target accepted by [`target_matches_qualifier`] is provably the
/// one `qualifier` names, so a unique match may be `Resolved`. Otherwise the
/// qualifier may name an external crate or package that only shares a module
/// name with this repository, and the match stays `Inferred`.
///
/// - Rust: `crate::` paths, and paths through a workspace crate's name.
/// - Python: modules importable from the repository root, a `src` root, or a
///   project directory that also holds the caller. A bare `import config` is
///   never matched to a module nested beside the caller.
pub fn qualifier_match_is_proven(
    caller_file: &str,
    dst_file: &str,
    dst_qname: &str,
    dst_name: &str,
    qualifier: &str,
) -> bool {
    if caller_file.ends_with(".rs") {
        let q_segs: Vec<&str> = qualifier.split("::").filter(|s| !s.is_empty()).collect();
        q_segs.first() == Some(&"crate")
            || rust_full_scope(dst_file, dst_qname, dst_name)
                .is_some_and(|dst| names_workspace_crate(dst_file, &dst, &q_segs))
    } else if caller_file.ends_with(".py") {
        let q_len = qualifier.split('.').filter(|s| !s.is_empty()).count();
        let module = python_file_module_segments(Path::new(dst_file));
        let scope_len = python_full_scope_segments(dst_file, dst_qname, dst_name).len();
        let Some(root) = scope_len.checked_sub(q_len).and_then(|n| module.get(..n)) else {
            return false;
        };
        let (project, src_root) = match root.split_last() {
            Some((last, project)) if last == "src" => (project, true),
            _ => (root, false),
        };
        let caller = python_file_module_segments(Path::new(caller_file));
        project.is_empty()
            || (caller.starts_with(project) && (src_root || module.len() - root.len() >= 2))
    } else {
        true
    }
}

/// Whether a qualified call that matches no candidate in its qualifier's scope
/// still resolves by name alone (as `Inferred`). Rust `pub use` and Python
/// `__init__` re-exports reach definitions outside the named module, and a Java
/// type inherits methods. Go package qualifiers are exact, so Go calls stay
/// unresolved instead.
pub fn qualified_call_falls_back_to_name(caller_file: &str) -> bool {
    [".rs", ".py", ".java"]
        .iter()
        .any(|extension| caller_file.ends_with(extension))
}

/// Whether a stored `Inferred` call edge at `edge_line` may be the name-only
/// fallback of a qualified call fact at `fact_line` (see
/// [`qualified_call_falls_back_to_name`]), so re-resolving the fact clears it.
pub fn name_fallback_owns_edge(
    caller_file: &str,
    fact_line: i64,
    edge_line: i64,
    edge_inferred: bool,
) -> bool {
    qualified_call_falls_back_to_name(caller_file) && edge_inferred && edge_line == fact_line
}

/// Qualified call target strings stored in reference facts that may resolve to
/// the definition `(file, qualified_name, name)`.
pub fn qualified_call_targets(file: &str, qualified_name: &str, name: &str) -> Vec<String> {
    let mut targets = Vec::new();
    if file.ends_with(".go") {
        if let Some(target) = package_call_target(file, name) {
            targets.push(target);
        }
    } else if file.ends_with(".py") {
        let scope = python_full_scope_segments(file, qualified_name, name);
        for start in 0..scope.len() {
            targets.push(format!("{}.{name}", scope[start..].join(".")));
        }
    } else if file.ends_with(".rs") {
        if let Some(scope) = rust_full_scope(file, qualified_name, name) {
            if scope.crate_root.is_some() {
                let mut path = vec!["crate"];
                path.extend(scope.segments.iter().map(String::as_str));
                path.push(name);
                targets.push(path.join("::"));
            }
            for start in 0..scope.segments.len() {
                targets.push(format!("{}::{name}", scope.segments[start..].join("::")));
            }
            let krate = scope
                .crate_root
                .as_deref()
                .filter(|root| root.file_name().is_some_and(|dir| dir == "src"))
                .and_then(Path::parent)
                .and_then(Path::file_name)
                .and_then(|dir| dir.to_str());
            if let Some(krate) = krate {
                let mut path = vec![krate.replace('-', "_")];
                path.extend(scope.segments.iter().cloned());
                path.push(name.to_owned());
                targets.push(path.join("::"));
            }
        }
    }
    targets
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn qualified_calls_split_for_go_python_and_rust_only() {
        assert_eq!(
            split_call_target("app/a.go", "//internal/yaml.v3.Marshal"),
            (Some("//internal/yaml.v3"), "Marshal")
        );
        assert_eq!(
            split_call_target("app/a.go", "//.Open"),
            (Some("//"), "Open")
        );
        assert_eq!(
            split_call_target("app/a.go", "yaml.v3.Marshal"),
            (None, "yaml.v3.Marshal")
        );
        assert_eq!(
            split_call_target("app/a.go", "Validate"),
            (None, "Validate")
        );
        assert_eq!(
            split_call_target("app/a.py", "app.auth.validate"),
            (Some("app.auth"), "validate")
        );
        assert_eq!(
            split_call_target("app/a.py", "validate"),
            (None, "validate")
        );
        assert_eq!(
            split_call_target("src/a.rs", "crate::auth::validate"),
            (Some("crate::auth"), "validate")
        );
        assert_eq!(
            split_call_target("src/a.rs", "auth::validate"),
            (Some("auth"), "validate")
        );
        assert_eq!(
            split_call_target("src/a.rs", "validate"),
            (None, "validate")
        );
        let receiver = receiver_target("crate::auth::Token", "check");
        assert_eq!(
            split_call_target("src/a.rs", &receiver),
            (Some("crate::auth::Token"), "check")
        );
        assert_eq!(split_receiver_target("crate::auth::Token::check"), None);
        let is_open = |target: &str, other| {
            let same_name = ["crate::Token::check", other];
            is_open_receiver_call("src/a.rs", target, 1, same_name.into_iter())
        };
        assert!(is_open(&receiver, "crate::Token::check"));
        assert!(!is_open(&receiver, "crate::Key::check"));
        assert!(!is_open("crate::auth::Token::check", "crate::Token::check"));
        assert_eq!(split_call_target("a.ts", "os.path"), (None, "os.path"));
        assert_eq!(split_call_target("a.java", "a.b"), (None, "a.b"));
        assert_eq!(
            split_call_target("a.java", &java_receiver_target("com/x/A.B", 2, "m")),
            (Some("com/x/A.B#2"), "m")
        );
    }

    #[test]
    fn java_parameters_are_counted() {
        for (signature, expected) in [
            ("void m()", Some(0)),
            ("void m( ) {}", Some(0)),
            ("public <T> T m(Map<K, V> a, int[] b) throws E", Some(2)),
            (
                "@Name(\"m(a)\") void m(@Size(min = 1, max = 2) int a)",
                Some(1),
            ),
            (
                "@m(1) List<T>m(\n    int a,\n    int b,\n    int c)",
                Some(3),
            ),
            ("void m(String... a)", None),
            ("void m(int a,", None),
            ("@Override", None),
            ("void am(int a)", None),
        ] {
            assert_eq!(java_arity(signature, "m"), expected, "{signature}");
        }
        let target = java_receiver_target("com/x/A", 1, "m");
        assert!(arity_fits("a.java", &target, "void m(int a)"));
        assert!(!arity_fits("a.java", &target, "void m()"));
        assert!(arity_fits("a.rs", "crate::A::m", "fn m()"));
    }

    #[test]
    fn java_receiver_types_are_found_by_package_directory() {
        let matches = |caller: &str, file: &str, qname: &str, qualifier: &str| {
            target_matches_qualifier(caller, file, qname, "m", qualifier)
        };
        let caller = "app/src/main/java/com/x/App.java";
        for (file, qname, qualifier) in [
            ("lib/src/main/java/com/x/A.java", "A.m", "com/x/A#2"),
            ("com/x/A.java", "A.m", "com/x/A"),
            ("src/com/x/Many.java", "A.B.m", "com/x/A.B"),
            ("app/src/main/java/com/x/A.java", "A.m", "x/A"),
            ("app/src/main/java/com/x/A.java", "A.m", "A"),
        ] {
            assert!(
                matches(caller, file, qname, qualifier),
                "{file} {qualifier}"
            );
        }
        for (file, qname, qualifier) in [
            ("lib/src/main/java/com/x/A.java", "A.m", "x/A"),
            ("lib/src/main/java/com/x/A.java", "A.m", "A"),
            ("lib/src/main/java/acom/x/A.java", "A.m", "com/x/A"),
            ("lib/src/main/java/com/x/A.java", "B.A.m", "com/x/A"),
            ("lib/src/main/java/com/x/A.java", "AA.m", "com/x/A"),
            ("lib/src/main/java/com/x/A.kt", "A.m", "com/x/A"),
        ] {
            assert!(
                !matches(caller, file, qname, qualifier),
                "{file} {qualifier}"
            );
        }
    }

    #[test]
    fn rust_file_modules_handle_src_mod_lib_and_workspaces() {
        let segs = |p: &str| rust_file_module_segments(Path::new(p));
        assert_eq!(segs("src/lib.rs"), Vec::<String>::new());
        assert_eq!(segs("src/main.rs"), Vec::<String>::new());
        assert_eq!(segs("lib.rs"), Vec::<String>::new());
        assert_eq!(segs("src/auth.rs"), vec!["auth"]);
        assert_eq!(segs("src/auth/mod.rs"), vec!["auth"]);
        assert_eq!(segs("src/auth/tokens.rs"), vec!["auth", "tokens"]);
        assert_eq!(segs("src/auth/tokens/mod.rs"), vec!["auth", "tokens"]);
        assert_eq!(segs("src/auth/main.rs"), vec!["auth", "main"]);
        assert_eq!(segs("crates/core/src/auth.rs"), vec!["auth"]);
        assert_eq!(segs("crates/core/src/auth/mod.rs"), vec!["auth"]);
        assert_eq!(segs("crates/core/src/lib.rs"), Vec::<String>::new());
        assert_eq!(segs("auth.rs"), vec!["auth"]);
    }

    #[test]
    fn rust_cargo_targets_are_their_own_crate_roots() {
        let scope = |p: &str| {
            let s = rust_module_scope(Path::new(p));
            (
                s.crate_root.map(|r| r.to_string_lossy().into_owned()),
                s.segments,
            )
        };
        let root = |r: &str, segs: &[&str]| {
            (
                Some(r.to_owned()),
                segs.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>(),
            )
        };
        assert_eq!(scope("src/lib.rs"), root("src", &[]));
        assert_eq!(
            scope("crates/a/src/auth/mod.rs"),
            root("crates/a/src", &["auth"])
        );
        assert_eq!(scope("src/bin/tool.rs"), root("src/bin/tool.rs", &[]));
        assert_eq!(scope("src/bin/tool/main.rs"), root("src/bin/tool", &[]));
        assert_eq!(
            scope("src/bin/tool/args.rs"),
            root("src/bin/tool", &["args"])
        );
        assert_eq!(scope("tests/it.rs"), root("tests/it.rs", &[]));
        assert_eq!(scope("tests/suite/main.rs"), root("tests/suite", &[]));
        assert_eq!(
            scope("crates/a/examples/demo.rs"),
            root("crates/a/examples/demo.rs", &[])
        );
        assert_eq!(scope("benches/speed.rs"), root("benches/speed.rs", &[]));
        assert_eq!(scope("build.rs"), root("build.rs", &[]));
        assert_eq!(scope("crates/a/build.rs"), root("crates/a/build.rs", &[]));
        // Shared test helpers belong to whichever test crates declare them.
        assert_eq!(
            scope("tests/common/mod.rs"),
            (None, vec!["common".to_owned()])
        );
        assert_eq!(scope("auth.rs"), (None, vec!["auth".to_owned()]));
    }

    #[test]
    fn only_provable_qualifier_matches_may_resolve() {
        let rs = |dst: &str, q: &str| {
            target_matches_qualifier("crates/app/src/a.rs", dst, "crate::load", "load", q)
                && qualifier_match_is_proven("crates/app/src/a.rs", dst, "crate::load", "load", q)
        };
        assert!(rs("crates/app/src/config.rs", "crate::config"));
        assert!(!rs("crates/app/src/config.rs", "config"));
        assert!(!rs("crates/other/src/config.rs", "config"));
        assert!(rs("crates/config/src/lib.rs", "config"));
        assert!(rs("crates/core-lib/src/config.rs", "core_lib::config"));
        assert!(!rs(
            "crates/core-lib/src/nested/config.rs",
            "core_lib::config"
        ));
        assert!(!rs("src/config.rs", "app::config"));
        assert!(
            qualified_call_targets("crates/core-lib/src/config.rs", "crate::load", "load")
                .contains(&"core_lib::config::load".to_owned())
        );

        let py = |caller: &str, dst: &str, qname: &str, q: &str| {
            target_matches_qualifier(caller, dst, qname, "load", q)
                && qualifier_match_is_proven(caller, dst, qname, "load", q)
        };
        assert!(py("app/main.py", "config.py", "load", "config"));
        assert!(py("app/main.py", "src/config.py", "load", "config"));
        assert!(!py("app/main.py", "app/config.py", "load", "config"));
        assert!(!py(
            "app/main.py",
            "tools/config.py",
            "Config.load",
            "config.Config"
        ));
        assert!(py(
            "svc/app/main.py",
            "svc/app/config.py",
            "load",
            "app.config"
        ));
        assert!(py(
            "svc/tests/t.py",
            "svc/src/app/config.py",
            "load",
            "app.config"
        ));
        assert!(!py(
            "app/main.py",
            "vendor/requests/api.py",
            "load",
            "requests.api"
        ));
        assert!(qualifier_match_is_proven(
            "a/a.go", "b/b.go", "Load", "Load", "b"
        ));
    }

    #[test]
    fn go_and_typescript_calls_do_not_fall_back_to_name_resolution() {
        assert!(qualified_call_falls_back_to_name("src/a.rs"));
        assert!(qualified_call_falls_back_to_name("app/a.py"));
        assert!(!qualified_call_falls_back_to_name("app/a.go"));
        assert!(!qualified_call_falls_back_to_name("app/a.ts"));
        assert!(qualified_call_falls_back_to_name("App.java"));
    }

    #[test]
    fn python_and_rust_qualifier_matching_and_targets_agree() {
        assert!(target_matches_qualifier(
            "app/login.py",
            "app/auth.py",
            "validate",
            "validate",
            "app.auth",
        ));
        assert!(target_matches_qualifier(
            "app/login.py",
            "src/app/auth/__init__.py",
            "validate",
            "validate",
            "app.auth",
        ));
        assert!(!target_matches_qualifier(
            "app/login.py",
            "app/billing.py",
            "validate",
            "validate",
            "app.auth",
        ));
        assert!(!target_matches_qualifier(
            "app/login.py",
            "app/auth.py",
            "Service.validate",
            "validate",
            "app.auth",
        ));
        assert!(target_matches_qualifier(
            "app/login.py",
            "app/auth.py",
            "Service.validate",
            "validate",
            "app.auth.Service",
        ));
        assert_eq!(
            qualified_call_targets("src/app/auth.py", "validate", "validate"),
            vec![
                "src.app.auth.validate",
                "app.auth.validate",
                "auth.validate",
            ]
        );

        let rs = |caller: &str, file: &str, qname: &str, name: &str, q: &str| {
            target_matches_qualifier(caller, file, qname, name, q)
        };
        // Node identity stays file-independent (`crate::validate` in
        // `src/auth.rs`); the file module scope is derived from the path.
        assert!(rs(
            "src/login.rs",
            "src/auth.rs",
            "crate::validate",
            "validate",
            "crate::auth"
        ));
        assert!(rs(
            "src/login.rs",
            "src/auth/mod.rs",
            "crate::validate",
            "validate",
            "auth"
        ));
        assert!(rs(
            "src/login.rs",
            "src/auth.rs",
            "crate::inner::check",
            "check",
            "crate::auth::inner"
        ));
        assert!(rs(
            "src/login.rs",
            "src/auth.rs",
            "crate::Service::check",
            "check",
            "crate::auth::Service"
        ));
        assert!(!rs(
            "src/login.rs",
            "src/auth.rs",
            "crate::validate",
            "validate",
            "crate"
        ));
        assert!(!rs(
            "src/login.rs",
            "src/billing/mod.rs",
            "crate::validate",
            "validate",
            "crate::auth"
        ));
        assert!(!rs(
            "crates/a/src/login.rs",
            "crates/b/src/auth.rs",
            "crate::validate",
            "validate",
            "crate::auth"
        ));
        // A binary target is its own crate: `crate::` there is not the library.
        assert!(!rs(
            "src/bin/tool.rs",
            "src/auth.rs",
            "crate::validate",
            "validate",
            "crate::auth"
        ));
        assert!(rs(
            "src/bin/tool/main.rs",
            "src/bin/tool/args.rs",
            "crate::parse",
            "parse",
            "crate::args"
        ));
        // Unknown crate roots are not assumed to be the same crate.
        assert!(!rs(
            "login.rs",
            "auth.rs",
            "crate::validate",
            "validate",
            "crate::auth"
        ));
        assert_eq!(
            qualified_call_targets("src/auth/tokens.rs", "crate::verify", "verify"),
            vec![
                "crate::auth::tokens::verify",
                "auth::tokens::verify",
                "tokens::verify"
            ]
        );
        assert_eq!(
            qualified_call_targets("tests/common/mod.rs", "crate::helper", "helper"),
            vec!["common::helper"]
        );
    }

    #[test]
    fn package_targets_match_exactly_one_directory() {
        assert!(file_in_package_dir(
            "internal/billing/b.go",
            "//internal/billing"
        ));
        assert!(file_in_package_dir("fx.go", "//"));
        assert!(!file_in_package_dir("billing/b.go", "//internal/billing"));
        assert!(!file_in_package_dir("billing/v2/b.go", "//billing"));
        assert!(!file_in_package_dir("billing/b.go", "//"));
        for file in ["billing/v2/b.go", "fx.go"] {
            let target = package_call_target(file, "Open").unwrap_or_default();
            let (package, name) = split_call_target("app/a.go", &target);
            assert_eq!(name, "Open");
            let package = package.unwrap_or_default();
            assert!(is_package_call_target(file, &NodeKind::Function, package));
            assert!(!is_package_call_target(file, &NodeKind::Method, package));
        }
        assert_eq!(package_call_target("lib.rs", "validate"), None);
    }

    #[test]
    fn candidate_count_at_limit_is_resolvable() {
        assert!(candidate_count_is_resolvable(MAX_RESOLVE_FANOUT));
    }

    #[test]
    fn candidate_count_above_limit_is_ambiguous() {
        assert!(!candidate_count_is_resolvable(MAX_RESOLVE_FANOUT + 1));
        assert!(!database_candidate_count_is_resolvable(-1));
        assert!(!database_candidate_count_is_resolvable(i64::MAX));
    }

    #[test]
    fn calls_accept_functions_and_methods_only() {
        assert!(target_kind_is_valid(&EdgeKind::Calls, &NodeKind::Function));
        assert!(target_kind_is_valid(&EdgeKind::Calls, &NodeKind::Method));
        assert!(!target_kind_is_valid(&EdgeKind::Calls, &NodeKind::Struct));
        assert_eq!(
            target_kind_labels(&EdgeKind::Calls),
            Some(&["function", "method"][..])
        );
    }

    #[test]
    fn target_kind_predicate_and_store_labels_agree() {
        let edges = [
            EdgeKind::Contains,
            EdgeKind::Calls,
            EdgeKind::Implements,
            EdgeKind::Inherits,
            EdgeKind::Uses,
            EdgeKind::Imports,
            EdgeKind::Annotated,
            EdgeKind::Throws,
            EdgeKind::References,
            EdgeKind::HandledBy,
        ];
        let nodes = [
            NodeKind::Folder,
            NodeKind::File,
            NodeKind::Module,
            NodeKind::Struct,
            NodeKind::Enum,
            NodeKind::Trait,
            NodeKind::Interface,
            NodeKind::TypeAlias,
            NodeKind::Function,
            NodeKind::Method,
            NodeKind::Property,
            NodeKind::Constant,
            NodeKind::Macro,
            NodeKind::Annotation,
            NodeKind::EnumMember,
            NodeKind::Section,
            NodeKind::Route,
        ];
        for edge in &edges {
            for node in &nodes {
                let label_allowed = target_kind_labels(edge)
                    .map(|labels| labels.contains(&node.to_string().as_str()))
                    .unwrap_or(true);
                assert_eq!(
                    target_kind_is_valid(edge, node),
                    label_allowed,
                    "policy differs for {edge} -> {node}"
                );
            }
        }
    }
}
