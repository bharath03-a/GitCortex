use std::{
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};

use anyhow::{Context, Result};
use rmcp::ServiceExt;
use tokio::io::AsyncReadExt;

use crate::embeddings::{node_text, Embedder, SemanticIndex};
use crate::mcp::branch_gc::{self, GitKeepState};
use crate::mcp::maintenance;
use crate::mcp::tools::{GitCortexServer, SemanticState};
use gitcortex_core::store::GraphStore;
use gitcortex_store::branch;

const COMPACT_MODE: u8 = 0;
const FULL_MODE: u8 = 1;
const STARTUP_IDLE_TIMEOUT: Duration = Duration::from_secs(15);
const CLIENT_IDLE_TIMEOUT: Duration = Duration::from_millis(500);
/// How long an idle daemon outlives its clients to finish a branch index. Past
/// this the job is abandoned: its dirty marker keeps the key from reading ready.
const TREE_JOB_DRAIN_CAP: Duration = Duration::from_secs(600);
/// No branch drop starts after this much of a cleanup run; the rest stays due.
const GC_RUN_BUDGET: Duration = Duration::from_secs(10);
/// Past the budget, a quiet daemon still waits this long for the drop already
/// in flight so exit never interrupts it in the normal case.
const SHUTDOWN_GC_GRACE: Duration = Duration::from_secs(30);
const MAX_BRANCH_DROPS_PER_RUN: usize = 8;

struct SocketGuard {
    path: PathBuf,
}

impl Drop for SocketGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

const MAX_UNIX_SOCKET_PATH_BYTES: usize = 96;
const MAX_FALLBACK_SOCKET_DIR_BYTES: usize = 64;

/// Socket used by the machine-local repository daemon. Uses `<data_dir>/mcp.sock`
/// when it fits within Unix `sun_path` limits, and falls back to a short
/// deterministic path keyed by the store path otherwise.
pub fn daemon_socket_path(repo_root: &Path) -> PathBuf {
    let repo_id = branch::storage_repo_id(repo_root);
    socket_path_for_data_dir(&branch::data_dir(&repo_id))
}

fn socket_path_for_data_dir(data_dir: &Path) -> PathBuf {
    let default_path = data_dir.join("mcp.sock");
    if default_path.as_os_str().as_encoded_bytes().len() <= MAX_UNIX_SOCKET_PATH_BYTES {
        return default_path;
    }
    let digest = blake3::hash(default_path.as_os_str().as_encoded_bytes());
    let short_id = &digest.to_hex()[..16];
    let base = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|dir| dir.as_os_str().as_encoded_bytes().len() <= MAX_FALLBACK_SOCKET_DIR_BYTES)
        .or_else(|| {
            let tmp = std::env::temp_dir();
            (tmp.as_os_str().as_encoded_bytes().len() <= MAX_FALLBACK_SOCKET_DIR_BYTES)
                .then_some(tmp)
        })
        .unwrap_or_else(|| PathBuf::from("/tmp"));
    base.join(format!("gcx-{short_id}.sock"))
}

pub fn daemon_log_path(repo_root: &Path) -> PathBuf {
    let repo_id = branch::storage_repo_id(repo_root);
    branch::data_dir(&repo_id).join("daemon.log")
}

/// Ask the live graph owner for observed readiness instead of equating an
/// advisory lock with a healthy watcher. The probe has a bounded timeout.
pub async fn daemon_readiness(repo_root: &Path) -> Result<serde_json::Value> {
    let data = daemon_call(
        repo_root,
        "graph_stats",
        serde_json::json!({}),
        Duration::from_secs(3),
    )
    .await?;
    data.get("index")
        .cloned()
        .context("daemon did not return index readiness; restart it with the current binary")
}

/// Whether a daemon completes an MCP handshake in time. A socket that merely
/// accepts connections may belong to a process that is stuck or suspended.
pub async fn daemon_answers(repo_root: &Path, timeout: Duration) -> bool {
    use tokio::io::AsyncWriteExt;
    let handshake = async {
        let mut stream = tokio::net::UnixStream::connect(daemon_socket_path(repo_root)).await?;
        stream.write_all(&[COMPACT_MODE]).await?;
        ().serve(stream).await?.cancel().await?;
        Ok::<_, anyhow::Error>(())
    };
    matches!(tokio::time::timeout(timeout, handshake).await, Ok(Ok(())))
}

/// Run one compact `gcx` action on the live daemon without starting one.
pub async fn daemon_call(
    repo_root: &Path,
    action: &str,
    params: serde_json::Value,
    timeout: Duration,
) -> Result<serde_json::Value> {
    use tokio::io::AsyncWriteExt;
    tokio::time::timeout(timeout, async {
        let mut stream = tokio::net::UnixStream::connect(daemon_socket_path(repo_root)).await?;
        stream.write_all(&[COMPACT_MODE]).await?;
        let client = ().serve(stream).await?;
        let response = client
            .call_tool(
                rmcp::model::CallToolRequestParams::new("gcx").with_arguments(
                    serde_json::json!({"action": action, "params": params})
                        .as_object()
                        .cloned()
                        .unwrap_or_default(),
                ),
            )
            .await;
        client.cancel().await?;
        let response = response?;
        anyhow::ensure!(
            response.is_error != Some(true),
            "daemon {action} query failed"
        );
        response
            .structured_content
            .context("daemon returned no structured result")
    })
    .await
    .with_context(|| format!("daemon {action} query timed out"))?
}

/// Own the embedded graph once and multiplex any number of local MCP clients.
/// Client proxies send one mode byte before the newline-delimited MCP stream.
pub async fn serve_daemon(repo_root: PathBuf) -> Result<()> {
    // Open Kuzu before advertising the socket. A successful client connect then
    // means the graph owner is fully ready, not merely that startup has begun.
    let handler = GitCortexServer::new_daemon(&repo_root).context("failed to open graph store")?;

    let socket_path = daemon_socket_path(&repo_root);
    if let Some(parent) = socket_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if let Ok(meta) = std::fs::symlink_metadata(&socket_path) {
        #[cfg(unix)]
        {
            use std::os::unix::fs::FileTypeExt;
            anyhow::ensure!(
                meta.file_type().is_socket(),
                "refusing to overwrite non-socket path {}",
                socket_path.display()
            );
        }
        std::fs::remove_file(&socket_path)
            .with_context(|| format!("remove stale socket {}", socket_path.display()))?;
    }
    let listener = tokio::net::UnixListener::bind(&socket_path)
        .with_context(|| format!("bind repository daemon socket {}", socket_path.display()))?;
    let _socket_guard = SocketGuard {
        path: socket_path.clone(),
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&socket_path, std::fs::Permissions::from_mode(0o600))?;
    }

    // The base handler owns Kuzu and all branch/semantic state. Per-client
    // clones differ only in whether they expose compact or full tool schemas.
    let gate = cleanup_gate();
    let watcher = spawn_background_services(&repo_root, &handler, gate.clone());

    tracing::info!(
        "GitCortex repository daemon listening at {}",
        socket_path.display()
    );
    let served = accept_until_idle(listener, handler, TREE_JOB_DRAIN_CAP, gate);
    serve_while_indexing(served, watcher).await?;
    tracing::info!("GitCortex repository daemon stopped after its last client disconnected");
    Ok(())
}

/// A daemon that cannot index must release the store, or hooks keep deferring to it.
async fn serve_while_indexing(
    served: impl std::future::Future<Output = Result<()>>,
    watcher: tokio::task::JoinHandle<()>,
) -> Result<()> {
    tokio::select! {
        served = served => served,
        _ = watcher => anyhow::bail!("the daemon can no longer index this repository"),
    }
}

async fn accept_until_idle(
    listener: tokio::net::UnixListener,
    handler: GitCortexServer,
    drain_cap: Duration,
    gate: CleanupGate,
) -> Result<()> {
    let gc_handler = handler.clone();
    let gc_gate = gate.clone();
    accept_until_idle_with(
        listener,
        handler,
        drain_cap,
        GcLimits {
            budget: GC_RUN_BUDGET,
            grace: SHUTDOWN_GC_GRACE,
        },
        gate,
        move |deadline| {
            tokio::spawn(attempt_branch_maintenance(
                gc_handler.repo_root().to_owned(),
                gc_handler.store_context().store,
                deadline,
                gc_gate,
            ))
        },
    )
    .await
}

