use std::{
    fs,
    path::{Path, PathBuf},
};

use gitcortex_core::error::{GitCortexError, Result};
use serde::{Deserialize, Serialize};

use crate::{
    branch,
    evidence::{self, Checkout, Doubt},
    lifecycle::{self, LIFECYCLE_DIR},
    meta::{self, BranchEntry, RepoMeta},
    swap::{self, SwapFiles, BACKUP_PREFIX, DISCARD_PREFIX},
    unrecorded::{self, Kept, Why},
};

/// Classification of an on-disk entry inside a repository data directory.
///
/// This is the authoritative inventory for compaction and the closed snapshot
/// contract: a snapshot contains strictly `Payload` + `Durable` entries, never
/// `Runtime` entries, and is refused while any `Unknown` entry exists.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EntryClass {
    /// KuzuDB payload files (`graph.kuzu`, `graph.kuzu.wal`).
    Payload,
    /// Durable sidecars and metadata (`schema_version`, `*.sha`, `*.dirty`,
    /// `*.overlay`, `*.ignore`, `*.epoch`, `*.derivation`, `*.unindexed`, `embeddings_*.bin`,
    /// `editor_prompted`, `repo.json`, `branches.json`, `last_branch_gc`).
    Durable,
    /// Process-local runtime files (`serve.lock`, `mcp.sock`, `daemon.log`,
    /// `calls.jsonl*`, `last_storage_reclaim`, `worktrees/*/`). Never copied or
    /// moved.
    Runtime,
    /// Any unrecognized file or directory (including interrupted compaction
    /// artifacts `compact-*/`, `graph.kuzu.pre-compact-*` or `graph.kuzu.discard-*`).
    Unknown,
}

/// Full inventory of a repository data directory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DataDirInventory {
    pub entries: Vec<(PathBuf, EntryClass)>,
}

impl DataDirInventory {
    /// True if any entry in the data directory is classified as [`EntryClass::Unknown`].
    pub fn has_unknown(&self) -> bool {
        self.entries
            .iter()
            .any(|(_, class)| *class == EntryClass::Unknown)
    }

    /// Paths classified as [`EntryClass::Unknown`].
    pub fn unknown_entries(&self) -> Vec<&Path> {
        self.entries
            .iter()
            .filter_map(|(path, class)| (*class == EntryClass::Unknown).then_some(path.as_path()))
            .collect()
    }

    /// Paths that belong in a closed snapshot (`Payload` + `Durable`).
    ///
    /// Returns an error if any [`EntryClass::Unknown`] entry is present so
    /// interrupted compactions or unexpected files are never silently dropped
    /// or copied.
    pub fn snapshot_entries(&self) -> Result<Vec<&Path>> {
        let unknown = self.unknown_entries();
        if !unknown.is_empty() {
            let names = unknown
                .iter()
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>()
                .join(", ");
            return Err(GitCortexError::Store(format!(
                "refusing snapshot while unknown entries exist in store directory: {names}"
            )));
        }
        Ok(self
            .entries
            .iter()
            .filter_map(|(path, class)| {
                matches!(class, EntryClass::Payload | EntryClass::Durable).then_some(path.as_path())
            })
            .collect())
    }
}

fn classify_top_level_file(file_name: &str) -> EntryClass {
    match file_name {
        "graph.kuzu" | "graph.kuzu.wal" => EntryClass::Payload,
        "schema_version" | "editor_prompted" | "repo.json" | "branches.json" | "last_branch_gc" => {
            EntryClass::Durable
        }
        "serve.lock" | "mcp.sock" | "daemon.log" | "calls.jsonl" | "last_storage_reclaim" => {
            EntryClass::Runtime
        }
        _ => {
            if file_name.starts_with("calls.jsonl.") {
                return EntryClass::Runtime;
            }
            for suffix in [
                ".sha",
                ".dirty",
                ".mutating",
                ".overlay",
                ".ignore",
                ".epoch",
                ".derivation",
                ".unindexed",
            ] {
                if let Some(stem) = file_name.strip_suffix(suffix) {
                    if !stem.is_empty() {
                        return EntryClass::Durable;
                    }
                }
            }
            if let Some(middle) = file_name
                .strip_prefix("embeddings_")
                .and_then(|s| s.strip_suffix(".bin"))
            {
                if !middle.is_empty() {
                    return EntryClass::Durable;
                }
            }
            EntryClass::Unknown
        }
    }
}

