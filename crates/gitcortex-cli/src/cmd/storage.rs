use std::{io::Write, path::PathBuf};

use anyhow::{Context, Result};
use clap::{Subcommand, ValueEnum};
use gitcortex_mcp::mcp::branch_gc::{prune_stale_branches, GitKeepState};
use gitcortex_store::{
    branch,
    kuzu::{CompactReport, KuzuGraphStore, ReclaimOutcome, ReclaimSkip},
    lifecycle::{empty_trash, trash_bytes},
    unrecorded::{cancel_offer, take_offer, write_offer, UNUSED_DAYS},
    usage::{
        apply_prune, inspect_repo_dir, plan_prune, scan_store_root, PrunePolicy, RepoStatus,
        RepoUsage,
    },
};

use crate::{
    cmd::{auto_cleanup, unrecorded},
    style::{header_style, hint_style, name_style, paint},
};

#[derive(Subcommand)]
pub enum StorageCmd {
    /// Inspect local GitCortex graph storage usage (current repository by default).
    List {
        /// List every store directory under the local GitCortex data root.
        #[arg(long)]
        all: bool,
        /// Output machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Report path-free disk totals for all local GitCortex stores as JSON.
    Summary,
    /// Reclaim orphaned stores, historical backups, or stale unknown stores (dry-run by default).
    Prune {
        /// Select stores whose repository directory was deleted, including those that
        /// automatic cleanup removes later.
        #[arg(long)]
        orphaned: bool,
        /// Select historical `*.bak-*` dirs and leftover `graph.kuzu.pre-compact-*` payloads.
        #[arg(long)]
        backups: bool,
        /// Select stores that do not record their checkout, if no checkout was found for
        /// them and they were not used for 30 days.
        #[arg(long, group = "unrecorded_stores")]
        unrecorded: bool,
        /// Like `--unrecorded`, for stores that were not used for DAYS days.
        #[arg(long, value_name = "DAYS", group = "unrecorded_stores")]
        unknown_older_than: Option<u32>,
        /// Look for checkouts in this folder too, for example on another drive.
        /// Can be repeated.
        #[arg(long, value_name = "FOLDER", requires = "unrecorded_stores")]
        search: Vec<PathBuf>,
        /// Keep this store, given by its name or path in the list. Can be repeated.
        #[arg(long, value_name = "STORE", requires = "unrecorded_stores")]
        keep: Vec<PathBuf>,
        /// Perform the deletions (without `--apply`, only prints the plan).
        #[arg(long)]
        apply: bool,
    },
    /// Show what automatic cleanup removes next, or switch it on or off.
    ///
    /// Once a day after a git hook, it removes stores whose checkout was deleted
    /// and that have not been used for 7 days.
    AutoCleanup {
        #[arg(value_enum)]
        switch: Option<Switch>,
    },
    /// Garbage-collect deleted branches and stale detached snapshots (dry-run by default).
    Gc {
        /// Drop the eligible branch tables and sidecars (without `--apply`, only prints the plan).
        #[arg(long)]
        apply: bool,
    },
    /// Reclaim unused space inside `graph.kuzu` via atomic payload swap (dry-run by default).
    Compact {
        /// Replace the graph only if that frees enough disk space.
        /// Otherwise print why it was skipped and exit successfully.
        #[arg(long, requires = "apply")]
        if_needed: bool,
        /// Perform the compaction (without `--apply`, only prints current payload usage).
        #[arg(long)]
        apply: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Switch {
    On,
    Off,
}

pub fn run(cmd: StorageCmd) -> Result<()> {
    match cmd {
        StorageCmd::List { all, json } => run_list(all, json),
        StorageCmd::Summary => {
            let summary = gitcortex_store::usage::summarize_storage_roots(
                &branch::data_root(),
                &branch::cache_root(),
            )?;
            println!("{}", serde_json::to_string_pretty(&summary)?);
            Ok(())
        }
        StorageCmd::Prune {
            orphaned,
            backups,
            unrecorded,
            unknown_older_than,
            search,
            keep,
            apply,
        } => {
            let unused_days = unknown_older_than.or(unrecorded.then_some(UNUSED_DAYS));
            run_prune(orphaned, backups, unused_days, &search, &keep, apply)
        }
        StorageCmd::AutoCleanup { switch } => auto_cleanup::run(switch),
        StorageCmd::Gc { apply } => run_gc(apply),
        StorageCmd::Compact {
            if_needed: true, ..
        } => run_compact_if_needed(),
        StorageCmd::Compact { apply, .. } => run_compact(apply),
    }
}

fn current_repo_root() -> Result<PathBuf> {
    let output = std::process::Command::new("git")
        .args(["rev-parse", "--show-toplevel"])
        .output()
        .context("git rev-parse --show-toplevel failed")?;
    if !output.status.success() {
        anyhow::bail!(
            "not inside a git repository (use `gcx storage list --all` to inspect every local store)"
        );
    }
    let raw = String::from_utf8(output.stdout)?.trim().to_owned();
    if raw.is_empty() {
        anyhow::bail!("git rev-parse --show-toplevel returned an empty path");
    }
    Ok(PathBuf::from(raw))
}

fn run_list(all: bool, json: bool) -> Result<()> {
    let entries: Vec<RepoUsage> = if all {
        scan_store_root(&branch::data_root())?
    } else {
        let repo_root = current_repo_root()?;
        let repo_id = branch::storage_repo_id(&repo_root);
        let dir = branch::data_dir(&repo_id);
        if dir.exists() {
            vec![inspect_repo_dir(&dir)?]
        } else {
            Vec::new()
        }
    };

    if json {
        println!("{}", serde_json::to_string_pretty(&entries)?);
        return Ok(());
    }

    if entries.is_empty() {
        if all {
            println!(
                "{}",
                paint(
                    hint_style(),
                    &format!(
                        "No GitCortex stores found in {}",
                        branch::data_root().display()
                    )
                )
            );
        } else {
            println!(
                "{}",
                paint(
                    hint_style(),
                    "No local GitCortex store for this repository yet. Run `gcx init` to create one."
                )
            );
        }
        return Ok(());
    }

    let mut total_bytes = 0u64;
    for entry in &entries {
        total_bytes = total_bytes.saturating_add(entry.bytes);
        let status = status_label(entry.status);
        let size = format_bytes(entry.bytes);
        let target = entry
            .meta
            .as_ref()
            .map(|m| m.worktree_root.display().to_string())
            .unwrap_or_else(|| entry.dir.display().to_string());
        println!(
            "{}  {:>9}  {:>3} br  {}  {}",
            paint(header_style(), &format!("{status:<11}")),
            paint(name_style(), &size),
            entry.branches.len(),
            paint(hint_style(), &entry.repo_id),
            target,
        );
    }

    if all {
        println!(
            "\n{} {} across {} store(s) in {}",
            paint(header_style(), "total:"),
            paint(name_style(), &format_bytes(total_bytes)),
            entries.len(),
            branch::data_root().display(),
        );
    }
    Ok(())
}

fn run_prune(
    orphaned: bool,
    backups: bool,
    unused_days: Option<u32>,
    search: &[PathBuf],
    keep: &[PathBuf],
    apply: bool,
) -> Result<()> {
    let root = branch::data_root();
    if unused_days.is_some() && !apply {
        // First, because the search can fail or be interrupted.
        cancel_offer(&root)?;
    }
    let policy = if !orphaned && !backups && unused_days.is_none() {
        PrunePolicy::default()
    } else {
        PrunePolicy {
            orphaned,
            backups,
            unrecorded: unused_days
                .map(|days| unrecorded::search(&root, days, search))
                .transpose()?,
        }
    };

    let plan = plan_prune(&root, &policy)?.keeping(keep)?;
    let plan = if policy.unrecorded.is_some() && apply {
        plan.only_offered(&take_offer(&root)?)
    } else {
        plan
    };
    if policy.unrecorded.is_some() && !apply {
        // Another preview can have finished during the search.
        cancel_offer(&root)?;
    }
    let trash = trash_bytes(&root);
    if apply {
        match empty_trash(&root) {
            Ok(0) => {}
            Ok(freed) => println!(
                "Deleted {} left by an interrupted removal.",
                format_bytes(freed)
            ),
            Err(error) => eprintln!("warning: cannot finish an interrupted removal: {error}"),
        }
    } else if trash > 0 {
        println!(
            "{} left by an interrupted removal; `--apply` deletes it.",
            format_bytes(trash)
        );
    }

    if let Some(policy) = &policy.unrecorded {
        unrecorded::print_kept(&plan, policy);
    }
    if plan.items.is_empty() {
        println!(
            "{}",
            paint(
                hint_style(),
                &format!("Nothing to prune in {}.", root.display())
            )
        );
        return Ok(());
    }

    for (usage, reason) in &plan.items {
        println!(
            "{}  {:>9}  {}{}",
            paint(header_style(), &format!("{reason:<18}")),
            paint(name_style(), &format_bytes(usage.bytes)),
            usage.dir.display(),
            if usage.status == RepoStatus::Unknown {
                unrecorded::details(&usage.dir)
            } else {
                String::new()
            },
        );
    }

    if !apply {
        println!(
            "\n{} {} across {} item(s). Re-run with `--apply` to delete.",
            paint(header_style(), "dry-run:"),
            paint(name_style(), &format_bytes(plan.bytes)),
            plan.items.len(),
        );
        if plan
            .items
            .iter()
            .any(|(usage, _)| usage.status == RepoStatus::Backup)
        {
            println!(
                "A backup is deleted only if its live graph can be read and returns the same rows. Index pages are not checked."
            );
        }
        if policy.unrecorded.is_some() {
            // Only now, because the output can end early, for example in a pager.
            std::io::stdout().flush()?;
            write_offer(&root, &plan)?;
        }
        return Ok(());
    }

    let report = apply_prune(&plan)?;
    println!(
        "\n{} {} reclaimed.",
        paint(header_style(), "pruned:"),
        paint(name_style(), &format_bytes(report.removed)),
    );
    if !report.skipped_changed.is_empty() {
        println!(
            "Skipped {} changed prune target(s). Run the preview again.",
            report.skipped_changed.len()
        );
    }
    for (path, reason) in &report.skipped_recovery {
        println!("Kept {}: {reason}.", path.display());
    }
    if !report.skipped_recovery.is_empty() {
        println!("Kept backups are never removed automatically; delete them by hand once the live graph is known good.");
    }

    if !report.skipped_locked.is_empty() {
        println!(
            "{} {} locked item(s) skipped:",
            paint(header_style(), "skipped:"),
            report.skipped_locked.len(),
        );
        for path in &report.skipped_locked {
            println!("  {}", path.display());
        }
    }
    Ok(())
}

fn run_gc(apply: bool) -> Result<()> {
    let repo_root = current_repo_root()?;
    let state = GitKeepState::load(&repo_root)?;

    let Some(mut store) = KuzuGraphStore::try_open_if_unlocked(&repo_root, "storage gc")? else {
        println!(
            "{}",
            paint(
                hint_style(),
                "Skipped branch GC: repository graph store is currently locked by another process."
            )
        );
        return Ok(());
    };

    let report = if apply {
        prune_stale_branches(&repo_root, &mut store, &state)?
    } else {
        store.plan_prune_branches(&|entry| state.should_keep(entry))?
    };

    if report.dropped.is_empty() {
        println!(
            "{}",
            paint(
                hint_style(),
                &format!(
                    "Nothing to garbage-collect ({} branch(es) kept).",
                    report.kept
                )
            )
        );
    } else {
        for name in &report.dropped {
            println!("  {} {}", paint(header_style(), "drop"), name);
        }
        if apply {
            println!(
                "\n{} dropped {} branch(es), kept {}.",
                paint(header_style(), "gc:"),
                report.dropped.len(),
                report.kept,
            );
        } else {
            println!(
                "\n{} would drop {} branch(es), keep {}. Re-run with `--apply` to drop.",
                paint(header_style(), "dry-run:"),
                report.dropped.len(),
                report.kept,
            );
        }
    }

    if !report.unregistered.is_empty() {
        println!(
            "{} {} unregistered pre-registry table(s) left untouched: {}",
            paint(hint_style(), "note:"),
            report.unregistered.len(),
            report.unregistered.join(", "),
        );
    }
    Ok(())
}

fn run_compact(apply: bool) -> Result<()> {
    let repo_root = current_repo_root()?;
    let repo_id = branch::storage_repo_id(&repo_root);
    let db_path = branch::db_path(&repo_id);

    if !apply {
        if !db_path.exists() {
            println!(
                "{}",
                paint(
                    hint_style(),
                    "No local GitCortex store for this repository yet. Run `gcx init` to create one."
                )
            );
            return Ok(());
        }
        let payload_bytes: u64 = branch::payload_files(&repo_id)
            .into_iter()
            .filter_map(|p| std::fs::metadata(p).ok().map(|m| m.len()))
            .sum();
        let branches = gitcortex_store::meta::read_branch_registry(&repo_id)
            .unwrap_or_default()
            .len();
        println!(
            "{} payload {} ({} registered branch(es)) at {}. Re-run with `--apply` to compact.",
            paint(header_style(), "dry-run:"),
            paint(name_style(), &format_bytes(payload_bytes)),
            branches,
            db_path.display(),
        );
        return Ok(());
    }

    print_compact_report(KuzuGraphStore::compact(&repo_root)?);
    Ok(())
}

fn run_compact_if_needed() -> Result<()> {
    match KuzuGraphStore::reclaim_if_needed(&current_repo_root()?)? {
        ReclaimOutcome::Reclaimed(report) => print_compact_report(report),
        ReclaimOutcome::Skipped(reason) => println!(
            "{}",
            paint(
                hint_style(),
                &format!("Skipped compaction: {}.", skip_reason(reason))
            )
        ),
    }
    Ok(())
}

fn print_compact_report(report: CompactReport) {
    let saved = report.before.saturating_sub(report.after);
    println!(
        "{} {} -> {} ({} reclaimed).",
        paint(header_style(), "compact:"),
        paint(name_style(), &format_bytes(report.before)),
        paint(name_style(), &format_bytes(report.after)),
        paint(name_style(), &format_bytes(saved)),
    );
}

fn skip_reason(reason: ReclaimSkip) -> &'static str {
    match reason {
        ReclaimSkip::NoGraph => "this repository has no local graph yet",
        ReclaimSkip::NotGrown => "the graph has not grown enough since it was last compacted",
        ReclaimSkip::InterruptedWrite => {
            "an interrupted write left the graph incomplete; run `gcx init` first"
        }
        ReclaimSkip::Busy => "the graph store is in use by another process",
        ReclaimSkip::RecoveryArtifacts => {
            "files from an interrupted operation are next to the graph and were left in place"
        }
        ReclaimSkip::PayloadTooSmall => "the graph is too small to free enough disk space",
        ReclaimSkip::Unchanged => "the graph has not changed since the last attempt",
        ReclaimSkip::Cooldown => "the last attempt was less than 24 hours ago",
        ReclaimSkip::InsufficientSpace => "there is not enough free disk space to build a copy",
        ReclaimSkip::InsufficientSavings => "a compacted copy would not free enough disk space",
    }
}

fn status_label(status: RepoStatus) -> &'static str {
    match status {
        RepoStatus::Active => "active",
        RepoStatus::Orphaned => "orphaned",
        RepoStatus::Unreachable => "unreachable",
        RepoStatus::Unknown => "unknown",
        RepoStatus::Backup => "backup",
    }
}

pub(crate) fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GIB {
        format!("{:.1} GiB", b / GIB)
    } else if b >= MIB {
        format!("{:.1} MiB", b / MIB)
    } else if b >= KIB {
        format!("{:.1} KiB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::*;

    #[derive(Parser)]
    struct TestCli {
        #[command(subcommand)]
        cmd: StorageCmd,
    }

    fn parse_compact(flags: &[&str]) -> Option<(bool, bool)> {
        let args = ["gcx", "compact"].iter().chain(flags);
        match TestCli::try_parse_from(args).ok()?.cmd {
            StorageCmd::Compact { if_needed, apply } => Some((if_needed, apply)),
            _ => None,
        }
    }

    #[test]
    fn compact_if_needed_is_opt_in_and_requires_apply() {
        assert_eq!(parse_compact(&[]), Some((false, false)));
        assert_eq!(parse_compact(&["--apply"]), Some((false, true)));
        assert_eq!(
            parse_compact(&["--if-needed", "--apply"]),
            Some((true, true))
        );
        assert_eq!(parse_compact(&["--if-needed"]), None);
    }
}
