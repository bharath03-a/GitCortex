use std::{
    path::{Path, PathBuf},
    time::SystemTime,
};

use anyhow::{Context, Result};
use gitcortex_store::{
    checkouts::usual_folders,
    cleanup,
    unrecorded::{branch_names, last_used, Policy, Why},
    usage::PrunePlan,
};

use crate::{
    cmd::storage::format_bytes,
    style::{header_style, hint_style, name_style, paint},
};

const LISTED_FOLDERS: usize = 5;

/// Look for checkouts in the usual folders and in `folders`.
pub fn search(root: &Path, unused_days: u32, folders: &[PathBuf]) -> Result<Policy> {
    eprintln!("Looking for the checkouts of stores that do not record one...");
    let folders = [folders, &usual_folders()].concat();
    Policy::search(root, unused_days, &folders)
        .context("cannot tell which stores belong to a checkout")
}

/// When a store was last used and what it holds.
pub fn details(dir: &Path) -> String {
    let used = last_used(dir)
        .ok()
        .flatten()
        .and_then(|used| SystemTime::now().duration_since(used).ok())
        .map_or("last use unknown".to_owned(), |unused| {
            match unused.as_secs() / 86_400 {
                0 => "used today".to_owned(),
                1 => "last used 1 day ago".to_owned(),
                days => format!("last used {days} days ago"),
            }
        });
    let branches = branch_names(dir);
    if branches.is_empty() {
        format!("  {used}")
    } else {
        format!("  {used}, branches: {}", branches.join(", "))
    }
}

pub fn print_kept(plan: &PrunePlan, policy: &Policy) {
    for kept in &plan.kept_unrecorded {
        let why = match &kept.why {
            Why::Checkout(path) => format!("belongs to {}", path.display()),
            Why::InUse => "in use".to_owned(),
            Why::UsedRecently => format!("used in the last {} days", policy.unused_days),
            Why::NotRecognized => "not recognized as a store of gcx only".to_owned(),
            Why::Asked => "named with --keep".to_owned(),
        };
        println!(
            "{}  {:>9}  {}{}  {}",
            paint(hint_style(), &format!("{:<18}", "kept")),
            paint(name_style(), &format_bytes(kept.store.bytes)),
            kept.store.repo_id,
            details(&kept.store.dir),
            paint(hint_style(), &why),
        );
    }
    let checkouts = &policy.checkouts;
    if checkouts.searched.is_empty() {
        return;
    }
    println!(
        "{} {}",
        paint(header_style(), "searched:"),
        listed(&checkouts.searched, usize::MAX)
    );
    if !checkouts.not_searched.is_empty() {
        println!(
            "{} {}",
            paint(header_style(), "not searched:"),
            listed(&checkouts.not_searched, LISTED_FOLDERS)
        );
    }
    println!(
        "A checkout anywhere else, such as on another drive or in another folder, cannot be recognised, and its store is listed for deletion. Add `--search <FOLDER>` for such a folder, or keep a store with `--keep <STORE>`."
    );
    if let Some(why) = cleanup::unavailable(&gitcortex_store::branch::data_root()) {
        println!("Checkouts of other machines cannot be recognised either: {why}.");
    }
}

fn listed(folders: &[PathBuf], most: usize) -> String {
    let shown: Vec<_> = folders
        .iter()
        .take(most)
        .map(|dir| dir.display().to_string())
        .collect();
    match folders.len().saturating_sub(shown.len()) {
        0 => shown.join(", "),
        more => format!("{} and {more} more", shown.join(", ")),
    }
}
