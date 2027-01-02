use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, AtomicU64},
    Arc, Mutex,
};

use gitcortex_core::{
    schema::NodeKind,
    store::{AttributeFilter, GraphStore},
};
use gitcortex_store::kuzu::KuzuGraphStore;

use crate::embeddings::{Embedder, SemanticIndex};

use super::checkout::{Checkout, CheckoutCache};
use super::git_helpers::working_changes;
use super::helpers::{detect_current_branch, parse_node_kind, parse_visibility};
use super::params::*;

pub enum SemanticState {
    /// Background initialiser not done yet — search is text-only.
    Pending,
    /// Model loaded and index populated.
    Ready {
        branch: String,
        embedder: Box<Embedder>,
        index: Box<SemanticIndex>,
    },
    /// Not opted in via `GCX_ENABLE_SEMANTIC=1`, or initialisation failed — text-only forever.
    Disabled,
}
use rmcp::{
    handler::server::router::tool::ToolRouter,
    handler::server::wrapper::Parameters,
    model::{CallToolResult, ContentBlock, GetPromptResult, PromptMessage, Role},
    prompt, prompt_handler, prompt_router,
    service::RequestContext,
    tool, tool_handler, tool_router, RoleServer,
};
use serde_json::json;

// ── Server ────────────────────────────────────────────────────────────────────

/// The MCP server handler. One shared `KuzuGraphStore` wrapped in `Arc<Mutex>`
/// so all handler calls can share state safely.
#[derive(Clone)]
pub struct GitCortexServer {
    store: Arc<Mutex<KuzuGraphStore>>,
    repo_root: PathBuf,
    tree_jobs: super::tree_jobs::TreeIndexJobs,
    default_branch: Arc<Mutex<String>>,
    graph_revision: Arc<AtomicU64>,
    watcher_unhealthy: Arc<AtomicBool>,
    watcher_pending: Arc<AtomicBool>,
    rebuild: super::rebuild::RebuildStatus,
    compact: bool,
    audit: Arc<super::audit::CallAudit>,
    audit_actions: Arc<std::collections::BTreeSet<String>>,
    /// Approximate token budget for a single tool's list payload. List-returning
    /// tools truncate their items to fit this, setting `truncated: true`, so a
    /// high-fan-out symbol can never make the graph arm dump more than a grep
    /// would read. Configurable via `GCX_RESPONSE_BUDGET` (token count).
    response_budget: usize,
    /// Semantic search state. Starts as `Pending`; background task flips to
    /// `Ready` once the model is loaded and missing vectors are embedded.
    /// `Arc<Mutex<…>>` so the background task and all clone'd handler instances
    /// share the same index.
    pub semantic: Arc<Mutex<SemanticState>>,
    /// Per-session: fresh for each MCP connection (see `clone_with_mode`).
    index_memo: Arc<super::index_memo::ReadyIndexMemo>,
    checkout: Arc<CheckoutCache>,
    /// Runs once, between the first readiness check of a call and its query.
    #[cfg(test)]
    pub(crate) mid_call: MidCall,
}

#[cfg(test)]
type MidCall = Arc<Mutex<Option<Box<dyn FnOnce() + Send>>>>;

/// Default per-tool response token budget when `GCX_RESPONSE_BUDGET` is unset.
const DEFAULT_RESPONSE_BUDGET: usize = 2000;
/// Floor so a misconfigured tiny budget still returns something useful.
const MIN_RESPONSE_BUDGET: usize = 400;

/// Shared state owned by the repository watcher.
pub struct WatcherContext {
    pub store: Arc<Mutex<KuzuGraphStore>>,
    pub branch: Arc<Mutex<String>>,
    pub graph_revision: Arc<AtomicU64>,
    pub unhealthy: Arc<AtomicBool>,
    pub pending: Arc<AtomicBool>,
    pub rebuild: super::rebuild::RebuildStatus,
}

impl WatcherContext {
    /// Start the checkout watcher for this server's graph.
    pub fn spawn(self, root: PathBuf) -> tokio::task::JoinHandle<()> {
        super::watcher::spawn_file_watcher_with_pending(
            root,
            self.store,
            self.branch,
            self.graph_revision,
            self.unhealthy,
            self.pending,
            self.rebuild,
        )
    }
}

impl GitCortexServer {
    pub fn new(repo_root: &Path) -> anyhow::Result<Self> {
        Self::new_with_mode(repo_root, false)
    }

    pub fn new_with_mode(repo_root: &Path, compact: bool) -> anyhow::Result<Self> {
        Self::with_store(repo_root, compact, KuzuGraphStore::open(repo_root)?)
    }

    pub fn new_daemon(repo_root: &Path) -> anyhow::Result<Self> {
        Self::with_store(repo_root, true, KuzuGraphStore::open_for_daemon(repo_root)?)
    }

    fn with_store(repo_root: &Path, compact: bool, store: KuzuGraphStore) -> anyhow::Result<Self> {
        let default_branch = detect_current_branch(repo_root).unwrap_or_default();
        let response_budget = std::env::var("GCX_RESPONSE_BUDGET")
            .ok()
            .and_then(|s| s.parse::<usize>().ok())
            .unwrap_or(DEFAULT_RESPONSE_BUDGET)
            .max(MIN_RESPONSE_BUDGET);
        let store = Arc::new(Mutex::new(store));
        Ok(Self {
            tree_jobs: super::tree_jobs::TreeIndexJobs::new(repo_root, store.clone()),
            store,
            repo_root: repo_root.to_owned(),
            default_branch: Arc::new(Mutex::new(default_branch)),
            graph_revision: Arc::new(AtomicU64::new(0)),
            watcher_unhealthy: Arc::new(AtomicBool::new(false)),
            watcher_pending: Arc::new(AtomicBool::new(false)),
            rebuild: Default::default(),
            compact,
            audit: Arc::new(super::audit::CallAudit::from_env()),
            audit_actions: Arc::new(
                Self::tool_router()
                    .into_iter()
                    .map(|route| route.attr.name.into_owned())
                    .collect(),
            ),
            response_budget,
            semantic: Arc::new(Mutex::new(SemanticState::Pending)),
            index_memo: Arc::default(),
            checkout: Arc::default(),
            #[cfg(test)]
            mid_call: Arc::default(),
        })
    }

    /// Clone the shared server state while selecting the tool-schema mode for
    /// one MCP client. This lets the repository daemon serve compact and full
    /// clients without opening KuzuDB more than once.
    pub fn clone_with_mode(&self, compact: bool) -> Self {
        let mut cloned = self.clone();
        cloned.compact = compact;
        cloned.index_memo = Arc::default();
        cloned
    }

    fn resolve_branch(&self, requested: Option<&str>) -> String {
        requested.map(str::to_owned).unwrap_or_else(|| {
            self.checkout
                .read(&self.repo_root)
                .map(|checkout| checkout.branch)
                .unwrap_or_default()
        })
    }

    pub(crate) fn repo_root(&self) -> &Path {
        &self.repo_root
    }

    /// Whether a branch index or a rebuild of the checkout is queued or running.
    pub(crate) fn has_active_index_job(&self) -> bool {
        self.tree_jobs.is_active() || self.rebuild.is_active()
    }

    fn is_applying_index(&self) -> bool {
        self.tree_jobs.is_applying() || self.rebuild.is_applying()
    }

    #[cfg(test)]
    pub(crate) fn tree_jobs(&self) -> &super::tree_jobs::TreeIndexJobs {
        &self.tree_jobs
    }

    /// Readiness of one requested scope given the checkout observed for this
    /// request.
    pub(crate) fn scope_readiness(
        &self,
        store: &dyn GraphStore,
        checkout: Option<&Checkout>,
        scope: &str,
    ) -> super::readiness::IndexReadiness {
        // Unknown checkout: this scope may be the watcher's key, so start no job.
        let Some(checkout) = checkout else {
            if let Some(state) = super::readiness::mutation_readiness(store, scope) {
                return state;
            }
            return super::readiness::without_evidence(
                "unavailable",
                scope,
                "Could not determine the current checkout. Verify the repository and fall back to source inspection.".to_owned(),
            );
        };
        if checkout.branch != scope {
            return self.tree_scope_readiness(store, scope);
        }
        let pending = self
            .watcher_pending
            .load(std::sync::atomic::Ordering::Acquire);
        let mut state = super::readiness::inspect_checkout(
            &self.repo_root,
            store,
            scope,
            pending,
            Some(checkout),
            || super::readiness::changed_sources(&self.repo_root),
        );
        let rebuilding = super::derivation::is_outdated(&state) && self.rebuild.is_active();
        if rebuilding {
            state.next_action = super::derivation::REBUILDING_ACTION.to_owned();
        }
        if !state.mutation_unavailable()
            && self
                .watcher_unhealthy
                .load(std::sync::atomic::Ordering::Acquire)
        {
            state.state = "degraded";
            state.reason = None;
            state.working_tree_verified = false;
            if rebuilding {
                return state;
            }
            state.next_action = "Watcher synchronization is incomplete or failed. Wait for recovery or inspect source and restart gcx serve.".to_owned();
        }
        state
    }

    #[cfg(test)]
    pub(crate) fn readiness_scopes(
        &self,
        scopes: &[String],
    ) -> Result<Vec<super::readiness::IndexReadiness>, rmcp::ErrorData> {
        self.readiness_scopes_inner(scopes, false)
    }

    fn readiness_scopes_inner(
        &self,
        scopes: &[String],
        nonblocking: bool,
    ) -> Result<Vec<super::readiness::IndexReadiness>, rmcp::ErrorData> {
        let poisoned = || rmcp::ErrorData::internal_error("store mutex poisoned", None);
        // A branch apply can hold the store for a long time; never park a worker
        // behind it just to learn that the graph is busy.
        let store = match self.store.try_lock() {
            Ok(store) => store,
            Err(std::sync::TryLockError::Poisoned(_)) => return Err(poisoned()),
            Err(std::sync::TryLockError::WouldBlock) if nonblocking || self.is_applying_index() => {
                return Ok(scopes
                    .iter()
                    .map(|scope| super::readiness::store_busy(&self.repo_root, scope))
                    .collect());
            }
            Err(std::sync::TryLockError::WouldBlock) => {
                self.store.lock().map_err(|_| poisoned())?
            }
        };
        let checkout = self.checkout.read_for(&self.repo_root, scopes);
        Ok(scopes
            .iter()
            .map(|scope| self.scope_readiness(&*store, checkout.as_ref(), scope))
            .collect())
    }

