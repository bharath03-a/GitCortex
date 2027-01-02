use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    Arc, Mutex,
};
use std::time::Duration;

use gitcortex_core::{graph::GraphDiff, store::GraphStore};
use gitcortex_indexer::indexer::{is_markdown, IncrementalIndexer};
use gitcortex_store::kuzu::KuzuGraphStore;
use notify::event::{EventKind, ModifyKind};
use notify::{Event, RecommendedWatcher, RecursiveMode, Watcher};
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use tokio::time::{interval, sleep_until, Instant, Interval, MissedTickBehavior};
use tracing::{info, warn};

use super::rebuild::{RebuildStatus, Rebuilder};

const DEBOUNCE_MS: u64 = 500;
const MAX_BATCH_MS: u64 = 2_000;
const MAX_PENDING: usize = 4096;
const MIN_IDLE_PROBE: Duration = Duration::from_secs(2);
const MAX_IDLE_PROBE: Duration = Duration::from_secs(8);
const RESTART_DELAY: Duration = Duration::from_secs(5);

type EventHandler = Box<dyn FnMut(notify::Result<Event>) + Send>;
/// Starts notifications for a root; dropping the returned guard stops them.
pub(crate) type StartNotifications = fn(&Path, EventHandler) -> notify::Result<Box<dyn Send>>;

fn start_notifications(root: &Path, handler: EventHandler) -> notify::Result<Box<dyn Send>> {
    let mut watcher: RecommendedWatcher = notify::recommended_watcher(handler)?;
    watcher.watch(root, RecursiveMode::Recursive)?;
    Ok(Box::new(watcher))
}

fn next_probe_period(period: Duration, active: bool) -> Duration {
    if active {
        MIN_IDLE_PROBE
    } else {
        (period * 2).min(MAX_IDLE_PROBE)
    }
}

/// Quiet, healthy checkouts check HEAD and the polled `.gitcortex/ignore` at
/// most every `MIN_IDLE_PROBE` and sources every `probe_period`; any event, pending work or degraded state
/// keeps every debounce tick live.
fn skip_quiet_tick(
    healthy_idle: bool,
    since_head_probe: Duration,
    since_source_probe: Duration,
    probe_period: Duration,
) -> bool {
    healthy_idle && since_head_probe < MIN_IDLE_PROBE && since_source_probe < probe_period
}

/// Earliest time the active batch is quiet; the only deadline worth a wakeup.
/// The burst cap stays on periodic ticks, where sustained writes coalesce.
fn quiet_deadline(last: Instant) -> Instant {
    last + Duration::from_millis(DEBOUNCE_MS)
}

fn burst_expired(first: Option<Instant>, now: Instant) -> bool {
    first.is_some_and(|first| {
        now.saturating_duration_since(first) >= Duration::from_millis(MAX_BATCH_MS)
    })
}

fn batch_due(has_pending: bool, first: Option<Instant>, last: Instant, now: Instant) -> bool {
    burst_expired(first, now) || (has_pending && now >= quiet_deadline(last))
}

/// An open batch probes sources once when it becomes due, which also finds
/// missed events, so the periodic fallback only runs between batches.
fn source_probe_due(active: bool, batch_open: bool, since: Duration, period: Duration) -> bool {
    active || (!batch_open && since >= period)
}

/// Wait for the periodic tick or the batch wakeup, whichever is first.
async fn tick_or_wakeup(tick: &mut Interval, wakeup: Option<Instant>) {
    tokio::select! {
        _ = tick.tick() => {}
        _ = sleep_until(wakeup.unwrap_or_else(Instant::now)), if wakeup.is_some() => {}
    }
}

/// Preserve the branch cache across ordinary source-event ticks (where
/// `HeadProbe` and namespace stamps detect ref/HEAD changes), while
/// invalidating on explicit rescan, unhealthy/unestablished checkout state, or
/// ignore-rule changes/read failures.
fn invalidate_branch_cache(
    rescan: bool,
    unhealthy: bool,
    scope_unknown: bool,
    rules_uncertain: bool,
) -> bool {
    rescan || unhealthy || scope_unknown || rules_uncertain
}

/// Rules file hash; `None` when it could not be read safely.
type RulesHash = Option<Option<String>>;

fn queue_pending(pending: &mut HashSet<PathBuf>, path: PathBuf, rescan: &AtomicBool) {
    if pending.contains(&path) || pending.len() < MAX_PENDING {
        pending.insert(path);
    } else {
        rescan.store(true, Ordering::Release);
    }
}

/// Bump the epoch before raising, so a concurrent startup clear that misses
/// the flag still observes the epoch change.
fn raise_rescan(epoch: &AtomicU64, rescan: &AtomicBool) {
    epoch.fetch_add(1, Ordering::SeqCst);
    rescan.store(true, Ordering::SeqCst);
}

/// Clear the startup rescan unless one was raised since `pre_epoch`; returns
/// whether a rescan is still needed.
fn clear_startup_rescan(rescan: &AtomicBool, epoch: &AtomicU64, pre_epoch: u64) -> bool {
    rescan.store(false, Ordering::SeqCst);
    if epoch.load(Ordering::SeqCst) != pre_epoch {
        rescan.store(true, Ordering::SeqCst);
    }
    rescan.load(Ordering::SeqCst)
}

fn indexes_event(kind: EventKind) -> bool {
    matches!(
        kind,
        EventKind::Modify(ModifyKind::Data(_) | ModifyKind::Any | ModifyKind::Name(_))
            | EventKind::Create(_)
            | EventKind::Remove(_)
    )
}

/// Keep ingress and pending sets bounded. A dropped event triggers explicit
/// reconciliation; it is never treated as a successful incremental update.
#[cfg(test)]
pub fn spawn_file_watcher(
    repo_root: PathBuf,
    store_arc: Arc<Mutex<KuzuGraphStore>>,
    branch: Arc<Mutex<String>>,
    graph_revision: Arc<AtomicU64>,
    unhealthy: Arc<AtomicBool>,
) -> tokio::task::JoinHandle<()> {
    spawn_file_watcher_with_pending(
        repo_root,
        store_arc,
        branch,
        graph_revision,
        unhealthy,
        Arc::new(AtomicBool::new(false)),
        RebuildStatus::default(),
    )
}

pub fn spawn_file_watcher_with_pending(
    repo_root: PathBuf,
    store_arc: Arc<Mutex<KuzuGraphStore>>,
    branch: Arc<Mutex<String>>,
    graph_revision: Arc<AtomicU64>,
    unhealthy: Arc<AtomicBool>,
    events_pending: Arc<AtomicBool>,
    rebuild: RebuildStatus,
) -> tokio::task::JoinHandle<()> {
    spawn_watcher_with(
        repo_root,
        store_arc,
        branch,
        graph_revision,
        unhealthy,
        events_pending,
        rebuild,
        start_notifications,
    )
}

/// Runs until aborted, or until the store can never be written again. The
/// owner must then exit, so that hooks can index instead of deferring to it.
#[allow(clippy::too_many_arguments)]
pub(crate) fn spawn_watcher_with(
    repo_root: PathBuf,
    store_arc: Arc<Mutex<KuzuGraphStore>>,
    branch: Arc<Mutex<String>>,
    graph_revision: Arc<AtomicU64>,
    unhealthy: Arc<AtomicBool>,
    events_pending: Arc<AtomicBool>,
    rebuild: RebuildStatus,
    start: StartNotifications,
) -> tokio::task::JoinHandle<()> {
    unhealthy.store(true, Ordering::Release);
    tokio::spawn(async move {
        loop {
            let mut watcher = JoinSet::new();
            watcher.spawn(run_watcher(
                repo_root.clone(),
                store_arc.clone(),
                branch.clone(),
                graph_revision.clone(),
                unhealthy.clone(),
                events_pending.clone(),
                rebuild.clone(),
                start,
            ));
            let ended = watcher.join_next().await;
            unhealthy.store(true, Ordering::Release);
            events_pending.store(true, Ordering::Release);
            if store_arc.is_poisoned() {
                warn!("file watcher stopped: a crash made the graph store unusable");
                return;
            }
            warn!("file watcher crashed; restarting it: {ended:?}");
            tokio::time::sleep(RESTART_DELAY).await;
        }
    })
}

/// Paths in `head`'s tree. Git status can hide changes on assume-unchanged or
/// sparse paths, so returns `None` when those flags could affect a source.
fn committed_paths(
    root: &Path,
    head: &str,
    indexer: &IncrementalIndexer,
) -> Option<HashSet<PathBuf>> {
    let repo = git2::Repository::open(root).ok()?;
    let index = repo.index().ok()?;
    if index.has_conflicts()
        || index.iter().any(|entry| {
            (entry.flags & git2::IndexEntryFlag::VALID.bits() != 0
                || entry.flags_extended & git2::IndexEntryExtendedFlag::SKIP_WORKTREE.bits() != 0)
                && indexer.includes_path(Path::new(std::ffi::OsStr::from_bytes(&entry.path)))
        })
    {
        return None;
    }
    let commit = repo.find_commit(git2::Oid::from_str(head).ok()?).ok()?;
    let tree = commit.tree().ok()?;
    let files = repo.diff_tree_to_tree(None, Some(&tree), None).ok()?;
    let paths = files
        .deltas()
        .filter_map(|delta| delta.new_file().path().map(Path::to_owned))
        .collect();
    Some(paths)
}

/// Whether the graph holds only `committed` sources and lacks none that define
/// symbols. Reads recreate missing tables empty, so tables alone prove little.
fn graph_covers_commit(
    root: &Path,
    store: &KuzuGraphStore,
    branch: &str,
    indexer: &IncrementalIndexer,
    committed: &HashSet<PathBuf>,
) -> Option<bool> {
    let indexed: HashSet<PathBuf> = store
        .indexed_source_paths(branch)
        .ok()?
        .into_iter()
        .collect();
    // Older watchers could retain ignored or deleted sources. Committed indexing
    // also covers tracked `.gitcortex/` docs, which the disk reconcile keeps.
    if indexed
        .iter()
        .any(|path| !committed.contains(path) || !indexer.includes_committed_path(path))
    {
        return Some(false);
    }
    // Binary, oversized, and empty sources legitimately have no nodes.
    let absent: Vec<PathBuf> = committed
        .iter()
        .filter(|path| indexer.includes_path(path) && !indexed.contains(*path))
        .map(|path| root.join(path))
        .filter(|path| std::fs::symlink_metadata(path).is_ok_and(|meta| meta.is_file()))
        .collect();
    let missed = indexer.index_files_from_disk(&absent).ok()?;
    Some(missed.added_nodes.is_empty())
}

/// Largest source the indexer parses; larger files yield no symbols either way.
const RAW_CHECK_LIMIT: u64 = gitcortex_indexer::indexer::MAX_PARSE_BYTES as u64;

/// Whether every eligible committed source on disk is byte-identical to its
/// committed blob. Git status hides checkout transforms (`ident`, `eol`,
/// `filter`, `working-tree-encoding`) whose expansion the graph never saw.
/// Compares object-header size first, then hashes raw (unfiltered) bytes.
/// Paths resolve via `IncrementalIndexer::source_path`, so a symlinked leaf
/// or parent is a mismatch and nothing outside the checkout is opened.
fn raw_checkout_matches(
    root: &Path,
    head: &str,
    indexer: &IncrementalIndexer,
    committed: &HashSet<PathBuf>,
) -> Option<bool> {
    let repo = git2::Repository::open(root).ok()?;
    let odb = repo.odb().ok()?;
    let tree = repo
        .find_commit(git2::Oid::from_str(head).ok()?)
        .ok()?
        .tree()
        .ok()?;
    for path in committed
        .iter()
        .filter(|path| indexer.includes_committed_path(path))
    {
        let entry = tree.get_path(path).ok()?;
        if !matches!(entry.filemode(), 0o100644 | 0o100755) {
            continue;
        }
        let Some(disk) = indexer.source_path(path).ok()? else {
            return Some(false);
        };
        let meta = std::fs::symlink_metadata(&disk).ok()?;
        let (size, _) = odb.read_header(entry.id()).ok()?;
        if !meta.is_file() || meta.len() != size as u64 {
            return Some(false);
        }
        // Both sides exceed the parse limit, so neither contributes symbols.
        if meta.len() > RAW_CHECK_LIMIT {
            continue;
        }
        if git2::Oid::hash_file(git2::ObjectType::Blob, &disk).ok()? != entry.id() {
            return Some(false);
        }
    }
    Some(true)
}

/// Certify an existing committed graph, or bootstrap a missing one from
/// immutable Git objects. An absent marker is weaker evidence than a recorded
/// absence of rules. Any uncertainty leaves the startup disk rescan armed.
fn clean_startup(
    root: &Path,
    store: &mut KuzuGraphStore,
    branch: &str,
    head: &str,
    revision: &AtomicU64,
) -> Option<Option<String>> {
    store.check_graph_readable(branch).ok()?;
    let indexer = IncrementalIndexer::new(root).ok()?;
    let committed = committed_paths(root, head, &indexer)?;
    store.unindexed_files(branch).ok()?;
    let indexed = store.last_indexed_sha(branch).ok()?;
    if store.working_tree_dirty(branch).ok()? || indexed.as_deref().is_some_and(|sha| sha != head) {
        return None;
    }
    let rules = super::ignore_rules::rules_hash(root).ok()?;
    let from_git = super::ignore_rules::committed_rules_hash(root, head).ok()?;
    // `gcx init` leaves its rules file untracked. That is no edit, and the
    // recorded hash below proves that the graph was built under those rules.
    // A graph bootstrapped from Git would not be.
    if (rules != from_git && indexed.is_none())
        || super::ignore_rules::rules_modified(root, head).ok()?
        || !super::readiness::changed_sources(root).ok()?.is_empty()
        || !checkout_matches(root, branch, head)
    {
        return None;
    }
    // Before bootstrap/coverage: a transformed checkout falls back to disk reconcile.
    if !raw_checkout_matches(root, head, &indexer, &committed)? {
        return None;
    }
    if indexed.is_none() {
        super::tree_jobs::bootstrap_tree_index(root, store, branch, head).ok()?;
        revision.fetch_add(1, Ordering::Release);
        if !super::readiness::changed_sources(root).ok()?.is_empty() {
            return None;
        }
    }
    // A replaced database can leave a valid SHA and ignore marker behind.
    // Never use those sidecars alone as proof that the graph survived.
    if !store.has_branch_tables(branch).ok()?
        || !graph_covers_commit(root, store, branch, &indexer, &committed)?
    {
        return None;
    }
    let recorded =
        gitcortex_store::branch::read_indexed_ignore_hash(store.repo_id(), branch).ok()??;
    (recorded == rules
        && super::ignore_rules::rules_hash(root).ok()? == rules
        && store.last_indexed_sha(branch).ok()?.as_deref() == Some(head)
        && !store.working_tree_dirty(branch).ok()?
        && checkout_matches(root, branch, head))
    .then_some(rules)
}

/// notify's macOS kqueue backend reports a directory that vanished between
/// its event and `read_dir` as a pathless `NotFound` I/O error. It names no
/// lost notification, so it alone need not poison the startup retry; the
/// retry still re-verifies Git source state and rejects any epoch change.
fn is_vanished_dir_error(error: &notify::Error) -> bool {
    cfg!(target_os = "macos")
        && error.paths.is_empty()
        && matches!(&error.kind, notify::ErrorKind::Io(io) if io.kind() == std::io::ErrorKind::NotFound)
}