struct GcLimits {
    budget: Duration,
    grace: Duration,
}

impl GcLimits {
    fn give_up(&self) -> tokio::time::Instant {
        tokio::time::Instant::now() + self.budget + self.grace
    }
}

/// Held for the whole of any branch cleanup, periodic or shutdown. The daemon
/// closes it on exit, so no cleanup can start that exiting would cut off.
type CleanupGate = Arc<tokio::sync::Semaphore>;

fn cleanup_gate() -> CleanupGate {
    Arc::new(tokio::sync::Semaphore::new(1))
}

async fn accept_until_idle_with(
    listener: tokio::net::UnixListener,
    handler: GitCortexServer,
    drain_cap: Duration,
    limits: GcLimits,
    gate: CleanupGate,
    start_gc: impl FnOnce(std::time::Instant) -> tokio::task::JoinHandle<maintenance::Outcome>,
) -> Result<()> {
    let clients = Arc::new(AtomicUsize::new(0));
    let changed = Arc::new(tokio::sync::Notify::new());
    let mut ever_connected = false;
    let mut draining_since = None;
    let mut start_gc = Some(start_gc);
    let mut shutdown_gc = ShutdownGc::NotStarted;
    // One limit per idle period for every kind of cleanup still running.
    let mut gc_give_up = None;

    loop {
        let idle_timeout = if ever_connected {
            CLIENT_IDLE_TIMEOUT
        } else {
            STARTUP_IDLE_TIMEOUT
        };
        if clients.load(Ordering::Acquire) == 0 {
            tokio::select! {
                accepted = listener.accept() => {
                    let (stream, _) = accepted.context("accept MCP client")?;
                    ever_connected = true;
                    draining_since = None;
                    gc_give_up = None;
                    spawn_client(handler.clone(), stream, clients.clone(), changed.clone());
                }
                _ = changed.notified() => {}
                outcome = shutdown_gc.finish(*gc_give_up.get_or_insert_with(|| limits.give_up())),
                    if matches!(shutdown_gc, ShutdownGc::Running(_)) =>
                {
                    log_shutdown_maintenance(&outcome);
                    shutdown_gc = ShutdownGc::Finished;
                }
                _ = tokio::time::sleep(idle_timeout) => {
                    if clients.load(Ordering::Acquire) == 0 {
                        if !handler.has_active_index_job() {
                            // Cleanup runs while the socket still accepts, so a
                            // client arriving meanwhile is served by this
                            // daemon instead of racing a new one for the store.
                            match (&shutdown_gc, start_gc.take()) {
                                (ShutdownGc::NotStarted, Some(start)) => {
                                    gc_give_up = Some(limits.give_up());
                                    shutdown_gc = ShutdownGc::Running(start(
                                        std::time::Instant::now() + limits.budget,
                                    ));
                                }
                                (ShutdownGc::Running(_), _) => {}
                                _ => break,
                            }
                            continue;
                        }
                        let since = *draining_since.get_or_insert_with(std::time::Instant::now);
                        if since.elapsed() >= drain_cap {
                            tracing::warn!("abandoning a branch index after the idle drain limit");
                            break;
                        }
                    }
                }
            }
        } else {
            tokio::select! {
                accepted = listener.accept() => {
                    let (stream, _) = accepted.context("accept MCP client")?;
                    ever_connected = true;
                    spawn_client(handler.clone(), stream, clients.clone(), changed.clone());
                }
                _ = changed.notified() => {}
            }
        }
    }

    // A periodic cleanup may have started since the shutdown one finished, or
    // while a branch index was being drained.
    let give_up = gc_give_up.unwrap_or_else(|| limits.give_up());
    let idle = tokio::time::timeout_at(give_up, gate.acquire()).await;
    gate.close();
    if idle.is_err() {
        tracing::warn!("exiting with branch cleanup still running past the drain limit");
    }
    Ok(())
}

/// Due branch cleanup on a graceful exit, so short sessions that never reach
/// the periodic tick still get retention.
enum ShutdownGc {
    NotStarted,
    Running(tokio::task::JoinHandle<maintenance::Outcome>),
    Finished,
}

impl ShutdownGc {
    /// Resolves once a running cleanup ends; pending otherwise. The cleanup
    /// stops starting drops at its own deadline, so this normally waits at most
    /// one drop past it. `give_up` only guards a wedged task (e.g. hung Git);
    /// interrupting a drop then is still crash-consistent in the store.
    async fn finish(&mut self, give_up: tokio::time::Instant) -> maintenance::Outcome {
        let Self::Running(task) = self else {
            return std::future::pending().await;
        };
        match tokio::time::timeout_at(give_up, task).await {
            Ok(Ok(outcome)) => outcome,
            Ok(Err(_)) => maintenance::Outcome::Failed("branch cleanup task failed".to_owned()),
            Err(_) => maintenance::Outcome::Failed("branch cleanup timed out".to_owned()),
        }
    }
}

// Logs carry no repository paths.
fn log_shutdown_maintenance(outcome: &maintenance::Outcome) {
    match outcome {
        maintenance::Outcome::Completed { dropped } => {
            tracing::info!(dropped, "shutdown branch cleanup completed")
        }
        maintenance::Outcome::SkippedBusy => {
            tracing::info!("shutdown branch cleanup skipped: store busy")
        }
        maintenance::Outcome::Failed(error) => {
            tracing::warn!(%error, "shutdown branch cleanup failed")
        }
        maintenance::Outcome::SkippedNotDue => {
            tracing::debug!("shutdown branch cleanup not due")
        }
    }
}

fn spawn_client(
    handler: GitCortexServer,
    mut stream: tokio::net::UnixStream,
    clients: Arc<AtomicUsize>,
    changed: Arc<tokio::sync::Notify>,
) {
    clients.fetch_add(1, Ordering::AcqRel);
    tokio::spawn(async move {
        let result = async {
            let mode = match stream.read_u8().await {
                Ok(mode) => mode,
                // A starting daemon probes liveness by connecting and closing.
                Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => {
                    return Ok(());
                }
                Err(error) => return Err(error).context("read MCP client mode"),
            };
            let compact = match mode {
                COMPACT_MODE => true,
                FULL_MODE => false,
                other => anyhow::bail!("unsupported MCP client mode byte {other}"),
            };
            let service = handler
                .clone_with_mode(compact)
                .serve(stream)
                .await
                .context("start MCP client")?;
            service.waiting().await.context("MCP client stopped")?;
            Ok::<_, anyhow::Error>(())
        }
        .await;
        if let Err(error) = result {
            tracing::warn!("MCP client connection ended with an error: {error:#}");
        }
        clients.fetch_sub(1, Ordering::AcqRel);
        changed.notify_one();
    });
}

/// Run existing retention policy through the process that already owns Kuzu.
fn spawn_branch_maintenance(repo_root: &Path, handler: &GitCortexServer, gate: CleanupGate) {
    let repo_root = repo_root.to_owned();
    let store = Arc::downgrade(&handler.store_context().store);
    tokio::spawn(async move {
        let mut status = maintenance::Status::default();
        let mut delay = maintenance::INITIAL_DELAY;
        loop {
            tokio::time::sleep(delay).await;
            let Some(store) = store.upgrade() else {
                return;
            };
            let deadline = std::time::Instant::now() + GC_RUN_BUDGET;
            let outcome =
                attempt_branch_maintenance(repo_root.clone(), store, deadline, gate.clone()).await;
            let (next, next_delay) = status.record(outcome, maintenance::now_unix());
            log_maintenance(&next, next_delay);
            status = next;
            delay = next_delay;
        }
    });
}