    fn try_lock_for_diagnostic(
        &self,
        branch: &str,
    ) -> Result<std::sync::MutexGuard<'_, KuzuGraphStore>, CallToolResult> {
        match self.store.try_lock() {
            Ok(guard) => Ok(guard),
            Err(std::sync::TryLockError::Poisoned(_)) => {
                Err(CallToolResult::error(vec![ContentBlock::text(
                    "store mutex poisoned",
                )]))
            }
            Err(std::sync::TryLockError::WouldBlock) => {
                let readiness = super::readiness::store_busy(&self.repo_root, branch);
                Err(CallToolResult::structured(json!({
                    "status": "index_not_ready",
                    "index": readiness,
                    "message": "Graph coverage cannot support this query. Empty or stale evidence does not establish that there are no dependencies. Inspect source and relevant tests."
                })))
            }
        }
    }

    /// Readiness of a branch other than the checkout, scheduling a background
    /// tree index when its committed graph is absent or out of date.
    fn tree_scope_readiness(
        &self,
        store: &dyn GraphStore,
        branch: &str,
    ) -> super::readiness::IndexReadiness {
        use super::tree_jobs::{resolve_local_branch, JobStatus, RETRY_AFTER};
        let sha = match resolve_local_branch(&self.repo_root, branch) {
            Ok(Some(sha)) => sha,
            // Never enqueue a typo: the ref must exist before any work.
            Ok(None) => return self.non_branch_readiness(store, branch),
            Err(error) => {
                return super::readiness::without_evidence(
                    "unavailable",
                    branch,
                    format!(
                        "Could not read branch {branch}: {error}. Fall back to source inspection."
                    ),
                );
            }
        };
        let mut state = super::readiness::inspect_commit(store, branch, &sha);
        let outdated = super::derivation::is_outdated(&state);
        // Indexing the same commit again would miss the same files.
        if (!matches!(state.state, "missing" | "stale" | "unverified")
            && !outdated
            && state.reason != Some("interrupted_mutation"))
            || super::unindexed::is_incomplete(&state)
        {
            return state;
        }
        state.reason = None;
        match self.tree_jobs.request(branch, &sha) {
            JobStatus::Started | JobStatus::AlreadyRunning => {
                state.state = "indexing";
                state.next_action =
                    format!("Branch {branch} is being indexed from commit {sha}; retry shortly.");
            }
            // Keep this text constant between calls: `next_action` takes part in
            // the before/after comparison that detects a changed index.
            JobStatus::Failed { error, .. } => {
                state.state = "missing";
                state.next_action = format!(
                    "Indexing branch {branch} from commit {sha} failed: {error}. Retry after {} s, or close MCP sessions and run gcx index --branch {branch}.",
                    RETRY_AFTER.as_secs()
                );
            }
        }
        state
    }

    /// A key that is not a local branch: a detached or full-SHA key answers from
    /// its persisted commit; anything else has no graph. Neither starts a job.
    fn non_branch_readiness(
        &self,
        store: &dyn GraphStore,
        key: &str,
    ) -> super::readiness::IndexReadiness {
        if let Some(state) = super::readiness::mutation_readiness(store, key) {
            return state;
        }
        match store.last_indexed_sha(key) {
            Ok(Some(sha)) => super::readiness::inspect_commit(store, key, &sha),
            Ok(None) => super::readiness::without_evidence(
                "missing",
                key,
                super::tree_jobs::missing_branch_message(&self.repo_root, key),
            ),
            Err(error) => super::readiness::without_evidence(
                "unavailable",
                key,
                format!(
                    "Could not read the index for {key}: {error}. Fall back to source inspection."
                ),
            ),
        }
    }

    /// Truncate a list of JSON items to fit `response_budget`, returning the
    /// kept items and whether truncation occurred. Token size is estimated as
    /// serialized bytes / 4 (the usual rule of thumb) — cheap and good enough
    /// to bound payloads. Always keeps at least one item so a single large
    /// result is never dropped to nothing.
    fn budget_items(&self, items: Vec<serde_json::Value>) -> (Vec<serde_json::Value>, bool) {
        let budget_bytes = self.response_budget * 4;
        let mut kept: Vec<serde_json::Value> = Vec::with_capacity(items.len());
        let mut used = 0usize;
        let total = items.len();
        for item in items {
            let sz = item.to_string().len() + 2; // +2 for ", " separators
            if !kept.is_empty() && used + sz > budget_bytes {
                break;
            }
            used += sz;
            kept.push(item);
        }
        let truncated = kept.len() < total;
        (kept, truncated)
    }

    /// Return the shared arcs + branch needed by the background semantic indexer.
    pub fn semantic_context(
        &self,
    ) -> (
        Arc<Mutex<SemanticState>>,
        Arc<Mutex<KuzuGraphStore>>,
        String,
    ) {
        (
            self.semantic.clone(),
            self.store.clone(),
            self.resolve_branch(None),
        )
    }

    /// Return the shared store arc + branch needed by the file watcher.
    pub fn store_context(&self) -> WatcherContext {
        WatcherContext {
            store: self.store.clone(),
            branch: self.default_branch.clone(),
            graph_revision: self.graph_revision.clone(),
            unhealthy: self.watcher_unhealthy.clone(),
            pending: self.watcher_pending.clone(),
            rebuild: self.rebuild.clone(),
        }
    }

    fn active_tool_router(&self) -> ToolRouter<Self> {
        Self::tool_router_for_mode(self.compact)
    }

    pub(crate) fn tool_router_for_mode(compact: bool) -> ToolRouter<Self> {
        let mut router = Self::tool_router();
        // `#[tool]` only accepts literals; the action table is the one source.
        if let Some(route) = router.map.get_mut("gcx") {
            route.attr.description = Some(super::guidance::compact_tool_description().into());
        }
        if compact {
            for name in [
                "plan_query",
                "answer_query",
                "lookup_symbol",
                "find_callers",
                "pre_edit_impact",
                "blast_radius",
                "review_cross_branch",
                "symbol_context",
                "list_definitions",
                "branch_diff_graph",
                "detect_changes",
                "find_callees",
                "find_implementors",
                "trace_path",
                "list_symbols_in_range",
                "graph_stats",
                "ast_search",
                "type_hierarchy",
                "find_importers",
                "find_type_usages",
                "module_dependencies",
                "get_call_sites",
                "find_unused_symbols",
                "get_subgraph",
                "wiki_symbol",
                "search_code",
                "start_tour",
                "find_god_nodes",
                "find_clusters",
                "find_cycles",
                "health_report",
            ] {
                router.disable_route(name);
            }
        }
        router
    }
}

// ── Tool implementations ──────────────────────────────────────────────────────