fn collect_worktree_runtime_entries(
    dir: &Path,
    out: &mut Vec<(PathBuf, EntryClass)>,
) -> Result<()> {
    let mut stack = vec![dir.to_path_buf()];
    let mut found_file = false;
    while let Some(current) = stack.pop() {
        let entries = match fs::read_dir(&current) {
            Ok(e) => e,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => return Err(GitCortexError::Io(err)),
        };
        for entry in entries {
            let entry = entry?;
            let path = entry.path();
            let ft = entry.file_type()?;
            if ft.is_dir() {
                stack.push(path);
            } else {
                found_file = true;
                out.push((path, EntryClass::Runtime));
            }
        }
    }
    if !found_file {
        out.push((dir.to_path_buf(), EntryClass::Runtime));
    }
    Ok(())
}

/// Build the classified inventory of an explicit repository data directory.
pub fn data_dir_inventory_in_dir(dir: &Path) -> Result<DataDirInventory> {
    let read_dir = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok(DataDirInventory {
                entries: Vec::new(),
            });
        }
        Err(err) => return Err(GitCortexError::Io(err)),
    };

    let payload_set = branch::payload_files_in_dir(dir);
    let mut entries = Vec::new();
    for entry in read_dir {
        let entry = entry?;
        let path = entry.path();
        let ft = entry.file_type()?;
        let name = entry.file_name();
        let name_str = name.to_string_lossy();

        if payload_set.iter().any(|p| p == &path) {
            entries.push((path, EntryClass::Payload));
            continue;
        }

        if ft.is_dir() {
            if name_str == "worktrees" {
                collect_worktree_runtime_entries(&path, &mut entries)?;
            } else {
                entries.push((path, EntryClass::Unknown));
            }
        } else {
            entries.push((path, classify_top_level_file(&name_str)));
        }
    }

    entries.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(DataDirInventory { entries })
}

/// Build the classified inventory of `branch::data_dir(repo_id)`.
pub fn data_dir_inventory(repo_id: &str) -> Result<DataDirInventory> {
    data_dir_inventory_in_dir(&branch::data_dir(repo_id))
}

// ── Store root scanning (`gcx storage list`) ─────────────────────────────────

/// Ownership/liveness status of a store directory under the data root.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RepoStatus {
    /// `repo.json` exists and its `worktree_root` exists on disk.
    Active,
    /// `repo.json` exists and `worktree_root` was deleted. The folder that held it
    /// is still there, or was a temporary folder of the system.
    Orphaned,
    /// `repo.json` exists and `worktree_root` is gone, but perhaps only out of reach
    /// (e.g. an unmounted external volume or a locked worktree). Never pruned.
    Unreachable,
    /// No `repo.json` (upgraded pre-metadata store or unrecognized directory).
    Unknown,
    /// Historical backup directory (`*.bak-*`).
    Backup,
}

/// Usage and metadata summary for a single store directory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoUsage {
    pub repo_id: String,
    pub dir: PathBuf,
    pub bytes: u64,
    pub meta: Option<RepoMeta>,
    pub status: RepoStatus,
    pub branches: Vec<BranchEntry>,
}

/// Recursive file size sum in bytes for `path` (does not follow symlinks).
pub fn dir_size_bytes(path: &Path) -> u64 {
    let mut total = 0u64;
    let mut stack = vec![path.to_path_buf()];
    while let Some(current) = stack.pop() {
        let meta = match fs::symlink_metadata(&current) {
            Ok(m) => m,
            Err(_) => continue,
        };
        let ft = meta.file_type();
        if ft.is_symlink() {
            continue;
        }
        if ft.is_file() {
            total = total.saturating_add(meta.len());
            continue;
        }
        if ft.is_dir() {
            let Ok(entries) = fs::read_dir(&current) else {
                continue;
            };
            for entry in entries.flatten() {
                stack.push(entry.path());
            }
        }
    }
    total
}

