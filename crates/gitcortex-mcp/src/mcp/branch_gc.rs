//! Shared Git retention rules for daemon, hook, and manual branch GC.
use std::{cell::Cell, collections::HashSet, path::Path, time::Instant};

use anyhow::{Context, Result};
use gitcortex_store::{
    branch::{self, BranchKind},
    kuzu::{BranchGcReport, KuzuGraphStore},
    meta::BranchEntry,
};

struct GitOutput {
    code: Option<i32>,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

impl From<std::process::Output> for GitOutput {
    fn from(out: std::process::Output) -> Self {
        Self {
            code: out.status.code(),
            stdout: out.stdout,
            stderr: out.stderr,
        }
    }
}

const BRANCH_REF: &str = "branch refs/heads/";

/// Kuzu ignores case in table names, and some filesystems do in sidecar names,
/// so keys that fold together can name the same storage. Per-character folding also matches
/// pairs such as the Greek sigmas that lowercasing alone keeps apart.
fn storage_identity(key: &str) -> String {
    key.chars()
        .flat_map(char::to_uppercase)
        .flat_map(char::to_lowercase)
        .collect()
}

pub struct GitKeepState {
    /// Full names under `refs/heads/`, plus every checked-out spelling.
    local_branches: HashSet<String>,
    preserve_detached: bool,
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
            .env("LC_ALL", "C")
            .env("LANGUAGE", "C")
            .current_dir(repo_root)
            .output()
            .context("git worktree list failed")?;
        Self::from_inventory(local_branches, &wt_out.into(), || {
            std::process::Command::new("git")
                .args(["worktree", "list", "--porcelain"])
                .current_dir(repo_root)
                .output()
                .map(Into::into)
                .context("legacy git worktree list failed")
        })
    }