#[tool_router]
impl GitCortexServer {
    /// Compile a natural-language repository question into a safe typed action.
    #[tool(
        description = "Use when you want to see which typed action a plain-English question maps to before running it. Compile a common repository question into a typed, read-only GitCortex action. \
        Supports callers, callees, symbol definitions, pre-edit impact, type usages, symbol context, and implementors. \
        Unsupported or malformed questions return needs_clarification; no Cypher, SQL, or shell is generated or executed."
    )]
    fn plan_query(&self, Parameters(p): Parameters<PlanQueryParams>) -> CallToolResult {
        CallToolResult::structured(json!(super::planner::plan_question(&p.question)))
    }

    /// Plan and execute one supported repository question through read-only handlers.
    #[tool(
        description = "Use when you have a plain-English question such as 'who calls X' and want the answer in one call. Answer a supported repository question in one call using a deterministic typed plan. \
        Routes only to read-only callers, callees, exact symbol, pre-edit impact, type-usage, symbol-context, or implementor handlers. \
        Unsupported questions return needs_clarification and are not executed."
    )]
    fn answer_query(&self, Parameters(p): Parameters<AnswerQueryParams>) -> CallToolResult {
        use super::planner::PlannedAction;

        let plan = super::planner::plan_question(&p.question);
        let (Some(action), Some(symbol)) = (plan.action, plan.symbol.clone()) else {
            return CallToolResult::structured(json!(plan));
        };
        match action {
            PlannedAction::FindCallers => self.find_callers(Parameters(FindCallersParams {
                function_name: symbol,
                depth: p.depth,
                include_inferred: p.include_inferred,
                branch: p.branch,
            })),
            PlannedAction::FindCallees => self.find_callees(Parameters(FindCalleesParams {
                function_name: symbol,
                depth: p.depth,
                include_inferred: p.include_inferred,
                branch: p.branch,
            })),
            PlannedAction::LookupSymbol => self.lookup_symbol(Parameters(LookupSymbolParams {
                name: symbol,
                fuzzy: Some(false),
                branch: p.branch,
            })),
            PlannedAction::PreEditImpact => self.pre_edit_impact(Parameters(FindCallersParams {
                function_name: symbol,
                depth: p.depth,
                include_inferred: p.include_inferred,
                branch: p.branch,
            })),
            PlannedAction::FindTypeUsages => {
                self.find_type_usages(Parameters(FindTypeUsagesParams {
                    name: symbol,
                    branch: p.branch,
                }))
            }
            PlannedAction::SymbolContext => self.symbol_context(Parameters(SymbolContextParams {
                name: symbol,
                include_inferred: p.include_inferred,
                branch: p.branch,
            })),
            PlannedAction::FindImplementors => {
                self.find_implementors(Parameters(FindImplementorsParams {
                    trait_name: symbol,
                    branch: p.branch,
                }))
            }
        }
    }

    /// Look up all nodes (functions, structs, traits, etc.) by name.
    #[tool(
        description = "Use when you need where a symbol is defined. Look up nodes in the code knowledge graph by name. Set fuzzy=true for substring matching (e.g. 'auth' finds 'validate_auth', 'auth_middleware'). Default is exact match."
    )]
    fn lookup_symbol(&self, Parameters(p): Parameters<LookupSymbolParams>) -> CallToolResult {
        let branch = self.resolve_branch(p.branch.as_deref());
        let fuzzy = p.fuzzy.unwrap_or(false);
        let store = match self.store.lock() {
            Ok(g) => g,
            Err(_) => {
                return CallToolResult::error(vec![ContentBlock::text("store mutex poisoned")])
            }
        };
        let nodes = if !fuzzy && (p.name.contains("::") || p.name.contains('.')) {
            store.search_nodes(&branch, &p.name, 50).map(|nodes| {
                nodes
                    .into_iter()
                    .filter(|node| node.qualified_name.eq_ignore_ascii_case(&p.name))
                    .collect()
            })
        } else {
            store.lookup_symbol(&branch, &p.name, fuzzy)
        };
        match nodes {
            Ok(nodes) => {
                let items: Vec<_> = nodes
                    .iter()
                    .filter(|n| !matches!(n.kind, NodeKind::Section))
                    .map(|n| {
                        json!({
                            "id": n.id.as_str(),
                            "kind": n.kind.to_string(),
                            "name": n.name,
                            "qualified_name": n.qualified_name,
                            "file": n.file.display().to_string(),
                            "start_line": n.span.start_line,
                            "end_line": n.span.end_line,
                            "visibility": format!("{:?}", n.metadata.visibility),
                            "is_async": n.metadata.is_async,
                            "is_unsafe": n.metadata.is_unsafe,
                        })
                    })
                    .collect();
                let (items, _) = self.budget_items(items);
                CallToolResult::structured(json!(items))
            }
            Err(e) => CallToolResult::error(vec![ContentBlock::text(format!("query failed: {e}"))]),
        }
    }

    /// Find all callers of a function or method, with optional multi-hop depth.
    #[tool(
        description = "Use when asked who calls a function or method, or where it is used. Find callers of one exact function or method. Ambiguous short names \
        return qualified candidates without traversal. Evidence is confidence-ranked, \
        production-before-test, globally budgeted, and includes total coverage. depth=1 \
        (default) is direct; depth=2..5 adds ranked transitive callers. Name-only (inferred) \
        callers are not confirmed: a few are in possible_matches, include_inferred=true includes all."
    )]
    fn find_callers(&self, Parameters(p): Parameters<FindCallersParams>) -> CallToolResult {
        let branch = self.resolve_branch(p.branch.as_deref());
        let store = match self.store.lock() {
            Ok(g) => g,
            Err(_) => {
                return CallToolResult::error(vec![ContentBlock::text("store mutex poisoned")])
            }
        };
        let options = super::agent::AgentQueryOptions {
            limit: 25,
            budget_tokens: self.response_budget.min(600),
            include_inferred: p.include_inferred.unwrap_or(false),
        };
        match super::agent::find_callers(
            &*store,
            &branch,
            &p.function_name,
            p.depth.unwrap_or(1),
            options,
        ) {
            Ok(response) => CallToolResult::structured(json!(response)),
            Err(e) => CallToolResult::error(vec![ContentBlock::text(format!("query failed: {e}"))]),
        }
    }

    /// Compute the blast radius of a function before editing it.
    #[tool(
        description = "Use BEFORE editing, renaming, or removing a function or method's \
        signature or behavior — not just to answer 'who calls this?' after the fact. Returns \
        bounded observed callers within the given hop radius, ranked by confidence and production-before-test, \
        plus a risk_level (LOW/MEDIUM/HIGH/CRITICAL) based on caller count. Use the result to decide \
        how carefully to make the change and who else is affected before writing the edit. \
        Ambiguous short names return qualified candidates without traversal. depth=1 (default) is \
        direct callers; depth=2..5 adds ranked transitive callers. Name-only (inferred) callers are not \
        confirmed but raise risk_level: a few are in possible_matches, include_inferred=true includes all."
    )]
    fn pre_edit_impact(&self, Parameters(p): Parameters<FindCallersParams>) -> CallToolResult {
        let branch = self.resolve_branch(p.branch.as_deref());
        let store = match self.store.lock() {
            Ok(g) => g,
            Err(_) => {
                return CallToolResult::error(vec![ContentBlock::text("store mutex poisoned")])
            }
        };
        let options = super::agent::AgentQueryOptions {
            limit: 25,
            budget_tokens: self.response_budget.min(600),
            include_inferred: p.include_inferred.unwrap_or(false),
        };
        match super::agent::find_callers(
            &*store,
            &branch,
            &p.function_name,
            p.depth.unwrap_or(1),
            options,
        ) {
            Ok(response) => CallToolResult::structured(json!(response)),
            Err(e) => CallToolResult::error(vec![ContentBlock::text(format!("query failed: {e}"))]),
        }
    }

    /// Get a 360° view of a symbol: definition, callers, callees, and type usages.
    #[tool(
        description = "Use when you need a symbol's definition, callers, callees, and type users in one call. Get bounded context for a symbol in one call: where it's defined, \
        what calls it (callers), what it calls (callees), and which code references it as a type. \
        Use this instead of chaining lookup_symbol + find_callers separately. Name-only (inferred) edges are not confirmed: a few are in possible_matches, include_inferred=true includes all."
    )]
    fn symbol_context(&self, Parameters(p): Parameters<SymbolContextParams>) -> CallToolResult {
        let branch = self.resolve_branch(p.branch.as_deref());
        let store = match self.store.lock() {
            Ok(g) => g,
            Err(_) => {
                return CallToolResult::error(vec![ContentBlock::text("store mutex poisoned")])
            }
        };
        let options = super::agent::AgentQueryOptions {
            limit: 25,
            budget_tokens: self.response_budget.min(800),
            include_inferred: p.include_inferred.unwrap_or(false),
        };
        match super::agent::symbol_context(&*store, &branch, &p.name, options) {
            Ok(response) => CallToolResult::structured(json!(response)),
            Err(e) => CallToolResult::error(vec![ContentBlock::text(format!("query failed: {e}"))]),
        }
    }

    /// List all symbols defined in a source file, ordered by line number.
    #[tool(
        description = "Use when you need a file's outline without reading the whole file. List all functions, structs, traits, and other definitions in a source file, ordered by line number."
    )]
    fn list_definitions(&self, Parameters(p): Parameters<ListDefinitionsParams>) -> CallToolResult {
        let branch = self.resolve_branch(p.branch.as_deref());
        let store = match self.store.lock() {
            Ok(g) => g,
            Err(_) => {
                return CallToolResult::error(vec![ContentBlock::text("store mutex poisoned")])
            }
        };
        match store.list_definitions(&branch, Path::new(&p.file)) {
            Ok(nodes) => {
                let items: Vec<_> = nodes
                    .iter()
                    .map(|n| {
                        json!({
                            "kind": n.kind.to_string(),
                            "name": n.name,
                            "qualified_name": n.qualified_name,
                            "start_line": n.span.start_line,
                            "end_line": n.span.end_line,
                            "loc": n.metadata.loc,
                            "visibility": format!("{:?}", n.metadata.visibility),
                            "is_async": n.metadata.is_async,
                        })
                    })
                    .collect();
                let (items, _) = self.budget_items(items);
                CallToolResult::structured(json!(items))
            }
            Err(e) => CallToolResult::error(vec![ContentBlock::text(format!("query failed: {e}"))]),
        }
    }

    /// Aggregate counts for the branch's graph — orientation before exploring.
    #[tool(
        description = "Use when first sizing up an unfamiliar repo or checking index readiness. Get aggregate counts for the code graph: total nodes/edges plus per-kind breakdowns (how many functions, structs, calls edges, etc)."
    )]
    fn graph_stats(&self, Parameters(p): Parameters<GraphStatsParams>) -> CallToolResult {
        let branch = self.resolve_branch(p.branch.as_deref());
        let store = match self.try_lock_for_diagnostic(&branch) {
            Ok(g) => g,
            Err(busy_or_err) => return busy_or_err,
        };
        match store.graph_stats(&branch) {
            Ok(stats) => {
                let to_obj = |pairs: &[(String, u64)]| -> serde_json::Value {
                    json!(pairs
                        .iter()
                        .map(|(k, c)| json!({ "kind": k, "count": c }))
                        .collect::<Vec<_>>())
                };
                CallToolResult::structured(json!({
                    "branch": branch,
                    "total_nodes": stats.total_nodes,
                    "total_edges": stats.total_edges,
                    "nodes_by_kind": to_obj(&stats.nodes_by_kind),
                    "edges_by_kind": to_obj(&stats.edges_by_kind),
                }))
            }
            Err(e) => CallToolResult::error(vec![ContentBlock::text(format!("query failed: {e}"))]),
        }
    }

    /// Structural search over node attributes (no name needed).
    #[tool(
        description = "Use when you need symbols by shape, not name: async functions, public structs, tests, HTTP routes. Find symbols by structural attributes rather than name: kind (function/method/struct/route/...), is_async, visibility (pub/pub_crate/private), cyclomatic complexity range, and annotation/decorator (e.g. annotation='Test' finds @Test methods, 'route' finds @app.route handlers, 'derive' finds #[derive(...)]). Use kind='route' to list HTTP routes detected in the codebase (currently Express.js) — each result's 'name' is 'METHOD /path' (e.g. 'GET /users/:id'). Combine filters to answer 'all async methods', 'public structs', 'functions with complexity ≥ 10', 'all test functions', or 'all HTTP routes'. Optional name_contains narrows further (e.g. name_contains='/users' to find routes under a path prefix). Default limit=30."
    )]
    fn ast_search(&self, Parameters(p): Parameters<AstSearchParams>) -> CallToolResult {
        let branch = self.resolve_branch(p.branch.as_deref());
        let limit = p.limit.unwrap_or(30).min(200);

        let kind = p.kind.as_deref().and_then(parse_node_kind);
        // Reject an unknown kind string rather than silently ignoring it.
        if p.kind.is_some() && kind.is_none() {
            return CallToolResult::error(vec![ContentBlock::text(format!(
                "unknown kind '{}'. Valid: function, method, struct, enum, trait, \
                 interface, type_alias, property, constant, macro, annotation, \
                 enum_member, module, file, folder, route",
                p.kind.as_deref().unwrap_or("")
            ))]);
        }
        let visibility = p.visibility.as_deref().and_then(parse_visibility);
        if p.visibility.is_some() && visibility.is_none() {
            return CallToolResult::error(vec![ContentBlock::text(
                "unknown visibility. Valid: pub, pub_crate, private".to_owned(),
            )]);
        }

        let filter = AttributeFilter {
            kind,
            is_async: p.is_async,
            visibility,
            min_complexity: p.min_complexity,
            max_complexity: p.max_complexity,
            name_contains: p.name_contains.clone(),
            annotation: p.annotation.clone(),
        };

        if filter.is_empty() {
            return CallToolResult::error(vec![ContentBlock::text(
                "ast_search needs at least one filter (kind, is_async, visibility, \
                 complexity bound, name_contains, or annotation)"
                    .to_owned(),
            )]);
        }

        let store = match self.store.lock() {
            Ok(g) => g,
            Err(_) => {
                return CallToolResult::error(vec![ContentBlock::text("store mutex poisoned")])
            }
        };
        match store.search_by_attributes(&branch, &filter, limit) {
            Ok(nodes) => {
                let items: Vec<_> = nodes
                    .iter()
                    .map(|n| {
                        json!({
                            "kind": n.kind.to_string(),
                            "name": n.name,
                            "qualified_name": n.qualified_name,
                            "file": n.file.display().to_string(),
                            "start_line": n.span.start_line,
                            "visibility": format!("{:?}", n.metadata.visibility),
                            "is_async": n.metadata.is_async,
                            "complexity": n.metadata.lld.complexity,
                            "annotations": n.metadata.annotations,
                        })
                    })
                    .collect();
                let (items, truncated) = self.budget_items(items);
                CallToolResult::structured(json!({
                    "branch": branch,
                    "results": items,
                    "returned": items.len(),
                    "truncated": truncated,
                }))
            }
            Err(e) => CallToolResult::error(vec![ContentBlock::text(format!("query failed: {e}"))]),
        }
    }

    /// Compute the graph diff between two branches.
    #[tool(
        description = "Use when reviewing a branch: which symbols it adds or removes versus another branch. Show what nodes were added or removed between two branches. Useful for understanding what changed in a feature branch vs main."
    )]
    fn branch_diff_graph(&self, Parameters(p): Parameters<BranchDiffParams>) -> CallToolResult {
        let store = match self.store.lock() {
            Ok(g) => g,
            Err(_) => {
                return CallToolResult::error(vec![ContentBlock::text("store mutex poisoned")])
            }
        };
        match store.branch_diff(&p.from_branch, &p.to_branch) {
            Ok(diff) => {
                let added: Vec<_> = diff
                    .added_nodes
                    .iter()
                    .map(|n| {
                        json!({
                            "kind": n.kind.to_string(),
                            "name": n.name,
                            "file": n.file.display().to_string(),
                            "start_line": n.span.start_line,
                        })
                    })
                    .collect();

                // Resolve removed node IDs to full node objects from the from_branch.
                let from_nodes = match store.list_all_nodes(&p.from_branch) {
                    Ok(n) => n,
                    Err(e) => {
                        return CallToolResult::error(vec![ContentBlock::text(format!(
                            "failed to list nodes on from_branch: {e}"
                        ))])
                    }
                };
                let from_map: std::collections::HashMap<_, _> =
                    from_nodes.iter().map(|n| (n.id.clone(), n)).collect();
                let removed: Vec<_> = diff
                    .removed_node_ids
                    .iter()
                    .filter_map(|id| from_map.get(id))
                    .map(|n| {
                        json!({
                            "kind": n.kind.to_string(),
                            "name": n.name,
                            "file": n.file.display().to_string(),
                            "start_line": n.span.start_line,
                        })
                    })
                    .collect();

                CallToolResult::structured(json!({
                    "from": p.from_branch,
                    "to": p.to_branch,
                    "added_nodes": added,
                    "removed_nodes": removed,
                }))
            }
            Err(e) => CallToolResult::error(vec![ContentBlock::text(format!("query failed: {e}"))]),
        }
    }

    #[tool(
        description = "Use when reviewing changes between exact Git revisions. Reports changed symbols, affected callers, risk, and changed files it could not assess. Requires committed snapshots indexed by full SHA."
    )]
    async fn blast_radius(&self, Parameters(p): Parameters<BlastRadiusParams>) -> CallToolResult {
        let server = self.clone();
        match tokio::task::spawn_blocking(move || server.blast_radius_inner(p)).await {
            Ok(result) => result,
            Err(_) => CallToolResult::error(vec![ContentBlock::text("Blast radius task failed.")]),
        }
    }

    fn blast_radius_inner(&self, p: BlastRadiusParams) -> CallToolResult {
        use super::revision::{resolve_exact_revision, RevisionError};
        let resolve = |rev: &str| resolve_exact_revision(&self.repo_root, rev);
        let (base, head) = match (resolve(&p.base), resolve(&p.head)) {
            (Ok(base), Ok(head)) => (base, head),
            (Err(err @ (RevisionError::Ambiguous(_) | RevisionError::Unsupported(_))), _)
            | (_, Err(err @ (RevisionError::Ambiguous(_) | RevisionError::Unsupported(_)))) => {
                return CallToolResult::error(vec![ContentBlock::text(format!("{err}."))])
            }
            _ => {
                return CallToolResult::error(vec![ContentBlock::text(
                    "Invalid Git base or head revision.",
                )])
            }
        };
        let Ok(store) = self.store.lock() else {
            return CallToolResult::error(vec![ContentBlock::text("Graph store unavailable.")]);
        };
        let base_index = super::readiness::inspect_commit(&*store, &base, &base);
        let head_index = super::readiness::inspect_commit(&*store, &head, &head);
        if base_index.state != "ready" || head_index.state != "ready" {
            return CallToolResult::structured(json!({
                "state": "not_ready", "base": base, "head": head,
                "base_index": base_index, "head_index": head_index,
            }));
        }

        let impact = match super::impact::analyze(&*store, &base, &head, p.depth.unwrap_or(2)) {
            Ok(impact) => impact,
            Err(err) => return CallToolResult::error(vec![ContentBlock::text(err.to_string())]),
        };
        let changed = &impact.changed;
        let coverage =
            match super::coverage::Coverage::between(&self.repo_root, &base, &head, changed) {
                Ok(coverage) => coverage,
                Err(err) => {
                    return CallToolResult::error(vec![ContentBlock::text(format!(
                        "comparing changed files failed: {err}"
                    ))])
                }
            };
        // Keep MCP responses bounded while retaining exact counts.
        const MAX_ITEMS: usize = 50;
        let mut report = super::impact::report_json(
            &impact.changed[..impact.changed.len().min(MAX_ITEMS)],
            &impact.affected[..impact.affected.len().min(MAX_ITEMS)],
            &base,
            &head,
            coverage.risk(&impact),
        );
        report["coverage"] = coverage.to_json();
        report["changed_count"] = json!(impact.changed.len());
        report["affected_count"] = json!(impact.affected.len());
        report["truncated"] =
            json!(impact.changed.len() > MAX_ITEMS || impact.affected.len() > MAX_ITEMS);
        report["state"] = json!("ready");
        report["base_index"] = json!(base_index);
        report["head_index"] = json!(head_index);
        CallToolResult::structured(report)
    }

    #[tool(
        description = "Use when two branches share a merge base and you need to know whether B adds calls to declarations A changed. Experimental: joins base→head_a changes with base→head_b call edges from a partial index (unresolved calls and ignored, oversized or unsupported files are missing), can include weak name-only matches, and compiles nothing. Requires all three commits indexed by full SHA; stop active MCP sessions before indexing them with the CLI. An empty result or zero unresolved_references is not a safety verdict."
    )]
    async fn review_cross_branch(
        &self,
        Parameters(p): Parameters<super::cross_branch::surface::ReviewCrossBranchParams>,
    ) -> CallToolResult {
        let server = self.clone();
        match tokio::task::spawn_blocking(move || server.review_cross_branch_inner(&p)).await {
            Ok(result) => result,
            Err(_) => {
                CallToolResult::error(vec![ContentBlock::text("Cross-branch review task failed.")])
            }
        }
    }

    fn review_cross_branch_inner(
        &self,
        p: &super::cross_branch::surface::ReviewCrossBranchParams,
    ) -> CallToolResult {
        let Ok(store) = self.store.lock() else {
            return CallToolResult::error(vec![ContentBlock::text("Graph store unavailable.")]);
        };
        match super::cross_branch::surface::review_cross_branch(&self.repo_root, &*store, p) {
            Ok(payload) => CallToolResult::structured(payload),
            Err(err) => CallToolResult::error(vec![ContentBlock::text(err.to_string())]),
        }
    }

    /// Detect which indexed symbols are affected by current staged (or HEAD) changes.
    #[tool(
        description = "Use before committing or reviewing local edits: changed symbols, their callers, and risk. Map the current git diff (staged changes, or HEAD diff if nothing is staged) \
        to the indexed symbol graph. Returns which functions/structs were changed or deleted (`deleted: true`, \
        with the callers that still name them), their direct callers, and a risk level. Use this before committing to understand blast radius automatically."
    )]
    fn detect_changes(&self, Parameters(p): Parameters<DetectChangesParams>) -> CallToolResult {
        self.detect_changes_for(&self.resolve_branch(p.branch.as_deref()))
    }

    pub(crate) fn detect_changes_for(&self, branch: &str) -> CallToolResult {
        let changes = match working_changes(&self.repo_root) {
            Ok(Some(changes)) => changes,
            Ok(None) => {
                return CallToolResult::success(vec![ContentBlock::text(
                    "No staged or unstaged changes detected.",
                )])
            }
            Err(e) => {
                return CallToolResult::error(vec![ContentBlock::text(format!(
                    "could not read the git changes: {e:#}"
                ))])
            }
        };
        let store = match self.store.lock() {
            Ok(g) => g,
            Err(_) => {
                return CallToolResult::error(vec![ContentBlock::text("store mutex poisoned")])
            }
        };
        let symbols = match super::detect_changes::changed_symbols(&*store, branch, &changes) {
            Ok(symbols) => symbols,
            Err(e) => {
                return CallToolResult::error(vec![ContentBlock::text(format!(
                    "query failed: {e}"
                ))])
            }
        };

        let total_affected: usize = symbols.iter().map(|s| 1 + s.callers.len()).sum();
        let changed_symbols: Vec<_> = symbols.iter().map(|s| s.to_json()).collect();

        if changed_symbols.is_empty() {
            return CallToolResult::success(vec![ContentBlock::text(
                "Changed lines do not overlap with any indexed symbols.",
            )]);
        }

        let risk_level = match total_affected {
            0..=5 => "LOW",
            6..=20 => "MEDIUM",
            21..=50 => "HIGH",
            _ => "CRITICAL",
        };

        CallToolResult::structured(json!({
            "risk_level": risk_level,
            "total_affected": total_affected,
            "changed_symbols": changed_symbols,
        }))
    }

    /// Find all callees of a function/method, tracing forward through the call graph.
    #[tool(
        description = "Use when you need what a function calls (downstream). Find all functions/methods that the named function calls. \
        Inverse of find_callers — traces forward (downstream). Use depth=1..5 to walk multiple hops. \
        Returns callees grouped by hop distance, verified edges first; name-only (inferred) callees are not confirmed: a few are in possible_matches, include_inferred=true includes all. \
        Ambiguous names return candidates (use a qualified_name or node id)."
    )]
    fn find_callees(&self, Parameters(p): Parameters<FindCalleesParams>) -> CallToolResult {
        let branch = self.resolve_branch(p.branch.as_deref());
        let depth = p.depth.unwrap_or(1).max(1);
        let store = match self.store.lock() {
            Ok(g) => g,
            Err(_) => {
                return CallToolResult::error(vec![ContentBlock::text("store mutex poisoned")])
            }
        };
        let options = super::agent::AgentQueryOptions {
            limit: 100,
            include_inferred: p.include_inferred.unwrap_or(false),
            ..Default::default()
        };
        match super::agent::find_callees(&*store, &branch, &p.function_name, depth, options) {
            Ok(response) => CallToolResult::structured(json!(response)),
            Err(e) => CallToolResult::error(vec![ContentBlock::text(format!("query failed: {e}"))]),
        }
    }

    /// Find all structs/classes that implement a trait or interface.
    #[tool(
        description = "Use when you need every type that implements a trait or interface. Find all concrete types (structs, classes) that implement or inherit the named \
        trait or interface. Works for Rust traits, Java/TypeScript interfaces, and Go structural types."
    )]
    fn find_implementors(
        &self,
        Parameters(p): Parameters<FindImplementorsParams>,
    ) -> CallToolResult {
        let branch = self.resolve_branch(p.branch.as_deref());
        let store = match self.store.lock() {
            Ok(g) => g,
            Err(_) => {
                return CallToolResult::error(vec![ContentBlock::text("store mutex poisoned")])
            }
        };
        match store.find_implementors(&branch, &p.trait_name) {
            Ok(nodes) => {
                let items: Vec<_> = nodes
                    .iter()
                    .map(|n| {
                        json!({
                            "kind": n.kind.to_string(),
                            "name": n.name,
                            "qualified_name": n.qualified_name,
                            "file": n.file.display().to_string(),
                            "start_line": n.span.start_line,
                        })
                    })
                    .collect();
                let (items, truncated) = self.budget_items(items);
                CallToolResult::structured(json!({
                    "trait": p.trait_name,
                    "implementors": items,
                    "truncated": truncated,
                }))
            }
            Err(e) => CallToolResult::error(vec![ContentBlock::text(format!("query failed: {e}"))]),
        }
    }

    /// List the in-repo modules a module depends on.
    #[tool(
        description = "Use when you need which in-repo modules a module depends on. List the in-repo modules a given module depends on, resolved by following its imports to the defining module of each imported symbol. Useful for understanding internal coupling and architecture. Only intra-repo dependencies appear (external/stdlib imports are not graphed)."
    )]
    fn module_dependencies(
        &self,
        Parameters(p): Parameters<ModuleDependenciesParams>,
    ) -> CallToolResult {
        let branch = self.resolve_branch(p.branch.as_deref());
        let store = match self.store.lock() {
            Ok(g) => g,
            Err(_) => {
                return CallToolResult::error(vec![ContentBlock::text("store mutex poisoned")])
            }
        };
        match store.module_dependencies(&branch, &p.name) {
            Ok(nodes) => {
                let items: Vec<_> = nodes
                    .iter()
                    .map(|n| {
                        json!({
                            "name": n.name,
                            "file": n.file.display().to_string(),
                        })
                    })
                    .collect();
                CallToolResult::structured(json!({
                    "module": p.name,
                    "depends_on": items,
                }))
            }
            Err(e) => CallToolResult::error(vec![ContentBlock::text(format!("query failed: {e}"))]),
        }
    }

    /// Find functions/methods that use a type in their signature.
    #[tool(
        description = "Use before changing a type's fields or shape, to see which functions take or return it. Find functions/methods that reference a type as a parameter or return type (follows Uses edges). The type-level analogue of find_callers: answers 'what would break if I change type T's shape'. Returns the using functions/methods."
    )]
    fn find_type_usages(&self, Parameters(p): Parameters<FindTypeUsagesParams>) -> CallToolResult {
        let branch = self.resolve_branch(p.branch.as_deref());
        let store = match self.store.lock() {
            Ok(g) => g,
            Err(_) => {
                return CallToolResult::error(vec![ContentBlock::text("store mutex poisoned")])
            }
        };
        match store.find_type_usages(&branch, &p.name) {
            Ok(nodes) => {
                let items: Vec<_> = nodes
                    .iter()
                    .map(|n| {
                        json!({
                            "kind": n.kind.to_string(),
                            "name": n.name,
                            "qualified_name": n.qualified_name,
                            "file": n.file.display().to_string(),
                            "start_line": n.span.start_line,
                        })
                    })
                    .collect();
                let (items, truncated) = self.budget_items(items);
                CallToolResult::structured(json!({
                    "type": p.name,
                    "usages": items,
                    "truncated": truncated,
                }))
            }
            Err(e) => CallToolResult::error(vec![ContentBlock::text(format!("query failed: {e}"))]),
        }
    }

    /// Find the exact call sites (caller + line) of a function.
    #[tool(
        description = "Use when you must review or edit every call of a function, line by line. Find every call site of a function: the calling symbol AND the source line of each call. Where find_callers gives only the calling functions, this pinpoints the exact line each call happens on — useful for reviewing or editing every invocation."
    )]
    fn get_call_sites(&self, Parameters(p): Parameters<GetCallSitesParams>) -> CallToolResult {
        let branch = self.resolve_branch(p.branch.as_deref());
        let store = match self.store.lock() {
            Ok(g) => g,
            Err(_) => {
                return CallToolResult::error(vec![ContentBlock::text("store mutex poisoned")])
            }
        };
        match store.find_call_sites(&branch, &p.name) {
            Ok(sites) => {
                let items: Vec<_> = sites
                    .iter()
                    .map(|s| {
                        json!({
                            "caller": s.caller.name,
                            "caller_kind": s.caller.kind.to_string(),
                            "file": s.caller.file.display().to_string(),
                            "line": s.line,
                            "caller_start_line": s.caller.span.start_line,
                        })
                    })
                    .collect();
                let total = items.len();
                let (items, truncated) = self.budget_items(items);
                CallToolResult::structured(json!({
                    "function": p.name,
                    "call_sites": items,
                    "count": total,
                    "returned": items.len(),
                    "truncated": truncated,
                }))
            }
            Err(e) => CallToolResult::error(vec![ContentBlock::text(format!("query failed: {e}"))]),
        }
    }

    /// Find which files/modules import a given symbol.
    #[tool(
        description = "Use before renaming or moving a symbol, to see which files import it. Find which files/modules import a given symbol (follows Imports edges). Answers 'who depends on X' at the import level. Returns the importing module nodes."
    )]
    fn find_importers(&self, Parameters(p): Parameters<FindImportersParams>) -> CallToolResult {
        let branch = self.resolve_branch(p.branch.as_deref());
        let store = match self.store.lock() {
            Ok(g) => g,
            Err(_) => {
                return CallToolResult::error(vec![ContentBlock::text("store mutex poisoned")])
            }
        };
        match store.find_importers(&branch, &p.name) {
            Ok(nodes) => {
                let items: Vec<_> = nodes
                    .iter()
                    .map(|n| {
                        json!({
                            "kind": n.kind.to_string(),
                            "name": n.name,
                            "qualified_name": n.qualified_name,
                            "file": n.file.display().to_string(),
                            "start_line": n.span.start_line,
                        })
                    })
                    .collect();
                let (items, truncated) = self.budget_items(items);
                CallToolResult::structured(json!({
                    "symbol": p.name,
                    "importers": items,
                    "truncated": truncated,
                }))
            }
            Err(e) => CallToolResult::error(vec![ContentBlock::text(format!("query failed: {e}"))]),
        }
    }

    /// Map both directions of a type's relationships in one call.
    #[tool(
        description = "Use when you need a type's supertypes and subtypes together. Map a type's full relationship hierarchy in one call: supertypes (the traits/interfaces/classes it implements or extends) AND subtypes (the types that implement or extend it). Where find_implementors gives only the downward direction, this gives both. Works across Rust traits, Java/TypeScript interfaces, and inheritance chains."
    )]
    fn type_hierarchy(&self, Parameters(p): Parameters<TypeHierarchyParams>) -> CallToolResult {
        let branch = self.resolve_branch(p.branch.as_deref());
        let store = match self.store.lock() {
            Ok(g) => g,
            Err(_) => {
                return CallToolResult::error(vec![ContentBlock::text("store mutex poisoned")])
            }
        };
        match store.type_hierarchy(&branch, &p.name) {
            Ok(h) => {
                let to_items = |nodes: &[gitcortex_core::graph::Node]| -> serde_json::Value {
                    json!(nodes
                        .iter()
                        .map(|n| json!({
                            "kind": n.kind.to_string(),
                            "name": n.name,
                            "qualified_name": n.qualified_name,
                            "file": n.file.display().to_string(),
                            "start_line": n.span.start_line,
                        }))
                        .collect::<Vec<_>>())
                };
                CallToolResult::structured(json!({
                    "type": p.name,
                    "supertypes": to_items(&h.supertypes),
                    "subtypes": to_items(&h.subtypes),
                }))
            }
            Err(e) => CallToolResult::error(vec![ContentBlock::text(format!("query failed: {e}"))]),
        }
    }

    /// Find a call path between two symbols in the codebase.
    #[tool(
        description = "Use when asked how function A reaches function B across files. Find the shortest call path from one exact function to another, traversed by node ID \
        over resolved call edges (name-only inferred edges only with include_inferred). Accepts short or qualified names; ambiguous names return qualified candidates \
        instead of a path. found=false if no path exists within 6 hops."
    )]
    fn trace_path(&self, Parameters(p): Parameters<TracePathParams>) -> CallToolResult {
        let branch = self.resolve_branch(p.branch.as_deref());
        let store = match self.store.lock() {
            Ok(g) => g,
            Err(_) => {
                return CallToolResult::error(vec![ContentBlock::text("store mutex poisoned")])
            }
        };
        let options = super::agent::AgentQueryOptions {
            include_inferred: p.include_inferred.unwrap_or(false),
            ..Default::default()
        };
        match super::agent::trace_path(&*store, &branch, &p.from, &p.to, options) {
            Ok(response) => CallToolResult::structured(json!(response)),
            Err(e) => CallToolResult::error(vec![ContentBlock::text(format!("query failed: {e}"))]),
        }
    }

    /// Find all indexed symbols that overlap a line range in a file.
    #[tool(
        description = "Use when mapping a stack trace, diff hunk, or grep hit to its enclosing symbol. List all symbols (functions, structs, etc.) in a source file whose span \
        overlaps the given line range."
    )]
    fn list_symbols_in_range(
        &self,
        Parameters(p): Parameters<ListSymbolsInRangeParams>,
    ) -> CallToolResult {
        let branch = self.resolve_branch(p.branch.as_deref());
        let store = match self.store.lock() {
            Ok(g) => g,
            Err(_) => {
                return CallToolResult::error(vec![ContentBlock::text("store mutex poisoned")])
            }
        };
        let path = Path::new(&p.file);
        match store.list_symbols_in_range(&branch, path, p.start_line, p.end_line) {
            Ok(nodes) => {
                let items: Vec<_> = nodes
                    .iter()
                    .map(|n| {
                        json!({
                            "kind": n.kind.to_string(),
                            "name": n.name,
                            "qualified_name": n.qualified_name,
                            "start_line": n.span.start_line,
                            "end_line": n.span.end_line,
                            "loc": n.metadata.loc,
                        })
                    })
                    .collect();
                let (items, truncated) = self.budget_items(items);
                CallToolResult::structured(json!({
                    "file": p.file,
                    "range": { "start": p.start_line, "end": p.end_line },
                    "symbols": items,
                    "truncated": truncated,
                }))
            }
            Err(e) => CallToolResult::error(vec![ContentBlock::text(format!("query failed: {e}"))]),
        }
    }

    /// Find symbols with no callers or type references — potential dead code.
    #[tool(
        description = "Use when looking for dead code to remove. Find symbols that are never called or used as a type anywhere in the indexed \
        codebase. Names with too many same-name definitions to resolve are left out if anything references them. \
        Investigation leads only: verify source, dynamic uses, and tests before removing or renaming. \
        Pass kind='function' to restrict to functions only."
    )]
    fn find_unused_symbols(
        &self,
        Parameters(p): Parameters<FindUnusedSymbolsParams>,
    ) -> CallToolResult {
        let branch = self.resolve_branch(p.branch.as_deref());
        let kind = p.kind.as_deref().and_then(|k| match k {
            "function" => Some(NodeKind::Function),
            "method" => Some(NodeKind::Method),
            "struct" => Some(NodeKind::Struct),
            "trait" => Some(NodeKind::Trait),
            "interface" => Some(NodeKind::Interface),
            "enum" => Some(NodeKind::Enum),
            "constant" => Some(NodeKind::Constant),
            _ => None,
        });
        let store = match self.store.lock() {
            Ok(g) => g,
            Err(_) => {
                return CallToolResult::error(vec![ContentBlock::text("store mutex poisoned")])
            }
        };
        let limit = p.limit.unwrap_or(30).min(200);
        match store.find_unused_symbols(&branch, kind) {
            Ok(nodes) => {
                // Return a ranked head, not the whole list. An agent acts on the
                // first handful; dumping every unused symbol costs more tokens
                // than a grep the model would have run instead.
                let items: Vec<_> = nodes
                    .iter()
                    .take(limit)
                    .map(|n| {
                        json!({
                            "kind": n.kind.to_string(),
                            "name": n.name,
                            "qualified_name": n.qualified_name,
                            "file": n.file.display().to_string(),
                            "start_line": n.span.start_line,
                            "visibility": format!("{:?}", n.metadata.visibility),
                        })
                    })
                    .collect();
                let total = nodes.len();
                let (items, budget_trunc) = self.budget_items(items);
                CallToolResult::structured(json!({
                    "branch": branch,
                    "unused_symbols": items,
                    "count": total,
                    "returned": items.len(),
                    "truncated": total > items.len() || budget_trunc,
                }))
            }
            Err(e) => CallToolResult::error(vec![ContentBlock::text(format!("query failed: {e}"))]),
        }
    }

    /// Return a neighbourhood subgraph around a seed symbol.
    #[tool(
        description = "Use when you need one symbol's callers, callees, types, and imports in one bounded digest. Return a compact relationship digest for one exact symbol. Ambiguous \
        short names return qualified candidates without traversal. Evidence is ranked into \
        callers/callees/type/import relation buckets with total coverage counts; raw graph \
        arrays are intentionally omitted. Direction='out' downstream, 'in' upstream, or \
        'both' (default); depth defaults to 1. Name-only (inferred) edges are not confirmed: \
        a few direct ones are in possible_matches, include_inferred=true traverses all. ONE successful call is sufficient."
    )]
    fn get_subgraph(&self, Parameters(p): Parameters<GetSubgraphParams>) -> CallToolResult {
        let branch = self.resolve_branch(p.branch.as_deref());
        let store = match self.store.lock() {
            Ok(g) => g,
            Err(_) => {
                return CallToolResult::error(vec![ContentBlock::text("store mutex poisoned")])
            }
        };
        let options = super::agent::AgentQueryOptions {
            limit: p.limit.unwrap_or(20),
            budget_tokens: self.response_budget.min(800),
            include_inferred: p.include_inferred.unwrap_or(false),
        };
        match super::agent::get_subgraph(
            &*store,
            &branch,
            &p.seed_name,
            p.depth.unwrap_or(1),
            p.direction.as_deref().unwrap_or("both"),
            options,
        ) {
            Ok(response) => CallToolResult::structured(json!(response)),
            Err(e) => CallToolResult::error(vec![ContentBlock::text(format!("query failed: {e}"))]),
        }
    }

    /// Render a wiki-style markdown summary for a symbol.
    #[tool(
        description = "Use when you need a deep explanation of one symbol. Markdown wiki for a symbol: signature, doc-comment, top callers/callees. \
        name accepts a name, qualified name or node id; ambiguous names return candidates with ids. \
        Name-only (inferred) edges are omitted unless include_inferred=true. \
        Use lookup_symbol for a quick definition."
    )]
    fn wiki_symbol(&self, Parameters(p): Parameters<WikiSymbolParams>) -> CallToolResult {
        let branch = self.resolve_branch(p.branch.as_deref());
        let store = match self.store.lock() {
            Ok(g) => g,
            Err(_) => {
                return CallToolResult::error(vec![ContentBlock::text("store mutex poisoned")])
            }
        };
        let include_inferred = p.include_inferred.unwrap_or(false);
        match super::wiki::render_symbol(&*store, &branch, &p.name, include_inferred) {
            Ok(page) => CallToolResult::structured(json!({
                "status": page.status,
                "symbol": p.name,
                "branch": branch,
                "markdown": page.markdown,
                "candidates": page.candidates,
                "coverage": {
                    "confidence_mix": { "inferred_omitted": page.inferred_omitted },
                },
                "next_action": page.next_action,
            })),
            Err(e) => CallToolResult::error(vec![ContentBlock::text(format!("wiki failed: {e}"))]),
        }
    }

    /// Search the graph by name + qualified-name with deterministic ranking.
    #[tool(
        description = "Use when you know roughly what code does, or part of its name, but not where it is. Search the code graph by name or description. Returns a compact ranked \
        evidence envelope with file/line, signature, optional doc summary, and coverage counts. \
        Optional kind and file fields filter the ranked evidence before pagination. \
        Compact evidence is the default: the top 3 hits carry signature and first doc line, every hit its line span; set include_details=true for all hits. \
        Uses deterministic lexical ranking (CamelCase-aware and typo-tolerant), with the same ranking as the CLI. \
        Use offset with coverage.next_offset for stable progressive expansion. Default limit=10."
    )]
    fn search_code(&self, Parameters(p): Parameters<SearchCodeParams>) -> CallToolResult {
        let branch = self.resolve_branch(p.branch.as_deref());

        // ── Text search ───────────────────────────────────────────────────────
        let text_hits = {
            let store = match self.store.lock() {
                Ok(g) => g,
                Err(_) => {
                    return CallToolResult::error(vec![ContentBlock::text("store mutex poisoned")])
                }
            };
            match super::search::search_filtered(
                &*store,
                &branch,
                &p.query,
                p.kind.as_deref(),
                p.file.as_deref(),
            ) {
                Ok(h) => h,
                Err(e) => {
                    return CallToolResult::error(vec![ContentBlock::text(format!(
                        "search failed: {e}"
                    ))])
                }
            }
        };

        let limit = p.limit.unwrap_or(10).clamp(1, 200);
        let offset = p.offset.unwrap_or(0).min(10_000);
        let detail = if p.include_details.unwrap_or(false) {
            super::agent::SearchDetail::Full
        } else {
            super::agent::SearchDetail::Compact
        };
        let mut all_hits = text_hits;

        // Strip Section nodes — doc headings are not code symbols.
        all_hits.retain(|h| h.kind != "section");

        all_hits.sort_by(|a, b| {
            b.score
                .cmp(&a.score)
                .then_with(|| a.name.len().cmp(&b.name.len()))
                .then_with(|| a.qualified_name.cmp(&b.qualified_name))
                .then_with(|| a.id.cmp(&b.id))
        });
        all_hits = super::search::filter_hits(all_hits, p.kind.as_deref(), p.file.as_deref());

        let store = match self.store.lock() {
            Ok(g) => g,
            Err(_) => {
                return CallToolResult::error(vec![ContentBlock::text("store mutex poisoned")])
            }
        };
        match super::agent::format_search_page(
            &*store,
            &branch,
            &p.query,
            all_hits,
            false,
            offset,
            limit,
            detail,
            self.response_budget.min(600),
        ) {
            Ok(response) => CallToolResult::structured(json!(response)),
            Err(e) => {
                CallToolResult::error(vec![ContentBlock::text(format!("search failed: {e}"))])
            }
        }
    }

    /// Generate a guided tour through the repo's important symbols.
    #[tool(
        description = "Use when orienting in an unfamiliar repo or subsystem. Generate a guided tour through the codebase. Without a seed, picks the \
        highest-centrality public functions/structs to give a new contributor an entry path. \
        With a seed, BFS-walks outward from it along call edges. Returns ordered tour steps \
        with rationale per step and a rendered markdown plan. \
        Use this as a starting map. Check index readiness and verify relevant source and tests; \
        an empty tour does not establish that the repository has no relationships."
    )]
    fn start_tour(&self, Parameters(p): Parameters<StartTourParams>) -> CallToolResult {
        let branch = self.resolve_branch(p.branch.as_deref());
        let store = match self.store.lock() {
            Ok(g) => g,
            Err(_) => {
                return CallToolResult::error(vec![ContentBlock::text("store mutex poisoned")])
            }
        };
        match super::tour::generate(&*store, &branch, p.seed.as_deref(), p.limit) {
            Ok(tour) => {
                let markdown = super::tour::render_markdown(&tour);
                CallToolResult::structured(json!({
                    "branch": tour.branch,
                    "seed": tour.seed,
                    "component_count": tour.components.len(),
                    "step_count": tour.steps.len(),
                    "report": markdown,
                }))
            }
            Err(e) => CallToolResult::error(vec![ContentBlock::text(format!("tour failed: {e}"))]),
        }
    }

    /// Find high-fan-in "hub" symbols — functions or methods many callers depend on.
    #[tool(
        description = "Use when looking for over-coupled hub functions. Find high-centrality hub symbols (god nodes) — functions/methods with many \
        inbound Calls edges. Ranked by in-degree descending. Deterministic across re-runs. \
        min_in_degree default 10, limit default 20."
    )]
    fn find_god_nodes(&self, Parameters(p): Parameters<FindGodNodesParams>) -> CallToolResult {
        let branch = self.resolve_branch(p.branch.as_deref());
        let store = match self.store.lock() {
            Ok(g) => g,
            Err(_) => {
                return CallToolResult::error(vec![ContentBlock::text("store mutex poisoned")])
            }
        };
        match super::centrality::find_god_nodes(&*store, &branch, p.min_in_degree, p.limit) {
            Ok(nodes) => {
                let items: Vec<serde_json::Value> = nodes.iter().map(|n| json!(n)).collect();
                let (items, truncated) = self.budget_items(items);
                CallToolResult::structured(json!({
                    "branch": branch,
                    "count": nodes.len(),
                    "truncated": truncated,
                    "nodes": items,
                }))
            }
            Err(e) => CallToolResult::error(vec![ContentBlock::text(format!(
                "find_god_nodes failed: {e}"
            ))]),
        }
    }

    /// Detect code communities via label propagation clustering.
    #[tool(
        description = "Use when mapping a codebase's subsystems. Detect code communities via label-propagation clustering over Contains + \
        Calls edges. Returns clusters of related symbols, ranked by size. Deterministic across \
        re-runs on the same indexed graph. min_cluster_size default 3, limit default 20."
    )]
    fn find_clusters(&self, Parameters(p): Parameters<FindClustersParams>) -> CallToolResult {
        let branch = self.resolve_branch(p.branch.as_deref());
        let store = match self.store.lock() {
            Ok(g) => g,
            Err(_) => {
                return CallToolResult::error(vec![ContentBlock::text("store mutex poisoned")])
            }
        };
        match super::clustering::find_clusters(&*store, &branch, p.min_cluster_size, p.limit) {
            Ok(clusters) => {
                let items: Vec<serde_json::Value> = clusters.iter().map(|c| json!(c)).collect();
                let (items, truncated) = self.budget_items(items);
                CallToolResult::structured(json!({
                    "branch": branch,
                    "count": clusters.len(),
                    "truncated": truncated,
                    "clusters": items,
                }))
            }
            Err(e) => CallToolResult::error(vec![ContentBlock::text(format!(
                "find_clusters failed: {e}"
            ))]),
        }
    }

    /// Detect import cycles via Tarjan's SCC algorithm over `Imports` edges.
    #[tool(
        description = "Use when hunting circular imports. Detect circular import dependencies via Tarjan SCC on Imports edges. \
        Returns each cycle as a list of node IDs. Useful for spotting architectural debt. \
        Skipped when the graph has >10 000 import edges (too large). limit default 20."
    )]
    fn find_cycles(&self, Parameters(p): Parameters<FindCyclesParams>) -> CallToolResult {
        let branch = self.resolve_branch(p.branch.as_deref());
        let store = match self.store.lock() {
            Ok(g) => g,
            Err(_) => {
                return CallToolResult::error(vec![ContentBlock::text("store mutex poisoned")])
            }
        };
        use gitcortex_core::schema::EdgeKind;
        let import_edges = match store.list_edges_by_kind(&branch, EdgeKind::Imports) {
            Ok(e) => e,
            Err(e) => {
                return CallToolResult::error(vec![ContentBlock::text(format!(
                    "find_cycles: store error: {e}"
                ))])
            }
        };
        if import_edges.len() > 10_000 {
            return CallToolResult::structured(json!({
                "branch": branch,
                "skipped": true,
                "reason": "import graph too large (>10 000 edges); run on a smaller branch",
                "cycles": [],
            }));
        }
        let limit = p.limit.unwrap_or(20).min(100);
        let mut cycles = match gitcortex_core::graph::find_import_cycles(&import_edges) {
            Ok(c) => c,
            Err(e) => {
                return CallToolResult::error(vec![ContentBlock::text(format!(
                    "cycle detection failed: {e}"
                ))])
            }
        };
        let total = cycles.len();
        cycles.truncate(limit);
        CallToolResult::structured(json!({
            "branch": branch,
            "total_cycles": total,
            "truncated": total > limit,
            "cycles": cycles,
        }))
    }

    /// Composite health report: unused symbols + import cycles + hub nodes.
    #[tool(
        description = "Use when asked for a code-health overview. Generate a severity-ranked health report for the codebase. \
        Combines: unused symbol count (DEAD CODE), import cycles (CIRCULAR DEPS), \
        and hub/god nodes with high in-degree (COUPLING RISK). Returns a markdown \
        summary with counts and top offenders. ONE call replaces three separate \
        find_unused_symbols + find_cycles + find_god_nodes calls."
    )]
    fn health_report(&self, Parameters(p): Parameters<HealthReportParams>) -> CallToolResult {
        let branch = self.resolve_branch(p.branch.as_deref());

        let store = match self.try_lock_for_diagnostic(&branch) {
            Ok(g) => g,
            Err(busy_or_err) => return busy_or_err,
        };

        // ── Unused symbols ────────────────────────────────────────────────────
        let unused_count = store
            .find_unused_symbols(&branch, None)
            .map(|v| v.len())
            .unwrap_or(0);

        // ── Import cycles ─────────────────────────────────────────────────────
        let (cycle_count, top_cycles) = {
            use gitcortex_core::schema::EdgeKind;
            match store.list_edges_by_kind(&branch, EdgeKind::Imports) {
                Ok(edges) if edges.len() <= 10_000 => {
                    match gitcortex_core::graph::find_import_cycles(&edges) {
                        Ok(cycles) => {
                            let total = cycles.len();
                            let top: Vec<_> = cycles.into_iter().take(5).collect();
                            (total, top)
                        }
                        Err(_) => (0, vec![]),
                    }
                }
                _ => (0, vec![]),
            }
        };

        // ── God nodes (coupling hubs) ─────────────────────────────────────────
        let (god_count, top_gods) =
            match super::centrality::find_god_nodes(&*store, &branch, Some(5), Some(10)) {
                Ok(nodes) => {
                    let total = nodes.len();
                    let top: Vec<_> = nodes
                        .iter()
                        .take(5)
                        .map(|n| {
                            json!({
                                "name": n.name,
                                "file": n.file.clone(),
                                "in_degree": n.in_degree,
                            })
                        })
                        .collect();
                    (total, top)
                }
                Err(_) => (0, vec![]),
            };
        drop(store);

        // ── Severity ──────────────────────────────────────────────────────────
        let severity = if cycle_count > 0 || god_count > 5 {
            "HIGH"
        } else if unused_count > 20 || god_count > 0 {
            "MEDIUM"
        } else {
            "LOW"
        };

        // ── Markdown report ───────────────────────────────────────────────────
        let mut md = format!("# Codebase Health Report — `{branch}`\n\n");
        md.push_str(&format!("**Overall severity: {severity}**\n\n"));
        md.push_str("| Check | Count | Severity |\n|-------|-------|----------|\n");
        md.push_str(&format!(
            "| Dead code (unused symbols) | {unused_count} | {} |\n",
            if unused_count > 20 {
                "⚠ MEDIUM"
            } else {
                "✓ LOW"
            }
        ));
        md.push_str(&format!(
            "| Circular imports | {cycle_count} | {} |\n",
            if cycle_count > 0 {
                "🔴 HIGH"
            } else {
                "✓ NONE"
            }
        ));
        md.push_str(&format!(
            "| Hub nodes (in-degree ≥ 5) | {god_count} | {} |\n\n",
            if god_count > 5 {
                "🔴 HIGH"
            } else if god_count > 0 {
                "⚠ MEDIUM"
            } else {
                "✓ LOW"
            }
        ));

        if !top_cycles.is_empty() {
            md.push_str("## Top Import Cycles\n");
            for (i, cycle) in top_cycles.iter().take(5).enumerate() {
                md.push_str(&format!("{}. {cycle:?}\n", i + 1));
            }
            md.push('\n');
        }

        if !top_gods.is_empty() {
            md.push_str("## Top Hub Nodes\n");
            for g in &top_gods {
                md.push_str(&format!(
                    "- **{}** ({} callers) — {}\n",
                    g["name"].as_str().unwrap_or("?"),
                    g["in_degree"],
                    g["file"].as_str().unwrap_or("?"),
                ));
            }
            md.push('\n');
        }

        CallToolResult::structured(json!({
            "branch": branch,
            "severity": severity,
            "unused_count": unused_count,
            "cycle_count": cycle_count,
            "god_node_count": god_count,
            "top_cycles": top_cycles,
            "top_god_nodes": top_gods,
            "report": md,
        }))
    }

    /// Single-entry dispatch — one schema instead of fifteen.
    ///
    /// Prefer this tool to keep per-turn schema overhead low. All individual
    /// tools remain available for direct use; this is an additive alias.
    #[tool(description = "Compact dispatch; text set from guidance::DISPATCH_ACTIONS.")]
    async fn gcx(&self, Parameters(p): Parameters<GcxDispatchParams>) -> CallToolResult {
        let branch_val = p
            .params
            .get("branch")
            .and_then(|v| v.as_str())
            .map(|s| s.to_owned());

        // Helper: extract a string field from params.
        macro_rules! str_field {
            ($key:expr) => {
                match p.params.get($key).and_then(|v| v.as_str()) {
                    Some(s) => s.to_owned(),
                    None => {
                        return CallToolResult::error(vec![ContentBlock::text(format!(
                            "gcx dispatch: params.{} is required for action={}",
                            $key, p.action
                        ))])
                    }
                }
            };
        }

        let result = match p.action.as_str() {
            "plan_query" => self.plan_query(Parameters(PlanQueryParams {
                question: str_field!("question"),
            })),
            "answer_query" => self.answer_query(Parameters(AnswerQueryParams {
                question: str_field!("question"),
                depth: p
                    .params
                    .get("depth")
                    .and_then(|v| v.as_u64())
                    .map(|n| n as u8),
                include_inferred: p.params.get("include_inferred").and_then(|v| v.as_bool()),
                branch: branch_val,
            })),
            "lookup_symbol" => self.lookup_symbol(Parameters(LookupSymbolParams {
                name: str_field!("name"),
                fuzzy: p.params.get("fuzzy").and_then(|v| v.as_bool()),
                branch: branch_val,
            })),
            "find_callers" => self.find_callers(Parameters(FindCallersParams {
                function_name: str_field!("function_name"),
                depth: p
                    .params
                    .get("depth")
                    .and_then(|v| v.as_u64())
                    .map(|n| n as u8),
                include_inferred: p.params.get("include_inferred").and_then(|v| v.as_bool()),
                branch: branch_val,
            })),
            "blast_radius" => {
                let Ok(params) = serde_json::from_value(json!(p.params)) else {
                    return CallToolResult::error(vec![ContentBlock::text(
                        "blast_radius requires string base and head revisions and optional integer depth (0–255).",
                    )]);
                };
                self.blast_radius(Parameters(params)).await
            }
            "review_cross_branch" => match serde_json::from_value(json!(p.params)) {
                Ok(params) => self.review_cross_branch(Parameters(params)).await,
                Err(err) => {
                    return CallToolResult::error(vec![ContentBlock::text(format!(
                    "review_cross_branch requires string base, head_a and head_b revisions: {err}"
                ))])
                }
            },
            "pre_edit_impact" => self.pre_edit_impact(Parameters(FindCallersParams {
                function_name: str_field!("function_name"),
                depth: p
                    .params
                    .get("depth")
                    .and_then(|v| v.as_u64())
                    .map(|n| n as u8),
                include_inferred: p.params.get("include_inferred").and_then(|v| v.as_bool()),
                branch: branch_val,
            })),
            "find_callees" => self.find_callees(Parameters(FindCalleesParams {
                function_name: str_field!("function_name"),
                depth: p
                    .params
                    .get("depth")
                    .and_then(|v| v.as_u64())
                    .map(|n| n as u8),
                include_inferred: p.params.get("include_inferred").and_then(|v| v.as_bool()),
                branch: branch_val,
            })),
            "find_unused_symbols" => {
                self.find_unused_symbols(Parameters(FindUnusedSymbolsParams {
                    kind: p
                        .params
                        .get("kind")
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_owned()),
                    limit: p
                        .params
                        .get("limit")
                        .and_then(|v| v.as_u64())
                        .map(|n| n as usize),
                    branch: branch_val,
                }))
            }
            "get_subgraph" => self.get_subgraph(Parameters(GetSubgraphParams {
                seed_name: str_field!("seed_name"),
                depth: p
                    .params
                    .get("depth")
                    .and_then(|v| v.as_u64())
                    .map(|n| n as u8),
                direction: p
                    .params
                    .get("direction")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_owned()),
                limit: p
                    .params
                    .get("limit")
                    .and_then(|v| v.as_u64())
                    .map(|n| n as usize),
                include_inferred: p.params.get("include_inferred").and_then(|v| v.as_bool()),
                branch: branch_val,
            })),
            "search_code" => self.search_code(Parameters(SearchCodeParams {
                query: str_field!("query"),
                kind: p
                    .params
                    .get("kind")
                    .and_then(|v| v.as_str())
                    .map(str::to_owned),
                file: p
                    .params
                    .get("file")
                    .and_then(|v| v.as_str())
                    .map(str::to_owned),
                limit: p
                    .params
                    .get("limit")
                    .and_then(|v| v.as_u64())
                    .map(|n| n as usize),
                offset: p
                    .params
                    .get("offset")
                    .and_then(|v| v.as_u64())
                    .map(|n| n as usize),
                include_details: p.params.get("include_details").and_then(|v| v.as_bool()),
                branch: branch_val,
            })),
            "start_tour" => self.start_tour(Parameters(StartTourParams {
                seed: p
                    .params
                    .get("seed")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_owned()),
                limit: p
                    .params
                    .get("limit")
                    .and_then(|v| v.as_u64())
                    .map(|n| n as usize),
                branch: branch_val,
            })),
            "wiki_symbol" => self.wiki_symbol(Parameters(WikiSymbolParams {
                name: str_field!("name"),
                include_inferred: p.params.get("include_inferred").and_then(|v| v.as_bool()),
                branch: branch_val,
            })),
            "trace_path" => self.trace_path(Parameters(TracePathParams {
                from: p
                    .params
                    .get("from")
                    .or_else(|| p.params.get("src"))
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_owned())
                    .unwrap_or_default(),
                to: p
                    .params
                    .get("to")
                    .or_else(|| p.params.get("dst"))
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_owned())
                    .unwrap_or_default(),
                include_inferred: p.params.get("include_inferred").and_then(|v| v.as_bool()),
                branch: branch_val,
            })),
            "list_definitions" => self.list_definitions(Parameters(ListDefinitionsParams {
                file: str_field!("file"),
                branch: branch_val,
            })),
            "symbol_context" => self.symbol_context(Parameters(SymbolContextParams {
                name: str_field!("name"),
                include_inferred: p.params.get("include_inferred").and_then(|v| v.as_bool()),
                branch: branch_val,
            })),
            "graph_stats" => self.graph_stats(Parameters(GraphStatsParams { branch: branch_val })),
            "type_hierarchy" => self.type_hierarchy(Parameters(TypeHierarchyParams {
                name: str_field!("name"),
                branch: branch_val,
            })),
            "find_importers" => self.find_importers(Parameters(FindImportersParams {
                name: str_field!("name"),
                branch: branch_val,
            })),
            "get_call_sites" => self.get_call_sites(Parameters(GetCallSitesParams {
                name: str_field!("name"),
                branch: branch_val,
            })),
            "find_type_usages" => self.find_type_usages(Parameters(FindTypeUsagesParams {
                name: str_field!("name"),
                branch: branch_val,
            })),
            "module_dependencies" => {
                self.module_dependencies(Parameters(ModuleDependenciesParams {
                    name: str_field!("name"),
                    branch: branch_val,
                }))
            }
            "ast_search" => self.ast_search(Parameters(AstSearchParams {
                kind: p
                    .params
                    .get("kind")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_owned()),
                is_async: p.params.get("is_async").and_then(|v| v.as_bool()),
                visibility: p
                    .params
                    .get("visibility")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_owned()),
                min_complexity: p
                    .params
                    .get("min_complexity")
                    .and_then(|v| v.as_u64())
                    .map(|n| n as u32),
                max_complexity: p
                    .params
                    .get("max_complexity")
                    .and_then(|v| v.as_u64())
                    .map(|n| n as u32),
                name_contains: p
                    .params
                    .get("name_contains")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_owned()),
                annotation: p
                    .params
                    .get("annotation")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_owned()),
                limit: p
                    .params
                    .get("limit")
                    .and_then(|v| v.as_u64())
                    .map(|n| n as usize),
                branch: branch_val,
            })),
            "list_symbols_in_range" => {
                self.list_symbols_in_range(Parameters(ListSymbolsInRangeParams {
                    file: str_field!("file"),
                    start_line: p
                        .params
                        .get("start_line")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(1) as u32,
                    end_line: p
                        .params
                        .get("end_line")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(u32::MAX as u64) as u32,
                    branch: branch_val,
                }))
            }
            "find_god_nodes" => self.find_god_nodes(Parameters(FindGodNodesParams {
                min_in_degree: p
                    .params
                    .get("min_in_degree")
                    .and_then(|v| v.as_u64())
                    .map(|n| n as u32),
                limit: p
                    .params
                    .get("limit")
                    .and_then(|v| v.as_u64())
                    .map(|n| n as usize),
                branch: branch_val,
            })),
            "find_clusters" => self.find_clusters(Parameters(FindClustersParams {
                min_cluster_size: p
                    .params
                    .get("min_cluster_size")
                    .and_then(|v| v.as_u64())
                    .map(|n| n as usize),
                limit: p
                    .params
                    .get("limit")
                    .and_then(|v| v.as_u64())
                    .map(|n| n as usize),
                branch: branch_val,
            })),
            "find_cycles" => self.find_cycles(Parameters(FindCyclesParams {
                limit: p
                    .params
                    .get("limit")
                    .and_then(|v| v.as_u64())
                    .map(|n| n as usize),
                branch: branch_val,
            })),
            "health_report" => {
                self.health_report(Parameters(HealthReportParams { branch: branch_val }))
            }
            other => {
                return CallToolResult::error(vec![ContentBlock::text(format!(
                    "gcx dispatch: unknown action '{other}'. Valid: {}",
                    super::guidance::dispatch_action_names()
                ))])
            }
        };
        result
    }
}

