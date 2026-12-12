/// Maximum number of same-language candidates that name-based resolution may
/// connect to. Larger candidate sets are too ambiguous to produce useful graph
/// edges and must be left unresolved.
pub const MAX_RESOLVE_FANOUT: usize = 8;

use std::path::Path;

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

/// Go calls through an imported package are recorded as `<package dir>.<Name>`
/// (the import path's last segment), so resolution can stay inside that
/// package. Returns `(package dir, name)`; other targets are unqualified.
pub fn split_call_target<'a>(caller_file: &str, target: &'a str) -> (Option<&'a str>, &'a str) {
    if !caller_file.ends_with(".go") {
        return (None, target);
    }
    match target.rsplit_once('.') {
        Some((dir, name)) if !dir.is_empty() && !name.is_empty() => (Some(dir), name),
        _ => (None, target),
    }
}

/// Whether `file` lives directly in a directory named `dir`, or in its Go
/// major-version subdirectory (`dir/v2/`).
pub fn file_in_package_dir(file: &str, dir: &str) -> bool {
    let mut parents = Path::new(file)
        .parent()
        .into_iter()
        .flat_map(Path::ancestors);
    match parents.next().and_then(Path::file_name) {
        Some(name) if name == dir => true,
        Some(name) if name.to_str().is_some_and(is_major_version) => parents
            .next()
            .and_then(Path::file_name)
            .is_some_and(|name| name == dir),
        _ => false,
    }
}

/// Go module major-version path element such as `v2`.
pub fn is_major_version(segment: &str) -> bool {
    segment
        .strip_prefix('v')
        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

/// The qualified call target under which other Go files reach `name` in `file`.
pub fn package_call_target(file: &str, name: &str) -> Option<String> {
    if !file.ends_with(".go") {
        return None;
    }
    let dir = Path::new(file).parent()?.file_name()?.to_str()?;
    Some(format!("{dir}.{name}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn go_package_calls_split_on_the_last_dot_only_for_go_callers() {
        assert_eq!(
            split_call_target("app/bill.go", "billing.Validate"),
            (Some("billing"), "Validate")
        );
        assert_eq!(
            split_call_target("app/a.go", "yaml.v3.Marshal"),
            (Some("yaml.v3"), "Marshal")
        );
        assert_eq!(
            split_call_target("app/a.go", "Validate"),
            (None, "Validate")
        );
        assert_eq!(split_call_target("a.py", "os.path"), (None, "os.path"));
    }

    #[test]
    fn package_dir_matches_the_parent_directory() {
        assert!(file_in_package_dir("billing/billing.go", "billing"));
        assert!(file_in_package_dir("internal/billing/b.go", "billing"));
        assert!(!file_in_package_dir("auth/auth.go", "billing"));
        assert!(!file_in_package_dir("billing.go", "billing"));
        assert!(file_in_package_dir("billing/v2/b.go", "billing"));
        assert!(!file_in_package_dir("auth/v2/a.go", "billing"));
        assert_eq!(
            package_call_target("internal/billing/b.go", "Validate").as_deref(),
            Some("billing.Validate")
        );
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