/// The one cleanup path shared by periodic and shutdown maintenance.
async fn attempt_branch_maintenance(
    repo_root: PathBuf,
    store: Arc<std::sync::Mutex<gitcortex_store::kuzu::KuzuGraphStore>>,
    deadline: std::time::Instant,
    gate: CleanupGate,
) -> maintenance::Outcome {
    attempt_with_inventory(repo_root, store, deadline, gate, GitKeepState::load).await
}

/// `inventory` runs Git, which can stall, so it never runs under the store
/// lock that client queries need.
async fn attempt_with_inventory(
    repo_root: PathBuf,
    store: Arc<std::sync::Mutex<gitcortex_store::kuzu::KuzuGraphStore>>,
    deadline: std::time::Instant,
    gate: CleanupGate,
    inventory: impl FnOnce(&Path) -> Result<GitKeepState> + Send + 'static,
) -> maintenance::Outcome {
    run_cleanup(gate, move || {
        let repo_id = branch::storage_repo_id(&repo_root);
        if !gitcortex_store::meta::branch_gc_due_now(&repo_id) {
            return maintenance::Outcome::SkippedNotDue;
        }
        if std::time::Instant::now() >= deadline {
            return maintenance::Outcome::SkippedBusy;
        }
        let inventory = match inventory(&repo_root) {
            Ok(inventory) => inventory,
            Err(error) => {
                return maintenance::Outcome::Failed(maintenance::failure_category(&error))
            }
        };
        maintenance::attempt_with_store(
            &store,
            |store| gitcortex_store::meta::branch_gc_due_now(store.repo_id()),
            |store| maintain_branches(&repo_root, store, &inventory, deadline),
        )
    })
    .await
}

async fn run_cleanup(
    gate: CleanupGate,
    work: impl FnOnce() -> maintenance::Outcome + Send + 'static,
) -> maintenance::Outcome {
    let Ok(permit) = gate.acquire_owned().await else {
        // The daemon is exiting; cleanup stays due for the next one.
        return maintenance::Outcome::SkippedBusy;
    };
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        work()
    })
    .await
    .unwrap_or_else(|error| {
        let reason = if error.is_panic() {
            "panicked"
        } else {
            "cancelled"
        };
        maintenance::Outcome::Failed(format!("branch cleanup task {reason}"))
    })
}

// Logs carry no repository paths.
fn log_maintenance(status: &maintenance::Status, next: Duration) {
    let last_attempt = status.last_attempt_unix.unwrap_or(0);
    let failures = status.consecutive_failures;
    let retry_secs = next.as_secs();
    match &status.last_outcome {
        Some(maintenance::Outcome::Completed { dropped }) => tracing::info!(
            dropped,
            last_attempt,
            retry_secs,
            "automatic branch cleanup completed"
        ),
        Some(maintenance::Outcome::SkippedBusy) => tracing::info!(
            last_attempt,
            failures,
            retry_secs,
            "automatic branch cleanup skipped: store busy"
        ),
        Some(maintenance::Outcome::Failed(error)) => tracing::warn!(
            %error,
            last_attempt,
            failures,
            retry_secs,
            "automatic branch cleanup failed; backing off"
        ),
        Some(maintenance::Outcome::SkippedNotDue) | None => {
            tracing::debug!(last_attempt, retry_secs, "automatic branch cleanup not due")
        }
    }
}

fn maintain_branches(
    repo_root: &Path,
    store: &mut gitcortex_store::kuzu::KuzuGraphStore,
    inventory: &GitKeepState,
    deadline: std::time::Instant,
) -> Result<usize> {
    maintain_branches_bounded(
        repo_root,
        store,
        inventory,
        MAX_BRANCH_DROPS_PER_RUN,
        deadline,
    )
}

fn maintain_branches_bounded(
    repo_root: &Path,
    store: &mut gitcortex_store::kuzu::KuzuGraphStore,
    inventory: &GitKeepState,
    max_drops: usize,
    deadline: std::time::Instant,
) -> Result<usize> {
    let (report, more) =
        branch_gc::prune_stale_branches_bounded(repo_root, store, inventory, max_drops, deadline)?;
    // Stay due so the next run continues where this one stopped.
    if !more {
        gitcortex_store::meta::mark_branch_gc_now(store.repo_id())?;
    }
    Ok(report.dropped.len())
}

// Shipped queries are lexical; vector prewarming costs CPU with no consumer, so it is opt-in.
fn semantic_prewarm_enabled(enable: Option<&std::ffi::OsStr>, disabled: bool) -> bool {
    !disabled && enable.is_some_and(|value| value == "1")
}