// ── Prompt implementations ────────────────────────────────────────────────────

#[prompt_router]
impl GitCortexServer {
    /// Analyse the blast radius of changed files before committing.
    /// Walks the call graph from changed symbols to find all downstream callers
    /// and produces a risk assessment (LOW / MEDIUM / HIGH / CRITICAL).
    #[prompt(
        name = "detect_impact",
        description = "Pre-commit impact analysis — maps changed files to affected callers and scores risk"
    )]
    fn detect_impact(&self, Parameters(p): Parameters<DetectImpactParams>) -> GetPromptResult {
        let branch = self.resolve_branch(p.branch.as_deref());
        let files = p.changed_files.trim().to_owned();

        let user_msg = format!(
            r#"I am about to commit changes to these files on branch `{branch}`:

{files}

Please analyse the blast radius of these changes using the GitCortex knowledge graph:

1. For each changed file call `list_definitions` to identify which symbols were likely touched.
2. For each key function or struct, call `find_callers` to find direct callers.
3. Repeat `find_callers` one level deeper for any HIGH-traffic callers.
4. Summarise your findings as:
   - **Changed symbols**: list each modified function/struct with its file and line.
   - **Direct callers**: who calls the changed code.
   - **Transitive callers**: notable callers two hops away.
   - **Risk level**: LOW / MEDIUM / HIGH / CRITICAL with a one-line justification.
   - **Recommended actions**: tests to run, reviewers to notify, docs to update.
"#
        );

        GetPromptResult::new(vec![PromptMessage::new_text(Role::User, user_msg)])
            .with_description("Impact analysis of staged changes using the call graph")
    }

    /// Generate a Mermaid architecture diagram from the knowledge graph.
    /// Summarises modules, key structs/traits, and their relationships.
    #[prompt(
        name = "generate_map",
        description = "Architecture documentation — produces a Mermaid diagram of modules, types, and key relationships"
    )]
    fn generate_map(&self, Parameters(p): Parameters<GenerateMapParams>) -> GetPromptResult {
        let branch = self.resolve_branch(p.branch.as_deref());

        let user_msg = format!(
            r#"Generate an architecture map of this codebase on branch `{branch}` using GitCortex.

Steps:
1. Call `list_definitions` on each major source file to collect modules, structs, traits, and functions.
2. Call `find_callers` on the top-level entry points to understand key execution flows.
3. Call `lookup_symbol` on core traits to find all their implementors.

Then produce:

## Architecture Overview
A prose summary (3–5 sentences) of what this codebase does and how it is structured.

## Module Map
```mermaid
graph TD
  %% Add nodes for each module/crate and edges for depends-on relationships
```

## Key Types
A table: | Type | Kind | Responsibility | Implemented by |

## Core Flows
Numbered list of the 2–4 most important execution paths (entry point → key functions → output).

## Dependency Notes
Any circular dependencies, large fan-outs, or architectural concerns visible in the graph.
"#
        );

        GetPromptResult::new(vec![PromptMessage::new_text(Role::User, user_msg)]).with_description(
            "Architecture documentation with Mermaid diagram from the knowledge graph",
        )
    }
}