fn is_backup_dir_name(name: &str) -> bool {
    name.split_once(".bak-")
        .map(|(prefix, suffix)| !prefix.is_empty() && !suffix.is_empty())
        .unwrap_or(false)
}

fn classify_repo_status(dir_name: &str, meta: Option<&RepoMeta>) -> RepoStatus {
    if is_backup_dir_name(dir_name) {
        return RepoStatus::Backup;
    }
    let Some(meta) = meta else {
        return RepoStatus::Unknown;
    };
    match evidence::checkout(meta) {
        Checkout::Exists => RepoStatus::Active,
        Checkout::Deleted => RepoStatus::Orphaned,
        // Offered with a preview, so this does not have to be certain.
        Checkout::Unproven(Doubt::NoRepository) => RepoStatus::Orphaned,
        Checkout::Unproven(Doubt::NotRecorded | Doubt::OtherParent)
            if evidence::probably_deleted(meta) =>
        {
            RepoStatus::Orphaned
        }
        Checkout::Unproven(_) => RepoStatus::Unreachable,
    }
}

/// Inspect a single repository data directory and return its [`RepoUsage`].
pub fn inspect_repo_dir(dir: &Path) -> Result<RepoUsage> {
    let repo_id = dir
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let bytes = dir_size_bytes(dir);
    let is_backup = is_backup_dir_name(&repo_id);
    let meta = if is_backup {
        None
    } else {
        meta::read_repo_meta_in_dir(dir).ok().flatten()
    };
    let branches = if is_backup {
        Vec::new()
    } else {
        meta::read_branch_registry_in_dir(dir).unwrap_or_default()
    };
    let status = classify_repo_status(&repo_id, meta.as_ref());
    Ok(RepoUsage {
        repo_id,
        dir: dir.to_path_buf(),
        bytes,
        meta,
        status,
        branches,
    })
}

/// Scan every repository store directory under `root`.
///
/// Ignores non-directory entries, the legacy `models` cache directory and
/// `.lifecycle`.
pub fn scan_store_root(root: &Path) -> Result<Vec<RepoUsage>> {
    let read_dir = match fs::read_dir(root) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(GitCortexError::Io(err)),
    };

    let mut repos = Vec::new();
    for entry in read_dir {
        let entry = entry?;
        let ft = entry.file_type()?;
        if !ft.is_dir() {
            continue;
        }
        let name = entry.file_name();
        if name == "models" || name == LIFECYCLE_DIR {
            continue;
        }
        repos.push(inspect_repo_dir(&entry.path())?);
    }

    repos.sort_by(|a, b| a.repo_id.cmp(&b.repo_id));
    Ok(repos)
}

/// Stores that hold a graph but no `repo.json`, so nothing tells which checkout
/// they belong to.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct UnrecordedStores {
    pub count: usize,
    pub bytes: u64,
}

/// Count stores without a recorded checkout. Looks only below `root`, never at
/// checkout paths, which can hang on a dead mount.
pub fn unrecorded_stores(root: &Path) -> Result<UnrecordedStores> {
    let entries = match fs::read_dir(root) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Default::default()),
        Err(err) => return Err(err.into()),
    };
    let mut found = UnrecordedStores::default();
    for entry in entries {
        let entry = entry?;
        let dir = entry.path();
        if !entry.file_type()?.is_dir()
            || is_backup_dir_name(&entry.file_name().to_string_lossy())
            || !unrecorded::is_unrecorded(&dir)
        {
            continue;
        }
        found.count += 1;
        found.bytes = found.bytes.saturating_add(dir_size_bytes(&dir));
    }
    Ok(found)
}

/// Path-free storage totals suitable for sharing in a support report.
#[derive(Debug, Default, Serialize)]
pub struct StorageSummary {
    pub total: StorageBytes,
    pub by_component: std::collections::BTreeMap<&'static str, StorageBytes>,
}

#[derive(Debug, Default, Serialize)]
pub struct StorageBytes {
    pub apparent_bytes: u64,
    #[cfg(unix)]
    pub allocated_bytes: u64,
}

impl StorageBytes {
    fn add_file(&mut self, metadata: &fs::Metadata) {
        self.apparent_bytes = self.apparent_bytes.saturating_add(metadata.len());
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            self.allocated_bytes = self
                .allocated_bytes
                .saturating_add(metadata.blocks().saturating_mul(512));
        }
    }
}