/// Every callback error keeps the ordinary rescan, health, and epoch
/// publication; only errors other than the narrow subtype mark loss.
fn on_callback_error(
    error: &notify::Error,
    dropped: &AtomicBool,
    epoch: &AtomicU64,
    rescan: &AtomicBool,
    health: &AtomicBool,
    pending: &AtomicBool,
) {
    if !is_vanished_dir_error(error) {
        dropped.store(true, Ordering::SeqCst);
    }
    raise_rescan(epoch, rescan);
    health.store(true, Ordering::Release);
    pending.store(true, Ordering::Release);
}

/// One bounded retry after a certified clean startup lost a race only to
/// notifications that never reached the queue. The epoch is captured before a
/// fresh, authoritative verification, so any later event, dropped batch,
/// queued path, dirty flag, rules change, or branch switch still falls back to
/// the normal startup rescan. Returns the verified rules and captured epoch.
#[allow(clippy::too_many_arguments)]
fn retry_clean_startup(
    root: &Path,
    store: &Mutex<KuzuGraphStore>,
    branch: &str,
    head: &str,
    revision: &AtomicU64,
    epoch: &AtomicU64,
    dropped: &AtomicBool,
    queued: impl Fn() -> bool,
) -> Option<(Option<String>, u64)> {
    let retry_epoch = epoch.load(Ordering::SeqCst);
    if dropped.load(Ordering::SeqCst) || queued() {
        return None;
    }
    let rules = store.lock().ok().and_then(|mut store| {
        if store.working_tree_dirty(branch).ok()? {
            return None;
        }
        clean_startup(root, &mut store, branch, head, revision)
    })?;
    (epoch.load(Ordering::SeqCst) == retry_epoch && !dropped.load(Ordering::SeqCst) && !queued())
        .then_some((rules, retry_epoch))
}

#[allow(clippy::too_many_arguments)]
async fn run_watcher(
    repo_root: PathBuf,
    store_arc: Arc<Mutex<KuzuGraphStore>>,
    branch: Arc<Mutex<String>>,
    graph_revision: Arc<AtomicU64>,
    unhealthy: Arc<AtomicBool>,
    events_pending: Arc<AtomicBool>,
    rebuild: RebuildStatus,
    start: StartNotifications,
) {
    let (tx, mut rx) = mpsc::channel::<PathBuf>(MAX_PENDING);
    let rescan = Arc::new(AtomicBool::new(true));
    let callback_rescan = rescan.clone();
    let callback_health = unhealthy.clone();
    let callback_pending = events_pending.clone();
    let event_epoch = Arc::new(AtomicU64::new(0));
    let callback_epoch = event_epoch.clone();
    // Set before the epoch bump whenever notifications may have been lost, so
    // the startup retry never treats a dropped batch as verified.
    let dropped_events = Arc::new(AtomicBool::new(false));
    let callback_dropped = dropped_events.clone();
    let notifications = start(
        &repo_root,
        Box::new(move |res: notify::Result<Event>| {
            let event = match res {
                Ok(event) => event,
                Err(error) => {
                    on_callback_error(
                        &error,
                        &callback_dropped,
                        &callback_epoch,
                        &callback_rescan,
                        &callback_health,
                        &callback_pending,
                    );
                    return;
                }
            };
            if event.need_rescan() {
                callback_dropped.store(true, Ordering::SeqCst);
                raise_rescan(&callback_epoch, &callback_rescan);
                callback_health.store(true, Ordering::Release);
                callback_pending.store(true, Ordering::Release);
            }
            if !indexes_event(event.kind) {
                return;
            }
            for path in event.paths {
                // Ignore-config edits (.gitignore, .git/info/exclude,
                // .gitcortex/ignore) can add or remove untracked source files
                // from scope without touching the source files themselves.
                if is_ignore_config_path(&path) {
                    raise_rescan(&callback_epoch, &callback_rescan);
                    callback_health.store(true, Ordering::Release);
                    callback_pending.store(true, Ordering::Release);
                    continue;
                }
                // Directory removal/rename may hide many source files. Reconcile
                // once rather than guessing which descendants still exist.
                if !should_watch(&path) {
                    if matches!(
                        event.kind,
                        EventKind::Remove(_) | EventKind::Modify(ModifyKind::Name(_))
                    ) && !ignored_path(&path)
                    {
                        raise_rescan(&callback_epoch, &callback_rescan);
                        callback_health.store(true, Ordering::Release);
                        callback_pending.store(true, Ordering::Release);
                    }
                    continue;
                }
                callback_epoch.fetch_add(1, Ordering::AcqRel);
                callback_pending.store(true, Ordering::Release);
                if tx.try_send(path).is_err() {
                    callback_dropped.store(true, Ordering::SeqCst);
                    callback_rescan.store(true, Ordering::Release);
                    callback_health.store(true, Ordering::Release);
                }
            }
        }),
    );
    // Stays set after a failed start: a watcher that is shutting down can still
    // send events, and they must be drained until its channel closes.
    let mut receiving = true;
    match &notifications {
        Ok(_) => info!("file watcher active on {}", repo_root.display()),
        Err(error) => warn!("no file notifications, polling for changes instead: {error}"),
    }

    let mut pending = HashSet::new();
    let mut snapshots = HashMap::new();
    let mut snapshot_limit = MAX_PENDING;

    let mut first_event = None;
    let mut last_event = Instant::now();
    let mut wakeup: Option<Instant> = None;
    let mut previous_scope: Option<(String, String)> = None;
    let mut observed_disk: HashMap<PathBuf, Option<(u64, Option<std::time::SystemTime>)>> =
        HashMap::new();
    let mut last_probe = Instant::now();
    let mut probe_period = MIN_IDLE_PROBE;
    let mut last_head_probe = Instant::now();
    // `.gitcortex/ignore` hash the graph was last reconciled under; events in
    // `.gitcortex/` are not delivered, so rule edits are detected by polling.
    let mut applied_rules: Option<RulesHash> = None;

    let mut rebuilder = Rebuilder::new(&repo_root, rebuild.clone());

    // Arm notifications before checking the graph. Keep the store guard
    // local to verification, and reject a raced result before publishing it.
    if let Some(CheckoutState {
        branch: current,
        head: Some(head),
    }) = checkout_state(&repo_root)
    {
        rebuilder.is_due(&current);
        let pre_epoch = event_epoch.load(Ordering::Acquire);
        let recertified = store_arc.lock().ok().and_then(|mut store| {
            if !store.working_tree_dirty(&current).ok()? {
                let rules =
                    clean_startup(&repo_root, &mut store, &current, &head, &graph_revision)?;
                return Some((rules, Vec::new(), HashMap::new(), true));
            }
            if store.last_indexed_sha(&current).ok()?.as_deref() != Some(head.as_str())
                || !store.has_branch_tables(&current).ok()?
            {
                return None;
            }
            let changed = super::readiness::changed_sources(&repo_root).ok()?;
            let cp =
                super::readiness::verify_overlay_checkpoint(&repo_root, &current, &head, &changed)?;
            checkout_matches(&repo_root, &current, &head)
                .then(|| (cp.ignore, changed, cp.files.into_iter().collect(), false))
        });
        if let Some((rules, changed, restored, clean)) = recertified {
            let mut accepted = (event_epoch.load(Ordering::Acquire) == pre_epoch && rx.is_empty())
                .then_some((rules, pre_epoch));
            // Only a certified clean result may retry; a dirty overlay never does.
            if accepted.is_none() && clean {
                accepted = retry_clean_startup(
                    &repo_root,
                    &store_arc,
                    &current,
                    &head,
                    &graph_revision,
                    &event_epoch,
                    &dropped_events,
                    || !rx.is_empty(),
                );
            }
            if let Some((rules, pre_epoch)) = accepted {
                applied_rules = Some(Some(rules));
                snapshots = restored;
                for relative in changed {
                    let path = repo_root.join(relative);
                    let stamp = std::fs::symlink_metadata(&path)
                        .ok()
                        .map(|metadata| (metadata.len(), metadata.modified().ok()));
                    observed_disk.insert(path, stamp);
                }
                snapshot_limit = snapshots.len().saturating_add(MAX_PENDING);
                previous_scope = Some((current.clone(), head));
                if let Ok(mut active) = branch.lock() {
                    *active = current;
                }
                let needs_rescan = clear_startup_rescan(&rescan, &event_epoch, pre_epoch);
                events_pending.store(
                    event_epoch.load(Ordering::Acquire) != pre_epoch || !rx.is_empty(),
                    Ordering::Release,
                );
                unhealthy.store(needs_rescan, Ordering::Release);
            }
        }
    }

    let mut branch_cache = BranchCache::default();
    let mut tick = interval(Duration::from_millis(DEBOUNCE_MS));
    tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            path = rx.recv(), if receiving => {
                let Some(path) = path else {
                    receiving = false;
                    if notifications.is_ok() {
                        warn!("file notifications stopped, polling for changes instead");
                        rescan.store(true, Ordering::Release);
                        events_pending.store(true, Ordering::Release);
                        unhealthy.store(true, Ordering::Release);
                    }
                    continue;
                };
                probe_period = MIN_IDLE_PROBE;
                last_event = Instant::now();
                first_event.get_or_insert(last_event);
                wakeup = Some(quiet_deadline(last_event));
                events_pending.store(true, Ordering::Release);
                queue_pending(&mut pending, path, &rescan);
                if rescan.load(Ordering::Acquire) {
                    branch_cache.invalidate();
                    unhealthy.store(true, Ordering::Release);
                }
            }
            _ = tick_or_wakeup(&mut tick, wakeup) => {
                if store_arc.is_poisoned() { return; }
                // One shot, so an elapsed deadline cannot spin the loop.
                if wakeup.is_some_and(|at| at <= Instant::now()) { wakeup = None; }
                let healthy_idle = previous_scope.is_some() && pending.is_empty()
                    && first_event.is_none() && !unhealthy.load(Ordering::Acquire)
                    && !events_pending.load(Ordering::Acquire) && !rescan.load(Ordering::Acquire)
                    && !rebuild.is_active();
                if skip_quiet_tick(healthy_idle, last_head_probe.elapsed(), last_probe.elapsed(), probe_period) {
                    continue;
                }
                last_head_probe = Instant::now();
                let rules = super::ignore_rules::rules_hash(&repo_root).ok();
                let rules_changed = applied_rules.as_ref().is_some_and(|applied| applied != &rules);
                if invalidate_branch_cache(
                    rescan.load(Ordering::Acquire),
                    unhealthy.load(Ordering::Acquire),
                    previous_scope.is_none(),
                    rules_changed || rules.is_none(),
                ) {
                    branch_cache.invalidate();
                }
                let Some((CheckoutState { branch: current, head: Some(head) }, cached)) =
                    branch_cache.resolve(&repo_root, Instant::now())
                else {
                    branch_cache.invalidate();
                    unhealthy.store(true, Ordering::Release);
                    continue;
                };
                let scope = (current.clone(), head.clone());
                let branch_changed = previous_scope.as_ref().is_none_or(|previous| previous.0 != current);
                let head_changed = previous_scope.as_ref().is_some_and(|previous| previous.1 != head);
                let due = batch_due(!pending.is_empty(), first_event, last_event, Instant::now());
                // Coalescing OS backends can omit a create event when a rename
                // happens in the same directory. Probe changed source metadata
                // on active batches. Back off only after quiet, successful scans.
                // Query-time readiness still verifies against disk independently.
                let active = due || head_changed || branch_changed || rescan.load(Ordering::Acquire);
                let mut probed_dirty = None;
                if source_probe_due(active, first_event.is_some(), last_probe.elapsed(), probe_period) {
                    match super::readiness::changed_sources(&repo_root) {
                        Ok(paths) => {
                            probed_dirty = Some(!paths.is_empty());
                            let mut observed = HashMap::new();
                            for relative in paths {
                                let path = repo_root.join(relative);
                                let stamp = std::fs::symlink_metadata(&path).ok().map(|metadata| (metadata.len(), metadata.modified().ok()));
                                if observed_disk.get(&path) != Some(&stamp) {
                                    events_pending.store(true, Ordering::Release);
                                    queue_pending(&mut pending, path.clone(), &rescan);
                                }
                                observed.insert(path, stamp);
                            }
                            for old in observed_disk.keys() {
                                if !observed.contains_key(old) {
                                    events_pending.store(true, Ordering::Release);
                                    queue_pending(&mut pending, old.clone(), &rescan);
                                }
                            }
                            observed_disk = observed;
                            // Git reports no change when only permissions did.
                            for path in super::unindexed::readable_now(&repo_root, &current) {
                                events_pending.store(true, Ordering::Release);
                                queue_pending(&mut pending, path, &rescan);
                            }
                            if !pending.is_empty() { first_event.get_or_insert_with(Instant::now); }
                        }
                        Err(_) => { rescan.store(true, Ordering::Release); }
                    }
                    probe_period = next_probe_period(probe_period,
                        active || !pending.is_empty() || rescan.load(Ordering::Acquire));
                    last_probe = Instant::now();
                }
                let due = due || burst_expired(first_event, Instant::now());
                let recover = rescan.swap(false, Ordering::AcqRel) || branch_changed || rules_changed;
                // Edits and commits are small and go first. A reconcile reads
                // every file anyway, so a rebuild replaces it.
                let quiet = !due && !head_changed && pending.is_empty();
                let rebuild_now = rebuilder.is_due(&current) && (recover || quiet);
                if !recover && !due && !head_changed && !rebuild_now { continue; }
                // Recovery and HEAD sync can write before apply_disk_batch.
                // Ordinary saves already check the CLI checkout before and after
                // writing the disk batch, and sync_commit(false) does no work.
                if cached && (recover || head_changed) {
                    let expected = CheckoutState { branch: current.clone(), head: Some(head.clone()) };
                    if !branch_cache.revalidate(&repo_root, &expected, Instant::now()) {
                        events_pending.store(true, Ordering::Release);
                        unhealthy.store(true, Ordering::Release);
                        if recover { rescan.store(true, Ordering::Release); }
                        continue;
                    }
                }
                // This attempt covers the armed batch; a failure retries on ticks.
                wakeup = None;
                events_pending.store(true, Ordering::Release);
                if recover || head_changed {
                    unhealthy.store(true, Ordering::Release);
                }
                let epoch = event_epoch.load(Ordering::Acquire);
                if recover { snapshots.clear(); }
                if rebuild_now {
                    let mut rebuilt = HashMap::new();
                    let result = blocking(|| {
                        rebuilder.run(&repo_root, &store_arc, &current, &head, &graph_revision, &mut rebuilt)
                    });
                    match result {
                        Ok(()) => snapshots = rebuilt,
                        Err(failure) => {
                            warn!("automatic rebuild of an outdated graph failed: {:#}", failure.error);
                            if recover || failure.wrote {
                                branch_cache.invalidate();
                                rescan.store(true, Ordering::Release);
                                unhealthy.store(true, Ordering::Release);
                            } else {
                                let more_events = event_epoch.load(Ordering::Acquire) != epoch || !rx.is_empty();
                                events_pending.store(more_events, Ordering::Release);
                            }
                            continue;
                        }
                    }
                }
                let result = if rebuild_now {
                    Ok(())
                } else if recover {
                    reconcile_disk(&repo_root, &store_arc, &current, &head, &graph_revision, &mut snapshots)
                } else {
                    let mut paths: Vec<_> = pending.iter().cloned().collect();
                    paths.sort();
                    let mode = match probed_dirty {
                        _ if head_changed => BatchMode::Incremental,
                        Some(true) => BatchMode::ProbedDirty,
                        Some(false) => BatchMode::ProbedClean,
                        None => BatchMode::Incremental,
                    };
                    let proof = branch_cache.proof(&current, &head, Instant::now());
                    sync_commit(&repo_root, &store_arc, &current, &head, head_changed, &mut snapshots)
                        .and_then(|()| apply_disk_batch_inner(&repo_root, &store_arc, &current, &head, &paths, &graph_revision, &mut snapshots, mode, proof.as_ref()))
                };
                match result {
                    Ok(()) => {
                        // Bound historical tombstones during long dirty coding
                        // sessions. Reconciliation compacts to the current
                        // source set, rather than retaining every past path.
                        if recover || rebuild_now { snapshot_limit = snapshots.len().saturating_add(MAX_PENDING); }
                        else if snapshots.len() > snapshot_limit { rescan.store(true, Ordering::Release); }
                        previous_scope = Some(scope);
                        applied_rules = Some(rules);
                        if let Ok(mut active) = branch.lock() { *active = current; }
                        pending.clear(); first_event = None;
                        let more_events = event_epoch.load(Ordering::Acquire) != epoch || !rx.is_empty();
                        let needs_rescan = rescan.load(Ordering::Acquire);
                        events_pending.store(needs_rescan || more_events, Ordering::Release);
                        // Never clear an overflow that arrived while applying.
                        unhealthy.store(needs_rescan, Ordering::Release);
                    }
                    Err(error) => {
                        branch_cache.invalidate();
                        rescan.store(true, Ordering::Release);
                        events_pending.store(true, Ordering::Release);
                        unhealthy.store(true, Ordering::Release);
                        warn!("watcher update failed; evidence remains degraded: {error}");
                    }
                }
            }
        }
    }
}

