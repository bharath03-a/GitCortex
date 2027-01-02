//! Background rebuild of the checked-out graph when an older extractor built
//! it. Other branches are rebuilt by [`super::tree_jobs`] when they are used.
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::Instant,
};

use gitcortex_core::{error::Result, store::GraphStore};
use gitcortex_indexer::{is_derivation_current, IncrementalIndexer, INDEX_DERIVATION_VERSION};
use gitcortex_store::{branch, kuzu::KuzuGraphStore};

use super::tree_jobs::{ApplyingGuard, RETRY_AFTER};
use super::watcher;

/// What sessions may know about the rebuild that the watcher runs.
#[derive(Clone, Default)]
pub struct RebuildStatus {
    active: Arc<AtomicBool>,
    applying: Arc<AtomicBool>,
}

impl RebuildStatus {
    /// Whether a rebuild of the checkout is scheduled or running.
    pub(crate) fn is_active(&self) -> bool {
        self.active.load(Ordering::Acquire)
    }
    /// Whether the rebuild holds, or waits for, the store to write it.
    pub(crate) fn is_applying(&self) -> bool {
        self.applying.load(Ordering::Acquire)
    }
}

pub(crate) struct Failure {
    pub(crate) error: anyhow::Error,
    /// The graph may have changed and needs a reconcile.
    pub(crate) wrote: bool,
}

/// Runs in the watcher, which owns the checked-out graph: no other writer of
/// this store can run at the same time.
pub(crate) struct Rebuilder {
    repo_id: String,
    status: RebuildStatus,
    not_before: Option<Instant>,
    superseded: u32,
}

/// Rebuilds that a commit or checkout may stop, per process, before another one
/// counts as a failure.
const MAX_SUPERSEDED: u32 = 5;

impl Rebuilder {
    pub(crate) fn new(root: &Path, status: RebuildStatus) -> Self {
        Self {
            repo_id: branch::storage_repo_id(root),
            status,
            not_before: None,
            superseded: 0,
        }
    }

    /// Whether the graph of `branch` must be rebuilt now. Also publishes it.
    pub(crate) fn is_due(&self, branch: &str) -> bool {
        let due = self.not_before.is_none_or(|at| Instant::now() >= at)
            && self.may_start(branch).unwrap_or(false);
        self.status.active.store(due, Ordering::Release);
        due
    }

    fn may_start(&self, key: &str) -> Result<bool> {
        let recorded = branch::read_derivation_version(&self.repo_id, key)?;
        Ok(!is_derivation_current(recorded)
            && branch::read_last_sha(&self.repo_id, key)?.is_some()
            // An interrupted write has its own repair, which is also a rebuild.
            && !branch::mutation_marker_path(&self.repo_id, key).try_exists()?
            && branch::may_rebuild(&self.repo_id, key, INDEX_DERIVATION_VERSION)?)
    }

    pub(crate) fn run(
        &mut self,
        root: &Path,
        store: &Arc<Mutex<KuzuGraphStore>>,
        branch: &str,
        head: &str,
        revision: &AtomicU64,
        snapshots: &mut HashMap<PathBuf, Option<String>>,
    ) -> std::result::Result<(), Failure> {
        self.run_with(root, store, branch, head, revision, snapshots, || ())
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn run_with(
        &mut self,
        root: &Path,
        store: &Arc<Mutex<KuzuGraphStore>>,
        branch: &str,
        head: &str,
        revision: &AtomicU64,
        snapshots: &mut HashMap<PathBuf, Option<String>>,
        before_apply: impl FnOnce(),
    ) -> std::result::Result<(), Failure> {
        let mut wrote = false;
        let mut superseded = false;
        let result = (|| {
            let claimed = branch::claim_rebuild(&self.repo_id, branch, INDEX_DERIVATION_VERSION)?;
            anyhow::ensure!(claimed, "too many unfinished rebuilds");
            tracing::info!("rebuilding a graph that an older extractor built");
            let rules = super::ignore_rules::rules_hash(root).ok();
            let epoch = lock(store)?.mutation_epoch(branch)?;
            // Parsed with the store released, so that queries still answer.
            let (diff, indexed_head) = IncrementalIndexer::new(root)?.run(None)?;
            before_apply();
            let _applying = ApplyingGuard::new(self.status.applying.clone());
            let mut graph = lock(store)?;
            if indexed_head != head
                || !watcher::checkout_matches(root, branch, head)
                || graph.mutation_epoch(branch)? != epoch
            {
                superseded = self.superseded < MAX_SUPERSEDED;
                if superseded {
                    branch::release_rebuild(&self.repo_id, branch, INDEX_DERIVATION_VERSION)?;
                }
                anyhow::bail!("the checkout or its graph changed during the rebuild");
            }
            wrote = true;
            let run = watcher::CommitRun {
                full: true,
                replace: true,
                rules: rules.as_ref(),
            };
            watcher::apply_commit_run(root, &mut graph, branch, &diff, run, snapshots)?;
            drop(graph);
            watcher::overlay_edits(root, store, branch, head, revision, snapshots)
        })();
        self.status.active.store(false, Ordering::Release);
        self.superseded += u32::from(superseded);
        self.not_before = (result.is_err() && !superseded).then(|| Instant::now() + RETRY_AFTER);
        result.map_err(|error| Failure { error, wrote })
    }
}

fn lock(
    store: &Mutex<KuzuGraphStore>,
) -> anyhow::Result<std::sync::MutexGuard<'_, KuzuGraphStore>> {
    store
        .lock()
        .map_err(|_| anyhow::anyhow!("store mutex poisoned"))
}