/// Returns the watcher task, which ends only when it can never index again.
fn spawn_background_services(
    repo_root: &Path,
    handler: &GitCortexServer,
    gate: CleanupGate,
) -> tokio::task::JoinHandle<()> {
    spawn_branch_maintenance(repo_root, handler, gate);
    // The watcher and semantic indexer run once per repository daemon, not once
    // per editor connection.
    let watch = handler.store_context();
    let watch_branch = watch.branch.clone();
    let graph_revision = watch.graph_revision.clone();
    let watcher = watch.spawn(repo_root.to_owned());

    let (sem_arc, store_arc, default_branch) = handler.semantic_context();
    if !semantic_prewarm_enabled(
        std::env::var_os("GCX_ENABLE_SEMANTIC").as_deref(),
        std::env::var_os("GCX_DISABLE_SEMANTIC").is_some(),
    ) {
        if let Ok(mut state) = sem_arc.lock() {
            *state = SemanticState::Disabled;
        }
        tracing::info!(
            "semantic vector prewarming off (set GCX_ENABLE_SEMANTIC=1; GCX_DISABLE_SEMANTIC overrides)"
        );
        return watcher;
    }
    let repo_id = branch::storage_repo_id(repo_root);
    tokio::task::spawn(async move {
        let mut indexed_branch = String::new();
        let mut indexed_revision = u64::MAX;
        loop {
            let active_branch = watch_branch
                .lock()
                .map(|branch| branch.clone())
                .unwrap_or_else(|_| default_branch.clone());
            let revision = graph_revision.load(std::sync::atomic::Ordering::Acquire);
            if active_branch != indexed_branch || revision != indexed_revision {
                let branch_changed = active_branch != indexed_branch;
                if branch_changed {
                    if let Ok(mut state) = sem_arc.lock() {
                        *state = SemanticState::Pending;
                    }
                }
                let task_sem = sem_arc.clone();
                let task_store = store_arc.clone();
                let task_branch = active_branch.clone();
                let task_repo_id = repo_id.clone();
                let result = tokio::task::spawn_blocking(move || {
                    if branch_changed {
                        run_background_indexer(task_sem, task_store, &task_branch, &task_repo_id)
                    } else {
                        refresh_background_indexer(task_sem, task_store, &task_branch)
                    }
                })
                .await;
                match result {
                    Ok(Ok(())) => {
                        tracing::info!("semantic indexer finished for branch '{active_branch}'")
                    }
                    Ok(Err(error)) => tracing::warn!("semantic indexer failed: {error}"),
                    Err(error) => tracing::warn!("semantic indexer panicked: {error}"),
                }
                indexed_branch = active_branch;
                indexed_revision = revision;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    });
    watcher
}

fn run_background_indexer(
    sem_arc: std::sync::Arc<std::sync::Mutex<SemanticState>>,
    store_arc: std::sync::Arc<std::sync::Mutex<gitcortex_store::kuzu::KuzuGraphStore>>,
    branch: &str,
    repo_id: &str,
) -> anyhow::Result<()> {
    // 1. Initialise the embedding model (downloads on first run).
    let embedder = match Embedder::new(&branch::models_dir()) {
        Ok(e) => e,
        Err(e) => {
            tracing::warn!("semantic search disabled: {e}");
            if let Ok(mut s) = sem_arc.lock() {
                *s = SemanticState::Disabled;
            }
            return Ok(());
        }
    };

    // 2. Load or create per-branch vector index.
    let index_path =
        branch::data_dir(repo_id).join(format!("embeddings_{}.bin", branch::sanitize(branch)));
    let mut index = SemanticIndex::load_or_create(&index_path);

    // 3. Embed nodes that don't yet have a vector.
    let nodes = {
        let store = store_arc
            .lock()
            .map_err(|_| anyhow::anyhow!("store mutex poisoned"))?;
        store.list_all_nodes(branch).unwrap_or_default()
    };

    update_semantic_index(&embedder, &mut index, &nodes, branch);

    // 4. Flip to Ready.
    if let Ok(mut s) = sem_arc.lock() {
        *s = SemanticState::Ready {
            branch: branch.to_owned(),
            embedder: Box::new(embedder),
            index: Box::new(index),
        };
    }

    Ok(())
}

fn refresh_background_indexer(
    sem_arc: std::sync::Arc<std::sync::Mutex<SemanticState>>,
    store_arc: std::sync::Arc<std::sync::Mutex<gitcortex_store::kuzu::KuzuGraphStore>>,
    branch: &str,
) -> anyhow::Result<()> {
    let nodes = {
        let store = store_arc
            .lock()
            .map_err(|_| anyhow::anyhow!("store mutex poisoned"))?;
        store.list_all_nodes(branch).unwrap_or_default()
    };
    let mut state = sem_arc
        .lock()
        .map_err(|_| anyhow::anyhow!("semantic mutex poisoned"))?;
    if let SemanticState::Ready {
        branch: indexed_branch,
        embedder,
        index,
    } = &mut *state
    {
        if indexed_branch == branch {
            update_semantic_index(embedder, index, &nodes, branch);
        }
    }
    Ok(())
}

fn update_semantic_index(
    embedder: &Embedder,
    index: &mut SemanticIndex,
    nodes: &[gitcortex_core::graph::Node],
    branch: &str,
) {
    let live_ids: std::collections::HashSet<String> =
        nodes.iter().map(|node| node.id.as_str()).collect();
    let pruned = index.retain_ids(&live_ids);
    if pruned > 0 {
        tracing::info!("semantic index: pruned {pruned} stale vectors");
    }

    let missing: Vec<_> = nodes
        .iter()
        .filter(|node| index.needs_embedding(node))
        .collect();
    if !missing.is_empty() {
        tracing::info!(
            "semantic indexer: embedding {} new nodes on branch '{branch}'",
            missing.len()
        );
        const BATCH: usize = 32;
        for chunk in missing.chunks(BATCH) {
            let texts: Vec<String> = chunk.iter().map(|node| node_text(node)).collect();
            let ids: Vec<String> = chunk.iter().map(|node| node.id.as_str()).collect();
            let fingerprints: Vec<_> = chunk
                .iter()
                .map(|node| crate::embeddings::node_fingerprint(node))
                .collect();
            match embedder.embed_batch(texts) {
                Ok(vectors) => {
                    for ((id, fingerprint), vector) in
                        ids.into_iter().zip(fingerprints).zip(vectors)
                    {
                        index.insert(id, vector, fingerprint);
                    }
                }
                Err(error) => tracing::warn!("embedding batch failed: {error}"),
            }
        }
        index.save();
        tracing::info!("semantic index: {} vectors", index.len());
    } else if pruned > 0 {
        index.save();
    } else {
        tracing::info!("semantic index up-to-date: {} vectors", index.len());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::readiness::inspect_commit;
    use crate::mcp::test_support::{commit_file, git, run_async, TempRepo};
    use rmcp::model::CallToolRequestParams;
    use tokio::io::AsyncWriteExt;

    const DEADLINE: Duration = Duration::from_secs(15);

    #[test]
    fn semantic_prewarm_is_opt_in_and_disable_overrides() {
        let one = std::ffi::OsStr::new("1");
        assert!(!semantic_prewarm_enabled(None, false));
        assert!(!semantic_prewarm_enabled(
            Some(std::ffi::OsStr::new("0")),
            false
        ));
        assert!(semantic_prewarm_enabled(Some(one), false));
        assert!(!semantic_prewarm_enabled(Some(one), true));
        assert!(!semantic_prewarm_enabled(None, true));
    }

    #[test]
    fn daemon_maintenance_prunes_only_confirmed_stale_branches() {
        run_async(|repo| async move {
            let sha = commit_file(repo.path(), "fixture.rs", "fn target() {}\n", "base");
            for name in ["to-delete", "deadbeef", "detached_deadbeef_cafebabe"] {
                git(repo.path(), &["branch", name]);
            }
            let handler = GitCortexServer::new_daemon(repo.path()).expect("server");
            let context = handler.store_context();
            let mut store = context.store.lock().expect("store");
            for name in [
                "main",
                "to-delete",
                "deadbeef",
                "detached_deadbeef_cafebabe",
                sha.as_str(),
            ] {
                super::super::tree_jobs::apply_tree_index(repo.path(), &mut *store, name, &sha)
                    .expect("index branch");
            }
            git(repo.path(), &["branch", "-D", "to-delete"]);
            maintain_branches(
                repo.path(),
                &mut store,
                &inventory(repo.path()),
                std::time::Instant::now() + DEADLINE,
            )
            .expect("maintenance");
            assert!(store.last_indexed_sha("to-delete").unwrap().is_none());
            assert_eq!(
                store.last_indexed_sha("main").unwrap().as_deref(),
                Some(sha.as_str())
            );
            assert_eq!(
                store.last_indexed_sha(&sha).unwrap().as_deref(),
                Some(sha.as_str())
            );
            for name in ["deadbeef", "detached_deadbeef_cafebabe"] {
                assert_eq!(
                    store.last_indexed_sha(name).unwrap().as_deref(),
                    Some(sha.as_str())
                );
            }
            assert!(!gitcortex_store::meta::branch_gc_due_now(store.repo_id()));
        });
    }

    #[test]
    fn daemon_maintenance_skips_busy_owner_without_pruning() {
        run_async(|repo| async move {
            let sha = commit_file(repo.path(), "fixture.rs", "fn target() {}\n", "base");
            git(repo.path(), &["branch", "to-delete"]);
            let handler = GitCortexServer::new_daemon(repo.path()).expect("server");
            let context = handler.store_context();
            {
                let mut store = context.store.lock().expect("store");
                super::super::tree_jobs::apply_tree_index(
                    repo.path(),
                    &mut *store,
                    "to-delete",
                    &sha,
                )
                .expect("index branch");
            }
            git(repo.path(), &["branch", "-D", "to-delete"]);
            let held = context.store.lock().expect("owner holds store");
            let outcome = maintenance::attempt_with_store(
                &context.store,
                |_| panic!("due-ness is checked under the lock"),
                |store| {
                    maintain_branches(
                        repo.path(),
                        store,
                        &inventory(repo.path()),
                        std::time::Instant::now() + DEADLINE,
                    )
                },
            );
            assert_eq!(outcome, maintenance::Outcome::SkippedBusy);
            assert!(held.last_indexed_sha("to-delete").unwrap().is_some());
            let repo_id = held.repo_id().to_owned();
            drop(held);
            assert!(gitcortex_store::meta::branch_gc_due_now(&repo_id));
        });
    }

    fn inventory(root: &Path) -> GitKeepState {
        GitKeepState::load(root).expect("git inventory")
    }

    /// Run due cleanup on a repo whose `to-delete` is gone, calling `meanwhile`
    /// after the inventory is taken and before the store is locked.
    async fn cleanup_racing(
        repo: &Arc<TempRepo>,
        handler: &GitCortexServer,
        meanwhile: impl FnOnce(&Path) + Send + 'static,
    ) -> maintenance::Outcome {
        attempt_with_inventory(
            repo.path().to_owned(),
            handler.store_context().store,
            std::time::Instant::now() + DEADLINE,
            cleanup_gate(),
            |root| {
                let state = GitKeepState::load(root)?;
                meanwhile(root);
                Ok(state)
            },
        )
        .await
    }

    #[test]
    fn branch_recreated_after_the_inventory_is_kept() {
        run_async(|repo| async move {
            let (handler, sha) = seed_stale_branch(repo.path());
            let outcome = cleanup_racing(&repo, &handler, |root| {
                git(root, &["branch", "to-delete"]);
            })
            .await;
            assert_eq!(outcome, maintenance::Outcome::Completed { dropped: 0 });
            assert_eq!(indexed_sha(&handler, "to-delete"), Some(sha));
        });
    }

    #[test]
    fn branch_checked_out_after_the_inventory_is_kept() {
        run_async(|repo| async move {
            let (handler, sha) = seed_stale_branch(repo.path());
            let elsewhere = tempfile::tempdir().expect("tempdir");
            let path = elsewhere.path().join("wt");
            // An unborn branch exists only as a worktree's HEAD.
            let outcome = cleanup_racing(&repo, &handler, move |root| {
                let path = path.to_str().expect("utf-8 path");
                git(root, &["worktree", "add", "--detach", path]);
                let worktree = Path::new(path);
                git(worktree, &["symbolic-ref", "HEAD", "refs/heads/to-delete"]);
            })
            .await;
            assert_eq!(outcome, maintenance::Outcome::Completed { dropped: 0 });
            assert_eq!(indexed_sha(&handler, "to-delete"), Some(sha));
        });
    }

    #[test]
    fn commit_detached_after_the_inventory_is_kept() {
        run_async(|repo| async move {
            let (handler, sha) = seed_stale_branch(repo.path());
            let key = format!(
                "detached_{}_{}",
                branch::worktree_id(repo.path()),
                &sha[..8]
            );
            {
                let store = handler.store_context().store;
                let mut store = store.lock().expect("store");
                super::super::tree_jobs::apply_tree_index(repo.path(), &mut *store, &key, &sha)
                    .expect("index snapshot");
            }
            let outcome = cleanup_racing(&repo, &handler, |root| {
                git(root, &["switch", "--detach"]);
            })
            .await;
            assert_eq!(outcome, maintenance::Outcome::Completed { dropped: 1 });
            assert_eq!(indexed_sha(&handler, &key), Some(sha));
        });
    }

    #[test]
    fn unreadable_refs_after_the_inventory_drop_nothing() {
        run_async(|repo| async move {
            let (handler, sha) = seed_stale_branch(repo.path());
            let outcome = cleanup_racing(&repo, &handler, |root| {
                std::fs::remove_file(root.join(".git/HEAD")).expect("remove HEAD");
            })
            .await;
            assert!(
                matches!(outcome, maintenance::Outcome::Failed(_)),
                "{outcome:?}"
            );
            assert_eq!(indexed_sha(&handler, "to-delete"), Some(sha));
        });
    }

    #[test]
    fn stray_worktree_file_allows_cleanup_but_malformed_worktree_fails_closed() {
        run_async(|repo| async move {
            let (handler, sha) = seed_stale_branch(repo.path());
            let wt_dir = tempfile::tempdir().expect("tempdir");
            let wt_path = wt_dir.path().join("wt");
            let wt_str = wt_path.to_str().expect("utf-8 path");
            git(repo.path(), &["worktree", "add", "--detach", wt_str]);
            git(&wt_path, &["symbolic-ref", "HEAD", "refs/heads/wt-live"]);
            let admin_dir = PathBuf::from(git(&wt_path, &["rev-parse", "--absolute-git-dir"]));

            // Seed the unborn worktree branch too so cleanup must preserve it.
            let name = "wt-live";
            {
                let store = handler.store_context().store;
                let mut store = store.lock().expect("store");
                super::super::tree_jobs::apply_tree_index(repo.path(), &mut *store, name, &sha)
                    .expect("index wt branch");
            }

            // A stray file like .DS_Store in .git/worktrees must not block cleanup.
            let worktrees = repo.path().join(".git/worktrees");
            std::fs::write(worktrees.join(".DS_Store"), b"stray").expect("write .DS_Store");
            let outcome = attempt_branch_maintenance(
                repo.path().to_owned(),
                handler.store_context().store,
                std::time::Instant::now() + DEADLINE,
                cleanup_gate(),
            )
            .await;
            assert_eq!(outcome, maintenance::Outcome::Completed { dropped: 1 });
            assert_eq!(indexed_sha(&handler, "to-delete"), None);
            assert_eq!(indexed_sha(&handler, "main"), Some(sha.clone()));
            assert_eq!(indexed_sha(&handler, "wt-live"), Some(sha.clone()));

            // Seed another stale branch, then break the genuine worktree registration
            // while the stray file is still present: cleanup must fail closed.
            git(repo.path(), &["branch", "keep-on-error"]);
            {
                let store = handler.store_context().store;
                let mut store = store.lock().expect("store");
                super::super::tree_jobs::apply_tree_index(
                    repo.path(),
                    &mut *store,
                    "keep-on-error",
                    &sha,
                )
                .expect("index stale branch");
            }
            git(repo.path(), &["branch", "-D", "keep-on-error"]);

            let inv = inventory(repo.path());
            std::fs::remove_file(admin_dir.join("HEAD")).expect("remove worktree HEAD");
            let err = {
                let store = handler.store_context().store;
                let mut store = store.lock().expect("store");
                maintain_branches(
                    repo.path(),
                    &mut store,
                    &inv,
                    std::time::Instant::now() + DEADLINE,
                )
                .expect_err("malformed registered worktree must fail closed")
            };
            let msg = err.to_string();
            assert!(
                msg.contains("could not recheck Git before dropping a branch"),
                "{err:#}"
            );
            assert_eq!(indexed_sha(&handler, "keep-on-error"), Some(sha));
        });
    }

    #[test]
    fn store_stays_free_while_git_stalls_and_a_timeout_drops_nothing() {
        run_async(|repo| async move {
            let (handler, sha) = seed_stale_branch(repo.path());
            let (stalled_tx, stalled_rx) = tokio::sync::oneshot::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
            let cleanup = tokio::spawn(attempt_with_inventory(
                repo.path().to_owned(),
                handler.store_context().store,
                std::time::Instant::now() + DEADLINE,
                cleanup_gate(),
                move |_| {
                    let _ = stalled_tx.send(());
                    let _ = release_rx.recv();
                    Err(std::io::Error::from(std::io::ErrorKind::TimedOut).into())
                },
            ));
            stalled_rx.await.expect("git started");
            let free = handler.store_context().store.try_lock().is_ok();
            release_tx.send(()).expect("release");
            let outcome = cleanup.await.expect("cleanup");
            assert!(free, "store was locked while Git ran");
            assert_eq!(
                outcome,
                maintenance::Outcome::Failed("branch cleanup failed: io timed out".to_owned())
            );
            assert_eq!(indexed_sha(&handler, "to-delete"), Some(sha));
            let repo_id = branch::storage_repo_id(repo.path());
            assert!(gitcortex_store::meta::branch_gc_due_now(&repo_id));
        });
    }

    struct Idling {
        handler: GitCortexServer,
        daemon: tokio::task::JoinHandle<Result<()>>,
        permit: tokio::sync::OwnedSemaphorePermit,
        feature: String,
        gate: CleanupGate,
        _socket: tempfile::TempDir,
    }

    // A client starts a branch job held behind the permit, then disconnects.
    async fn client_leaves_during_job(repo: Arc<TempRepo>, drain_cap: Duration) -> Idling {
        let head = commit_file(repo.path(), "a.rs", "pub fn base() {}\n", "base");
        git(repo.path(), &["switch", "-c", "feat/x"]);
        let feature = commit_file(repo.path(), "b.rs", "pub fn feature() {}\n", "feature");
        git(repo.path(), &["switch", "main"]);
        let handler = GitCortexServer::new_daemon(repo.path()).expect("server");
        crate::mcp::tree_jobs::apply_tree_index(
            repo.path(),
            &mut *handler.store_context().store.lock().expect("store"),
            "main",
            &head,
        )
        .expect("index main");
        let permit = handler.tree_jobs().hold_permit().await;
        let gate = cleanup_gate();
        let socket = tempfile::tempdir_in("/tmp").expect("socket dir");
        let path = socket.path().join("mcp.sock");
        let listener = tokio::net::UnixListener::bind(&path).expect("bind");
        let daemon = tokio::spawn(accept_until_idle(
            listener,
            handler.clone(),
            drain_cap,
            gate.clone(),
        ));
        let mut stream = tokio::net::UnixStream::connect(&path)
            .await
            .expect("connect");
        stream.write_all(&[COMPACT_MODE]).await.expect("mode");
        let client = ().serve(stream).await.expect("client");
        let data = client
            .call_tool(
                CallToolRequestParams::new("gcx").with_arguments(
                    serde_json::json!({"action": "graph_stats", "params": {"branch": "feat/x"}})
                        .as_object()
                        .cloned()
                        .unwrap_or_default(),
                ),
            )
            .await
            .expect("call")
            .structured_content
            .expect("structured");
        assert_eq!(data["index"]["state"], "indexing", "{data}");
        client.cancel().await.expect("cancel");
        Idling {
            handler,
            daemon,
            permit,
            feature,
            gate,
            _socket: socket,
        }
    }

    #[test]
    fn idle_daemon_finishes_an_active_tree_job_before_exiting() {
        run_async(|repo| async move {
            let idling = client_leaves_during_job(repo, Duration::from_secs(600)).await;
            tokio::time::sleep(CLIENT_IDLE_TIMEOUT * 4).await;
            assert!(!idling.daemon.is_finished(), "daemon abandoned the job");
            drop(idling.permit);
            tokio::time::timeout(DEADLINE, idling.daemon)
                .await
                .expect("daemon exits once the job is done")
                .expect("task")
                .expect("daemon");
            let store = idling.handler.store_context().store;
            let store = store.lock().expect("store");
            let state = inspect_commit(&*store, "feat/x", &idling.feature);
            assert_eq!(state.state, "ready");
        });
    }

    #[test]
    fn idle_drain_is_capped_when_a_job_never_finishes() {
        run_async(|repo| async move {
            let idling = client_leaves_during_job(repo, Duration::from_millis(1)).await;
            tokio::time::timeout(DEADLINE, idling.daemon)
                .await
                .expect("the drain cap ends the wait")
                .expect("task")
                .expect("daemon");
            assert!(idling.handler.has_active_index_job());
            drop(idling.permit);
        });
    }

    /// Daemon handler with live `main`, deleted stale `to-delete`, and an
    /// immutable commit snapshot, all indexed.
    fn seed_stale_branch(repo: &Path) -> (GitCortexServer, String) {
        let sha = commit_file(repo, "fixture.rs", "fn target() {}\n", "base");
        git(repo, &["branch", "to-delete"]);
        let handler = GitCortexServer::new_daemon(repo).expect("server");
        {
            let context = handler.store_context();
            let mut store = context.store.lock().expect("store");
            for name in ["main", "to-delete", sha.as_str()] {
                super::super::tree_jobs::apply_tree_index(repo, &mut *store, name, &sha)
                    .expect("index branch");
            }
        }
        git(repo, &["branch", "-D", "to-delete"]);
        (handler, sha)
    }

    fn indexed_sha(handler: &GitCortexServer, name: &str) -> Option<String> {
        let store = handler.store_context().store;
        let store = store.lock().expect("store");
        store.last_indexed_sha(name).expect("lookup")
    }

    async fn connect_compact_client(
        path: &Path,
    ) -> rmcp::service::RunningService<rmcp::RoleClient, ()> {
        let mut stream = tokio::net::UnixStream::connect(path)
            .await
            .expect("connect");
        stream.write_all(&[COMPACT_MODE]).await.expect("mode");
        ().serve(stream).await.expect("client")
    }

    #[tokio::test]
    async fn a_daemon_that_can_no_longer_index_stops_serving() {
        let watcher = tokio::spawn(async {});
        let served = serve_while_indexing(std::future::pending(), watcher);
        let stopped = tokio::time::timeout(Duration::from_secs(5), served).await;
        assert!(stopped.expect("daemon stops").is_err());
    }

    struct Listening {
        daemon: tokio::task::JoinHandle<Result<()>>,
        path: PathBuf,
        _socket: tempfile::TempDir,
    }

    fn listen(handler: &GitCortexServer) -> Listening {
        listen_with(handler, cleanup_gate())
    }

    fn listen_with(handler: &GitCortexServer, gate: CleanupGate) -> Listening {
        let socket = tempfile::tempdir_in("/tmp").expect("socket dir");
        let path = socket.path().join("mcp.sock");
        let listener = tokio::net::UnixListener::bind(&path).expect("bind");
        let daemon = tokio::spawn(accept_until_idle(
            listener,
            handler.clone(),
            TREE_JOB_DRAIN_CAP,
            gate,
        ));
        Listening {
            daemon,
            path,
            _socket: socket,
        }
    }

    async fn exits(daemon: tokio::task::JoinHandle<Result<()>>) {
        tokio::time::timeout(DEADLINE, daemon)
            .await
            .expect("daemon exits")
            .expect("task")
            .expect("daemon");
    }

    #[test]
    fn short_daemon_session_prunes_due_stale_branches_on_graceful_shutdown() {
        run_async(|repo| async move {
            let (handler, sha) = seed_stale_branch(repo.path());
            let repo_id = branch::storage_repo_id(repo.path());
            assert!(gitcortex_store::meta::branch_gc_due_now(&repo_id));
            let gate = cleanup_gate();
            spawn_branch_maintenance(repo.path(), &handler, gate.clone());
            let daemon = listen_with(&handler, gate);

            let client = connect_compact_client(&daemon.path).await;
            tokio::time::sleep(CLIENT_IDLE_TIMEOUT * 2).await;
            assert!(
                gitcortex_store::meta::branch_gc_due_now(&repo_id),
                "branch GC must not fire while a short session is open"
            );
            assert_eq!(indexed_sha(&handler, "to-delete"), Some(sha.clone()));

            client.cancel().await.expect("cancel");
            exits(daemon.daemon).await;
            assert_eq!(indexed_sha(&handler, "to-delete"), None);
            assert_eq!(indexed_sha(&handler, "main"), Some(sha.clone()));
            assert_eq!(indexed_sha(&handler, &sha), Some(sha.clone()));
            assert!(!gitcortex_store::meta::branch_gc_due_now(&repo_id));
        });
    }

    #[test]
    fn last_disconnect_keeps_index_after_case_only_branch_rename() {
        run_async(|repo| async move {
            let (handler, sha) = seed_stale_branch(repo.path());
            {
                let store = handler.store_context().store;
                let mut store = store.lock().expect("store");
                git(repo.path(), &["switch", "-c", "Foo"]);
                super::super::tree_jobs::apply_tree_index(repo.path(), &mut *store, "Foo", &sha)
                    .expect("index Foo");
                git(repo.path(), &["branch", "-M", "Foo", "foo"]);
                super::super::tree_jobs::apply_tree_index(repo.path(), &mut *store, "foo", &sha)
                    .expect("index foo");
            }
            let daemon = listen(&handler);
            let client = connect_compact_client(&daemon.path).await;
            client.cancel().await.expect("cancel");
            exits(daemon.daemon).await;

            assert_eq!(indexed_sha(&handler, "to-delete"), None, "cleanup ran");
            assert_eq!(indexed_sha(&handler, "foo"), Some(sha));
            let store = handler.store_context().store;
            let store = store.lock().expect("store");
            let found = store.lookup_symbol("foo", "target", false).expect("lookup");
            assert_eq!(found.len(), 1);
        });
    }

    #[test]
    fn graceful_shutdown_skips_branch_gc_when_not_due() {
        run_async(|repo| async move {
            let (handler, sha) = seed_stale_branch(repo.path());
            let repo_id = branch::storage_repo_id(repo.path());
            gitcortex_store::meta::mark_branch_gc_now(&repo_id).expect("mark gc");
            let daemon = listen(&handler);
            let client = connect_compact_client(&daemon.path).await;
            client.cancel().await.expect("cancel");
            exits(daemon.daemon).await;
            assert_eq!(indexed_sha(&handler, "to-delete"), Some(sha));
        });
    }

    #[test]
    fn abandoned_drain_shutdown_skips_branch_gc() {
        run_async(|repo| async move {
            let repo_id = branch::storage_repo_id(repo.path());
            let idling = client_leaves_during_job(repo, Duration::from_millis(1)).await;
            assert!(gitcortex_store::meta::branch_gc_due_now(&repo_id));
            exits(idling.daemon).await;
            assert!(idling.handler.has_active_index_job());
            assert!(
                gitcortex_store::meta::branch_gc_due_now(&repo_id),
                "branch GC must not run after an abandoned drain"
            );
            drop(idling.permit);
        });
    }

    #[test]
    fn graceful_shutdown_skips_busy_store_without_blocking() {
        run_async(|repo| async move {
            let (handler, sha) = seed_stale_branch(repo.path());
            let repo_id = branch::storage_repo_id(repo.path());
            let daemon = listen(&handler);
            let client = connect_compact_client(&daemon.path).await;
            let (locked_tx, locked_rx) = tokio::sync::oneshot::channel();
            let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
            let holder_store = handler.store_context().store;
            let holder = std::thread::spawn(move || {
                let _held = holder_store.lock().expect("hold store lock");
                let _ = locked_tx.send(());
                let _ = release_rx.blocking_recv();
            });
            locked_rx.await.expect("lock acquired");
            client.cancel().await.expect("cancel");
            exits(daemon.daemon).await;
            let _ = release_tx.send(());
            holder.join().expect("lock holder exited");
            assert!(
                gitcortex_store::meta::branch_gc_due_now(&repo_id),
                "skipped GC must stay due for a later session"
            );
            assert_eq!(indexed_sha(&handler, "to-delete"), Some(sha));
        });
    }

    #[test]
    fn shutdown_does_not_rerun_gc_after_periodic_maintenance() {
        run_async(|repo| async move {
            let (handler, sha) = seed_stale_branch(repo.path());
            let daemon = listen(&handler);
            let client = connect_compact_client(&daemon.path).await;
            let outcome = attempt_branch_maintenance(
                repo.path().to_owned(),
                handler.store_context().store,
                std::time::Instant::now() + DEADLINE,
                cleanup_gate(),
            )
            .await;
            assert_eq!(outcome, maintenance::Outcome::Completed { dropped: 1 });
            {
                let store = handler.store_context().store;
                let mut store = store.lock().expect("store");
                git(repo.path(), &["branch", "after-periodic"]);
                super::super::tree_jobs::apply_tree_index(
                    repo.path(),
                    &mut *store,
                    "after-periodic",
                    &sha,
                )
                .expect("index branch");
            }
            git(repo.path(), &["branch", "-D", "after-periodic"]);
            client.cancel().await.expect("cancel");
            exits(daemon.daemon).await;
            assert_eq!(indexed_sha(&handler, "after-periodic"), Some(sha));
        });
    }

    #[test]
    fn socket_keeps_serving_while_shutdown_gc_runs() {
        run_async(|repo| async move {
            let handler = GitCortexServer::new_daemon(repo.path()).expect("server");
            let socket = tempfile::tempdir_in("/tmp").expect("socket dir");
            let path = socket.path().join("mcp.sock");
            let listener = tokio::net::UnixListener::bind(&path).expect("bind");
            let (started_tx, started_rx) = tokio::sync::oneshot::channel();
            let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
            let daemon = tokio::spawn(accept_until_idle_with(
                listener,
                handler.clone(),
                TREE_JOB_DRAIN_CAP,
                GcLimits {
                    budget: DEADLINE,
                    grace: DEADLINE,
                },
                cleanup_gate(),
                move |_| {
                    tokio::spawn(async move {
                        let _ = started_tx.send(());
                        let _ = release_rx.await;
                        maintenance::Outcome::Completed { dropped: 0 }
                    })
                },
            ));
            let first = connect_compact_client(&path).await;
            first.cancel().await.expect("cancel");
            started_rx.await.expect("shutdown GC started");

            let second = connect_compact_client(&path).await;
            second.list_all_tools().await.expect("served during GC");
            let _ = release_tx.send(());
            tokio::time::sleep(CLIENT_IDLE_TIMEOUT * 3).await;
            assert!(
                !daemon.is_finished(),
                "daemon must keep a connected client after GC"
            );
            second.cancel().await.expect("cancel");
            exits(daemon).await;
        });
    }

    #[test]
    fn shutdown_gc_wait_is_bounded_by_budget_and_grace() {
        run_async(|repo| async move {
            let handler = GitCortexServer::new_daemon(repo.path()).expect("server");
            let socket = tempfile::tempdir_in("/tmp").expect("socket dir");
            let path = socket.path().join("mcp.sock");
            let listener = tokio::net::UnixListener::bind(&path).expect("bind");
            let daemon = tokio::spawn(accept_until_idle_with(
                listener,
                handler,
                TREE_JOB_DRAIN_CAP,
                GcLimits {
                    budget: Duration::from_millis(50),
                    grace: Duration::from_millis(50),
                },
                cleanup_gate(),
                |_| tokio::spawn(std::future::pending::<maintenance::Outcome>()),
            ));
            let client = connect_compact_client(&path).await;
            client.cancel().await.expect("cancel");
            exits(daemon).await;
        });
    }

    #[test]
    fn shutdown_waits_for_in_flight_cleanup_past_its_budget() {
        run_async(|repo| async move {
            let handler = GitCortexServer::new_daemon(repo.path()).expect("server");
            let socket = tempfile::tempdir_in("/tmp").expect("socket dir");
            let path = socket.path().join("mcp.sock");
            let listener = tokio::net::UnixListener::bind(&path).expect("bind");
            let finished = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let flag = finished.clone();
            let daemon = tokio::spawn(accept_until_idle_with(
                listener,
                handler,
                TREE_JOB_DRAIN_CAP,
                GcLimits {
                    budget: Duration::from_millis(50),
                    grace: DEADLINE,
                },
                cleanup_gate(),
                move |deadline| {
                    // Models one drop that started before the deadline.
                    tokio::spawn(async move {
                        tokio::time::sleep_until(
                            tokio::time::Instant::from_std(deadline) + CLIENT_IDLE_TIMEOUT * 3,
                        )
                        .await;
                        flag.store(true, Ordering::Release);
                        maintenance::Outcome::Completed { dropped: 1 }
                    })
                },
            ));
            let client = connect_compact_client(&path).await;
            client.cancel().await.expect("cancel");
            exits(daemon).await;
            assert!(
                finished.load(Ordering::Acquire),
                "daemon exited while cleanup was still dropping tables"
            );
        });
    }

    /// A periodic cleanup that holds the gate and the store, as a real drop
    /// does, until `release` is sent.
    struct InFlight {
        release: std::sync::mpsc::Sender<()>,
        finished: Arc<std::sync::atomic::AtomicBool>,
    }

    async fn periodic_cleanup_in_flight(handler: &GitCortexServer, gate: &CleanupGate) -> InFlight {
        let finished = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release, release_rx) = std::sync::mpsc::channel::<()>();
        let flag = finished.clone();
        let store = handler.store_context().store;
        tokio::spawn(run_cleanup(gate.clone(), move || {
            let _store = store.lock().expect("store");
            let _ = started_tx.send(());
            let _ = release_rx.recv();
            flag.store(true, Ordering::Release);
            maintenance::Outcome::Completed { dropped: 1 }
        }));
        started_rx.await.expect("periodic cleanup started");
        InFlight { release, finished }
    }

    #[test]
    fn shutdown_waits_for_a_periodic_cleanup_already_in_flight() {
        run_async(|repo| async move {
            let (handler, _) = seed_stale_branch(repo.path());
            let gate = cleanup_gate();
            let daemon = listen_with(&handler, gate.clone());
            let client = connect_compact_client(&daemon.path).await;
            let periodic = periodic_cleanup_in_flight(&handler, &gate).await;

            client.cancel().await.expect("cancel");
            tokio::time::sleep(CLIENT_IDLE_TIMEOUT * 5).await;
            assert!(
                !daemon.daemon.is_finished(),
                "daemon exited during a periodic drop"
            );
            periodic.release.send(()).expect("release");
            exits(daemon.daemon).await;
            assert!(periodic.finished.load(Ordering::Acquire));
            // The shutdown run waited its turn, then found the work still due.
            assert_eq!(indexed_sha(&handler, "to-delete"), None);
        });
    }

    #[test]
    fn abandoned_index_drain_still_waits_for_periodic_cleanup() {
        run_async(|repo| async move {
            let idling = client_leaves_during_job(repo, Duration::from_millis(1)).await;
            let periodic = periodic_cleanup_in_flight(&idling.handler, &idling.gate).await;
            tokio::time::sleep(CLIENT_IDLE_TIMEOUT * 5).await;
            assert!(!idling.daemon.is_finished(), "daemon exited during a drop");
            periodic.release.send(()).expect("release");
            exits(idling.daemon).await;
            assert!(periodic.finished.load(Ordering::Acquire));
            assert!(idling.handler.has_active_index_job());
            drop(idling.permit);
        });
    }

    #[test]
    fn wedged_periodic_cleanup_cannot_hold_the_daemon_past_the_drain_limit() {
        run_async(|repo| async move {
            let handler = GitCortexServer::new_daemon(repo.path()).expect("server");
            let gate = cleanup_gate();
            let socket = tempfile::tempdir_in("/tmp").expect("socket dir");
            let path = socket.path().join("mcp.sock");
            let listener = tokio::net::UnixListener::bind(&path).expect("bind");
            let periodic = periodic_cleanup_in_flight(&handler, &gate).await;
            let gc_gate = gate.clone();
            let daemon = tokio::spawn(accept_until_idle_with(
                listener,
                handler,
                TREE_JOB_DRAIN_CAP,
                GcLimits {
                    budget: Duration::from_millis(50),
                    grace: Duration::from_millis(50),
                },
                gate.clone(),
                move |_| tokio::spawn(run_cleanup(gc_gate, || panic!("gate is held"))),
            ));
            let client = connect_compact_client(&path).await;
            client.cancel().await.expect("cancel");
            exits(daemon).await;
            assert!(!periodic.finished.load(Ordering::Acquire));
            periodic.release.send(()).expect("release");

            let late = run_cleanup(gate, || panic!("cleanup started after exit")).await;
            assert_eq!(late, maintenance::Outcome::SkippedBusy);
        });
    }

    #[test]
    fn shutdown_skips_inventory_once_maintenance_budget_is_spent() {
        run_async(|repo| async move {
            let (handler, sha) = seed_stale_branch(repo.path());
            let repo_id = branch::storage_repo_id(repo.path());
            let gate = cleanup_gate();
            let socket = tempfile::tempdir_in("/tmp").expect("socket dir");
            let path = socket.path().join("mcp.sock");
            let listener = tokio::net::UnixListener::bind(&path).expect("bind");
            let periodic = periodic_cleanup_in_flight(&handler, &gate).await;

            let inventory_called = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let called = inventory_called.clone();
            let (started_tx, started_rx) = tokio::sync::oneshot::channel();
            let (outcome_tx, outcome_rx) = tokio::sync::oneshot::channel();
            let gc_root = repo.path().to_owned();
            let gc_store = handler.store_context().store;
            let gc_gate = gate.clone();
            let daemon = tokio::spawn(accept_until_idle_with(
                listener,
                handler.clone(),
                TREE_JOB_DRAIN_CAP,
                GcLimits {
                    budget: Duration::from_millis(50),
                    grace: DEADLINE,
                },
                gate,
                move |deadline| {
                    let _ = started_tx.send(deadline);
                    tokio::spawn(async move {
                        let outcome = attempt_with_inventory(
                            gc_root,
                            gc_store,
                            deadline,
                            gc_gate,
                            move |_| {
                                called.store(true, Ordering::Release);
                                panic!("inventory must not run after budget is spent");
                            },
                        )
                        .await;
                        let _ = outcome_tx.send(outcome.clone());
                        outcome
                    })
                },
            ));

            let client = connect_compact_client(&path).await;
            client.cancel().await.expect("cancel");
            let deadline = started_rx.await.expect("shutdown GC started");
            tokio::time::sleep_until(
                tokio::time::Instant::from_std(deadline) + Duration::from_millis(25),
            )
            .await;
            periodic.release.send(()).expect("release");
            exits(daemon).await;

            assert!(periodic.finished.load(Ordering::Acquire));
            assert_eq!(
                outcome_rx.await.expect("shutdown outcome"),
                maintenance::Outcome::SkippedBusy
            );
            assert!(
                !inventory_called.load(Ordering::Acquire),
                "external inventory must be skipped once budget is spent"
            );
            assert_eq!(indexed_sha(&handler, "to-delete"), Some(sha));
            assert!(gitcortex_store::meta::branch_gc_due_now(&repo_id));
        });
    }

    #[test]
    fn maintenance_past_its_deadline_starts_no_drop_and_stays_due() {
        run_async(|repo| async move {
            let (handler, sha) = seed_stale_branch(repo.path());
            let store = handler.store_context().store;
            let mut store = store.lock().expect("store");
            let repo_id = store.repo_id().to_owned();
            let dropped = maintain_branches_bounded(
                repo.path(),
                &mut store,
                &inventory(repo.path()),
                MAX_BRANCH_DROPS_PER_RUN,
                std::time::Instant::now(),
            )
            .expect("maintenance");
            assert_eq!(dropped, 0);
            assert_eq!(
                store.last_indexed_sha("to-delete").expect("lookup"),
                Some(sha)
            );
            assert!(gitcortex_store::meta::branch_gc_due_now(&repo_id));
        });
    }

    #[test]
    fn bounded_maintenance_leaves_gc_due_until_all_stale_branches_drop() {
        run_async(|repo| async move {
            let sha = commit_file(repo.path(), "fixture.rs", "fn target() {}\n", "base");
            let stale = ["gone-a", "gone-b", "gone-c"];
            let handler = GitCortexServer::new_daemon(repo.path()).expect("server");
            let store = handler.store_context().store;
            let mut store = store.lock().expect("store");
            for name in stale {
                git(repo.path(), &["branch", name]);
                super::super::tree_jobs::apply_tree_index(repo.path(), &mut *store, name, &sha)
                    .expect("index branch");
                git(repo.path(), &["branch", "-D", name]);
            }
            let repo_id = store.repo_id().to_owned();
            let first = maintain_branches_bounded(
                repo.path(),
                &mut store,
                &inventory(repo.path()),
                2,
                std::time::Instant::now() + DEADLINE,
            )
            .expect("first");
            assert_eq!(first, 2);
            assert!(gitcortex_store::meta::branch_gc_due_now(&repo_id));
            let second = maintain_branches_bounded(
                repo.path(),
                &mut store,
                &inventory(repo.path()),
                2,
                std::time::Instant::now() + DEADLINE,
            )
            .expect("second");
            assert_eq!(second, 1);
            assert!(!gitcortex_store::meta::branch_gc_due_now(&repo_id));
            for name in stale {
                assert!(store.last_indexed_sha(name).expect("lookup").is_none());
            }
        });
    }

    #[test]
    fn long_data_dir_socket_path_fits_unix_limit() {
        let short = Path::new("/tmp/gcx/abc123");
        assert_eq!(socket_path_for_data_dir(short), short.join("mcp.sock"));

        let long_a = PathBuf::from(format!("/tmp/{}/repo_a", "nested_dir_".repeat(12)));
        let long_b = PathBuf::from(format!("/tmp/{}/repo_b", "nested_dir_".repeat(12)));
        let sock_a = socket_path_for_data_dir(&long_a);
        let sock_b = socket_path_for_data_dir(&long_b);
        assert!(
            sock_a.as_os_str().as_encoded_bytes().len() <= MAX_UNIX_SOCKET_PATH_BYTES,
            "fallback socket path too long: {}",
            sock_a.display()
        );
        assert_eq!(sock_a, socket_path_for_data_dir(&long_a));
        assert_ne!(sock_a, sock_b);
    }
}
