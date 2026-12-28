use std::path::{Path, PathBuf};

use anyhow::Context;
use git2::{
    Delta, Diff, DiffDelta, DiffOptions, Index, IndexEntryExtendedFlag, Patch, Repository, Tree,
};
use gitcortex_indexer::IncrementalIndexer;

use super::readiness::is_indexable_source_bytes;

/// Inclusive 1-based line range.
type Lines = (u32, u32);

/// Changed lines of one indexed source file.
pub(crate) struct FileChange {
    pub path: PathBuf,
    /// Lines added or edited, in the changed file.
    pub new_lines: Vec<Lines>,
    /// Lines removed or edited, in `HEAD`.
    pub old_lines: Vec<Lines>,
    /// Source in `HEAD`, if lines were removed from an indexable file.
    pub old_source: Option<String>,
    pub deleted: bool,
}

/// Staged changes, or all changes against `HEAD` if nothing is staged. Read
/// through libgit2 so that no diff setting of the user alters the result.
/// `None` if there are no changes at all; files outside the index are skipped.
pub(crate) fn working_changes(repo_root: &Path) -> anyhow::Result<Option<Vec<FileChange>>> {
    let repo = Repository::open(repo_root)?;
    let indexer = IncrementalIndexer::new(repo_root)?;
    let head = match repo.head() {
        Ok(head) => Some(head.peel_to_tree()?),
        Err(e) if e.code() == git2::ErrorCode::UnbornBranch => None,
        Err(e) => return Err(e.into()),
    };
    let git_index = repo.index()?;
    let staged = repo.diff_tree_to_index(head.as_ref(), None, Some(&mut options()))?;
    // During a conflicted merge the cleanly merged files are staged, but the
    // resolutions exist only on disk.
    let use_staged = !git_index.has_conflicts()
        && staged
            .deltas()
            .any(|delta| !is_intent_to_add(&git_index, &delta));
    let diff = if use_staged {
        staged
    } else {
        // Compared without the index, which hides conflicted files.
        let mut options = options();
        options
            .include_untracked(true)
            .recurse_untracked_dirs(true)
            .show_untracked_content(true);
        repo.diff_tree_to_workdir(head.as_ref(), Some(&mut options))?
    };
    let tracked: Vec<usize> = diff
        .deltas()
        .enumerate()
        .filter(|(_, delta)| delta.status() != Delta::Untracked || in_index(&git_index, delta))
        .map(|(position, _)| position)
        .collect();
    if tracked.is_empty() {
        return Ok(None);
    }
    tracked
        .into_iter()
        .filter_map(|position| {
            file_change(&repo, &indexer, head.as_ref(), &diff, position).transpose()
        })
        .collect::<anyhow::Result<_>>()
        .map(Some)
}

/// Whether the entry comes from `git add --intent-to-add`.
fn is_intent_to_add(index: &Index, delta: &DiffDelta<'_>) -> bool {
    delta
        .new_file()
        .path()
        .and_then(|path| index.get_path(path, 0))
        .is_some_and(|entry| {
            IndexEntryExtendedFlag::from_bits_truncate(entry.flags_extended)
                .contains(IndexEntryExtendedFlag::INTENT_TO_ADD)
        })
}

/// Whether any stage of the index holds the file, conflict stages included.
fn in_index(index: &Index, delta: &DiffDelta<'_>) -> bool {
    delta
        .new_file()
        .path()
        .is_some_and(|path| (0..=3).any(|stage| index.get_path(path, stage).is_some()))
}

fn options() -> DiffOptions {
    let mut options = DiffOptions::new();
    options
        .context_lines(0)
        .interhunk_lines(0)
        .ignore_submodules(true)
        .force_text(true);
    options
}

fn file_change(
    repo: &Repository,
    indexer: &IncrementalIndexer,
    head: Option<&Tree<'_>>,
    diff: &Diff<'_>,
    position: usize,
) -> anyhow::Result<Option<FileChange>> {
    let Some(delta) = diff.get_delta(position) else {
        return Ok(None);
    };
    let Some(path) = delta.new_file().path().or_else(|| delta.old_file().path()) else {
        return Ok(None);
    };
    if !indexer.includes_committed_path(path) {
        return Ok(None);
    }
    let path = path.to_owned();
    let deleted = delta.status() == Delta::Deleted;
    let Some(patch) = Patch::from_diff(diff, position)? else {
        return Ok(None);
    };
    let (mut old_lines, mut new_lines) = (Vec::new(), Vec::new());
    for hunk in 0..patch.num_hunks() {
        let (hunk, _) = patch.hunk(hunk)?;
        old_lines.extend(lines(hunk.old_start(), hunk.old_lines()));
        new_lines.extend(lines(hunk.new_start(), hunk.new_lines()));
    }
    let old_source = match head {
        Some(head) if !old_lines.is_empty() => {
            let blob = head
                .get_path(&path)
                .and_then(|entry| repo.find_blob(entry.id()))
                .with_context(|| format!("HEAD version of {}", path.display()))?;
            is_indexable_source_bytes(blob.content())
                .then(|| String::from_utf8_lossy(blob.content()).into_owned())
        }
        _ => None,
    };
    Ok(Some(FileChange {
        path,
        new_lines,
        old_lines,
        old_source,
        deleted,
    }))
}

fn lines(start: u32, count: u32) -> Option<Lines> {
    (count > 0).then(|| (start, start + count - 1))
}