impl GitCortexServer {
    async fn call_tool_observed(
        &self,
        mut request: rmcp::model::CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, rmcp::ErrorData> {
        use std::sync::atomic::Ordering;

        // Apply the same contract to compact dispatch and individual tools.
        let compact = request.name == "gcx";
        let arguments = request.arguments.get_or_insert_with(Default::default);
        let action = if compact {
            arguments
                .get("action")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_owned()
        } else {
            request.name.to_string()
        };
        if matches!(
            action.as_str(),
            "plan_query" | "blast_radius" | "review_cross_branch"
        ) || action.is_empty()
        {
            let tcc = rmcp::handler::server::tool::ToolCallContext::new(self, request, context);
            return self.active_tool_router().call(tcc).await;
        }
        let params = if compact {
            arguments
                .entry("params")
                .or_insert_with(|| json!({}))
                .as_object_mut()
        } else {
            Some(arguments)
        };
        let Some(params) = params else {
            return Err(rmcp::ErrorData::invalid_params(
                "params must be an object",
                None,
            ));
        };
        if params
            .get("branch")
            .is_some_and(|v| !v.is_null() && !v.is_string())
        {
            return Err(rmcp::ErrorData::invalid_params(
                "branch must be a string",
                None,
            ));
        }
        let branch = self.resolve_branch(params.get("branch").and_then(|v| v.as_str()));
        // Pin branch once per request so a checkout cannot change the scope
        // between readiness checking and the inner tool's branch resolution.
        params.insert("branch".to_owned(), json!(branch));
        let scopes = if action == "branch_diff_graph" {
            ["from_branch", "to_branch"]
                .iter()
                .filter_map(|key| params.get(*key).and_then(|v| v.as_str()).map(str::to_owned))
                .collect::<Vec<_>>()
        } else {
            vec![branch]
        };
        let diagnostic = matches!(action.as_str(), "graph_stats" | "health_report");
        // Readiness runs git and waits on the store: keep it off async workers.
        // Diagnostics never block on a contended store mutex.
        let inspect = || async {
            let server = self.clone();
            let scopes = scopes.clone();
            tokio::task::spawn_blocking(move || server.readiness_scopes_inner(&scopes, diagnostic))
                .await
                .map_err(|_| rmcp::ErrorData::internal_error("readiness task panicked", None))?
        };
        let before = inspect().await?;
        let generation = self.graph_revision.load(Ordering::Acquire);
        let safety_sensitive = matches!(action.as_str(), "find_unused_symbols" | "detect_changes");
        // An outdated graph still answers, like `unverified`: its evidence is
        // incomplete but not absent.
        let blocked = !diagnostic
            && before.iter().any(|scope| {
                let outdated = super::derivation::is_outdated(scope);
                (matches!(
                    scope.state,
                    "missing" | "stale" | "unavailable" | "degraded" | "indexing"
                ) && !outdated)
                    || (safety_sensitive && (scope.state == "unverified" || outdated))
            });
        let index = if before.len() == 1 {
            json!(before[0])
        } else {
            json!({"scopes": before})
        };
        // Diagnostics stay non-errors, but cannot read a store held by an apply.
        let store_busy = (self.is_applying_index()
            && before.iter().any(|scope| scope.state == "indexing"))
            || (diagnostic
                && before.iter().any(|scope| {
                    scope.state == "indexing"
                        && scope.next_action
                            == "A branch index is being written to the graph; retry shortly."
                }));
        let mutation_unavailable = before.iter().find(|scope| scope.mutation_unavailable());
        if blocked || (diagnostic && (store_busy || mutation_unavailable.is_some())) {
            self.index_memo.reset();
            let blocking_state = before
                .iter()
                .map(|scope| scope.state)
                .find(|state| *state != "ready")
                .unwrap_or("unavailable");
            let mut payload = serde_json::Map::from_iter([
                ("status".to_owned(), json!("index_not_ready")),
                ("index".to_owned(), index),
                (
                    "message".to_owned(),
                    json!(mutation_unavailable.map_or(
                        "Graph coverage cannot support this query. Empty or stale evidence does not establish that there are no dependencies. Inspect source and relevant tests.",
                        |scope| scope.next_action.as_str(),
                    )),
                ),
            ]);
            if let Some(next) = super::guidance::teaching_hint(&action, &payload, blocking_state) {
                payload.insert("next".to_owned(), json!(next));
            }
            let payload = serde_json::Value::Object(payload);
            return Ok(if blocked {
                CallToolResult::structured_error(payload)
            } else {
                CallToolResult::structured(payload)
            });
        }
        #[cfg(test)]
        if let Some(run) = self.mid_call.lock().expect("mid call").take() {
            run();
        }
        let cancelled = context.ct.clone();
        let tcc = rmcp::handler::server::tool::ToolCallContext::new(self, request, context);
        let mut result = self.active_tool_router().call(tcc).await?;
        if diagnostic
            && result
                .structured_content
                .as_ref()
                .and_then(|v| v.get("status"))
                .and_then(|v| v.as_str())
                == Some("index_not_ready")
        {
            self.index_memo.reset();
            return Ok(result);
        }
        let after = inspect().await?;
        if before != after || generation != self.graph_revision.load(Ordering::Acquire) {
            self.index_memo.reset();
            return Ok(CallToolResult::structured_error(json!({
                "status": "index_changed", "index": index,
                "message": "Checkout or graph changed during the query; retry before relying on this evidence."
            })));
        }
        // MCP structuredContent is an object. Keep legacy list payloads under
        // items and synchronize text fallback with the exact same envelope.
        let mut data = match result.structured_content.take() {
            Some(serde_json::Value::Object(object)) => object,
            Some(value) => serde_json::Map::from_iter([("items".to_owned(), value)]),
            None => serde_json::Map::from_iter([("content".to_owned(), json!(result.content))]),
        };
        let unverified = before.iter().any(|scope| scope.state == "unverified");
        let outdated = before.iter().any(super::derivation::is_outdated);
        if unverified || outdated {
            let (warning, answer) = if outdated {
                let rebuilding = before
                    .iter()
                    .any(|scope| scope.next_action == super::derivation::REBUILDING_ACTION);
                (
                    if rebuilding {
                        super::derivation::REBUILDING_WARNING
                    } else {
                        super::derivation::WARNING
                    },
                    "Observed graph evidence only; the graph was built by an older extractor.",
                )
            } else if let Some(scope) = before
                .iter()
                .find(|scope| super::unindexed::is_incomplete(scope))
            {
                (
                    scope.next_action.as_str(),
                    "Observed graph evidence only; some files are missing from the graph.",
                )
            } else {
                (
                    "Working-tree evidence is unverified. Missing relationships do not establish safety; inspect source and relevant tests.",
                    "Observed graph evidence only; working-tree coverage is unverified.",
                )
            };
            data.insert("evidence_complete".to_owned(), json!(false));
            data.insert("warning".to_owned(), json!(warning));
            if data.contains_key("risk_level") {
                data.insert("risk_level".to_owned(), json!("UNKNOWN"));
                let note = super::agent::omitted_note(super::guidance::omitted_inferred(&data));
                data.insert("answer".to_owned(), json!(format!("{answer}{note}")));
            }
        }
        if super::guidance::hides_inferred(&data) {
            data.insert("evidence_complete".to_owned(), json!(false));
        }
        let effective_state = if unverified {
            "unverified"
        } else {
            before
                .iter()
                .map(|scope| scope.state)
                .find(|state| *state != "ready")
                .unwrap_or("ready")
        };
        // Diagnostics keep the full block: the daemon readiness probe reads it.
        let compactable = effective_state == "ready" && !diagnostic && result.is_error != Some(true)
            // A cancelled response is never delivered, so the client has not seen this block.
            && !cancelled.is_cancelled();
        data.insert(
            "index".to_owned(),
            self.index_memo.apply(index, compactable),
        );
        data.insert("graph_generation".to_owned(), json!(generation));
        if result.is_error != Some(true) {
            if !data.contains_key("next") {
                if let Some(next) = super::guidance::teaching_hint(&action, &data, effective_state)
                {
                    data.insert("next".to_owned(), json!(next));
                }
            }
            if let Some(budget_tokens) = self.agent_envelope_budget(&action, &data) {
                super::agent::enforce_envelope_budget(&mut data, budget_tokens, 0);
            }
        }
        let data = serde_json::Value::Object(data);
        result.content = vec![ContentBlock::text(data.to_string())];
        result.structured_content = Some(data);
        Ok(result)
    }

    fn agent_envelope_budget(
        &self,
        action: &str,
        data: &serde_json::Map<String, serde_json::Value>,
    ) -> Option<usize> {
        match action {
            "find_callers" | "pre_edit_impact" | "search_code" => {
                Some(self.response_budget.min(600))
            }
            "find_callees" => Some(self.response_budget),
            "get_subgraph" => Some(self.response_budget.min(800)),
            "symbol_context" => Some(self.response_budget.min(800)),
            "answer_query" => {
                if data.contains_key("risk_level") {
                    Some(self.response_budget.min(600))
                } else if (data.contains_key("used_by")
                    && data.contains_key("callers")
                    && data.contains_key("callees"))
                    || data.contains_key("relation_counts")
                {
                    Some(self.response_budget.min(800))
                } else if data.contains_key("semantic_available") {
                    Some(self.response_budget.min(600))
                } else if data.contains_key("hops") {
                    Some(self.response_budget)
                } else {
                    None
                }
            }
            _ => None,
        }
    }
}

// ── Combined ServerHandler (tools + prompts) ──────────────────────────────────

#[tool_handler(router = self.active_tool_router())]
#[prompt_handler(router = Self::prompt_router())]
impl rmcp::ServerHandler for GitCortexServer {
    async fn call_tool(
        &self,
        request: rmcp::model::CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, rmcp::ErrorData> {
        if !self.audit.enabled() {
            return self.call_tool_observed(request, context).await;
        }
        let started = std::time::Instant::now();
        let action = if request.name == "gcx" {
            request
                .arguments
                .as_ref()
                .and_then(|args| args.get("action"))
                .and_then(|value| value.as_str())
                .unwrap_or("")
        } else {
            request.name.as_ref()
        };
        // Only record advertised action names; unknown input may contain secrets.
        let action = if self.audit_actions.contains(action) {
            action.to_owned()
        } else {
            "unknown".to_owned()
        };
        let result = self.call_tool_observed(request, context).await;
        self.audit
            .record(&action, self.compact, started.elapsed(), &result);
        result
    }

    fn get_tool(&self, name: &str) -> Option<rmcp::model::Tool> {
        self.active_tool_router().get(name).cloned()
    }

    fn get_info(&self) -> rmcp::model::ServerInfo {
        rmcp::model::ServerInfo::new(
            rmcp::model::ServerCapabilities::builder()
                .enable_tools()
                .enable_prompts()
                .build(),
        )
        .with_server_info(rmcp::model::Implementation::new(
            "gitcortex",
            env!("CARGO_PKG_VERSION"),
        ))
        .with_instructions(super::guidance::server_instructions(self.compact))
    }
}

#[cfg(test)]
mod contract_tests {
    use std::path::PathBuf;

