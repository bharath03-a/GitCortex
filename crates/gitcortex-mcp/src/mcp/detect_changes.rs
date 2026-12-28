//! Maps changed lines to symbols. The graph describes the edited files, so
//! deleted symbols are found by parsing the `HEAD` source.
use std::path::Path;

use gitcortex_core::{error::Result, graph::Node, store::GraphStore};
use gitcortex_indexer::parser::parser_for_path;
use serde_json::json;

use super::git_helpers::FileChange;

pub(crate) struct ChangedSymbol {
    kind: String,
    name: String,
    file: String,
    /// Lines in `HEAD` for a deleted symbol.
    start_line: u32,
    end_line: u32,
    deleted: bool,
    pub callers: Vec<String>,
}

impl ChangedSymbol {
    fn new(node: &Node, deleted: bool, callers: &[Node]) -> Self {
        Self {
            kind: node.kind.to_string(),
            name: node.name.clone(),
            file: node.file.display().to_string(),
            start_line: node.span.start_line,
            end_line: node.span.end_line,
            deleted,
            callers: callers.iter().map(|c| c.name.clone()).collect(),
        }
    }

    fn deleted_file(path: &Path, end_line: u32) -> Self {
        Self {
            kind: "file".to_owned(),
            name: path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default(),
            file: path.display().to_string(),
            start_line: 1,
            end_line,
            deleted: true,
            callers: Vec::new(),
        }
    }

    pub(crate) fn to_json(&self) -> serde_json::Value {
        let mut value = json!({
            "kind": self.kind,
            "name": self.name,
            "file": self.file,
            "start_line": self.start_line,
            "end_line": self.end_line,
            "callers": self.callers,
        });
        if self.deleted {
            value["deleted"] = json!(true);
        }
        value
    }
}

pub(crate) fn changed_symbols(
    store: &dyn GraphStore,
    branch: &str,
    changes: &[FileChange],
) -> Result<Vec<ChangedSymbol>> {
    let mut out = Vec::new();
    for change in changes {
        let current = store.list_definitions(branch, &change.path)?;
        let old = old_definitions(change)?;
        let removed_from: Vec<&Node> = old
            .iter()
            .filter(|node| overlaps(node, &change.old_lines))
            .collect();
        let (deleted, edited): (Vec<&Node>, Vec<&Node>) = removed_from
            .into_iter()
            .partition(|node| is_deleted(node, &old, &current));

        for node in &current {
            let changed = overlaps(node, &change.new_lines)
                || edited
                    .iter()
                    .any(|was| continues_as(node, was, &old, &current));
            if changed {
                let callers = store.find_callers(branch, &node.name)?;
                out.push(ChangedSymbol::new(node, false, &callers));
            }
        }
        if change.deleted {
            let end_line = change.old_lines.last().map_or(1, |(_, end)| *end);
            out.push(ChangedSymbol::deleted_file(&change.path, end_line));
        }
        for node in deleted {
            let callers = store.find_callers_of_removed(branch, node)?;
            out.push(ChangedSymbol::new(node, true, &callers));
        }
    }
    Ok(out)
}

fn old_definitions(change: &FileChange) -> Result<Vec<Node>> {
    match (&change.old_source, parser_for_path(&change.path)) {
        (Some(source), Some(parser)) => Ok(parser.parse(&change.path, source)?.nodes),
        _ => Ok(Vec::new()),
    }
}

fn overlaps(node: &Node, ranges: &[(u32, u32)]) -> bool {
    ranges
        .iter()
        .any(|(start, end)| node.span.start_line <= *end && node.span.end_line >= *start)
}

fn same_symbol(a: &Node, b: &Node) -> bool {
    a.kind == b.kind && a.qualified_name == b.qualified_name
}

fn same_signature(a: &Node, b: &Node) -> bool {
    same_symbol(a, b) && a.metadata.definition.signature == b.metadata.definition.signature
}

fn count(nodes: &[Node], matches: impl Fn(&Node) -> bool) -> usize {
    nodes.iter().filter(|node| matches(node)).count()
}

/// Overloads share a qualified name: one is gone if there are fewer of them
/// and fewer with its signature.
fn is_deleted(node: &Node, old: &[Node], current: &[Node]) -> bool {
    count(current, |n| same_symbol(node, n)) < count(old, |n| same_symbol(node, n))
        && count(current, |n| same_signature(node, n)) < count(old, |n| same_signature(node, n))
}

/// Whether `node` is what the edited definition `was` became: the one with its
/// signature, or an overload whose signature is new if that one is gone.
fn continues_as(node: &Node, was: &Node, old: &[Node], current: &[Node]) -> bool {
    let grown = |of: &Node| {
        let (before, after) = (
            count(old, |n| same_signature(of, n)),
            count(current, |n| same_signature(of, n)),
        );
        after.cmp(&before)
    };
    same_signature(was, node)
        || (same_symbol(was, node) && grown(was).is_lt() && grown(node).is_gt())
}
