//! Stores without `repo.json`, which gcx before 0.8 wrote. They are deleted only on
//! request, and never if anything speaks against it.

use std::{
    collections::HashSet,
    fs, io,
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

use gitcortex_core::error::Result;

use crate::{
    branch,
    checkouts::Checkouts,
    cleanup::is_store_name,
    swap,
    usage::{data_dir_inventory_in_dir, scan_store_root, RepoStatus, RepoUsage},
};

/// How long a store must be unused if nothing else is asked for.
pub const UNUSED_DAYS: u32 = 30;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Policy {
    pub unused_days: u32,
    pub checkouts: Checkouts,
}

impl Policy {
    /// Search `folders` for the checkouts of the stores below `root`.
    pub fn search(root: &Path, unused_days: u32, folders: &[PathBuf]) -> Result<Self> {
        let stores: HashSet<_> = scan_store_root(root)?
            .into_iter()
            .filter(|store| store.status == RepoStatus::Unknown && is_unrecorded(&store.dir))
            .map(|store| store.repo_id)
            .collect();
        let checkouts = if stores.is_empty() {
            Checkouts::default()
        } else {
            Checkouts::search(&stores, folders, root)?
        };
        Ok(Self {
            unused_days,
            checkouts,
        })
    }
}

/// Why a store without a recorded checkout is kept.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Why {
    Checkout(PathBuf),
    InUse,
    UsedRecently,
    /// It holds files that gcx does not know, or its name is not a hash of a path.
    NotRecognized,
    /// The user named it.
    Asked,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Kept {
    pub store: RepoUsage,
    pub why: Why,
}

/// Whether `dir` holds a graph and nothing that names its checkout.
pub(crate) fn is_unrecorded(dir: &Path) -> bool {
    !swap::exists(&dir.join("repo.json")) && swap::is_regular_file(&dir.join("graph.kuzu"))
}

pub(crate) fn why_kept(store: &RepoUsage, policy: &Policy) -> Option<Why> {
    if let Some(checkout) = policy.checkouts.of_store(&store.repo_id) {
        return Some(Why::Checkout(checkout.to_path_buf()));
    }
    if branch::is_store_locked(&store.dir) {
        return Some(Why::InUse);
    }
    if !is_store_name(&store.repo_id) || !holds_only_known_files(&store.dir) {
        return Some(Why::NotRecognized);
    }
    (!is_unused(&store.dir, policy.unused_days)).then_some(Why::UsedRecently)
}

/// Checked again while the store is locked.
pub(crate) fn is_still_removable(dir: &Path, unused_days: Option<u32>) -> bool {
    is_unrecorded(dir)
        && holds_only_known_files(dir)
        && unused_days.is_some_and(|days| is_unused(dir, days))
}

fn holds_only_known_files(dir: &Path) -> bool {
    data_dir_inventory_in_dir(dir).is_ok_and(|files| !files.has_unknown())
}

fn is_unused(dir: &Path, days: u32) -> bool {
    let wait = Duration::from_secs(u64::from(days) * 86_400);
    last_used(dir)
        .ok()
        .flatten()
        .and_then(|used| SystemTime::now().duration_since(used).ok())
        .is_some_and(|unused| unused >= wait)
}

/// The latest change of any file in the store. gcx writes its name to `serve.lock`
/// at every open, but an empty one comes from locking the store to delete it.
pub fn last_used(dir: &Path) -> io::Result<Option<SystemTime>> {
    let mut latest = None;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let facts = entry.metadata()?;
        if entry.file_name() == "serve.lock" && facts.len() == 0 {
            continue;
        }
        latest = latest.max(Some(facts.modified()?));
    }
    Ok(latest)
}

/// The branches that were indexed, as far as file names tell, sorted.
pub fn branch_names(dir: &Path) -> Vec<String> {
    let mut names: Vec<_> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            Some(name.strip_suffix(".sha")?.to_owned())
        })
        .collect();
    names.sort();
    names
}