    use gitcortex_core::{
        graph::{Edge, GraphDiff, Node, NodeId, NodeMetadata, Span},
        schema::{EdgeKind, NodeKind},
        store::GraphStore,
    };
    use rmcp::handler::server::wrapper::Parameters;

    use super::{AnswerQueryParams, GitCortexServer};

    fn function(name: &str, file: &str) -> Node {
        Node {
            id: NodeId::stable(&format!("test:{file}:{name}")),
            kind: NodeKind::Function,
            name: name.to_owned(),
            qualified_name: format!("crate::{name}"),
            file: PathBuf::from(file),
            span: Span {
                start_line: 1,
                end_line: 1,
            },
            metadata: NodeMetadata::default(),
        }
    }

    #[test]
    fn compact_mode_exposes_exactly_one_dispatch_tool() {
        let names: Vec<String> = GitCortexServer::tool_router_for_mode(true)
            .into_iter()
            .map(|route| route.attr.name.into_owned())
            .collect();
        assert_eq!(names, vec!["gcx"]);
    }

    #[test]
    fn compact_dispatch_schema_declares_params_as_object() {
        let router = GitCortexServer::tool_router_for_mode(true);
        let tool = router.get("gcx").expect("gcx tool");
        let schema = serde_json::to_value(&tool.input_schema).expect("serialize schema");
        assert_eq!(schema["properties"]["params"]["type"], "object");
    }

