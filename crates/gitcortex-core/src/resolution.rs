/// Maximum number of same-language candidates that name-based resolution may
/// connect to. Larger candidate sets are too ambiguous to produce useful graph
/// edges and must be left unresolved.
pub const MAX_RESOLVE_FANOUT: usize = 8;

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

/// Go calls whose import is known to name one repository directory are recorded
/// as [`go_package_target`], so resolution stays inside that package. Returns
/// `(package, name)`; other targets are unqualified.
pub fn split_call_target<'a>(caller_file: &str, target: &'a str) -> (Option<&'a str>, &'a str) {
    if !caller_file.ends_with(".go") || !target.starts_with(GO_PACKAGE) {
        return (None, target);
    }
    match target.rsplit_once('.') {
        Some((dir, name)) if !name.is_empty() => (Some(dir), name),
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_go_package_targets_are_qualified() {
        let split = |file, target| split_call_target(file, target);
        assert_eq!(
            split("app/a.go", "//internal/yaml.v3.Marshal"),
            (Some("//internal/yaml.v3"), "Marshal")
        );
        assert_eq!(split("app/a.go", "//.Open"), (Some("//"), "Open"));
        assert_eq!(split("app/a.go", "Validate"), (None, "Validate"));
        assert_eq!(split("a.py", "os.path"), (None, "os.path"));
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