/// `branch` is the storage key from `helpers::detect_current_branch` (CLI), so
/// ref/tag ambiguity (`heads/foo`) and `core.abbrev` match every other reader.
/// `head` is the full commit id: `None` while HEAD is unborn or dangling.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct CheckoutState {
    pub(super) branch: String,
    head: Option<String>,
}

/// Detached keys depend on object-id uniqueness, which no ref stamp covers.
const BRANCH_CACHE_TTL: Duration = Duration::from_secs(30);
/// Branch keys are stamped; this only bounds inputs outside the stamp, such
/// as global Git config.
const BRANCH_CACHE_BACKSTOP: Duration = Duration::from_secs(10 * 60);

type FileStamp = Option<(u64, u64, i64, i64, i64, i64)>;

fn file_stamp(path: &Path) -> FileStamp {
    use std::os::unix::fs::MetadataExt;
    let m = std::fs::symlink_metadata(path).ok()?;
    Some((
        m.ino(),
        m.len(),
        m.mtime(),
        m.mtime_nsec(),
        m.ctime(),
        m.ctime_nsec(),
    ))
}

/// Files that can change `git symbolic-ref --short HEAD` for
/// `refs/heads/<name>` without moving HEAD: refs that make the short name
/// ambiguous (git's `ref_rev_parse_rules`, for `<name>` and the `heads/<name>`
/// fallback), packed refs, reftable, and repository config.
fn namespace_files(repo: &git2::Repository, symbolic: &[u8]) -> Option<Vec<PathBuf>> {
    let name = std::str::from_utf8(symbolic.strip_prefix(b"refs/heads/")?).ok()?;
    let git_dir = repo.path();
    let common = repo.commondir();
    let mut files = vec![
        common.join("packed-refs"),
        common.join("reftable/tables.list"),
        common.join("config"),
        git_dir.join("config.worktree"),
    ];
    for short in [name.to_owned(), format!("heads/{name}")] {
        for candidate in [
            short.clone(),
            format!("refs/{short}"),
            format!("refs/tags/{short}"),
            format!("refs/heads/{short}"),
            format!("refs/remotes/{short}"),
            format!("refs/remotes/{short}/HEAD"),
        ] {
            files.push(git_dir.join(&candidate));
            if common != git_dir {
                files.push(common.join(&candidate));
            }
        }
    }
    Some(files)
}

fn stamps(files: &[PathBuf]) -> Vec<FileStamp> {
    files.iter().map(|path| file_stamp(path)).collect()
}

/// Cheap in-process HEAD fingerprint: symbolic target, resolved full id and,
/// for branches, the ref namespace stamp that decides the short branch key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct HeadKey {
    pub(super) symbolic: Option<Vec<u8>>,
    pub(super) head: Option<git2::Oid>,
    pub(super) namespace: Option<Vec<FileStamp>>,
}

pub(super) fn head_key(root: &Path) -> Option<HeadKey> {
    probe_head(root).map(|(key, _)| key)
}

/// HEAD fingerprint plus the files whose unchanged stat proves it unchanged:
/// the checkout's `.git`, HEAD, the loose branch ref, and the namespace files.
const MAX_SYMREF_HOPS: usize = 5;

fn probe_head(root: &Path) -> Option<(HeadKey, Vec<PathBuf>)> {
    // `discover` mirrors git's upward search and resolves a linked worktree's
    // `.git` file to its per-worktree HEAD.
    let repo = git2::Repository::discover(root).ok()?;
    let head_ref = repo.find_reference("HEAD").ok()?;
    let symbolic = head_ref.symbolic_target_bytes().map(<[u8]>::to_vec);
    let head = head_ref
        .resolve()
        .ok()
        .and_then(|resolved| resolved.target())
        .filter(|oid| repo.find_object(*oid, None).is_ok());
    let namespace_files = symbolic
        .as_deref()
        .and_then(|target| namespace_files(&repo, target));
    let namespace = namespace_files.as_deref().map(stamps);
    let mut watched = vec![root.join(".git"), repo.path().join("HEAD")];
    if symbolic.is_some() {
        watched.push(repo.commondir().join("packed-refs"));
    }
    // Every hop of a chained symbolic ref can move the resolved commit.
    let mut next = symbolic.clone();
    for _ in 0..MAX_SYMREF_HOPS {
        let Some(target) = next.take() else { break };
        let path = Path::new(std::ffi::OsStr::from_bytes(&target));
        watched.push(repo.path().join(path));
        watched.push(repo.commondir().join(path));
        next = std::str::from_utf8(&target)
            .ok()
            .and_then(|name| repo.find_reference(name).ok())
            .and_then(|r| r.symbolic_target_bytes().map(<[u8]>::to_vec));
    }
    watched.extend(namespace_files.unwrap_or_default());
    (symbolic.is_some() || head.is_some()).then_some((
        HeadKey {
            symbolic,
            head,
            namespace,
        },
        watched,
    ))
}

/// Reuses the last HEAD fingerprint while every file it was read from is
/// stat-identical, so quiet ticks do not reopen the repository. Git replaces
/// refs by rename, so an update always changes the inode or timestamps.
#[derive(Debug, Default)]
struct HeadProbe {
    last: Option<(Vec<PathBuf>, Vec<FileStamp>, HeadKey)>,
}

impl HeadProbe {
    fn key(&mut self, root: &Path) -> Option<HeadKey> {
        if let Some((files, seen, key)) = &self.last {
            if &stamps(files) == seen {
                return Some(key.clone());
            }
        }
        self.last = None;
        let (first, files) = probe_head(root)?;
        let before = stamps(&files);
        let (key, _) = probe_head(root)?;
        // Cache only a read bracketed by identical stamps of a usable checkout.
        if key == first && before.first().is_some_and(Option::is_some) && stamps(&files) == before {
            self.last = Some((files, before, key.clone()));
        }
        Some(key)
    }
}

/// Uncached CLI resolution. Fails closed unless HEAD is identical before and
/// after the subprocess, so the branch key provably belongs to `key.head`.
pub(super) fn resolve_checkout(root: &Path) -> Option<(HeadKey, CheckoutState)> {
    let before = head_key(root)?;
    let branch = super::helpers::detect_current_branch(root)?;
    if head_key(root)? != before {
        return None;
    }
    let head = before.head.map(|oid| oid.to_string());
    Some((before, CheckoutState { branch, head }))
}

fn checkout_state(root: &Path) -> Option<CheckoutState> {
    resolve_checkout(root).map(|(_, state)| state)
}

/// Watcher tick cache of the CLI branch key. Ref-namespace changes that do
/// not move HEAD (e.g. a colliding tag) change the key's namespace stamp.
#[derive(Debug, Default)]
pub(super) struct BranchCache {
    pub(super) entry: Option<(HeadKey, String, Instant)>,
    probe: HeadProbe,
}

impl BranchCache {
    fn invalidate(&mut self) {
        self.entry = None;
        self.probe = HeadProbe::default();
    }

    /// Revalidate via CLI before recovery or HEAD sync. Clears the cache first
    /// so errors or mismatches fail closed, and re-seeds only when the verified
    /// checkout matches `expected`.
    fn revalidate(&mut self, root: &Path, expected: &CheckoutState, now: Instant) -> bool {
        self.invalidate();
        let Some((key, state)) = resolve_checkout(root) else {
            return false;
        };
        if state != *expected {
            return false;
        }
        self.entry = Some((key, state.branch, now));
        true
    }

    pub(super) fn get(&self, key: &HeadKey, now: Instant) -> Option<&str> {
        let (cached, branch, at) = self.entry.as_ref()?;
        let ttl = if key.namespace.is_some() {
            BRANCH_CACHE_BACKSTOP
        } else {
            BRANCH_CACHE_TTL
        };
        (cached == key && now.saturating_duration_since(*at) < ttl).then_some(branch.as_str())
    }

    /// Evidence that `branch`/`head` is still the checkout, valid while the
    /// cached CLI resolution is.
    fn proof(&self, branch: &str, head: &str, now: Instant) -> Option<CheckoutProof> {
        let (key, _, _) = self.entry.as_ref()?;
        if self.get(key, now) != Some(branch)
            || key.head.map(|oid| oid.to_string()).as_deref() != Some(head)
        {
            return None;
        }
        let stamped = self
            .probe
            .last
            .as_ref()
            .filter(|(_, _, probed)| probed == key)
            .map(|(files, seen, _)| (files.clone(), seen.clone()));
        Some(CheckoutProof {
            key: key.clone(),
            stamped,
        })
    }

    /// Returns the state and whether it came from cache (not CLI-verified).
    fn resolve(&mut self, root: &Path, now: Instant) -> Option<(CheckoutState, bool)> {
        let Some(key) = self.probe.key(root) else {
            self.invalidate();
            return None;
        };
        if let Some(branch) = self.get(&key, now) {
            let head = key.head.map(|oid| oid.to_string());
            return Some((
                CheckoutState {
                    branch: branch.to_owned(),
                    head,
                },
                true,
            ));
        }
        match resolve_checkout(root) {
            Some((key, state)) => {
                self.entry = Some((key, state.branch.clone(), now));
                Some((state, false))
            }
            None => {
                self.invalidate();
                None
            }
        }
    }
}

/// HEAD fingerprint a branch key was CLI-resolved under. While it holds, the
/// key cannot have changed, so batch checks need no `git` subprocess.
#[derive(Debug, Clone)]
struct CheckoutProof {
    key: HeadKey,
    stamped: Option<(Vec<PathBuf>, Vec<FileStamp>)>,
}

impl CheckoutProof {
    fn holds(&self, root: &Path) -> bool {
        self.stamped
            .as_ref()
            .is_some_and(|(files, seen)| &stamps(files) == seen)
            || head_key(root).as_ref() == Some(&self.key)
    }
}

fn checkout_unchanged(
    root: &Path,
    branch: &str,
    head: &str,
    proof: Option<&CheckoutProof>,
) -> bool {
    proof.is_some_and(|proof| proof.holds(root)) || checkout_matches(root, branch, head)
}

fn current_branch(root: &Path) -> Option<String> {
    checkout_state(root).map(|state| state.branch)
}

pub(super) fn checkout_matches(root: &Path, branch: &str, head: &str) -> bool {
    checkout_state(root)
        .is_some_and(|state| state.branch == branch && state.head.as_deref() == Some(head))
}