    #[test]
    fn compact_dispatch_advertises_progressive_search_controls() {
        let router = GitCortexServer::tool_router_for_mode(true);
        let description = router
            .get("gcx")
            .and_then(|tool| tool.description.as_deref())
            .unwrap_or("");
        for field in ["offset", "kind", "file", "include_details"] {
            assert!(
                description.contains(field),
                "compact gcx description omitted {field}: {description}"
            );
        }
    }

    #[test]
    fn search_contract_advertises_cli_parity_and_stable_lexical_pages() {
        let router = GitCortexServer::tool_router_for_mode(false);
        let description = router
            .get("search_code")
            .and_then(|tool| tool.description.as_deref())
            .unwrap_or("");
        assert!(description.contains("deterministic lexical ranking"));
        assert!(description.contains("same ranking as the CLI"));
        assert!(!description.contains("semantic vector"));
    }

    #[test]
    fn typed_question_planner_is_available_through_both_tool_modes() {
        let full = GitCortexServer::tool_router_for_mode(false);
        assert!(full.get("plan_query").is_some());
        assert!(full.get("answer_query").is_some());

        let compact = GitCortexServer::tool_router_for_mode(true);
        let dispatch = compact.get("gcx").expect("gcx tool");
        assert!(dispatch
            .description
            .as_deref()
            .unwrap_or("")
            .contains("plan_query"));
        assert!(dispatch
            .description
            .as_deref()
            .unwrap_or("")
            .contains("answer_query"));
    }