/// Summarize file sizes under the GitCortex data root without opening any
/// database or reading repository metadata. Symlinks are skipped.
pub fn summarize_storage_root(root: &Path) -> Result<StorageSummary> {
    summarize_storage_roots(root, root)
}

/// Summarize data and cache roots, counting overlapping paths only once.
pub fn summarize_storage_roots(data_root: &Path, cache_root: &Path) -> Result<StorageSummary> {
    let cache_models = fs::canonicalize(cache_root.join("models")).ok();
    let mut visited = std::collections::HashSet::new();
    let mut summary = StorageSummary::default();
    let mut pending = vec![
        (cache_root.to_path_buf(), 0usize, "other"),
        (data_root.to_path_buf(), 0usize, "other"),
    ];
    while let Some((path, depth, component)) = pending.pop() {
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        if metadata.file_type().is_symlink() {
            continue;
        }
        let canonical = fs::canonicalize(&path)?;
        if !visited.insert(canonical.clone()) {
            continue;
        }
        let component = if cache_models
            .as_ref()
            .is_some_and(|models| canonical.starts_with(models))
        {
            "models"
        } else {
            component
        };
        if metadata.is_file() {
            summary.total.add_file(&metadata);
            summary
                .by_component
                .entry(component)
                .or_default()
                .add_file(&metadata);
        } else if metadata.is_dir() {
            let entries = match fs::read_dir(&path) {
                Ok(entries) => entries,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error.into()),
            };
            for entry in entries {
                let entry = entry?;
                let name = entry.file_name();
                let name = name.to_string_lossy();
                let next_component = match (depth, component, name.as_ref()) {
                    (0, _, "models") => "models",
                    (0, _, name) if is_backup_dir_name(name) => "backups",
                    (1, "other", "graph.kuzu") => "graph",
                    (1, "other", "graph.kuzu.wal") => "wal",
                    (1, "other", name)
                        if name.starts_with(BACKUP_PREFIX)
                            || name.starts_with(DISCARD_PREFIX)
                            || name.starts_with("compact-") =>
                    {
                        "backups"
                    }
                    (1, "other", name)
                        if name.starts_with("embeddings_") && name.ends_with(".bin") =>
                    {
                        "embeddings"
                    }
                    _ => component,
                };
                pending.push((entry.path(), depth + 1, next_component));
            }
        }
    }
    Ok(summary)
}

// ── Storage pruning (`gcx storage prune`) ────────────────────────────────────

/// Policy controlling which store entries [`plan_prune`] selects for removal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrunePolicy {
    /// Remove [`RepoStatus::Orphaned`] stores.
    pub orphaned: bool,
    /// Remove historical `*.bak-*` dirs and leftover `graph.kuzu.pre-compact-*` payloads.
    pub backups: bool,
    /// Remove `Unknown` (metadata-less) stores that nothing speaks for. `None` never
    /// selects `Unknown` stores.
    pub unrecorded: Option<unrecorded::Policy>,
}

impl Default for PrunePolicy {
    fn default() -> Self {
        Self {
            orphaned: true,
            backups: true,
            unrecorded: None,
        }
    }
}

/// Dry-run plan produced by [`plan_prune`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrunePlan {
    unused_days: Option<u32>,
    identities: std::collections::HashMap<PathBuf, TargetIdentity>,
    pub items: Vec<(RepoUsage, &'static str)>,
    pub bytes: u64,
    /// Unrecorded stores that are not in `items`, if the policy asks for them, and
    /// what the user asked to keep.
    pub kept: Vec<Kept>,
}

impl PrunePlan {
    /// The same plan without `stores`, given by name or by path. Fails if one of
    /// them is not in the plan, because a typing error would delete it.
    pub fn keeping(self, stores: &[PathBuf]) -> Result<Self> {
        let is_it = |usage: &RepoUsage, store: &PathBuf| usage.dir.file_name() == store.file_name();
        for store in stores {
            let listed = self.items.iter().any(|(usage, _)| is_it(usage, store))
                || self.kept.iter().any(|kept| is_it(&kept.store, store));
            if store.file_name().is_none() || !listed {
                return Err(GitCortexError::Store(format!(
                    "{} is not one of the listed stores; nothing was deleted",
                    store.display()
                )));
            }
        }
        Ok(self.without(Why::Asked, |usage| {
            stores.iter().any(|store| is_it(usage, store))
        }))
    }

