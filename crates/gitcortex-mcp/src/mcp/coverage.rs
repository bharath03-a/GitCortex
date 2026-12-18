//! Changed files a blast-radius report does not account for, shared by the CLI
//! and MCP so that neither reports them as safe.
use std::{
    borrow::Cow,
    collections::{BTreeSet, HashSet},
    path::Path,
};

use git2::{Oid, Repository};
use gitcortex_core::graph::Node;
use serde_json::{json, Value};

use super::impact::Impact;

/// Files listed in machine-readable reports; the count is always exact.
pub const MAX_UNASSESSED_FILES: usize = 50;

pub struct Coverage {
    /// Sorted changed files in which no indexed symbol changed.
    pub unassessed: Vec<String>,
}

impl Coverage {
    /// Compare two full commit IDs with the symbols reported as changed.
    pub fn between(
        root: &Path,
        base: &str,
        head: &str,
        changed: &[Node],
    ) -> Result<Self, git2::Error> {
        let repo = Repository::open(root)?;
        let tree = |id: &str| {
            Oid::from_str(id)
                .and_then(|oid| repo.find_commit(oid))
                .and_then(|commit| commit.tree())
        };
        let (base, head) = (tree(base)?, tree(head)?);
        let diff = repo.diff_tree_to_tree(Some(&base), Some(&head), None)?;
        let assessed: HashSet<Cow<'_, str>> = changed
            .iter()
            .map(|node| node.file.to_string_lossy())
            .collect();
        let files: BTreeSet<String> = diff
            .deltas()
            .flat_map(|delta| {
                [delta.old_file(), delta.new_file()]
                    .map(|file| file.path().map(|path| path.to_string_lossy().into_owned()))
            })
            .flatten()
            .filter(|file| !assessed.contains(file.as_str()))
            .collect();
        Ok(Self {
            unassessed: files.into_iter().collect(),
        })
    }

    /// `NONE` claims that nothing changed, so it must not cover for files the
    /// graph says nothing about.
    pub fn risk(&self, impact: &Impact) -> &'static str {
        if impact.changed.is_empty() && !self.unassessed.is_empty() {
            "UNKNOWN"
        } else {
            impact.risk
        }
    }

    pub fn to_json(&self) -> Value {
        let count = self.unassessed.len();
        let listed = &self.unassessed[..count.min(MAX_UNASSESSED_FILES)];
        json!({
            "state": if count == 0 { "complete" } else { "partial" },
            "unassessed_file_count": count,
            "unassessed_files": listed,
            "truncated": count > listed.len(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn listed_files_are_bounded_and_the_count_is_exact() {
        for (count, state, listed) in [
            (0usize, "complete", 0usize),
            (50, "partial", 50),
            (51, "partial", 50),
        ] {
            let coverage = Coverage {
                unassessed: (0..count).map(|n| format!("{n:03}.sql")).collect(),
            };
            let json = coverage.to_json();
            assert_eq!(json["state"], state);
            assert_eq!(json["unassessed_file_count"], count);
            assert_eq!(
                json["unassessed_files"].as_array().map(Vec::len),
                Some(listed)
            );
            assert_eq!(json["truncated"], count > listed);
        }
    }
}
