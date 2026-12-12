//! Shared Git retention rules for daemon, hook, and manual branch GC.
use std::{collections::HashSet, path::Path};

use anyhow::{Context, Result};
use gitcortex_store::{
    branch::{self, BranchKind},
    kuzu::{BranchGcReport, KuzuGraphStore},
    meta::BranchEntry,
};

pub struct GitKeepState {
    local_branches: HashSet<String>,
    /// `(worktree_id_8hex, full_head_sha)` for each currently detached worktree.
    detached_heads: Vec<(String, String)>,
}

impl GitKeepState {
    pub fn load(repo_root: &Path) -> Result<Self> {
        let refs_out = std::process::Command::new("git")
            .args(["for-each-ref", "--format=%(refname:lstrip=2)", "refs/heads"])
            .current_dir(repo_root)
            .output()
            .context("git for-each-ref failed")?;
        if !refs_out.status.success() {
            anyhow::bail!("git for-each-ref refs/heads failed");
        }
        let local_branches: HashSet<String> = String::from_utf8(refs_out.stdout)?
            .lines()
            .filter(|l| !l.is_empty())
            .map(ToOwned::to_owned)
            .collect();

        let wt_out = std::process::Command::new("git")
            .args(["worktree", "list", "--porcelain", "-z"])
            .current_dir(repo_root)
            .output()
            .context("git worktree list failed")?;
        if !wt_out.status.success() {
            anyhow::bail!("git worktree list failed");
        }
        // Treat unreadable inventories as unknown rather than pruning from them.
        let text = String::from_utf8(wt_out.stdout)?;
        let mut detached_heads = Vec::new();
        for record in text.split("\0\0") {
            let mut path = None;
            let mut head = None;
            let mut detached = false;
            for field in record.split('\0') {
                if let Some(value) = field.strip_prefix("worktree ") {
                    path = Some(value);
                } else if let Some(value) = field.strip_prefix("HEAD ") {
                    head = Some(value);
                } else if field == "detached" {
                    detached = true;
                }
            }
            if detached {
                let (Some(path), Some(head)) = (path, head) else {
                    anyhow::bail!("incomplete detached worktree record");
                };
                detached_heads.push((branch::worktree_id(Path::new(path)), head.to_owned()));
            }
        }

        Ok(Self {
            local_branches,
            detached_heads,
        })
    }

    pub fn should_keep(&self, entry: &BranchEntry) -> bool {
        // A valid local ref can look like a detached snapshot key.
        if self.local_branches.contains(&entry.name) {
            return true;
        }
        match entry.kind {
            BranchKind::Commit => true,
            BranchKind::Branch => false,
            BranchKind::Detached => {
                if let Some(wt_id) = entry.worktree_id.as_deref() {
                    let short_sha = entry
                        .name
                        .strip_prefix(&format!("detached_{wt_id}_"))
                        .unwrap_or(&entry.name);
                    self.detached_heads
                        .iter()
                        .any(|(id, sha)| id == wt_id && sha.starts_with(short_sha))
                } else {
                    self.detached_heads
                        .iter()
                        .any(|(_, sha)| sha.starts_with(&entry.name))
                }
            }
        }
    }
}

pub fn prune_stale_branches(
    repo_root: &Path,
    store: &mut KuzuGraphStore,
) -> Result<BranchGcReport> {
    let state = GitKeepState::load(repo_root)?;
    Ok(store.prune_branches(&|entry| state.should_keep(entry))?)
}