    /// The same plan without unrecorded stores that are not in `offered`.
    pub fn only_offered(self, offered: &std::collections::HashSet<String>) -> Self {
        self.without(Why::NotOffered, |usage| {
            usage.status == RepoStatus::Unknown && !offered.contains(&usage.repo_id)
        })
    }

    fn without(self, why: Why, keep: impl Fn(&RepoUsage) -> bool) -> Self {
        let (kept, items): (Vec<_>, Vec<_>) =
            self.items.into_iter().partition(|(usage, _)| keep(usage));
        let kept = kept.into_iter().map(|(store, _)| Kept {
            store,
            why: why.clone(),
        });
        Self {
            bytes: items.iter().map(|(usage, _)| usage.bytes).sum(),
            items,
            kept: self.kept.into_iter().chain(kept).collect(),
            ..self
        }
    }
}

/// Outcome returned by [`apply_prune`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PruneReport {
    pub removed: u64,
    pub skipped_locked: Vec<PathBuf>,
    pub skipped_changed: Vec<PathBuf>,
    /// Backups kept, each with the reason it could not be proven redundant.
    pub skipped_recovery: Vec<(PathBuf, String)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TargetIdentity {
    #[cfg(unix)]
    inode: (u64, u64),
    created: Option<std::time::SystemTime>,
    graph_modified: Option<std::time::SystemTime>,
    wal_modified: Option<std::time::SystemTime>,
}

fn target_identity(path: &Path, metadata: &fs::Metadata) -> TargetIdentity {
    #[cfg(unix)]
    use std::os::unix::fs::MetadataExt;
    let modified = |path: &Path| {
        fs::symlink_metadata(path)
            .ok()
            .and_then(|m| m.modified().ok())
    };
    let (graph_modified, wal_modified) = if metadata.is_dir() {
        let [db, wal] = branch::payload_files_in_dir(path);
        (modified(&db), modified(&wal))
    } else {
        (metadata.modified().ok(), modified(&wal_of(path)))
    };
    TargetIdentity {
        #[cfg(unix)]
        inode: (metadata.dev(), metadata.ino()),
        created: metadata.created().ok(),
        graph_modified,
        wal_modified,
    }
}

fn wal_of(db: &Path) -> PathBuf {
    let mut name = db.as_os_str().to_owned();
    name.push(".wal");
    PathBuf::from(name)
}

fn regular_file(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.is_file())
}

/// Delete one leftover of a swap, or say why it must be kept. A backup goes only
/// once the live graph is read and returns the same rows; its WAL goes with it.
/// Callers hold the store's lock.
fn prune_leftover(store_dir: &Path, leftover: &Path) -> Result<Option<String>> {
    if !regular_file(&store_dir.join("graph.kuzu")) {
        return Ok(Some("the live graph is missing".to_owned()));
    }
    let name = leftover.file_name().unwrap_or_default().to_string_lossy();
    if let Some(suffix) = name.strip_prefix(DISCARD_PREFIX) {
        let files = SwapFiles::new(store_dir, suffix);
        if swap::exists(&files.backup_db) {
            return Ok(Some("a backup with the same number exists".to_owned()));
        }
        files.finish_discard()?;
        return Ok(None);
    }
    let suffix = name.strip_prefix(BACKUP_PREFIX).unwrap_or_default();
    if suffix.ends_with(".wal") {
        return Ok(Some(
            "its backup database was not compared in this run".to_owned(),
        ));
    }
    if let Some(reason) = graph_mismatch_reason(store_dir, leftover) {
        return Ok(Some(reason));
    }
    SwapFiles::new(store_dir, suffix).discard_backup()?;
    Ok(None)
}

fn graph_mismatch_reason(store_dir: &Path, backup: &Path) -> Option<String> {
    #[cfg(feature = "kuzu-backend")]
    return crate::kuzu::verify_live_matches_backup(store_dir, backup).err();
    #[cfg(not(feature = "kuzu-backend"))]
    {
        let _ = (store_dir, backup);
        Some("this build cannot open graphs to verify them".to_owned())
    }
}