    fn from_inventory(
        mut local_branches: HashSet<String>,
        wt_out: &GitOutput,
        legacy_list: impl FnOnce() -> Result<GitOutput>,
    ) -> Result<Self> {
        // Older Git (including 2.15) rejects -z. Its line-oriented output
        // cannot represent every worktree path unambiguously. Validate that
        // the inventory is available, then keep every detached snapshot.
        if wt_out.code == Some(129)
            && String::from_utf8_lossy(&wt_out.stderr).contains("unknown switch `z'")
        {
            let legacy = legacy_list()?;
            if legacy.code != Some(0) || !legacy.stdout.starts_with(b"worktree ") {
                anyhow::bail!("legacy git worktree inventory unavailable");
            }
            local_branches.extend(
                String::from_utf8_lossy(&legacy.stdout)
                    .lines()
                    .filter_map(|line| line.strip_prefix(BRANCH_REF))
                    .map(ToOwned::to_owned),
            );
            return Ok(Self {
                local_branches,
                preserve_detached: true,
                detached_heads: Vec::new(),
            });
        }
        if wt_out.code != Some(0) || !wt_out.stdout.starts_with(b"worktree ") {
            anyhow::bail!("git worktree list failed");
        }
        // Treat unreadable inventories as unknown rather than pruning from them.
        let text = std::str::from_utf8(&wt_out.stdout)?;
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
                } else if let Some(value) = field.strip_prefix(BRANCH_REF) {
                    local_branches.insert(value.to_owned());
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
            preserve_detached: false,
            detached_heads,
        })
    }

    pub fn should_keep(&self, entry: &BranchEntry) -> bool {
        // A valid local ref can look like a detached snapshot key. Indexing uses
        // Git's short name, which gains a prefix when a tag shares the name.
        let name = entry.name.as_str();
        if [
            Some(name),
            name.strip_prefix("heads/"),
            name.strip_prefix("refs/heads/"),
        ]
        .into_iter()
        .flatten()
        .any(|branch| self.local_branches.contains(branch))
        {
            return true;
        }
        let storage = storage_identity(&entry.key);
        if self
            .local_branches
            .iter()
            .any(|live| storage_identity(&branch::sanitize(live)) == storage)
        {
            return true;
        }
        match entry.kind {
            BranchKind::Commit => true,
            // Uppercase hex shares storage with a possibly live snapshot key.
            BranchKind::Branch => branch::key_kind(&storage) != BranchKind::Branch,
            BranchKind::Detached if self.preserve_detached => true,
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

/// Prune at most `max_drops` stale branches, starting no drop after
/// `deadline`. Also returns whether stale branches remain for a later run.
pub fn prune_stale_branches_bounded(
    repo_root: &Path,
    store: &mut KuzuGraphStore,
    max_drops: usize,
    deadline: Instant,
) -> Result<(BranchGcReport, bool)> {
    let state = GitKeepState::load(repo_root)?;
    let dropping = Cell::new(0usize);
    let deferred = Cell::new(false);
    let report = store.prune_branches(&|entry| {
        if state.should_keep(entry) {
            return true;
        }
        if dropping.get() >= max_drops || Instant::now() >= deadline {
            deferred.set(true);
            return true;
        }
        dropping.set(dropping.get() + 1);
        false
    })?;
    Ok((report, deferred.get()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHA: &str = "0123456789abcdef0123456789abcdef01234567";

    fn out(code: i32, stdout: &[u8], stderr: &str) -> GitOutput {
        GitOutput {
            code: Some(code),
            stdout: stdout.to_vec(),
            stderr: stderr.as_bytes().to_vec(),
        }
    }

    fn legacy_reject() -> GitOutput {
        out(
            129,
            b"",
            "error: unknown switch `z'\nusage: git worktree list",
        )
    }

    fn entry(name: &str, kind: BranchKind, wt: Option<&str>) -> BranchEntry {
        BranchEntry {
            name: name.to_owned(),
            key: name.to_owned(),
            kind,
            worktree_id: wt.map(ToOwned::to_owned),
            last_indexed_at: 0,
        }
    }

    fn no_legacy() -> Result<GitOutput> {
        panic!("legacy listing must not run")
    }

    #[test]
    fn legacy_git_preserves_every_detached_snapshot() {
        let legacy = format!("worktree /r\nHEAD {SHA}\ndetached\n\n");
        let state = GitKeepState::from_inventory(
            HashSet::from(["main".to_owned()]),
            &legacy_reject(),
            || Ok(out(0, legacy.as_bytes(), "")),
        )
        .expect("legacy inventory");
        assert!(state.preserve_detached);
        assert!(state.should_keep(&entry("detached_aa_ffff", BranchKind::Detached, Some("aa"))));
        assert!(state.should_keep(&entry("main", BranchKind::Branch, None)));
        assert!(!state.should_keep(&entry("gone", BranchKind::Branch, None)));
    }

    #[test]
    fn every_short_form_of_a_live_branch_is_kept() {
        let state = GitKeepState::from_inventory(
            HashSet::from(["main".to_owned()]),
            &out(0, b"worktree /r\0branch refs/heads/main\0\0", ""),
            no_legacy,
        )
        .expect("inventory");
        for name in ["main", "heads/main", "refs/heads/main"] {
            assert!(
                state.should_keep(&entry(name, BranchKind::Branch, None)),
                "{name}"
            );
        }
        for name in ["gone", "heads/gone", "refs/heads/gone", "tags/main"] {
            assert!(
                !state.should_keep(&entry(name, BranchKind::Branch, None)),
                "{name}"
            );
        }
    }

    // On case-insensitive filesystems HEAD can spell a branch differently from
    // the ref listing, and indexing follows HEAD.
    #[test]
    fn branch_checked_out_under_another_spelling_is_kept() {
        let modern = format!("worktree /r\0HEAD {SHA}\0branch refs/heads/Main\0\0");
        let legacy = format!("worktree /r\nHEAD {SHA}\nbranch refs/heads/Main\n\n");
        let branches = HashSet::from(["main".to_owned()]);
        let states = [
            GitKeepState::from_inventory(
                branches.clone(),
                &out(0, modern.as_bytes(), ""),
                no_legacy,
            ),
            GitKeepState::from_inventory(branches, &legacy_reject(), || {
                Ok(out(0, legacy.as_bytes(), ""))
            }),
        ];
        for state in states {
            let state = state.expect("inventory");
            assert!(state.should_keep(&entry("Main", BranchKind::Branch, None)));
            assert!(state.should_keep(&entry("heads/Main", BranchKind::Branch, None)));
        }
    }

    #[test]
    fn entry_sharing_storage_with_a_live_branch_is_kept() {
        let state = GitKeepState::from_inventory(
            HashSet::from(["foo".to_owned(), "feat/x".to_owned(), "\u{3c3}a".to_owned()]),
            &out(0, b"worktree /r\0branch refs/heads/foo\0\0", ""),
            no_legacy,
        )
        .expect("inventory");
        let keeps = |name: &str, kind| {
            state.should_keep(&BranchEntry {
                key: branch::sanitize(name),
                ..entry(name, kind, None)
            })
        };
        // Final, medial and capital sigma all fold together.
        for name in ["Foo", "FOO", "\u{3a3}A", "\u{3c2}a"] {
            assert!(keeps(name, BranchKind::Branch), "{name}");
        }
        // Snapshot keys are lowercase hex, so this shares one's storage.
        assert!(keeps("DEADBEEF", BranchKind::Branch));
        // A digest of the exact name separates these keys.
        for name in ["Feat/x", "fool", "gone"] {
            assert!(!keeps(name, BranchKind::Branch), "{name}");
        }
    }

    #[test]
    fn legacy_git_with_unusable_inventory_aborts() {
        for legacy in [
            out(0, b"", ""),
            out(1, b"worktree /r\n", ""),
            out(0, b"garbage", ""),
        ] {
            let err =
                GitKeepState::from_inventory(HashSet::new(), &legacy_reject(), move || Ok(legacy));
            assert!(err.is_err());
        }
        let spawn_err = GitKeepState::from_inventory(HashSet::new(), &legacy_reject(), || {
            anyhow::bail!("spawn failed")
        });
        assert!(spawn_err.is_err());
    }

    #[test]
    fn other_129_failures_do_not_take_legacy_path() {
        let other = out(129, b"", "usage: git worktree list");
        assert!(GitKeepState::from_inventory(HashSet::new(), &other, no_legacy).is_err());
    }

    #[test]
    fn malformed_inventory_aborts() {
        let cases: Vec<GitOutput> = vec![
            out(128, b"", "fatal: not a git repository"),
            out(0, b"", ""),
            out(0, b"bogus\0\0", ""),
            out(0, b"worktree /r\0HEAD \xff\xfe\0detached\0\0", ""),
        ];
        for case in &cases {
            assert!(GitKeepState::from_inventory(HashSet::new(), case, no_legacy).is_err());
        }
    }

    #[test]
    fn incomplete_detached_record_aborts() {
        let missing_head = b"worktree /r\0branch refs/heads/main\0\0worktree /d\0detached\0\0";
        let missing_path = format!("worktree /r\0\0HEAD {SHA}\0detached\0\0");
        for case in [&missing_head[..], missing_path.as_bytes()] {
            let err = GitKeepState::from_inventory(HashSet::new(), &out(0, case, ""), no_legacy)
                .err()
                .expect("incomplete record must abort");
            assert!(err
                .to_string()
                .contains("incomplete detached worktree record"));
        }
    }

    #[test]
    fn complete_inventory_keeps_only_live_detached_heads() {
        let inv = format!("worktree /r\0HEAD {SHA}\0branch refs/heads/main\0\0worktree /d\0HEAD {SHA}\0detached\0\0");
        let state =
            GitKeepState::from_inventory(HashSet::new(), &out(0, inv.as_bytes(), ""), no_legacy)
                .expect("inventory");
        let wt = branch::worktree_id(Path::new("/d"));
        let live = format!("detached_{wt}_{}", &SHA[..8]);
        assert!(state.should_keep(&entry(&live, BranchKind::Detached, Some(&wt))));
        let stale = format!("detached_{wt}_deadbeef");
        assert!(!state.should_keep(&entry(&stale, BranchKind::Detached, Some(&wt))));
    }
}