#[cfg(test)]
fn git(root: &Path, args: &[&str]) -> Option<String> {
    let out = std::process::Command::new("git")
        .args(args)
        .current_dir(root)
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

fn indexed_under_current_rules(root: &Path, branch: &str) -> bool {
    super::ignore_rules::rules_hash(root)
        .and_then(|rules| super::ignore_rules::indexed_rules_match(root, branch, &rules))
        .unwrap_or(false)
}

/// Add uncommitted edits to a graph that a full run has just written from every
/// tracked file under the current rules.
fn apply_edits(
    root: &Path,
    store: &Arc<Mutex<KuzuGraphStore>>,
    branch: &str,
    head: &str,
    revision: &AtomicU64,
    snapshots: &mut HashMap<PathBuf, Option<String>>,
) -> anyhow::Result<()> {
    // Edits in reserved directories, such as a guide that `gcx init` updated, do
    // not count as changed sources, so they must not block certification.
    let indexer = IncrementalIndexer::new(root)?;
    snapshots.retain(|path, _| indexer.includes_path(path));
    let paths: Vec<_> = super::readiness::changed_sources(root)?
        .into_iter()
        .map(|path| root.join(path))
        .collect();
    apply_disk_batch_inner(
        root,
        store,
        branch,
        head,
        &paths,
        revision,
        snapshots,
        BatchMode::Incremental,
        None,
    )
}

/// Finish a rebuild: certify its graph, with any uncommitted edits.
pub(super) fn overlay_edits(
    root: &Path,
    store: &Arc<Mutex<KuzuGraphStore>>,
    branch: &str,
    head: &str,
    revision: &AtomicU64,
    snapshots: &mut HashMap<PathBuf, Option<String>>,
) -> anyhow::Result<()> {
    if indexed_under_current_rules(root, branch) {
        apply_edits(root, store, branch, head, revision, snapshots)
    } else {
        reconcile_disk(root, store, branch, head, revision, snapshots)
    }
}

/// Run a long index step without starving other tasks of this worker.
fn blocking<T>(work: impl FnOnce() -> T) -> T {
    use tokio::runtime::{Handle, RuntimeFlavor};
    match Handle::try_current().map(|handle| handle.runtime_flavor()) {
        Ok(RuntimeFlavor::MultiThread) => tokio::task::block_in_place(work),
        _ => work(),
    }
}

pub(crate) fn reconcile_disk(
    root: &Path,
    store: &Arc<Mutex<KuzuGraphStore>>,
    branch: &str,
    head: &str,
    revision: &AtomicU64,
    snapshots: &mut HashMap<PathBuf, Option<String>>,
) -> anyhow::Result<()> {
    let (interrupted, list_damaged) = {
        let store = store
            .lock()
            .map_err(|_| anyhow::anyhow!("store mutex poisoned"))?;
        (
            store.mutation_interrupted(branch)?,
            store.unindexed_files(branch).is_err(),
        )
    };
    if interrupted || list_damaged {
        // Only a full run knows again which files are missing.
        sync_commit(root, store, branch, head, true, snapshots)?;
    }
    if interrupted && indexed_under_current_rules(root, branch) {
        return apply_edits(root, store, branch, head, revision, snapshots);
    }
    let (indexed, unindexed) = {
        let store = store
            .lock()
            .map_err(|_| anyhow::anyhow!("store mutex poisoned"))?;
        (
            store.list_all_nodes(branch)?,
            store.unindexed_files(branch)?,
        )
    };
    // Broad work only on startup, scope change, or explicit event-loss recovery.
    let out = std::process::Command::new("git")
        .args([
            "ls-files",
            "--cached",
            "--others",
            "--exclude-standard",
            "-z",
        ])
        .current_dir(root)
        .output()?;
    anyhow::ensure!(out.status.success(), "could not enumerate source files");
    let mut paths: HashSet<PathBuf> = out
        .stdout
        .split(|b| *b == 0)
        .filter(|bytes| !bytes.is_empty())
        .map(|bytes| root.join(std::ffi::OsStr::from_bytes(bytes)))
        .filter(|path| should_watch(path))
        .collect();
    paths.extend(
        indexed
            .into_iter()
            .filter(|node| node.kind != gitcortex_core::schema::NodeKind::Folder)
            .map(|node| node.file)
            .chain(unindexed.into_iter().map(|file| file.path))
            .map(|file| root.join(file))
            .filter(|path| should_watch(path)),
    );
    let mut paths: Vec<_> = paths.into_iter().collect();
    paths.sort();
    apply_disk_batch_inner(
        root,
        store,
        branch,
        head,
        &paths,
        revision,
        snapshots,
        BatchMode::Reconcile,
        None,
    )
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BatchMode {
    Reconcile,
    Incremental,
    ProbedDirty,
    /// This tick's probe, taken just before the batch, found no changed sources.
    ProbedClean,
}

#[cfg(test)]
pub(crate) fn apply_disk_batch(
    root: &Path,
    store: &Arc<Mutex<KuzuGraphStore>>,
    branch: &str,
    head: &str,
    paths: &[PathBuf],
    revision: &AtomicU64,
    snapshots: &mut HashMap<PathBuf, Option<String>>,
) -> anyhow::Result<()> {
    apply_disk_batch_inner(
        root,
        store,
        branch,
        head,
        paths,
        revision,
        snapshots,
        BatchMode::Incremental,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn apply_disk_batch_inner(
    root: &Path,
    store: &Arc<Mutex<KuzuGraphStore>>,
    branch: &str,
    head: &str,
    paths: &[PathBuf],
    revision: &AtomicU64,
    snapshots: &mut HashMap<PathBuf, Option<String>>,
    mode: BatchMode,
    proof: Option<&CheckoutProof>,
) -> anyhow::Result<()> {
    let full_reconcile = mode == BatchMode::Reconcile;
    let rules_before = super::ignore_rules::rules_hash(root).ok();
    let indexer = IncrementalIndexer::new(root)?;
    let (excluded, indexable) = split_untracked_excluded(root, paths)?;
    // This tick's probe already bracketed the batch start. Never use an
    // earlier tick's clean result to certify a batch.
    let clean_before = match mode {
        BatchMode::ProbedDirty => false,
        BatchMode::ProbedClean => true,
        BatchMode::Reconcile | BatchMode::Incremental => {
            super::readiness::changed_sources(root)?.is_empty()
        }
    };
    // Excluded paths only contribute removals, including any prior overlay nodes.
    let diff = {
        let mut diff = indexer.index_files_from_disk(&indexable)?;
        diff.removed_files.extend(excluded.iter().cloned());
        diff
    };
    anyhow::ensure!(
        checkout_unchanged(root, branch, head, proof),
        "checkout changed while indexing"
    );
    let changed_after = super::readiness::changed_sources(root)?;
    let clean = changed_after.is_empty();
    // A revert raced the probe. Let the watcher reconcile from fresh evidence
    // before modifying the store or publishing a checkpoint.
    anyhow::ensure!(
        mode != BatchMode::ProbedDirty || !clean,
        "working tree reverted during dirty batch"
    );
    let mut store = store
        .lock()
        .map_err(|_| anyhow::anyhow!("store mutex poisoned"))?;
    store.check_graph_readable(branch)?;
    // A reconcile skips some tracked files, such as `src/target/*.rs`. If an
    // outdated graph holds one, only a rebuild makes the graph current.
    let covers_graph = full_reconcile
        && (!super::derivation::outdated(&*store, branch)?
            || store
                .indexed_source_paths(branch)?
                .iter()
                .all(|path| should_watch(path)));
    super::readiness::remove_overlay_checkpoint(root, branch)?;
    store.bump_mutation_epoch(branch)?;
    store.set_working_tree_dirty(branch, true)?;
    store.apply_diff(branch, &diff)?;
    if covers_graph {
        store.set_index_derivation_version(branch, gitcortex_indexer::INDEX_DERIVATION_VERSION)?;
    }
    // Drop snapshots for files excluded by the untracked-file policy or by
    // `.gitcortex/ignore`, otherwise stale entries keep `snapshots.len()` out
    // of sync with `changed_after.len()` and block overlay certification.
    for rel in &excluded {
        snapshots.remove(rel);
    }
    for (path, hash) in &diff.source_hashes {
        if indexer.includes_path(path) {
            snapshots.insert(path.clone(), hash.clone());
        } else {
            snapshots.remove(path);
        }
    }
    for file in diff.unindexed_files.iter().filter(|file| file.retry) {
        snapshots.remove(&file.path);
    }
    super::unindexed::record(&mut *store, branch, &diff, false)?;
    // Certify only bytes indexed under rules that held for the whole batch and
    // that HEAD's committed rules (if any) still agree with.
    let rules_settled = rules_before.is_some()
        && super::ignore_rules::rules_hash(root).ok() == rules_before
        && !super::ignore_rules::rules_modified(root, head).unwrap_or(true);
    if full_reconcile && rules_settled {
        if let Some(rules) = rules_before.as_ref() {
            super::ignore_rules::persist_indexed_rules(root, branch, rules.as_deref())?;
        }
    }
    let clean_rules_synced = rules_before.as_ref().is_some_and(|rules| {
        full_reconcile
            || super::ignore_rules::indexed_rules_match(root, branch, rules).unwrap_or(false)
    });
    let verified = rules_settled
        && clean_rules_synced
        && clean_before
        && clean
        && snapshots_match_commit(root, head, snapshots)?;
    // Persist uncertainty across daemon restarts and historical branch queries.
    // A dirty graph is useful evidence, but cannot justify a safety conclusion.
    store.set_last_indexed_sha(branch, head)?;
    store.set_working_tree_dirty(branch, !verified)?;
    if verified {
        snapshots.clear();
        super::readiness::remove_overlay_checkpoint(root, branch)?;
    } else if !clean {
        let changed_set: HashSet<&PathBuf> = changed_after.iter().collect();
        let repo = git2::Repository::open(root)?;
        let tree = repo.find_commit(git2::Oid::from_str(head)?)?.tree()?;
        // Prune snapshots for paths that match the committed HEAD tree (for
        // example after a startup reconcile_disk or a completed revert), while
        // retaining any path whose indexed snapshot differs from HEAD.
        let mut to_remove = Vec::new();
        for (path, snap_hash) in snapshots.iter() {
            if !changed_set.contains(path) {
                let committed = match tree.get_path(path) {
                    Ok(entry) => Some(entry.id().to_string()),
                    Err(error) if error.code() == git2::ErrorCode::NotFound => None,
                    Err(error) => return Err(error.into()),
                };
                if &committed == snap_hash {
                    to_remove.push(path.clone());
                }
            }
        }
        for path in to_remove {
            snapshots.remove(&path);
        }

        // Only persist an overlay checkpoint when every dirty in-scope file has
        // been indexed into `snapshots` and no dirty file was skipped due to
        // size (> 512 KiB) or binary content. Bounds are checked before any
        // file is read under the store lock, and match `verify_overlay_checkpoint`.
        let mut total_bytes = 0u64;
        let all_changed_indexed = changed_after.len() <= super::readiness::MAX_OVERLAY_FILES
            && changed_after.len() == snapshots.len()
            && changed_after.iter().all(|rel| snapshots.contains_key(rel))
            && changed_after.iter().all(|rel| {
                let full = root.join(rel);
                match std::fs::symlink_metadata(&full) {
                    Ok(meta) => {
                        total_bytes = total_bytes.saturating_add(meta.len());
                        meta.is_file()
                            && !meta.file_type().is_symlink()
                            && meta.len() <= super::readiness::MAX_OVERLAY_FILE_BYTES
                            && total_bytes <= super::readiness::MAX_OVERLAY_TOTAL_BYTES
                            && std::fs::read(&full)
                                .ok()
                                .is_some_and(|b| super::readiness::is_indexable_source_bytes(&b))
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        matches!(snapshots.get(rel), Some(None))
                    }
                    Err(_) => false,
                }
            });
        if rules_settled && clean_rules_synced && all_changed_indexed {
            let files: std::collections::BTreeMap<PathBuf, Option<String>> = snapshots
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            super::readiness::write_overlay_checkpoint(root, branch, head, &files)?;
        } else {
            super::readiness::remove_overlay_checkpoint(root, branch)?;
        }
    } else {
        super::readiness::remove_overlay_checkpoint(root, branch)?;
    }
    revision.fetch_add(1, Ordering::Release);
    anyhow::ensure!(
        checkout_unchanged(root, branch, head, proof),
        "checkout changed while applying index"
    );
    Ok(())
}

pub(crate) fn sync_commit(
    root: &Path,
    store: &Arc<Mutex<KuzuGraphStore>>,
    branch: &str,
    head: &str,
    changed: bool,
    snapshots: &mut HashMap<PathBuf, Option<String>>,
) -> anyhow::Result<()> {
    if !changed {
        return Ok(());
    }
    let rules_before = super::ignore_rules::rules_hash(root).ok();
    let mut store = store
        .lock()
        .map_err(|_| anyhow::anyhow!("store mutex poisoned"))?;
    let interrupted = store.claim_repair(branch)?;
    let last = store.last_indexed_sha(branch)?;
    let rules_mismatch = rules_before.as_ref().is_none_or(|rules| {
        !super::ignore_rules::indexed_rules_match(root, branch, rules).unwrap_or(false)
    });
    let retries = super::unindexed::retries(&*store, branch).ok();
    let from_scratch = interrupted || rules_mismatch || retries.is_none();
    let base = if from_scratch { None } else { last.as_deref() };
    let (mut diff, indexed_head) = IncrementalIndexer::new(root)?
        .with_retries(retries.unwrap_or_default())
        .run(base)?;
    if from_scratch && !interrupted {
        diff.removed_files.extend(
            store
                .list_all_nodes(branch)?
                .into_iter()
                .filter(|node| node.kind != gitcortex_core::schema::NodeKind::Folder)
                .map(|node| node.file),
        );
    }
    anyhow::ensure!(
        indexed_head == head && current_branch(root).as_deref() == Some(branch),
        "checkout changed during commit synchronization"
    );
    let run = CommitRun {
        full: base.is_none(),
        replace: interrupted,
        rules: rules_before.as_ref(),
    };
    apply_commit_run(root, &mut store, branch, &diff, run, snapshots)
}

pub(super) struct CommitRun<'a> {
    pub(super) full: bool,
    /// Drop the whole graph first, rather than the files in the diff. The load
    /// is then the one of a first index.
    pub(super) replace: bool,
    /// Rules hash from when the run started; `None` if it could not be read.
    pub(super) rules: Option<&'a Option<String>>,
}

/// Write an index run. The branch stays marked dirty until a disk batch has
/// compared the graph with the working tree.
pub(super) fn apply_commit_run(
    root: &Path,
    store: &mut KuzuGraphStore,
    branch: &str,
    diff: &GraphDiff,
    run: CommitRun<'_>,
    snapshots: &mut HashMap<PathBuf, Option<String>>,
) -> anyhow::Result<()> {
    super::readiness::remove_overlay_checkpoint(root, branch)?;
    store.bump_mutation_epoch(branch)?;
    store.set_working_tree_dirty(branch, true)?;
    if run.replace {
        store.rebuild_interrupted_graph(branch, diff)?;
    } else {
        store.apply_diff(branch, diff)?;
    }
    if run.full {
        store.set_index_derivation_version(branch, gitcortex_indexer::INDEX_DERIVATION_VERSION)?;
    }
    super::ignore_rules::record_run_rules(root, branch, run.rules)?;
    super::unindexed::record(store, branch, diff, run.full)?;
    for file in diff.unindexed_files.iter().filter(|file| file.retry) {
        snapshots.remove(&file.path);
    }
    for (path, hash) in &diff.source_hashes {
        snapshots.insert(path.clone(), hash.clone());
    }
    Ok(())
}

/// Split untracked, excluded paths from paths to read from disk.
fn split_untracked_excluded(
    root: &Path,
    paths: &[PathBuf],
) -> anyhow::Result<(Vec<PathBuf>, Vec<PathBuf>)> {
    let repo = git2::Repository::open(root)?;
    let index = repo.index()?;
    let mut excluded = Vec::new();
    let mut kept = Vec::new();
    for path in paths {
        if let Ok(rel) = path.strip_prefix(root) {
            if index.get_path(rel, 0).is_none()
                && (is_markdown(rel) || repo.status_should_ignore(rel)?)
            {
                // A missing stage-0 entry can still be tracked in HEAD or in a conflict stage.
                let exclude = match repo.status_file(rel) {
                    Ok(status) => super::readiness::excludes_untracked_path(rel, status),
                    Err(error) if error.code() == git2::ErrorCode::NotFound => true,
                    Err(error) if error.code() == git2::ErrorCode::Ambiguous && path.is_dir() => {
                        true
                    }
                    Err(error) => return Err(error.into()),
                };
                if exclude {
                    excluded.push(rel.to_owned());
                    continue;
                }
            }
        }
        kept.push(path.clone());
    }
    Ok((excluded, kept))
}

use super::readiness::snapshots_match_commit;

use std::os::unix::ffi::OsStrExt;

fn ignored_path(path: &Path) -> bool {
    path.components().any(|component| {
        matches!(
            component.as_os_str().to_str(),
            Some("target" | ".git" | "node_modules" | ".gitcortex")
        )
    })
}

/// Ignore-rule configuration files whose creation, modification, or deletion
/// can change which untracked or tracked files belong in the graph.
fn is_ignore_config_path(path: &Path) -> bool {
    if path.ends_with(Path::new(".git/info/exclude"))
        || path.ends_with(Path::new(".gitcortex/ignore"))
    {
        return true;
    }
    path.file_name().and_then(|name| name.to_str()) == Some(".gitignore") && !ignored_path(path)
}

fn should_watch(path: &std::path::Path) -> bool {
    if ignored_path(path)
        || matches!(
            path.extension().and_then(|e| e.to_str()),
            Some("lock" | "tmp")
        )
    {
        return false;
    }
    matches!(
        path.extension().and_then(|e| e.to_str()),
        Some(
            "rs" | "py"
                | "ts"
                | "tsx"
                | "js"
                | "jsx"
                | "mjs"
                | "cjs"
                | "go"
                | "java"
                | "md"
                | "markdown"
        )
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use notify::event::{RemoveKind, RenameMode};

    #[test]
    fn clean_startup_reuses_exact_graph_and_rejects_uncertain_evidence() {
        use crate::mcp::test_support::{commit_file, git, lock_stores, TempRepo};
        let _guard = lock_stores();
        let repo = TempRepo::init();
        let root = repo.path();
        let head = commit_file(root, "a.rs", "pub fn original() {}\n", "base");
        let mut store = KuzuGraphStore::open(root).expect("store");
        let revision = AtomicU64::new(0);
        let check =
            |store: &mut KuzuGraphStore| clean_startup(root, store, "main", &head, &revision);
        assert_eq!(check(&mut store), Some(None));
        assert!(super::super::readiness::inspect(root, &store, "main").working_tree_verified);
        for flag in ["assume-unchanged", "skip-worktree"] {
            git(root, &["update-index", &format!("--{flag}"), "a.rs"]);
            assert_eq!(check(&mut store), None);
            git(root, &["update-index", &format!("--no-{flag}"), "a.rs"]);
        }
        let epoch = store.mutation_epoch("main").expect("epoch");
        assert_eq!(check(&mut store), Some(None));
        assert_eq!(store.mutation_epoch("main").expect("epoch"), epoch);
        assert_eq!(revision.load(Ordering::Acquire), 1);

        std::fs::write(root.join("a.rs"), "pub fn dirty() {}\n").expect("edit");
        assert_eq!(check(&mut store), None);
        git(root, &["restore", "a.rs"]);
        store.set_working_tree_dirty("main", true).expect("dirty");
        assert_eq!(check(&mut store), None);
        store.set_working_tree_dirty("main", false).expect("clean");
        git(root, &["checkout", "-b", "other"]);
        assert_eq!(check(&mut store), None);
        git(root, &["checkout", "main"]);
        assert_eq!(check(&mut store), Some(None));
        let rules = root.join(".gitcortex/ignore");
        std::fs::create_dir_all(rules.parent().expect("parent")).expect("dir");
        std::fs::write(&rules, "a.rs\n").expect("rules");
        assert_eq!(check(&mut store), None);
        std::fs::remove_file(rules).expect("remove rules");
        std::fs::remove_file(gitcortex_store::branch::indexed_ignore_path(
            store.repo_id(),
            "main",
        ))
        .expect("remove marker");
        assert_eq!(check(&mut store), None);
        let next = commit_file(root, "b.rs", "pub fn next() {}\n", "next");
        assert_eq!(
            clean_startup(root, &mut store, "main", &next, &revision),
            None
        );
        assert_eq!(store.mutation_epoch("main").expect("epoch"), epoch);
    }

    #[test]
    fn clean_startup_reuses_a_graph_built_under_untracked_rules() {
        use crate::mcp::ignore_rules::{persist_indexed_rules, rules_hash};
        use crate::mcp::test_support::{commit_file, lock_stores, TempRepo};
        let _guard = lock_stores();
        let repo = TempRepo::init();
        let root = repo.path();
        commit_file(root, "hidden.rs", "pub fn hidden() {}\n", "hidden");
        let head = commit_file(root, "a.rs", "pub fn a() {}\n", "a");
        let rules = root.join(".gitcortex/ignore");
        std::fs::create_dir_all(root.join(".gitcortex")).expect("dir");
        std::fs::write(&rules, "hidden.rs\n").expect("rules");
        let mut store = KuzuGraphStore::open(root).expect("store");
        let revision = AtomicU64::new(0);
        let check =
            |store: &mut KuzuGraphStore| clean_startup(root, store, "main", &head, &revision);
        assert_eq!(check(&mut store), None, "nothing is indexed");
        assert_eq!(store.last_indexed_sha("main").expect("sha"), None);

        let (diff, _) = IncrementalIndexer::new(root)
            .expect("indexer")
            .run(None)
            .expect("index");
        store.apply_diff("main", &diff).expect("apply");
        store.set_last_indexed_sha("main", &head).expect("sha");
        let version = |store: &mut KuzuGraphStore, version| {
            store
                .set_index_derivation_version("main", version)
                .expect("derivation")
        };
        version(&mut store, gitcortex_indexer::INDEX_DERIVATION_VERSION);
        let recorded = rules_hash(root).expect("hash");
        persist_indexed_rules(root, "main", recorded.as_deref()).expect("record");
        assert_eq!(check(&mut store), Some(recorded));
        version(&mut store, 0);
        assert!(check(&mut store).is_some(), "a rebuild follows");
        version(&mut store, gitcortex_indexer::INDEX_DERIVATION_VERSION);

        std::fs::write(&rules, "none.rs\n").expect("edit");
        assert_eq!(check(&mut store), None, "rules changed");
        std::fs::remove_file(&rules).expect("remove");
        assert_eq!(check(&mut store), None, "rules removed");
    }

    #[test]
    fn rules_restored_during_a_repair_do_not_certify_its_graph() {
        rules_restored_during_a_repair(false);
        rules_restored_during_a_repair(true);
    }

    fn rules_restored_during_a_repair(uncommitted: bool) {
        use crate::mcp::test_support::{commit_file, lock_stores, TempRepo};
        let _guard = lock_stores();
        let repo = TempRepo::init();
        let root = repo.path();
        std::fs::create_dir_all(root.join(".gitcortex")).expect("mkdir");
        commit_file(root, ".gitcortex/ignore", "ignored.rs\n", "rules");
        commit_file(root, "ignored.rs", "pub fn ignored() {}\n", "ignored");
        let head = commit_file(root, "kept.rs", "pub fn kept() {}\n", "kept");
        let mut store = KuzuGraphStore::open(root).expect("store");
        let revision = AtomicU64::new(0);
        assert!(clean_startup(root, &mut store, "main", &head, &revision).is_some());
        let marker = gitcortex_store::branch::mutation_marker_path(store.repo_id(), "main");
        std::fs::write(marker, "").expect("interrupt");

        let store = Arc::new(Mutex::new(store));
        let state = || {
            let store = store.lock().expect("store");
            let kept = store.lookup_symbol("main", "kept", false).expect("kept");
            let state = super::super::readiness::inspect(root, &*store, "main").state;
            (!kept.is_empty(), state)
        };
        let mut snapshots = HashMap::new();
        let rules = root.join(".gitcortex/ignore");
        let mut edits = Vec::new();
        if uncommitted {
            edits.push(root.join("extra.rs"));
            std::fs::write(&edits[0], "pub fn extra() {}\n").expect("extra");
        }
        std::fs::write(&rules, "kept.rs\n").expect("edit");
        sync_commit(root, &store, "main", &head, true, &mut snapshots).expect("repair");
        std::fs::write(&rules, "ignored.rs\n").expect("restore");
        apply_disk_batch(
            root,
            &store,
            "main",
            &head,
            &edits,
            &revision,
            &mut snapshots,
        )
        .expect("batch");
        assert!(!state().0);
        assert_ne!(state().1, "ready");

        reconcile_disk(root, &store, "main", &head, &revision, &mut snapshots).expect("reconcile");
        assert_eq!(state(), (true, "ready"));
    }

    #[test]
    fn a_reconcile_does_not_fail_on_unreadable_rules() {
        use crate::mcp::test_support::{commit_file, lock_stores, TempRepo};
        let _guard = lock_stores();
        let repo = TempRepo::init();
        let root = repo.path();
        let head = commit_file(root, "a.rs", "pub fn a() {}\n", "a");
        std::fs::create_dir_all(root.join(".gitcortex/ignore")).expect("directory");
        assert!(super::super::ignore_rules::rules_hash(root).is_err());
        let store = KuzuGraphStore::open(root).expect("store");
        let marker = gitcortex_store::branch::mutation_marker_path(store.repo_id(), "main");
        let store = Arc::new(Mutex::new(store));
        let revision = AtomicU64::new(0);
        for interrupted in [false, true] {
            if interrupted {
                std::fs::write(&marker, "").expect("interrupt");
            }
            let mut snapshots = HashMap::new();
            reconcile_disk(root, &store, "main", &head, &revision, &mut snapshots)
                .expect("reconcile");
            let store = store.lock().expect("store");
            assert!(!store
                .lookup_symbol("main", "a", false)
                .expect("a")
                .is_empty());
            let state = super::super::readiness::inspect(root, &*store, "main").state;
            assert_eq!(state, "unverified");
        }
    }

    #[test]
    fn a_damaged_list_of_missing_files_is_repaired() {
        use crate::mcp::test_support::{commit_file, lock_stores, TempRepo};
        let _guard = lock_stores();
        let repo = TempRepo::init();
        let root = repo.path();
        let first = commit_file(root, "a.rs", "pub fn a() {}\n", "a");
        let mut store = KuzuGraphStore::open(root).expect("store");
        let revision = AtomicU64::new(0);
        assert!(clean_startup(root, &mut store, "main", &first, &revision).is_some());
        let list = gitcortex_store::branch::unindexed_files_path(store.repo_id(), "main");
        let damage = || std::fs::write(&list, "a.rs").expect("damage");
        damage();
        assert!(store.unindexed_files("main").is_err());
        assert_eq!(
            clean_startup(root, &mut store, "main", &first, &revision),
            None
        );

        let store = Arc::new(Mutex::new(store));
        let mut snapshots = HashMap::new();
        let ready = |head: &str| {
            let store = store.lock().expect("store");
            assert!(store.unindexed_files("main").expect("list").is_empty());
            let state = super::super::readiness::inspect(root, &*store, "main");
            assert_eq!(state.state, "ready", "{head}: {:?}", state.reason);
        };
        reconcile_disk(root, &store, "main", &first, &revision, &mut snapshots).expect("reconcile");
        ready(&first);
        let next = commit_file(root, "b.rs", "pub fn b() {}\n", "b");
        damage();
        sync_commit(root, &store, "main", &next, true, &mut snapshots).expect("sync");
        reconcile_disk(root, &store, "main", &next, &revision, &mut snapshots).expect("reconcile");
        ready(&next);
        damage();
        let mut store = store.lock().expect("store");
        super::super::tree_jobs::apply_tree_index(root, &mut *store, "main", &next).expect("tree");
        assert!(store.unindexed_files("main").expect("list").is_empty());
    }

    #[test]
    fn clean_startup_rejects_ident_expanded_checkout() {
        use crate::mcp::test_support::{commit_file, git, lock_stores, TempRepo};
        use crate::mcp::tree_jobs::apply_tree_index;
        let _guard = lock_stores();
        let repo = TempRepo::init();
        let root = repo.path();
        commit_file(root, ".gitattributes", "*.md ident\n", "attrs");
        let head = commit_file(root, "doc.md", "# Title $Id$\n\nText\n", "doc");
        // Re-checkout so the working tree holds the expanded form.
        std::fs::remove_file(root.join("doc.md")).expect("remove");
        git(root, &["checkout", "--", "doc.md"]);
        let raw = std::fs::read_to_string(root.join("doc.md")).expect("read");
        assert!(
            raw.contains("$Id: "),
            "checkout did not expand ident: {raw}"
        );
        assert!(super::super::readiness::changed_sources(root)
            .expect("status")
            .is_empty());

        let mut store = KuzuGraphStore::open(root).expect("store");
        let revision = AtomicU64::new(0);
        apply_tree_index(root, &mut store, "main", &head).expect("index");
        let epoch = store.mutation_epoch("main").expect("epoch");
        assert_eq!(
            clean_startup(root, &mut store, "main", &head, &revision),
            None,
            "graph of committed blob certified against expanded checkout"
        );
        assert_eq!(store.mutation_epoch("main").expect("epoch"), epoch);

        // Control: without the transform the same graph is reused.
        commit_file(root, ".gitattributes", "", "drop ident");
        std::fs::remove_file(root.join("doc.md")).expect("remove");
        git(root, &["checkout", "--", "doc.md"]);
        let next = git(root, &["rev-parse", "HEAD"]);
        apply_tree_index(root, &mut store, "main", &next).expect("index");
        assert!(clean_startup(root, &mut store, "main", &next, &revision).is_some());
    }

    #[cfg(unix)]
    #[test]
    fn raw_checkout_rejects_symlinked_parent_with_identical_source() {
        use crate::mcp::test_support::{commit_file, TempRepo};
        let repo = TempRepo::init();
        let root = repo.path();
        let source = "pub fn hidden() {}\n";
        let head = commit_file(root, "nested/lib.rs", source, "nested");
        let indexer = IncrementalIndexer::new(root).expect("indexer");
        let committed = committed_paths(root, &head, &indexer).expect("committed");
        assert!(committed.contains(Path::new("nested/lib.rs")));
        assert_eq!(
            raw_checkout_matches(root, &head, &indexer, &committed),
            Some(true)
        );

        let outside = tempfile::tempdir().expect("outside");
        std::fs::write(outside.path().join("lib.rs"), source).expect("write");
        std::fs::remove_dir_all(root.join("nested")).expect("remove");
        std::os::unix::fs::symlink(outside.path(), root.join("nested")).expect("symlink");
        assert_eq!(
            raw_checkout_matches(root, &head, &indexer, &committed),
            Some(false),
            "identical source behind a symlinked parent was read and certified"
        );
    }

    #[test]
    fn clean_marker_cannot_certify_a_persisted_ignored_file() {
        use crate::mcp::test_support::{commit_file, lock_stores, TempRepo};
        let _guard = lock_stores();
        let repo = TempRepo::init();
        let root = repo.path();
        commit_file(root, ".gitignore", "ignored.rs\n", "ignore");
        let head = commit_file(root, "a.rs", "pub fn original() {}\n", "base");
        let mut store = KuzuGraphStore::open(root).expect("store");
        let revision = AtomicU64::new(0);
        assert_eq!(
            clean_startup(root, &mut store, "main", &head, &revision),
            Some(None)
        );
        let ignored = root.join("ignored.rs");
        std::fs::write(&ignored, "pub fn stray() {}\n").expect("ignored source");
        let diff = IncrementalIndexer::new(root)
            .expect("indexer")
            .index_files_from_disk(&[ignored])
            .expect("parse ignored source");
        store.apply_diff("main", &diff).expect("seed stale graph");
        assert!(!store.working_tree_dirty("main").expect("dirty marker"));
        assert!(super::super::readiness::changed_sources(root)
            .expect("status")
            .is_empty());
        assert_eq!(
            clean_startup(root, &mut store, "main", &head, &revision),
            None
        );
    }

    #[test]
    fn cold_startup_keeps_authored_sources_and_excludes_tracked_reserved_ones() {
        use crate::mcp::test_support::{commit_file, git, lock_stores, TempRepo};
        const GUIDE: &str = ".gitcortex/AGENT_GUIDE.md";
        let _guard = lock_stores();
        // Unstaging the guide must not change the outcome: HEAD still tracks it.
        for unstaged in [false, true] {
            let repo = TempRepo::init();
            let root = repo.path();
            commit_file(root, "a.rs", "pub fn original() {}\n", "base");
            commit_file(root, "binary.rs", "\0", "source without symbols");
            commit_file(root, ".gitcortex/tool.rs", "pub fn tool() {}\n", "tool");
            let head = commit_file(root, GUIDE, "# Guide\n\nText\n", "guide");
            if unstaged {
                git(root, &["rm", "--cached", GUIDE]);
            }
            let mut store = KuzuGraphStore::open(root).expect("store");
            let revision = AtomicU64::new(0);

            std::fs::write(root.join("a.rs"), "pub fn dirty() {}\n").expect("edit");
            assert_eq!(
                clean_startup(root, &mut store, "main", &head, &revision),
                None
            );
            assert_eq!(store.last_indexed_sha("main").expect("sha"), None);
            assert!(!store.has_branch_tables("main").expect("tables"));
            git(root, &["restore", "a.rs"]);

            assert_eq!(
                clean_startup(root, &mut store, "main", &head, &revision),
                Some(None)
            );
            assert_eq!(
                store.indexed_source_paths("main").expect("paths"),
                [PathBuf::from("a.rs")]
            );
            let found = |name: &str| {
                !store
                    .lookup_symbol("main", name, false)
                    .expect("lookup")
                    .is_empty()
            };
            assert!(found("original"));
            assert!(!found("tool"));
            assert!(super::super::readiness::inspect(root, &store, "main").working_tree_verified);
            assert_eq!(revision.load(Ordering::Acquire), 1);

            let epoch = store.mutation_epoch("main").expect("epoch");
            assert_eq!(
                clean_startup(root, &mut store, "main", &head, &revision),
                Some(None)
            );
            assert_eq!(store.mutation_epoch("main").expect("epoch"), epoch);
            assert_eq!(revision.load(Ordering::Acquire), 1);
        }
    }

    #[test]
    fn warm_graph_with_tracked_reserved_source_is_reused() {
        use crate::mcp::test_support::{commit_file, git, lock_stores, TempRepo};
        use crate::mcp::tree_jobs::apply_tree_index;
        const GUIDE: &str = ".gitcortex/AGENT_GUIDE.md";
        let _guard = lock_stores();
        let repo = TempRepo::init();
        let root = repo.path();
        commit_file(root, "a.rs", "pub fn original() {}\n", "base");
        commit_file(root, "binary.rs", "\0", "source without symbols");
        let head = commit_file(root, GUIDE, "# Guide\n\nText\n", "guide");
        let mut store = KuzuGraphStore::open(root).expect("store");
        let revision = AtomicU64::new(0);

        apply_tree_index(root, &mut store, "main", &head).expect("index");
        assert!(store
            .indexed_source_paths("main")
            .expect("paths")
            .contains(&PathBuf::from(GUIDE)));
        let epoch = store.mutation_epoch("main").expect("epoch");
        assert_eq!(
            clean_startup(root, &mut store, "main", &head, &revision),
            Some(None)
        );
        assert_eq!(store.mutation_epoch("main").expect("epoch"), epoch);
        assert_eq!(revision.load(Ordering::Acquire), 0);

        git(root, &["rm", GUIDE]);
        git(root, &["commit", "-m", "drop guide"]);
        let next = git(root, &["rev-parse", "HEAD"]);
        store.set_last_indexed_sha("main", &next).expect("sha");
        assert_eq!(
            clean_startup(root, &mut store, "main", &next, &revision),
            None,
            "nodes of a deleted reserved source were certified"
        );
    }

    #[test]
    fn index_claims_cannot_certify_missing_or_recreated_empty_tables() {
        use crate::mcp::test_support::{commit_file, lock_stores, TempRepo};
        let _guard = lock_stores();
        let repo = TempRepo::init();
        let root = repo.path();
        let head = commit_file(root, "a.rs", "pub fn original() {}\n", "base");
        let mut store = KuzuGraphStore::open(root).expect("store");
        let revision = AtomicU64::new(0);
        store.set_last_indexed_sha("main", &head).expect("sha");
        super::super::ignore_rules::persist_indexed_rules(root, "main", None).expect("rules");
        assert_eq!(
            clean_startup(root, &mut store, "main", &head, &revision),
            None
        );
        assert!(!store.has_branch_tables("main").expect("tables"));

        // Any concurrent read recreates the tables without their rows.
        assert!(store.list_all_nodes("main").expect("read").is_empty());
        assert!(store.has_branch_tables("main").expect("tables"));
        assert_eq!(
            clean_startup(root, &mut store, "main", &head, &revision),
            None
        );
    }

    #[test]
    fn tracked_source_excluded_by_committed_rules_is_not_certified() {
        use crate::mcp::test_support::{commit_file, lock_stores, TempRepo};
        use crate::mcp::tree_jobs::apply_tree_index;
        let _guard = lock_stores();
        let repo = TempRepo::init();
        let root = repo.path();
        commit_file(root, "a.rs", "pub fn original() {}\n", "base");
        commit_file(root, "b.rs", "pub fn excluded() {}\n", "excluded");
        let stale = IncrementalIndexer::new(root)
            .expect("indexer")
            .index_files_from_disk(&[root.join("b.rs")])
            .expect("parse");
        let head = commit_file(root, ".gitcortex/ignore", "b.rs\n", "rules");
        let mut store = KuzuGraphStore::open(root).expect("store");
        let revision = AtomicU64::new(0);
        apply_tree_index(root, &mut store, "main", &head).expect("index");
        assert!(clean_startup(root, &mut store, "main", &head, &revision).is_some());
        store.apply_diff("main", &stale).expect("seed stale graph");
        assert_eq!(
            clean_startup(root, &mut store, "main", &head, &revision),
            None
        );
    }

    #[test]
    fn deletion_and_rename_events_trigger_updates() {
        assert!(indexes_event(EventKind::Remove(RemoveKind::File)));
        assert!(indexes_event(EventKind::Modify(ModifyKind::Name(
            RenameMode::Both
        ))));
        assert!(!indexes_event(EventKind::Access(
            notify::event::AccessKind::Any
        )));
    }

    fn init_repo(root: &Path, branch: &str) -> git2::Repository {
        let repo = git2::Repository::init(root).expect("init");
        repo.set_head(&format!("refs/heads/{branch}"))
            .expect("unborn head");
        repo
    }

    fn commit(repo: &git2::Repository) -> git2::Oid {
        let sig = git2::Signature::now("Test", "t@t").expect("sig");
        let tree_id = repo.index().expect("index").write_tree().expect("tree");
        let tree = repo.find_tree(tree_id).expect("tree");
        let parent = repo.head().ok().and_then(|h| h.peel_to_commit().ok());
        let parents: Vec<_> = parent.iter().collect();
        repo.commit(Some("HEAD"), &sig, &sig, "c", &tree, &parents)
            .expect("commit")
    }

    #[test]
    fn idle_reconciliation_backs_off_and_resets_on_activity() {
        let mut period = MIN_IDLE_PROBE;
        for seconds in [4, 8, 8] {
            period = next_probe_period(period, false);
            assert_eq!(period, Duration::from_secs(seconds));
        }
        assert_eq!(next_probe_period(period, true), MIN_IDLE_PROBE);
    }

    #[test]
    fn only_healthy_idle_ticks_are_throttled() {
        let short = Duration::from_millis(500);
        assert!(skip_quiet_tick(true, short, short, MIN_IDLE_PROBE));
        assert!(!skip_quiet_tick(false, short, short, MIN_IDLE_PROBE));
        assert!(!skip_quiet_tick(
            true,
            MIN_IDLE_PROBE,
            short,
            MAX_IDLE_PROBE
        ));
        assert!(!skip_quiet_tick(
            true,
            short,
            MAX_IDLE_PROBE,
            MAX_IDLE_PROBE
        ));
    }

    /// Batch times in virtual ms for `events`, with periodic ticks at `phase`.
    fn batch_times(events: &[u64], phase: u64, until: u64) -> Vec<u64> {
        let start = Instant::now();
        let (mut first, mut last, mut wakeup) = (None, start, None::<Instant>);
        let mut batches = Vec::new();
        for ms in 0..=until {
            let now = start + Duration::from_millis(ms);
            if events.contains(&ms) {
                last = now;
                first.get_or_insert(now);
                wakeup = Some(quiet_deadline(last));
            }
            let woken = wakeup.is_some_and(|at| at <= now);
            let ticked = ms % DEBOUNCE_MS == phase;
            if (woken || ticked) && batch_due(first.is_some(), first, last, now) {
                batches.push(ms);
                first = None;
                wakeup = None;
            }
        }
        batches
    }

    #[test]
    fn single_save_is_due_at_the_quiet_deadline_for_any_tick_phase() {
        for phase in [0, 130, 499] {
            assert_eq!(batch_times(&[0], phase, 3_000), [500]);
        }
        assert_eq!(batch_times(&[0, 300, 700], 130, 3_000), [1_200]);
    }

    #[test]
    fn sustained_saves_coalesce_to_the_periodic_cap_then_flush_when_quiet() {
        let events: Vec<u64> = (0..=40).map(|n| n * 250).collect();
        assert_eq!(
            batch_times(&events, 130, 12_000),
            [2_130, 4_630, 7_130, 9_630, 10_500]
        );
    }

    #[test]
    fn periodic_source_probe_waits_for_an_open_batch() {
        let period = MIN_IDLE_PROBE;
        assert!(source_probe_due(false, false, period, period));
        assert!(!source_probe_due(false, true, period, period));
        assert!(source_probe_due(true, true, Duration::ZERO, period));
        assert!(!source_probe_due(false, false, Duration::ZERO, period));
    }

    #[tokio::test]
    async fn batch_wakeup_does_not_wait_for_the_periodic_tick() {
        let mut tick = interval(Duration::from_secs(3_600));
        tick.tick().await;
        let guard = Duration::from_secs(5);
        tokio::time::timeout(guard, tick_or_wakeup(&mut tick, Some(Instant::now())))
            .await
            .expect("batch deadline must wake the loop between ticks");
        let idle = Duration::from_millis(20);
        assert!(tokio::time::timeout(idle, tick_or_wakeup(&mut tick, None))
            .await
            .is_err());
    }

    #[test]
    fn checkout_state_reports_branch_and_head() {
        let tmp = tempfile::tempdir().expect("tmp");
        let repo = init_repo(tmp.path(), "feature/x");
        let oid = commit(&repo);
        assert_eq!(
            checkout_state(tmp.path()),
            Some(CheckoutState {
                branch: "feature/x".into(),
                head: Some(oid.to_string()),
            })
        );
        assert!(checkout_matches(tmp.path(), "feature/x", &oid.to_string()));
        assert!(!checkout_matches(tmp.path(), "main", &oid.to_string()));
        assert_eq!(current_branch(tmp.path()).as_deref(), Some("feature/x"));
    }

    #[test]
    fn checkout_state_unborn_branch_keeps_name_without_head() {
        let tmp = tempfile::tempdir().expect("tmp");
        init_repo(tmp.path(), "main");
        let state = checkout_state(tmp.path()).expect("state");
        assert_eq!(state.branch, "main");
        assert_eq!(state.head, None);
    }

    #[test]
    fn checkout_state_detached_uses_abbreviated_sha() {
        let tmp = tempfile::tempdir().expect("tmp");
        let repo = init_repo(tmp.path(), "main");
        let oid = commit(&repo);
        repo.set_head_detached(oid).expect("detach");
        let state = checkout_state(tmp.path()).expect("state");
        let full = oid.to_string();
        assert_eq!(state.head.as_deref(), Some(full.as_str()));
        assert!(state.branch.len() >= 7 && state.branch.len() < full.len());
        assert!(full.starts_with(&state.branch));
    }

    #[test]
    fn checkout_state_dangling_detached_head_is_invalid() {
        let tmp = tempfile::tempdir().expect("tmp");
        let repo = init_repo(tmp.path(), "main");
        commit(&repo);
        let missing = git2::Oid::from_str("0123456789abcdef0123456789abcdef01234567").expect("oid");
        std::fs::write(repo.path().join("HEAD"), format!("{missing}\n")).expect("head");
        assert_eq!(checkout_state(tmp.path()), None);
    }

    #[test]
    fn checkout_state_reads_linked_worktree_head() {
        let tmp = tempfile::tempdir().expect("tmp");
        let main_root = tmp.path().join("main");
        std::fs::create_dir(&main_root).expect("dir");
        let repo = init_repo(&main_root, "main");
        let base = commit(&repo);
        let wt_root = tmp.path().join("wt");
        repo.worktree("wt", &wt_root, None).expect("worktree");
        let wt_repo = git2::Repository::open(&wt_root).expect("open wt");
        let wt_head = commit(&wt_repo);
        assert_ne!(base, wt_head);
        assert_eq!(
            checkout_state(&wt_root),
            Some(CheckoutState {
                branch: "wt".into(),
                head: Some(wt_head.to_string()),
            })
        );
        assert_eq!(
            checkout_state(&main_root).and_then(|s| s.head),
            Some(base.to_string())
        );
    }

    fn git_ok(root: &Path, args: &[&str]) {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(root)
            .output()
            .expect("git");
        assert!(out.status.success(), "{args:?}: {:?}", out.stderr);
    }

    fn assert_parity(root: &Path) {
        let expected = super::super::helpers::detect_current_branch(root);
        assert_eq!(checkout_state(root).map(|s| s.branch), expected);
        let mut cache = BranchCache::default();
        let now = Instant::now();
        let (fresh, from_cache) = cache.resolve(root, now).expect("fresh");
        assert!(!from_cache);
        let (hit, from_cache) = cache.resolve(root, now).expect("cached");
        assert!(from_cache);
        assert_eq!(Some(fresh.branch.clone()), expected);
        assert_eq!(hit, fresh);
    }

    #[test]
    fn branch_key_parity_with_branch_tag_collision() {
        let tmp = tempfile::tempdir().expect("tmp");
        let repo = init_repo(tmp.path(), "foo");
        commit(&repo);
        git_ok(tmp.path(), &["tag", "foo"]);
        assert_parity(tmp.path());
    }

    #[test]
    fn branch_key_parity_detached_with_core_abbrev() {
        let tmp = tempfile::tempdir().expect("tmp");
        let repo = init_repo(tmp.path(), "main");
        let oid = commit(&repo);
        git_ok(tmp.path(), &["config", "core.abbrev", "16"]);
        repo.set_head_detached(oid).expect("detach");
        assert_parity(tmp.path());
        let state = checkout_state(tmp.path()).expect("state");
        assert_eq!(state.head, Some(oid.to_string()));
    }

    #[test]
    fn branch_key_parity_plain_and_unborn() {
        let tmp = tempfile::tempdir().expect("tmp");
        let repo = init_repo(tmp.path(), "feature/x");
        assert_eq!(
            checkout_state(tmp.path()).map(|s| s.branch),
            super::super::helpers::detect_current_branch(tmp.path())
        );
        commit(&repo);
        assert_parity(tmp.path());
    }

    #[test]
    fn branch_cache_misses_on_head_change_ttl_and_invalidate() {
        let tmp = tempfile::tempdir().expect("tmp");
        let repo = init_repo(tmp.path(), "main");
        commit(&repo);
        let mut cache = BranchCache::default();
        let start = Instant::now();
        cache.resolve(tmp.path(), start).expect("seed");
        let key = head_key(tmp.path()).expect("key");
        assert!(cache.get(&key, start).is_some());
        assert!(cache.get(&key, start + BRANCH_CACHE_TTL).is_some());
        assert!(cache.get(&key, start + BRANCH_CACHE_BACKSTOP).is_none());
        commit(&repo);
        let moved = head_key(tmp.path()).expect("key");
        assert!(cache.get(&moved, start).is_none());
        let switched = HeadKey {
            symbolic: Some(b"refs/heads/other".to_vec()),
            ..key.clone()
        };
        assert!(cache.get(&switched, start).is_none());
        cache.invalidate();
        assert!(cache.get(&key, start).is_none());
    }

    /// `from_cache == true` means no `git symbolic-ref` subprocess ran.
    fn resolve_at(cache: &mut BranchCache, root: &Path, at: Instant) -> (String, bool) {
        let (state, from_cache) = cache.resolve(root, at).expect("resolve");
        (state.branch, from_cache)
    }

    #[test]
    fn idle_branch_cache_spawns_no_git_while_refs_are_unchanged() {
        let tmp = tempfile::tempdir().expect("tmp");
        let repo = init_repo(tmp.path(), "main");
        commit(&repo);
        let mut cache = BranchCache::default();
        let start = Instant::now();
        assert_eq!(
            resolve_at(&mut cache, tmp.path(), start),
            ("main".into(), false)
        );
        for minutes in [1, 3, 9] {
            let at = start + Duration::from_secs(60 * minutes);
            assert_eq!(
                resolve_at(&mut cache, tmp.path(), at),
                ("main".into(), true)
            );
        }
    }

    #[test]
    fn idle_branch_cache_detects_loose_tag_collision_without_head_move() {
        let tmp = tempfile::tempdir().expect("tmp");
        let repo = init_repo(tmp.path(), "foo");
        commit(&repo);
        let mut cache = BranchCache::default();
        let now = Instant::now();
        assert_eq!(
            resolve_at(&mut cache, tmp.path(), now),
            ("foo".into(), false)
        );
        git_ok(tmp.path(), &["tag", "foo"]);
        assert_eq!(
            resolve_at(&mut cache, tmp.path(), now),
            ("heads/foo".into(), false)
        );
        assert_parity(tmp.path());
    }

    #[test]
    fn idle_branch_cache_detects_packed_tag_removal_without_head_move() {
        let tmp = tempfile::tempdir().expect("tmp");
        let repo = init_repo(tmp.path(), "foo");
        commit(&repo);
        git_ok(tmp.path(), &["tag", "foo"]);
        git_ok(tmp.path(), &["pack-refs", "--all"]);
        let mut cache = BranchCache::default();
        let now = Instant::now();
        assert_eq!(
            resolve_at(&mut cache, tmp.path(), now),
            ("heads/foo".into(), false)
        );
        assert_eq!(
            resolve_at(&mut cache, tmp.path(), now),
            ("heads/foo".into(), true)
        );
        git_ok(tmp.path(), &["tag", "-d", "foo"]);
        assert_eq!(
            resolve_at(&mut cache, tmp.path(), now),
            ("foo".into(), false)
        );
    }

    #[test]
    fn idle_branch_cache_detects_remote_collision_in_linked_worktree() {
        let tmp = tempfile::tempdir().expect("tmp");
        let main_root = tmp.path().join("main");
        std::fs::create_dir(&main_root).expect("dir");
        let repo = init_repo(&main_root, "main");
        commit(&repo);
        let wt_root = tmp.path().join("wt");
        repo.worktree("wt", &wt_root, None).expect("worktree");
        let mut cache = BranchCache::default();
        let now = Instant::now();
        assert_eq!(resolve_at(&mut cache, &wt_root, now), ("wt".into(), false));
        assert_eq!(resolve_at(&mut cache, &wt_root, now), ("wt".into(), true));
        git_ok(&main_root, &["update-ref", "refs/remotes/wt", "HEAD"]);
        let (branch, from_cache) = resolve_at(&mut cache, &wt_root, now);
        assert!(!from_cache);
        assert_eq!(
            Some(branch),
            super::super::helpers::detect_current_branch(&wt_root)
        );
    }

    #[test]
    fn head_probe_reuses_quiet_fingerprint_and_sees_every_head_move() {
        let tmp = tempfile::tempdir().expect("tmp");
        let main_root = tmp.path().join("main");
        std::fs::create_dir(&main_root).expect("dir");
        let repo = init_repo(&main_root, "main");
        commit(&repo);
        let wt_root = tmp.path().join("wt");
        repo.worktree("wt", &wt_root, None).expect("worktree");
        for (root, other) in [(&main_root, "other-main"), (&wt_root, "other-wt")] {
            let mut probe = HeadProbe::default();
            let seeded = probe.key(root).expect("seed");
            assert!(probe.last.is_some(), "quiet checkout is cached");
            assert_eq!(probe.key(root), Some(seeded.clone()));
            assert_eq!(head_key(root), Some(seeded.clone()));

            git_ok(
                root,
                &[
                    "-c",
                    "user.name=t",
                    "-c",
                    "user.email=t@t",
                    "commit",
                    "-q",
                    "--allow-empty",
                    "-m",
                    "x",
                ],
            );
            let moved = probe.key(root).expect("moved");
            assert_ne!(moved.head, seeded.head);
            assert_eq!(Some(moved.clone()), head_key(root));

            git_ok(root, &["switch", "-q", "-c", other]);
            let switched = probe.key(root).expect("switched");
            assert_ne!(switched.symbolic, moved.symbolic);
            assert_eq!(Some(switched.clone()), head_key(root));

            git_ok(root, &["switch", "-q", "--detach"]);
            let detached = probe.key(root).expect("detached");
            assert_eq!(detached.symbolic, None);
            assert_eq!(Some(detached), head_key(root));
        }
    }

    #[test]
    fn head_probe_sees_packed_ref_update_and_namespace_change() {
        let tmp = tempfile::tempdir().expect("tmp");
        let repo = init_repo(tmp.path(), "foo");
        commit(&repo);
        git_ok(tmp.path(), &["pack-refs", "--all"]);
        let mut probe = HeadProbe::default();
        let seeded = probe.key(tmp.path()).expect("seed");
        git_ok(tmp.path(), &["tag", "foo"]);
        let tagged = probe.key(tmp.path()).expect("tagged");
        assert_eq!(tagged.head, seeded.head);
        assert_ne!(tagged.namespace, seeded.namespace);
        git_ok(tmp.path(), &["pack-refs", "--all"]);
        let next = commit(&repo);
        git_ok(tmp.path(), &["pack-refs", "--all"]);
        assert_eq!(probe.key(tmp.path()).and_then(|k| k.head), Some(next));
        assert_eq!(probe.key(tmp.path()), head_key(tmp.path()));
    }

    #[test]
    fn detached_branch_key_keeps_short_ttl() {
        let tmp = tempfile::tempdir().expect("tmp");
        let repo = init_repo(tmp.path(), "main");
        let oid = commit(&repo);
        repo.set_head_detached(oid).expect("detach");
        let mut cache = BranchCache::default();
        let start = Instant::now();
        assert!(!resolve_at(&mut cache, tmp.path(), start).1);
        assert!(resolve_at(&mut cache, tmp.path(), start).1);
        assert!(!resolve_at(&mut cache, tmp.path(), start + BRANCH_CACHE_TTL).1);
    }

    #[test]
    fn branch_cache_fails_closed_on_dangling_head() {
        let tmp = tempfile::tempdir().expect("tmp");
        let repo = init_repo(tmp.path(), "main");
        commit(&repo);
        let mut cache = BranchCache::default();
        cache.resolve(tmp.path(), Instant::now()).expect("seed");
        std::fs::write(
            repo.path().join("HEAD"),
            "0123456789abcdef0123456789abcdef01234567\n",
        )
        .expect("head");
        assert!(cache.resolve(tmp.path(), Instant::now()).is_none());
        assert!(cache.entry.is_none());
    }

    #[test]
    fn branch_cache_invalidation_skips_ordinary_pending_events_and_preserves_safety_triggers() {
        assert!(!invalidate_branch_cache(false, false, false, false));
        assert!(invalidate_branch_cache(true, false, false, false));
        assert!(invalidate_branch_cache(false, true, false, false));
        assert!(invalidate_branch_cache(false, false, true, false));
        assert!(invalidate_branch_cache(false, false, false, true));
    }

    #[test]
    fn branch_cache_revalidate_reseeds_on_match_and_fails_closed_on_mismatch() {
        let tmp = tempfile::tempdir().expect("tmp");
        let repo = init_repo(tmp.path(), "main");
        let first = commit(&repo);
        let expected = CheckoutState {
            branch: "main".into(),
            head: Some(first.to_string()),
        };
        let mut cache = BranchCache::default();
        let now = Instant::now();
        let (state, from_cache) = cache.resolve(tmp.path(), now).expect("seed");
        assert_eq!(state, expected);
        assert!(!from_cache);

        assert!(cache.revalidate(tmp.path(), &expected, now));
        let (state, from_cache) = cache.resolve(tmp.path(), now).expect("reseeded");
        assert_eq!(state, expected);
        assert!(from_cache);

        let second = commit(&repo);
        assert!(!cache.revalidate(tmp.path(), &expected, now));
        assert!(cache.entry.is_none());
        let (state, from_cache) = cache.resolve(tmp.path(), now).expect("fresh");
        assert!(!from_cache);
        assert_eq!(state.branch, "main");
        assert_eq!(state.head, Some(second.to_string()));
    }

    #[test]
    fn checkout_proof_fails_on_external_commit_and_branch_switch() {
        let tmp = tempfile::tempdir().expect("tmp");
        let root = tmp.path();
        let repo = init_repo(root, "main");
        let first = commit(&repo).to_string();
        let mut cache = BranchCache::default();
        let now = Instant::now();
        cache.resolve(root, now).expect("seed");
        let proof = cache.proof("main", &first, now).expect("proof");
        assert!(proof.stamped.is_some());
        assert!(proof.holds(root));
        assert!(cache.proof("other", &first, now).is_none());
        assert!(cache.proof("main", &"0".repeat(40), now).is_none());

        let second = commit(&repo).to_string();
        assert!(!proof.holds(root));
        assert!(!checkout_unchanged(root, "main", &first, Some(&proof)));
        // A stale proof falls back to the CLI rather than failing a valid scope.
        assert!(checkout_unchanged(root, "main", &second, Some(&proof)));

        cache.resolve(root, now).expect("reseed");
        let proof = cache.proof("main", &second, now).expect("proof");
        git_ok(root, &["switch", "-q", "-c", "other"]);
        assert!(!proof.holds(root));
        assert!(!checkout_unchanged(root, "main", &second, Some(&proof)));
    }

    #[test]
    fn head_probe_sees_commit_through_chained_symbolic_ref() {
        let tmp = tempfile::tempdir().expect("tmp");
        let root = tmp.path();
        let repo = init_repo(root, "main");
        commit(&repo);
        git_ok(
            root,
            &["symbolic-ref", "refs/heads/alias", "refs/heads/main"],
        );
        git_ok(root, &["symbolic-ref", "HEAD", "refs/heads/alias"]);
        let mut probe = HeadProbe::default();
        let seeded = probe.key(root).expect("seed");
        assert!(probe.last.is_some(), "quiet checkout is cached");

        commit(&repo);
        let moved = probe.key(root).expect("moved");
        assert_ne!(moved.head, seeded.head, "a commit on the final ref is seen");
        assert_eq!(head_key(root), Some(moved));
    }

    #[test]
    fn proven_batches_still_reject_a_commit_made_before_indexing() {
        use crate::mcp::test_support::{commit_file, lock_stores, TempRepo};
        let _guard = lock_stores();
        let repo = TempRepo::init();
        let root = repo.path();
        let head = commit_file(root, "a.rs", "pub fn original() {}\n", "base");
        let store = Arc::new(Mutex::new(KuzuGraphStore::open(root).expect("store")));
        super::super::ignore_rules::persist_indexed_rules(root, "main", None).expect("rules");
        let revision = AtomicU64::new(0);
        let mut snapshots = HashMap::new();
        let mut cache = BranchCache::default();
        let now = Instant::now();
        cache.resolve(root, now).expect("seed");
        let proof = cache.proof("main", &head, now).expect("proof");

        apply_disk_batch_inner(
            root,
            &store,
            "main",
            &head,
            &[root.join("a.rs")],
            &revision,
            &mut snapshots,
            BatchMode::ProbedClean,
            Some(&proof),
        )
        .expect("clean proven batch");
        assert!(!store
            .lock()
            .expect("store")
            .working_tree_dirty("main")
            .expect("dirty"));

        commit_file(root, "b.rs", "pub fn external() {}\n", "external");
        let error = apply_disk_batch_inner(
            root,
            &store,
            "main",
            &head,
            &[root.join("b.rs")],
            &revision,
            &mut snapshots,
            BatchMode::Incremental,
            Some(&proof),
        )
        .expect_err("external commit must be detected");
        assert!(error.to_string().contains("checkout changed"));
    }

    #[test]
    fn checkout_state_outside_repo_is_none() {
        let tmp = tempfile::tempdir().expect("tmp");
        let ceiling = tmp.path().to_owned();
        // Guard against discovery escaping into an enclosing checkout.
        if git2::Repository::discover(&ceiling).is_ok() {
            return;
        }
        assert_eq!(checkout_state(&ceiling), None);
    }

    #[test]
    fn startup_rescan_clear_keeps_a_rescan_raised_after_the_snapshot() {
        let rescan = AtomicBool::new(true);
        let epoch = AtomicU64::new(0);
        let pre = epoch.load(Ordering::Acquire);
        assert!(!clear_startup_rescan(&rescan, &epoch, pre));
        rescan.store(true, Ordering::Release);
        raise_rescan(&epoch, &rescan);
        assert!(clear_startup_rescan(&rescan, &epoch, pre));
        assert!(rescan.load(Ordering::Acquire));
    }

    #[test]
    fn raced_clean_startup_retries_once_and_falls_back_on_genuine_changes() {
        use crate::mcp::test_support::{commit_file, git, lock_stores, TempRepo};
        let _guard = lock_stores();
        let repo = TempRepo::init();
        let root = repo.path();
        let head = commit_file(root, "a.rs", "pub fn original() {}\n", "base");
        let store = Mutex::new(KuzuGraphStore::open(root).expect("store"));
        let revision = AtomicU64::new(0);
        let dropped = AtomicBool::new(false);
        // First verification certified clean, but unqueued notifications raced it.
        let pre = 0;
        let epoch = AtomicU64::new(27);
        let rescan = AtomicBool::new(true);
        let retry = |epoch: &AtomicU64, queued: &dyn Fn() -> bool| {
            retry_clean_startup(
                root, &store, "main", &head, &revision, epoch, &dropped, queued,
            )
        };
        assert_ne!(epoch.load(Ordering::SeqCst), pre);
        let (rules, captured) = retry(&epoch, &|| false).expect("confirmed recovery");
        assert_eq!((rules, captured), (None, 27));
        assert!(!clear_startup_rescan(&rescan, &epoch, captured));
        let graph_epoch = store
            .lock()
            .expect("lock")
            .mutation_epoch("main")
            .expect("epoch");

        // A notification during the fresh verification invalidates it again.
        let bump = || {
            epoch.fetch_add(1, Ordering::SeqCst);
            false
        };
        assert_eq!(retry(&epoch, &bump), None);
        // Queued paths and dropped notifications are never cleared.
        assert_eq!(retry(&epoch, &|| true), None);
        dropped.store(true, Ordering::SeqCst);
        assert_eq!(retry(&epoch, &|| false), None);
        dropped.store(false, Ordering::SeqCst);

        // Genuine dirty state, a dirty overlay flag, changed rules, and a
        // branch switch all fall back to the normal rescan.
        std::fs::write(root.join("a.rs"), "pub fn dirty() {}\n").expect("edit");
        assert_eq!(retry(&epoch, &|| false), None);
        git(root, &["restore", "a.rs"]);
        store
            .lock()
            .expect("lock")
            .set_working_tree_dirty("main", true)
            .expect("dirty");
        assert_eq!(retry(&epoch, &|| false), None);
        store
            .lock()
            .expect("lock")
            .set_working_tree_dirty("main", false)
            .expect("clean");
        let rules = root.join(".gitcortex/ignore");
        std::fs::create_dir_all(rules.parent().expect("parent")).expect("dir");
        std::fs::write(&rules, "a.rs\n").expect("rules");
        assert_eq!(retry(&epoch, &|| false), None);
        std::fs::remove_file(rules).expect("remove rules");
        git(root, &["checkout", "-b", "other"]);
        assert_eq!(retry(&epoch, &|| false), None);
        git(root, &["checkout", "main"]);

        // Warm committed graph is reused, never rebuilt, by the retry.
        let current = epoch.load(Ordering::SeqCst);
        assert_eq!(retry(&epoch, &|| false), Some((None, current)));
        let store = store.lock().expect("lock");
        assert_eq!(store.mutation_epoch("main").expect("epoch"), graph_epoch);
    }

    fn io_error(kind: std::io::ErrorKind) -> notify::Error {
        notify::Error::io(std::io::Error::from(kind))
    }

    #[test]
    fn only_pathless_not_found_io_is_classified_as_vanished_dir_on_macos() {
        let narrow = notify::Error::io(std::io::Error::from_raw_os_error(2));
        assert_eq!(is_vanished_dir_error(&narrow), cfg!(target_os = "macos"));
        assert_eq!(
            is_vanished_dir_error(&io_error(std::io::ErrorKind::NotFound)),
            cfg!(target_os = "macos")
        );
        let pathful = io_error(std::io::ErrorKind::NotFound).add_path(PathBuf::from("gone"));
        assert!(!is_vanished_dir_error(&pathful));
        assert!(!is_vanished_dir_error(&io_error(
            std::io::ErrorKind::PermissionDenied
        )));
        assert!(!is_vanished_dir_error(&notify::Error::generic("unknown")));
        assert!(!is_vanished_dir_error(&notify::Error::path_not_found()));
        assert!(!is_vanished_dir_error(&notify::Error::new(
            notify::ErrorKind::MaxFilesWatch
        )));
    }

    #[test]
    fn every_callback_error_publishes_rescan_but_only_unknown_ones_mark_loss() {
        let fire = |error: notify::Error| {
            let flags = [
                AtomicBool::new(false),
                AtomicBool::new(false),
                AtomicBool::new(false),
            ];
            let (dropped, epoch) = (AtomicBool::new(false), AtomicU64::new(0));
            on_callback_error(&error, &dropped, &epoch, &flags[0], &flags[1], &flags[2]);
            assert_eq!(epoch.load(Ordering::SeqCst), 1);
            assert!(flags.iter().all(|flag| flag.load(Ordering::SeqCst)));
            dropped.load(Ordering::SeqCst)
        };
        assert_eq!(
            fire(notify::Error::io(std::io::Error::from_raw_os_error(2))),
            !cfg!(target_os = "macos")
        );
        assert!(fire(
            io_error(std::io::ErrorKind::NotFound).add_path(PathBuf::from("gone"))
        ));
        assert!(fire(notify::Error::generic("unknown")));
        assert!(fire(io_error(std::io::ErrorKind::Other)));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn startup_retry_survives_vanished_dir_errors_but_not_genuine_source_removal() {
        use crate::mcp::test_support::{commit_file, git, lock_stores, TempRepo};
        let _guard = lock_stores();
        let repo = TempRepo::init();
        let root = repo.path();
        commit_file(root, "a.rs", "pub fn a() {}\n", "base");
        let head = commit_file(root, "nested/b.rs", "pub fn b() {}\n", "nested");
        let store = Mutex::new(KuzuGraphStore::open(root).expect("store"));
        let revision = AtomicU64::new(0);
        let flags = [
            AtomicBool::new(true),
            AtomicBool::new(false),
            AtomicBool::new(false),
        ];
        let (dropped, epoch) = (AtomicBool::new(false), AtomicU64::new(0));
        let retry = |queued: &dyn Fn() -> bool| {
            retry_clean_startup(
                root, &store, "main", &head, &revision, &epoch, &dropped, queued,
            )
        };
        // Cold certification, then the replayed stall: 21 pathless NotFound.
        assert!(retry(&|| false).is_some());
        let graph_epoch = store
            .lock()
            .expect("lock")
            .mutation_epoch("main")
            .expect("epoch");
        for _ in 0..21 {
            let error = notify::Error::io(std::io::Error::from_raw_os_error(2));
            on_callback_error(&error, &dropped, &epoch, &flags[0], &flags[1], &flags[2]);
        }
        assert_eq!(epoch.load(Ordering::SeqCst), 21);
        let (_, captured) = retry(&|| false).expect("bounded clean re-verification");
        assert_eq!(captured, 21);
        assert!(!clear_startup_rescan(&flags[0], &epoch, captured));
        assert_eq!(
            store
                .lock()
                .expect("lock")
                .mutation_epoch("main")
                .expect("epoch"),
            graph_epoch
        );

        // A raced callback during the retry still fails closed.
        let raced = || {
            let error = notify::Error::io(std::io::Error::from_raw_os_error(2));
            on_callback_error(&error, &dropped, &epoch, &flags[0], &flags[1], &flags[2]);
            false
        };
        assert_eq!(retry(&raced), None);
        assert_eq!(retry(&|| true), None);

        // Genuine tracked-source directory removal is dirt the retry rejects.
        std::fs::remove_dir_all(root.join("nested")).expect("remove dir");
        assert_eq!(retry(&|| false), None);
        git(root, &["restore", "nested"]);
        assert!(retry(&|| false).is_some());

        // Any non-narrow error marks loss permanently for startup.
        let pathful = io_error(std::io::ErrorKind::NotFound).add_path(root.join("nested"));
        on_callback_error(&pathful, &dropped, &epoch, &flags[0], &flags[1], &flags[2]);
        assert_eq!(retry(&|| false), None);
    }

    #[test]
    fn ignore_config_paths_trigger_rescan() {
        assert!(is_ignore_config_path(Path::new("/repo/.gitignore")));
        assert!(is_ignore_config_path(Path::new("/repo/sub/.gitignore")));
        assert!(is_ignore_config_path(Path::new("/repo/.git/info/exclude")));
        assert!(is_ignore_config_path(Path::new("/repo/.gitcortex/ignore")));
        assert!(!is_ignore_config_path(Path::new("/repo/target/.gitignore")));
        assert!(!is_ignore_config_path(Path::new("/repo/src/lib.rs")));
    }

    #[test]
    fn source_probe_flood_is_bounded_and_requests_reconciliation() {
        let mut pending = HashSet::new();
        let rescan = AtomicBool::new(false);
        for index in 0..MAX_PENDING + 100 {
            queue_pending(
                &mut pending,
                PathBuf::from(format!("file_{index}.rs")),
                &rescan,
            );
        }
        assert_eq!(pending.len(), MAX_PENDING);
        assert!(rescan.load(Ordering::Acquire));
        rescan.store(false, Ordering::Release);
        queue_pending(&mut pending, PathBuf::from("file_0.rs"), &rescan);
        assert!(
            !rescan.load(Ordering::Acquire),
            "duplicates need no recovery"
        );
    }

    #[test]
    fn parsed_dirty_bytes_cannot_be_certified_after_a_revert() {
        let tmp = tempfile::tempdir().expect("repo");
        let root = tmp.path();
        for args in [
            vec!["init", "-b", "main"],
            vec!["config", "user.name", "Test"],
            vec!["config", "user.email", "t@t"],
        ] {
            assert!(std::process::Command::new("git")
                .args(args)
                .current_dir(root)
                .output()
                .expect("git")
                .status
                .success());
        }
        let path = root.join("a.rs");
        std::fs::write(&path, "pub fn original() {}\n").expect("source");
        for args in [vec!["add", "a.rs"], vec!["commit", "-m", "start"]] {
            assert!(std::process::Command::new("git")
                .args(args)
                .current_dir(root)
                .output()
                .expect("git")
                .status
                .success());
        }
        let head = git(root, &["rev-parse", "HEAD"]).expect("head");
        std::fs::write(&path, "pub fn dirty() {}\n").expect("edit");
        let diff = IncrementalIndexer::new(root)
            .expect("indexer")
            .index_files_from_disk(std::slice::from_ref(&path))
            .expect("parse");
        std::fs::write(path, "pub fn original() {}\n").expect("revert");
        assert!(super::super::readiness::changed_sources(root)
            .expect("status")
            .is_empty());
        let snapshots = diff.source_hashes.into_iter().collect();
        assert!(!snapshots_match_commit(root, &head, &snapshots).expect("verify snapshot"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn continuous_edits_rename_delete_and_branch_switch_converge() {
        fn git(root: &Path, args: &[&str]) {
            let output = std::process::Command::new("git")
                .args(args)
                .current_dir(root)
                .output()
                .expect("git");
            assert!(output.status.success(), "{args:?}: {:?}", output.stderr);
        }
        async fn wait_for(
            store: &Arc<Mutex<KuzuGraphStore>>,
            branch: &str,
            present: &str,
            absent: &[&str],
        ) {
            let started = Instant::now();
            loop {
                {
                    let store = store.lock().expect("store");
                    if !store
                        .lookup_symbol(branch, present, false)
                        .expect("lookup")
                        .is_empty()
                        && absent.iter().all(|name| {
                            store
                                .lookup_symbol(branch, name, false)
                                .expect("lookup")
                                .is_empty()
                        })
                    {
                        println!(
                            "checkpoint {branch}/{present}: {} ms",
                            started.elapsed().as_millis()
                        );
                        return;
                    }
                }
                assert!(
                    started.elapsed() < Duration::from_secs(12),
                    "watcher did not converge for {branch}/{present}"
                );
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path().canonicalize().expect("root");
        git(&root, &["init", "-b", "main"]);
        std::fs::write(root.join("a.rs"), "pub fn original() {}\n").expect("source");
        git(&root, &["add", "a.rs"]);
        git(
            &root,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=t@t",
                "commit",
                "-m",
                "start",
            ],
        );
        let store = Arc::new(Mutex::new(KuzuGraphStore::open(&root).expect("store")));
        let branch = Arc::new(Mutex::new("main".to_owned()));
        let revision = Arc::new(AtomicU64::new(0));
        let unhealthy = Arc::new(AtomicBool::new(false));
        let watcher = spawn_file_watcher(
            root.clone(),
            store.clone(),
            branch.clone(),
            revision.clone(),
            unhealthy.clone(),
        );
        wait_for(&store, "main", "original", &[]).await;
        std::fs::write(root.join("a.rs"), "pub fn edited() {}\n").expect("edit");
        wait_for(&store, "main", "edited", &["original"]).await;
        std::fs::rename(root.join("a.rs"), root.join("b.rs")).expect("rename");
        std::fs::write(root.join("c.rs"), "pub fn companion() {}\n").expect("create");
        wait_for(&store, "main", "companion", &[]).await;
        {
            let store = store.lock().expect("store");
            assert!(store
                .list_definitions("main", Path::new("a.rs"))
                .expect("old file")
                .is_empty());
            assert!(!store
                .list_definitions("main", Path::new("b.rs"))
                .expect("new file")
                .is_empty());
        }
        std::fs::remove_file(root.join("b.rs")).expect("delete");
        wait_for(&store, "main", "companion", &["edited"]).await;
        git(&root, &["add", "-A"]);
        git(
            &root,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=t@t",
                "commit",
                "-m",
                "evolve",
            ],
        );
        git(&root, &["checkout", "-b", "feature"]);
        std::fs::write(root.join("c.rs"), "pub fn feature_only() {}\n").expect("feature");
        wait_for(&store, "feature", "feature_only", &["companion"]).await;
        git(&root, &["reset", "--hard", "HEAD"]);
        git(&root, &["checkout", "main"]);
        wait_for(
            &store,
            "main",
            "companion",
            &["feature_only", "original", "edited"],
        )
        .await;
        watcher.abort();
        let _ = watcher.await;
        // Restart reconciles an existing graph, including prior disk overlays.
        let watcher = spawn_file_watcher(root, store.clone(), branch, revision, unhealthy);
        wait_for(&store, "main", "companion", &["feature_only"]).await;
        watcher.abort();
        let _ = watcher.await;
    }

    #[test]
    fn sustained_edits_converge_during_and_after_the_stream() {
        use crate::mcp::test_support::{commit_file, run_async};
        const LIMIT: Duration = Duration::from_secs(20);
        fn indexed_edits(store: &Mutex<KuzuGraphStore>) -> HashSet<String> {
            let store = store.lock().expect("store");
            store
                .list_definitions("main", Path::new("a.rs"))
                .expect("definitions")
                .into_iter()
                .map(|node| node.name)
                .filter(|name| name.starts_with("edit_"))
                .collect()
        }
        run_async(|repo| async move {
            commit_file(repo.path(), "a.rs", "pub fn edit_0() {}\n", "start");
            let root = repo.path().to_path_buf();
            let store = Arc::new(Mutex::new(KuzuGraphStore::open(&root).expect("store")));
            let watcher = spawn_file_watcher(
                root.clone(),
                store.clone(),
                Arc::new(Mutex::new("main".to_owned())),
                Arc::new(AtomicU64::new(0)),
                Arc::new(AtomicBool::new(false)),
            );
            let started = Instant::now();
            while !indexed_edits(&store).contains("edit_0") {
                assert!(started.elapsed() < LIMIT, "startup did not converge");
                tokio::time::sleep(Duration::from_millis(50)).await;
            }

            let started = Instant::now();
            let mut seen = indexed_edits(&store);
            let mut edit = 0;
            while seen.len() < 3 {
                assert!(started.elapsed() < LIMIT, "sustained edits starved batches");
                edit += 1;
                let source = format!("pub fn edit_{edit}() {{}}\n");
                std::fs::write(root.join("a.rs"), source).expect("edit");
                tokio::time::sleep(Duration::from_millis(100)).await;
                seen.extend(indexed_edits(&store));
            }

            let last = HashSet::from([format!("edit_{edit}")]);
            let stopped = Instant::now();
            while indexed_edits(&store) != last {
                assert!(stopped.elapsed() < LIMIT, "final edit did not converge");
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            watcher.abort();
            let _ = watcher.await;
        });
    }

    #[test]
    fn dirty_probe_followed_by_revert_retries_before_mutating_store() {
        use crate::mcp::test_support::{commit_file, TempRepo, STORE_LOCK};
        let _guard = STORE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let repo = TempRepo::init();
        let root = repo.path();
        let source = "pub fn original() {}\n";
        let head = commit_file(root, "a.rs", source, "base");
        let store = Arc::new(Mutex::new(KuzuGraphStore::open(root).expect("store")));
        let mut snapshots = HashMap::new();
        let revision = AtomicU64::new(0);
        let path = root.join("a.rs");
        std::fs::write(&path, "pub fn edited() {}\n").expect("edit");
        assert!(!super::super::readiness::changed_sources(root)
            .expect("probe")
            .is_empty());
        std::fs::write(&path, source).expect("revert");
        let error = apply_disk_batch_inner(
            root,
            &store,
            "main",
            &head,
            &[path],
            &revision,
            &mut snapshots,
            BatchMode::ProbedDirty,
            None,
        )
        .expect_err("reverted batch needs a fresh scan");
        assert!(error.to_string().contains("working tree reverted"));
        assert!(snapshots.is_empty());
        assert_eq!(revision.load(Ordering::Acquire), 0);
        reconcile_disk(root, &store, "main", &head, &revision, &mut snapshots).expect("retry");
        assert!(!store
            .lock()
            .expect("store")
            .working_tree_dirty("main")
            .expect("clean"));
    }

    #[test]
    fn watcher_prunes_vanished_nested_folders_and_keeps_surviving_sibling() {
        use crate::mcp::test_support::{commit_file, TempRepo, STORE_LOCK};
        use gitcortex_core::schema::NodeKind;
        let _guard = STORE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let repo = TempRepo::init();
        commit_file(
            repo.path(),
            "parent/sibling/stay.rs",
            "pub fn stay() {}\n",
            "stay",
        );
        let head = commit_file(
            repo.path(),
            "parent/vanish/deep/inner/gone.rs",
            "pub fn gone() {}\n",
            "gone",
        );
        let store = Arc::new(Mutex::new(
            KuzuGraphStore::open(repo.path()).expect("store"),
        ));
        let mut snapshots = HashMap::new();
        let revision = AtomicU64::new(0);
        reconcile_disk(
            repo.path(),
            &store,
            "main",
            &head,
            &revision,
            &mut snapshots,
        )
        .expect("initial reconcile");
        let gone_path = repo.path().join("parent/vanish/deep/inner/gone.rs");
        std::fs::remove_dir_all(repo.path().join("parent/vanish")).expect("remove vanish dir");
        apply_disk_batch(
            repo.path(),
            &store,
            "main",
            &head,
            &[gone_path],
            &revision,
            &mut snapshots,
        )
        .expect("watcher batch after dir removal");
        let folders: Vec<PathBuf> = {
            let guard = store.lock().expect("store");
            let mut f: Vec<PathBuf> = guard
                .list_all_nodes("main")
                .expect("nodes")
                .into_iter()
                .filter(|n| n.kind == NodeKind::Folder)
                .map(|n| n.file)
                .collect();
            f.sort();
            f
        };
        assert_eq!(
            folders,
            vec![PathBuf::from("parent"), PathBuf::from("parent/sibling")],
            "vanished nested folders must be pruned while surviving sibling folder remains"
        );
    }
}