/// Why a `<id>.bak-*` directory must be kept, or `None` once the `<id>` store
/// beside it returns the same rows. Callers hold both locks.
fn backup_dir_keep_reason(store_dir: &Path, backup_dir: &Path) -> Option<String> {
    let backup = backup_dir.join("graph.kuzu");
    if !regular_file(&backup) {
        return Some("it holds no graph to compare".to_owned());
    }
    if !data_dir_inventory_in_dir(backup_dir).is_ok_and(|files| !files.has_unknown()) {
        return Some("it holds files that cannot be compared".to_owned());
    }
    if !regular_file(&store_dir.join("graph.kuzu")) {
        return Some("the live graph is missing".to_owned());
    }
    graph_mismatch_reason(store_dir, &backup)
}

/// The store a `<id>.bak-*` directory was copied from.
fn backed_up_store_dir(backup_dir: &Path) -> Option<PathBuf> {
    let name = backup_dir.file_name()?.to_str()?;
    let (id, _) = name.split_once(".bak-")?;
    Some(backup_dir.with_file_name(id))
}

fn is_swap_leftover(file_name: &str) -> bool {
    [BACKUP_PREFIX, DISCARD_PREFIX].iter().any(|prefix| {
        file_name
            .strip_prefix(prefix)
            .is_some_and(|rest| !rest.is_empty())
    })
}

/// Compute a dry-run [`PrunePlan`] for `root` under `policy`. Never deletes files.
pub fn plan_prune(root: &Path, policy: &PrunePolicy) -> Result<PrunePlan> {
    let repos = scan_store_root(root)?;
    let mut items: Vec<(RepoUsage, &'static str)> = Vec::new();
    let mut bytes = 0u64;
    let mut kept = Vec::new();

    for repo in repos {
        match repo.status {
            RepoStatus::Orphaned if policy.orphaned => {
                bytes = bytes.saturating_add(repo.bytes);
                items.push((repo, "orphaned"));
                continue;
            }
            RepoStatus::Backup if policy.backups => {
                bytes = bytes.saturating_add(repo.bytes);
                items.push((repo, "backup"));
                continue;
            }
            RepoStatus::Unknown => {
                let asked = policy
                    .unrecorded
                    .as_ref()
                    .filter(|_| unrecorded::is_unrecorded(&repo.dir));
                if let Some(policy) = asked {
                    let Some(why) = unrecorded::why_kept(&repo, policy) else {
                        bytes = bytes.saturating_add(repo.bytes);
                        items.push((repo, "unrecorded"));
                        continue;
                    };
                    let store = repo.clone();
                    kept.push(Kept { store, why });
                }
            }
            RepoStatus::Unreachable => {
                // Never prune unreachable stores (e.g., unmounted volumes).
                continue;
            }
            RepoStatus::Active | RepoStatus::Orphaned | RepoStatus::Backup => {}
        }

        if !policy.backups {
            continue;
        }

        // Without a live graph these are crash-recovery copies. With one they are
        // only candidates: `apply_prune` compares the live graph before removal.
        if !regular_file(&repo.dir.join("graph.kuzu")) {
            continue;
        }
        let Ok(entries) = fs::read_dir(&repo.dir) else {
            continue;
        };
        let mut leftovers = Vec::new();
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if is_swap_leftover(&name_str) && entry.file_type()?.is_file() {
                leftovers.push(entry.path());
            }
        }
        leftovers.sort();
        for path in leftovers {
            let size = dir_size_bytes(&path);
            bytes = bytes.saturating_add(size);
            items.push((
                RepoUsage {
                    repo_id: repo.repo_id.clone(),
                    dir: path,
                    bytes: size,
                    meta: None,
                    status: RepoStatus::Backup,
                    branches: Vec::new(),
                },
                "pre-compact backup",
            ));
        }
    }

    let mut identities = std::collections::HashMap::new();
    for (usage, _) in &items {
        let metadata = fs::symlink_metadata(&usage.dir)?;
        identities.insert(usage.dir.clone(), target_identity(&usage.dir, &metadata));
    }
    Ok(PrunePlan {
        unused_days: policy.unrecorded.as_ref().map(|policy| policy.unused_days),
        items,
        bytes,
        kept,
        identities,
    })
}