    #[test]
    fn answer_query_executes_only_the_typed_read_only_plan() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut store = gitcortex_store::kuzu::KuzuGraphStore::open(tmp.path()).expect("store");
        let caller = function("caller", "caller.rs");
        let callee = function("callee", "callee.rs");
        let mut repository = function("Repository", "repository.rs");
        repository.kind = NodeKind::Trait;
        let mut implementation = function("SqlRepository", "sql_repository.rs");
        implementation.kind = NodeKind::Struct;
        let mut user = function("User", "user.rs");
        user.kind = NodeKind::Struct;
        let usage = function("save_user", "service.rs");
        let mut other_caller = function("caller", "other_caller.rs");
        other_caller.qualified_name = "crate::other::caller".to_owned();
        let other_callee = function("wrong_callee", "wrong_callee.rs");
        let mut other_repository = function("Repository", "other_repository.rs");
        other_repository.kind = NodeKind::Trait;
        other_repository.qualified_name = "crate::other::Repository".to_owned();
        let mut other_implementation = function("WrongRepository", "wrong_repository.rs");
        other_implementation.kind = NodeKind::Struct;
        let mut other_user = function("User", "other_user.rs");
        other_user.kind = NodeKind::Struct;
        other_user.qualified_name = "crate::other::User".to_owned();
        let other_usage = function("wrong_user_usage", "wrong_service.rs");
        store
            .apply_diff(
                "main",
                &GraphDiff {
                    added_nodes: vec![
                        caller.clone(),
                        callee.clone(),
                        repository.clone(),
                        implementation.clone(),
                        user.clone(),
                        usage.clone(),
                        other_caller.clone(),
                        other_callee.clone(),
                        other_repository.clone(),
                        other_implementation.clone(),
                        other_user.clone(),
                        other_usage.clone(),
                    ],
                    added_edges: vec![
                        Edge::call(caller.id, callee.id, 7),
                        Edge::new(implementation.id, repository.id, EdgeKind::Implements),
                        Edge::new(usage.id, user.id, EdgeKind::Uses),
                        Edge::call(other_caller.id, other_callee.id, 9),
                        Edge::new(
                            other_implementation.id,
                            other_repository.id,
                            EdgeKind::Implements,
                        ),
                        Edge::new(other_usage.id, other_user.id, EdgeKind::Uses),
                    ],
                    ..GraphDiff::default()
                },
            )
            .expect("apply graph");
        let server = GitCortexServer::with_store(tmp.path(), false, store).expect("server");

        let result = server.answer_query(Parameters(AnswerQueryParams {
            question: "Who calls callee?".to_owned(),
            depth: None,
            include_inferred: None,
            branch: Some("main".to_owned()),
        }));
        let output = result.structured_content.expect("structured answer");
        assert_eq!(output["status"], "ok");
        assert_eq!(output["evidence"][0]["symbol"], "caller");

        let definition = server.answer_query(Parameters(AnswerQueryParams {
            question: "Where is crate::callee defined?".to_owned(),
            depth: None,
            include_inferred: None,
            branch: Some("main".to_owned()),
        }));
        let output = definition
            .structured_content
            .expect("qualified definition answer");
        assert_eq!(output[0]["name"], "callee");
        assert_eq!(output[0]["qualified_name"], "crate::callee");

        let callees = server.answer_query(Parameters(AnswerQueryParams {
            question: "What does crate::caller call?".to_owned(),
            depth: None,
            include_inferred: None,
            branch: Some("main".to_owned()),
        }));
        let output = callees.structured_content.expect("qualified callees");
        assert_eq!(output["hops"][0]["callees"][0]["name"], "callee");
        assert_eq!(
            output["hops"][0]["callees"].as_array().map(Vec::len),
            Some(1)
        );

        let implementors = server.answer_query(Parameters(AnswerQueryParams {
            question: "What implements crate::Repository?".to_owned(),
            depth: None,
            include_inferred: None,
            branch: Some("main".to_owned()),
        }));
        let output = implementors
            .structured_content
            .expect("qualified implementors");
        assert_eq!(output["implementors"][0]["name"], "SqlRepository");
        assert_eq!(output["implementors"].as_array().map(Vec::len), Some(1));

        let usages = server.answer_query(Parameters(AnswerQueryParams {
            question: "Where is the type crate::User used?".to_owned(),
            depth: None,
            include_inferred: None,
            branch: Some("main".to_owned()),
        }));
        let output = usages.structured_content.expect("qualified type usages");
        assert_eq!(output["usages"][0]["name"], "save_user");
        assert_eq!(output["usages"].as_array().map(Vec::len), Some(1));

        let rejected = server.answer_query(Parameters(AnswerQueryParams {
            question: "MATCH (n) DETACH DELETE n".to_owned(),
            depth: None,
            include_inferred: None,
            branch: Some("main".to_owned()),
        }));
        let output = rejected.structured_content.expect("clarification plan");
        assert_eq!(output["status"], "needs_clarification");
        assert!(output.get("action").is_none());
    }

    #[test]
    fn pre_edit_impact_registered_with_pre_edit_nudge_in_description() {
        let router = GitCortexServer::tool_router_for_mode(false);
        let tool = router.get("pre_edit_impact").expect("pre_edit_impact tool");
        let description = tool.description.as_deref().unwrap_or("");
        assert!(
            description.contains("BEFORE"),
            "expected pre-edit nudge in description, got: {description}"
        );
    }
}
