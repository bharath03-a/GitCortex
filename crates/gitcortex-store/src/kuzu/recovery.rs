//! Resumes a compaction, restore or prune that was killed between file steps.

use std::{collections::BTreeSet, fs, path::Path};

use gitcortex_core::error::{GitCortexError, Result};

use super::compact::{compare_with_backup, BackupCheck};
use crate::{
    branch,
    swap::{self, SwapFiles, BACKUP_PREFIX, DISCARD_PREFIX, STAGING_PREFIX},
};

/// Never equal to a rules hash, so the next index run replaces every file. A
/// missing marker would match a repository without ignore rules, and files
/// deleted since the restored graph was written would keep their symbols.
const REBUILD_RULES_MARKER: &str = "rebuild-after-restore";

/// Whether the graph may be used after recovery.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Recovery {
    Usable,
    /// A WAL without its database. gcx 0.8.x left a backup WAL alone both after a
    /// harmless interrupted cleanup and after a restore that lost rows. A live WAL
    /// alone is left by a killed `gcx clean`.
    MayBeIncomplete,
}

impl Recovery {
    pub(super) fn require_usable(self) -> Result<()> {
        match self {
            Self::Usable => Ok(()),
            Self::MayBeIncomplete => Err(GitCortexError::Store(
                "index unavailable: an interrupted compaction or cleanup may have lost rows from this graph. Run `gcx clean && gcx init` to rebuild it".to_owned(),
            )),
        }
    }
}

/// Withdraw every branch's claim to hold its last indexed commit.
fn withdraw_index_claims(dir: &Path) -> Result<()> {
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if path.extension().is_some_and(|ext| ext == "sha") {
            let rules = path.with_extension("ignore");
            branch::write_atomic(&rules, REBUILD_RULES_MARKER.as_bytes())?;
            // An empty marker would mean that there are no ignore rules.
            swap::sync_file(&rules)?;
            fs::remove_file(&path)?;
        }
    }
    swap::sync_dir(dir)
}

/// Suffixes of the swaps with files left in `dir`, oldest first.
fn leftover_numbers(dir: &Path) -> Result<BTreeSet<(Option<u64>, String)>> {
    let mut suffixes = BTreeSet::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let is_dir = entry.file_type()?.is_dir();
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let suffix = if is_dir {
            // gcx only names staging directories after a timestamp.
            name.strip_prefix(STAGING_PREFIX)
                .filter(|suffix| suffix.parse::<u64>().is_ok())
        } else {
            name.strip_prefix(BACKUP_PREFIX)
                .map(|rest| rest.strip_suffix(".wal").unwrap_or(rest))
                .or_else(|| name.strip_prefix(DISCARD_PREFIX))
        };
        if let Some(suffix) = suffix.filter(|suffix| !suffix.is_empty()) {
            suffixes.insert((suffix.parse::<u64>().ok(), suffix.to_owned()));
        }
    }
    Ok(suffixes)
}

fn leftover_swaps(dir: &Path) -> Result<Vec<SwapFiles>> {
    Ok(leftover_numbers(dir)?
        .into_iter()
        .map(|(_, suffix)| SwapFiles::new(dir, &suffix))
        .collect())
}

/// A number for the next swap, higher than that of any leftover even if the
/// clock went back.
pub(super) fn next_swap_number(dir: &Path, now: u64) -> Result<u64> {
    let newest = leftover_numbers(dir)?
        .into_iter()
        .filter_map(|(n, _)| n)
        .max();
    let next = match newest {
        Some(newest) => newest.checked_add(1).ok_or_else(|| {
            GitCortexError::Store(format!(
                "a compaction leftover in {} has an invalid number; review it with `gcx storage prune --backups`",
                dir.display()
            ))
        })?,
        None => 0,
    };
    Ok(next.max(now))
}

fn has_staged_graph(swap: &SwapFiles) -> bool {
    swap::is_regular_file(&swap.staging.join("graph.kuzu"))
}

fn has_backup(swap: &SwapFiles) -> bool {
    swap::is_regular_file(&swap.backup_db)
}

fn is_discarded(swap: &SwapFiles) -> bool {
    swap::is_regular_file(&swap.discard_db) && !swap::exists(&swap.backup_db)
}

/// Bring the files in `dir` to a state that is safe to open, or change nothing
/// and say why not. Callers must hold the exclusive repository lock and must
/// not have the graph open.
pub(super) fn recover(repo_id: &str) -> Result<Recovery> {
    recover_dir(&branch::data_dir(repo_id))
}