pub(crate) fn try_lock_store_dir(store_dir: &Path) -> Result<Option<branch::RepositoryLock>> {
    let lock_path = store_dir.join("serve.lock");
    if fs::symlink_metadata(&lock_path).is_ok_and(|m| !m.is_file()) {
        return Ok(None);
    }
    Ok(branch::RepositoryLock::try_acquire_in(store_dir)?.flatten())
}

/// Moved aside first, so that an opener never finds a half-deleted store.
fn remove_whole_store(dir: &Path, lock: &mut branch::RepositoryLock) -> Result<()> {
    let Some(aside) = lifecycle::move_to_trash(dir)? else {
        return branch::remove_store_dir(dir);
    };
    lock.release_lifecycle();
    branch::remove_store_dir(&aside)
}

/// Execute a [`PrunePlan`], skipping any target that another process holds or is
/// about to open. Compaction backups and `*.bak-*` directories are removed only
/// after the live graph is compared with them under the store's lock.
pub fn apply_prune(plan: &PrunePlan) -> Result<PruneReport> {
    let mut report = PruneReport::default();
    // Deleted together with their backup database, which sorts before them.
    let mut removed_wals = Vec::new();

    for (usage, reason) in &plan.items {
        let target = &usage.dir;
        if removed_wals.contains(target) {
            report.removed = report.removed.saturating_add(usage.bytes);
            continue;
        }
        let payload = *reason == "pre-compact backup";
        let store_dir = if payload {
            target.parent().unwrap_or(target)
        } else {
            target
        };
        if !fs::symlink_metadata(store_dir).is_ok_and(|m| m.is_dir()) {
            report.skipped_changed.push(target.clone());
            continue;
        }
        // Nothing opens a backup directory.
        let lock = if payload || usage.status == RepoStatus::Backup {
            try_lock_store_dir(store_dir)?
        } else {
            branch::RepositoryLock::try_acquire_for_removal(store_dir)?
        };
        let Some(mut lock) = lock else {
            report.skipped_locked.push(target.clone());
            continue;
        };
        let Ok(meta) = fs::symlink_metadata(target) else {
            report.skipped_changed.push(target.clone());
            continue;
        };
        if plan.identities.get(target) != Some(&target_identity(target, &meta))
            || (payload && !meta.is_file())
            || (!payload && !meta.is_dir())
        {
            report.skipped_changed.push(target.clone());
            continue;
        }
        if payload {
            if let Some(reason) = prune_leftover(store_dir, target)? {
                report.skipped_recovery.push((target.clone(), reason));
                continue;
            }
            let name = target.file_name().unwrap_or_default().to_string_lossy();
            let backup = name.replacen(DISCARD_PREFIX, BACKUP_PREFIX, 1);
            removed_wals.push(wal_of(&target.with_file_name(backup)));
        } else {
            // Lock creation adds an empty file. Compare the current inventory,
            // including Git reachability, before removing a directory.
            if inspect_repo_dir(target)? != *usage
                || (usage.status == RepoStatus::Unknown
                    && !unrecorded::is_still_removable(target, plan.unused_days))
            {
                report.skipped_changed.push(target.clone());
                continue;
            }
            let mut _live_lock = None;
            if usage.status == RepoStatus::Backup {
                let live = backed_up_store_dir(target)
                    .filter(|dir| fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir()));
                let Some(live) = live else {
                    let reason = "the store it was copied from is missing".to_owned();
                    report.skipped_recovery.push((target.clone(), reason));
                    continue;
                };
                _live_lock = try_lock_store_dir(&live)?;
                if _live_lock.is_none() {
                    report.skipped_locked.push(target.clone());
                    continue;
                }
                if let Some(reason) = backup_dir_keep_reason(&live, target) {
                    report.skipped_recovery.push((target.clone(), reason));
                    continue;
                }
            }
            remove_whole_store(target, &mut lock)?;
        }
        report.removed = report.removed.saturating_add(usage.bytes);
    }

    Ok(report)
}