pub(super) fn recover_dir(dir: &Path) -> Result<Recovery> {
    if !dir.try_exists()? {
        return Ok(Recovery::Usable);
    }
    let [live_db, _] = branch::payload_files_in_dir(dir);
    let swaps = leftover_swaps(dir)?;

    let orphan_wal = swaps.iter().any(|swap| {
        swap::exists(&swap.backup_wal)
            && !swap::exists(&swap.backup_db)
            && !swap::exists(&swap.discard_db)
    });
    if orphan_wal {
        return Ok(Recovery::MayBeIncomplete);
    }

    for swap in &swaps {
        undo_partial_publish(dir, swap)?;
    }
    if !live_db.try_exists()? && restore_live_graph(dir, &swaps)? == Recovery::MayBeIncomplete {
        return Ok(Recovery::MayBeIncomplete);
    }
    for swap in &swaps {
        finish_swap(swap)?;
    }
    Ok(Recovery::Usable)
}

/// gcx 0.8.x published the new database and then its WAL. Killed in between, the
/// live graph lacks the rows in that WAL, and an earlier version may have
/// written to it since.
fn undo_partial_publish(dir: &Path, swap: &SwapFiles) -> Result<()> {
    let [staged_db, staged_wal] = branch::payload_files_in_dir(&swap.staging);
    if !has_backup(swap)
        || !swap::exists(&swap.live_db)
        || swap::exists(&staged_db)
        || !is_nonempty_file(&staged_wal)
    {
        return Ok(());
    }
    withdraw_index_claims(dir)?;
    if !swap::exists(&swap.live_wal) {
        // Back to an unfinished swap, whose backup is restored next.
        swap::rename(&swap.live_db, &staged_db)?;
    }
    Ok(())
}

fn is_nonempty_file(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.is_file() && m.len() > 0)
}

/// The live graph is missing: restore the backup of an unfinished swap, or else
/// the newest one.
///
/// Only an unfinished swap, whose staged graph is still in place, proves the
/// backup is the last live graph. Otherwise index claims are withdrawn first,
/// so neither an older backup nor an empty graph is certified, and a live WAL
/// that may belong to another database is not replayed into either.
fn restore_live_graph(dir: &Path, swaps: &[SwapFiles]) -> Result<Recovery> {
    let newest_first = || swaps.iter().rev().filter(|swap| has_backup(swap));
    let unfinished = newest_first().find(|swap| has_staged_graph(swap));
    let chosen = unfinished.or_else(|| newest_first().next());
    if let Some(swap) = chosen {
        swap.refuse_two_wals()?;
    }
    let [_, live_wal] = branch::payload_files_in_dir(dir);
    if unfinished.is_none() && is_nonempty_file(&live_wal) {
        return Ok(Recovery::MayBeIncomplete);
    }
    let is_last_live_graph = unfinished.is_some() && !swaps.iter().any(is_discarded);
    if !is_last_live_graph {
        withdraw_index_claims(dir)?;
    }
    if let Some(swap) = chosen {
        if unfinished.is_none() && swap::exists(&swap.backup_wal) {
            // Killed between the two renames, this looks like an unfinished swap
            // and is resumed. The claims are already withdrawn.
            swap.mark_unfinished()?;
        }
        swap.restore_backup()?;
        tracing::warn!(
            backup = %swap.backup_db.display(),
            "graph.kuzu was missing; restored it from a compaction backup"
        );
    }
    Ok(Recovery::Usable)
}

/// Finish one swap whose live graph is in place, or was lost for good.
fn finish_swap(swap: &SwapFiles) -> Result<()> {
    if is_discarded(swap) {
        return swap.finish_discard();
    }
    if !has_backup(swap) {
        // Staging only ever holds copies.
        return swap.remove_staging();
    }
    // The staging directory outlives the swap, so without it this backup was
    // already compared, or predates a restore. `gcx storage prune` can still
    // compare it; doing so on every open would slow down every query.
    if !swap::exists(&swap.staging) {
        return Ok(());
    }
    let dir = swap.live_db.parent().unwrap_or(Path::new("."));
    let (reason, compared) = match compare_with_backup(dir, &swap.backup_db) {
        BackupCheck::Same => return swap.discard_backup(),
        BackupCheck::Differs => ("its rows differ from the graph".to_owned(), true),
        BackupCheck::Unreadable(reason) => (reason, false),
    };
    tracing::warn!(
        backup = %swap.backup_db.display(),
        %reason,
        "kept a compaction backup; run `gcx storage prune --backups` to review it"
    );
    if compared {
        swap.remove_staging()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn swap_numbers_skip_every_kind_of_leftover() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(next_swap_number(dir.path(), 5).unwrap(), 5);
        for (n, name) in [(7, "discard-7"), (8, "pre-compact-8.wal")] {
            fs::write(dir.path().join(format!("graph.kuzu.{name}")), b"x").unwrap();
            assert_eq!(next_swap_number(dir.path(), 5).unwrap(), n + 1);
        }
        fs::create_dir(dir.path().join("compact-9")).unwrap();
        assert_eq!(next_swap_number(dir.path(), 5).unwrap(), 10);
        assert_eq!(next_swap_number(dir.path(), 50).unwrap(), 50);
    }
}
