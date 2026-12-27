pub mod export;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result};
use axum::{
    extract::{Path, Query, Request, State},
    http::{header, HeaderValue, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Json, Response},
    routing::get,
    Router,
};
use gitcortex_core::{
    graph::{in_degree_by_calls, Node},
    schema::{EdgeConfidence, NodeKind},
    store::{GraphStore, SymbolSelection, SymbolView},
};
use gitcortex_store::kuzu::KuzuGraphStore;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

static VIZ_INDEX: &[u8] = include_bytes!("../dist-viz/index.html");
static VIZ_FAVICON: &[u8] = include_bytes!("../dist-viz/favicon.svg");
static VIZ_JS: &[u8] = include_bytes!("../dist-viz/assets/main.js");
static VIZ_CSS: &[u8] = include_bytes!("../dist-viz/assets/main.css");
static VIZ_WEBGL: &[u8] = include_bytes!("../dist-viz/assets/webgl-device.js");
static VIZ_COSMOS: &[u8] = include_bytes!("../dist-viz/assets/CosmosCanvas.js");
static VIZ_COMPLEXITY_WORKER: &[u8] = include_bytes!("../dist-viz/assets/complexityWorker.js");
static VIZ_VIEW_WORKER: &[u8] = include_bytes!("../dist-viz/assets/viewWorker.js");
static VIZ_FAVICON_ICO: &[u8] = include_bytes!("../dist-viz/favicon.ico");
static VIZ_FONT_SPACE_GROTESK_400: &[u8] =
    include_bytes!("../dist-viz/assets/space-grotesk-latin-400-normal.woff2");
static VIZ_FONT_SPACE_GROTESK_500: &[u8] =
    include_bytes!("../dist-viz/assets/space-grotesk-latin-500-normal.woff2");
static VIZ_FONT_SPACE_GROTESK_600: &[u8] =
    include_bytes!("../dist-viz/assets/space-grotesk-latin-600-normal.woff2");
static VIZ_FONT_IBM_PLEX_MONO_400: &[u8] =
    include_bytes!("../dist-viz/assets/ibm-plex-mono-latin-400-normal.woff2");
static VIZ_FONT_IBM_PLEX_MONO_500: &[u8] =
    include_bytes!("../dist-viz/assets/ibm-plex-mono-latin-500-normal.woff2");
static VIZ_FONT_IBM_PLEX_MONO_600: &[u8] =
    include_bytes!("../dist-viz/assets/ibm-plex-mono-latin-600-normal.woff2");

/// Output format for `gcx viz`.
#[derive(clap::ValueEnum, Clone)]
pub enum VizFormat {
    /// Open the interactive WebGL force-directed graph in the browser
    /// (Cosmograph, served from a local Axum process).
    Web,
    /// Legacy `graph.html` printed to stdout. Graph data is embedded as inline
    /// JSON, but rendering requires remote vis-network from a CDN (offline or
    /// cached availability is not guaranteed). Pipe to a file:
    /// `gcx viz --format html > graph.html`.
    Html,
    /// Print a Graphviz DOT file to stdout.
    Dot,
    /// Print a static SVG (kind-grouped concentric layout) to stdout.
    Svg,
    /// Print a GraphML XML document to stdout (importable by Gephi, yEd, …).
    Graphml,
    /// Print Cypher `CREATE` statements to stdout, importable by Neo4j.
    Cypher,
}

/// Shared app state. `KuzuGraphStore` is held behind a `std::sync::Mutex` because
/// the underlying `kuzu::Connection` is not `Send`-safe across `.await`; all access
/// is gated through `tokio::task::spawn_blocking`, so the std mutex is correct and
/// won't be held across an await point.
struct AppState {
    store: std::sync::Mutex<KuzuGraphStore>,
    branch: String,
    repo_root: PathBuf,
    check_readiness: ReadinessCheck,
    select_symbol: SymbolSelector,
}

/// Whether the served graph matches the repository, as judged by the caller.
#[derive(Debug, Serialize)]
pub struct GraphReadiness {
    pub state: &'static str,
    pub next_action: String,
    /// The graph matches HEAD; only uncommitted edits are missing from it.
    pub only_uncommitted_edits: bool,
    /// The graph matches the working tree, including edits that HEAD lacks.
    pub includes_uncommitted_edits: bool,
}

/// Supplied by the caller because the readiness logic lives in `gitcortex-mcp`,
/// which this crate does not depend on.
pub type ReadinessCheck = fn(&std::path::Path, &dyn GraphStore, &str) -> GraphReadiness;

/// Name, qualified-name and node-ID resolution, supplied by the caller for the
/// same reason as [`ReadinessCheck`].
pub type SymbolSelector = fn(
    &dyn GraphStore,
    &str,
    &str,
    bool,
    SymbolView,
) -> gitcortex_core::error::Result<SymbolSelection>;

pub fn run(
    repo_root: PathBuf,
    store: KuzuGraphStore,
    branch: String,
    port: u16,
    format: VizFormat,
    check_readiness: ReadinessCheck,
    select_symbol: SymbolSelector,
) -> Result<()> {
    match format {
        VizFormat::Dot => {
            let dot = export::to_dot(&export::resolve_scope(
                &store,
                &branch,
                &export::ExportScope::legacy_full(),
            )?);
            print!("{dot}");
        }
        VizFormat::Html => {
            let html = export::to_html(&export::resolve_scope(
                &store,
                &branch,
                &export::ExportScope::legacy_full(),
            )?);
            print!("{html}");
        }
        VizFormat::Svg => {
            let svg = export::to_svg(&export::resolve_scope(
                &store,
                &branch,
                &export::ExportScope::legacy_full(),
            )?);
            print!("{svg}");
        }
        VizFormat::Graphml => {
            let xml = export::to_graphml(&export::resolve_scope(
                &store,
                &branch,
                &export::ExportScope::legacy_full(),
            )?);
            print!("{xml}");
        }
        VizFormat::Cypher => {
            let cy = export::to_cypher(&export::resolve_scope(
                &store,
                &branch,
                &export::ExportScope::legacy_full(),
            )?);
            print!("{cy}");
        }
        VizFormat::Web => {
            let state = Arc::new(AppState {
                store: std::sync::Mutex::new(store),
                branch,
                repo_root,
                check_readiness,
                select_symbol,
            });

            // Multi-thread runtime so spawn_blocking has a real worker pool to fall back to.
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()?;
            rt.block_on(serve(state, port))?;
        }
    }
    Ok(())
}

fn suggest_alternate_port(occupied: u16) -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .and_then(|listener| listener.local_addr())
        .map(|addr| addr.port())
        .ok()
        .filter(|&p| p != occupied && p > 0)
        .unwrap_or_else(|| {
            if occupied == u16::MAX {
                5679
            } else {
                occupied + 1
            }
        })
}

async fn serve(state: Arc<AppState>, port: u16) -> Result<()> {
    let addr = format!("127.0.0.1:{port}");
    let url = format!("http://{addr}");

    // Allowed Host headers. Computed once so the middleware closure can match
    // against them without re-allocating. Includes both `127.0.0.1` and
    // `localhost` (and their bare-name forms in case a tool strips the port).
    let allowed_hosts: Arc<Vec<String>> = Arc::new(vec![
        format!("127.0.0.1:{port}"),
        format!("localhost:{port}"),
        format!("[::1]:{port}"),
        "127.0.0.1".to_owned(),
        "localhost".to_owned(),
    ]);

    let app = Router::new()
        .route("/", get(root_handler))
        .route("/favicon.svg", get(favicon_handler))
        .route("/assets/main.js", get(js_handler))
        .route("/assets/main.css", get(css_handler))
        .route("/assets/webgl-device.js", get(webgl_handler))
        .route("/assets/CosmosCanvas.js", get(cosmos_handler))
        .route(
            "/assets/complexityWorker.js",
            get(complexity_worker_handler),
        )
        .route("/assets/viewWorker.js", get(view_worker_handler))
        .route("/favicon.ico", get(favicon_ico_handler))
        .route(
            "/assets/space-grotesk-latin-400-normal.woff2",
            get(font_space_grotesk_400_handler),
        )
        .route(
            "/assets/space-grotesk-latin-500-normal.woff2",
            get(font_space_grotesk_500_handler),
        )
        .route(
            "/assets/space-grotesk-latin-600-normal.woff2",
            get(font_space_grotesk_600_handler),
        )
        .route(
            "/assets/ibm-plex-mono-latin-400-normal.woff2",
            get(font_ibm_plex_mono_400_handler),
        )
        .route(
            "/assets/ibm-plex-mono-latin-500-normal.woff2",
            get(font_ibm_plex_mono_500_handler),
        )
        .route(
            "/assets/ibm-plex-mono-latin-600-normal.woff2",
            get(font_ibm_plex_mono_600_handler),
        )
        .route("/data", get(data_handler))
        .route("/api/graph/manifest", get(graph_manifest_handler))
        .route("/api/graph/nodes", get(graph_nodes_handler))
        .route("/api/graph/edges", get(graph_edges_handler))
        .route("/api/symbol-context/:name", get(symbol_context_handler))
        .route("/api/callers/:name", get(callers_handler))
        .route("/api/callers-by-id/:id", get(callers_by_id_handler))
        .route("/api/neighborhood/:id", get(neighborhood_handler))
        .route("/api/branches", get(branches_handler))
        .route("/api/branch-diff", get(branch_diff_handler))
        .route("/api/unused", get(unused_handler))
        .route("/api/god_nodes", get(god_nodes_handler))
        .route("/api/history/hot-files", get(hot_files_handler))
        .layer(middleware::from_fn(move |req, next| {
            let allowed = allowed_hosts.clone();
            host_header_guard(req, next, allowed)
        }))
        .with_state(state);

    let listener = tokio::net::TcpListener::bind(&addr).await.with_context(|| {
        let alt_port = suggest_alternate_port(port);
        format!(
            "failed to bind {addr} (port {port} is already in use); retry with an alternate port: `gcx viz --port {alt_port}`"
        )
    })?;

    tracing::info!(url = %url, "GitCortex viz listening");
    eprintln!(
        "GitCortex Viz → {url}  (press Ctrl-C to stop; holds the repository graph lock while running, so standalone CLI readers will report busy until stopped)"
    );
    if std::env::var_os("GCX_NO_BROWSER").is_none() {
        let _ = open::that(&url);
    }

    axum::serve(listener, app).await.context("axum serve")?;
    Ok(())
}

// ─── Middleware: Host-header allowlist ────────────────────────────────────────
//
// Defense against DNS-rebinding. The viz server binds to 127.0.0.1 only, but a
// malicious page on `evil.com` whose DNS resolves to 127.0.0.1 can drive the
// user's browser to call our endpoints — without this check the response is
// served and the page can exfiltrate code-graph data (file paths, function
// names, source body).
//
// Reject any request whose `Host` header isn't on the allowlist. Browsers
// always send the `Host` header; `curl` users can pass `--host` if needed.

async fn host_header_guard(
    req: Request,
    next: Next,
    allowed_hosts: Arc<Vec<String>>,
) -> Result<Response, StatusCode> {
    let Some(host) = req
        .headers()
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
    else {
        // Per RFC 7230 a Host header is mandatory for HTTP/1.1; drop the
        // request when it's missing or non-ASCII.
        return Err(StatusCode::BAD_REQUEST);
    };
    if !allowed_hosts.iter().any(|allowed| host == allowed) {
        tracing::warn!(host = %host, "rejected request with unrecognised Host header");
        return Err(StatusCode::FORBIDDEN);
    }
    let mut response = next.run(req).await;
    // Belt-and-suspenders: instruct user-agents not to cache responses across
    // origins. `Vary: Host` ensures a poisoned cache entry from one host is
    // not served to another.
    response
        .headers_mut()
        .insert(header::VARY, HeaderValue::from_static("Host"));
    Ok(response)
}

// ─── Static asset handlers ────────────────────────────────────────────────────

async fn root_handler() -> Response {
    static_response(VIZ_INDEX, "text/html; charset=utf-8")
}

async fn favicon_handler() -> Response {
    static_response(VIZ_FAVICON, "image/svg+xml")
}

async fn js_handler() -> Response {
    static_response(VIZ_JS, "application/javascript; charset=utf-8")
}

async fn css_handler() -> Response {
    static_response(VIZ_CSS, "text/css; charset=utf-8")
}

async fn webgl_handler() -> Response {
    static_response(VIZ_WEBGL, "application/javascript; charset=utf-8")
}

async fn cosmos_handler() -> Response {
    static_response(VIZ_COSMOS, "application/javascript; charset=utf-8")
}

async fn complexity_worker_handler() -> Response {
    static_response(
        VIZ_COMPLEXITY_WORKER,
        "application/javascript; charset=utf-8",
    )
}

async fn view_worker_handler() -> Response {
    static_response(VIZ_VIEW_WORKER, "application/javascript; charset=utf-8")
}

async fn font_space_grotesk_400_handler() -> Response {
    static_response(VIZ_FONT_SPACE_GROTESK_400, "font/woff2")
}

async fn font_space_grotesk_500_handler() -> Response {
    static_response(VIZ_FONT_SPACE_GROTESK_500, "font/woff2")
}

async fn font_space_grotesk_600_handler() -> Response {
    static_response(VIZ_FONT_SPACE_GROTESK_600, "font/woff2")
}

async fn font_ibm_plex_mono_400_handler() -> Response {
    static_response(VIZ_FONT_IBM_PLEX_MONO_400, "font/woff2")
}

async fn font_ibm_plex_mono_500_handler() -> Response {
    static_response(VIZ_FONT_IBM_PLEX_MONO_500, "font/woff2")
}

async fn font_ibm_plex_mono_600_handler() -> Response {
    static_response(VIZ_FONT_IBM_PLEX_MONO_600, "font/woff2")
}

async fn favicon_ico_handler() -> Response {
    static_response(VIZ_FAVICON_ICO, "image/x-icon")
}

fn static_response(bytes: &'static [u8], content_type: &'static str) -> Response {
    ([(header::CONTENT_TYPE, content_type)], bytes).into_response()
}

// ─── Helpers ──────────────────────────────────────────────────────────────────

async fn run_blocking<F, R>(label: &'static str, f: F) -> Result<R, Json<Value>>
where
    F: FnOnce() -> Result<R, anyhow::Error> + Send + 'static,
    R: Send + 'static,
{
    match tokio::task::spawn_blocking(f).await {
        Ok(Ok(r)) => Ok(r),
        Ok(Err(e)) => {
            tracing::warn!(error = format!("{e:#}").as_str(), "{label} failed");
            Err(Json(json!({ "error": format!("{e:#}") })))
        }
        Err(e) => {
            tracing::error!(error = %e, "{label} task panicked or was cancelled");
            Err(Json(json!({ "error": "internal task error" })))
        }
    }
}

fn with_locked_store<F, R>(state: &AppState, f: F) -> Result<R, anyhow::Error>
where
    F: FnOnce(&KuzuGraphStore) -> Result<R, anyhow::Error>,
{
    let store = state
        .store
        .lock()
        .map_err(|_| anyhow::anyhow!("store mutex poisoned"))?;
    f(&store)
}

fn node_json(n: &Node) -> Value {
    json!({
        "id":             n.id.as_str(),
        "name":           n.name,
        "kind":           n.kind.to_string(),
        "file":           n.file.display().to_string(),
        "start_line":     n.span.start_line,
        "end_line":       n.span.end_line,
        "qualified_name": n.qualified_name,
        "loc":            n.metadata.loc,
        "visibility":     n.metadata.visibility.to_string(),
        "is_async":       n.metadata.is_async,
        "is_unsafe":      n.metadata.is_unsafe,
    })
}

// ─── /data ────────────────────────────────────────────────────────────────────

#[tracing::instrument(skip(state), fields(branch = %state.branch))]
async fn data_handler(State(state): State<Arc<AppState>>) -> Json<Value> {
    let s = state.clone();
    let result = run_blocking("data_handler", move || {
        with_locked_store(&s, |store| {
            let nodes = store.list_all_nodes(&s.branch)?;
            let edges = store.list_all_edges(&s.branch)?;
            let readiness = (s.check_readiness)(&s.repo_root, store, &s.branch);
            Ok((nodes, edges, readiness))
        })
    })
    .await;

    let (nodes, edges, readiness) = match result {
        Ok(v) => v,
        Err(j) => return j,
    };

    let nodes_json: Vec<Value> = nodes.iter().map(node_json).collect();
    let edges_json: Vec<Value> = edges
        .iter()
        .map(|e| {
            json!({
                "src":        e.src.as_str(),
                "dst":        e.dst.as_str(),
                "kind":       e.kind.to_string(),
                "confidence": e.confidence.to_string(),
            })
        })
        .collect();

    Json(json!({ "nodes": nodes_json, "edges": edges_json, "readiness": readiness }))
}

// ─── /api/* ───────────────────────────────────────────────────────────────────

const DEFAULT_GRAPH_CHUNK: usize = 5_000;
const MAX_GRAPH_CHUNK: usize = 20_000;

#[derive(Debug, Deserialize)]
struct GraphBranchQuery {
    #[serde(default)]
    branch: Option<String>,
}

#[derive(Debug, Deserialize)]
struct GraphPageQuery {
    #[serde(default)]
    branch: Option<String>,
    #[serde(default)]
    offset: usize,
    #[serde(default)]
    limit: Option<usize>,
}

impl GraphPageQuery {
    fn page_limit(&self) -> usize {
        self.limit
            .unwrap_or(DEFAULT_GRAPH_CHUNK)
            .clamp(1, MAX_GRAPH_CHUNK)
    }
}

#[tracing::instrument(skip(state))]
async fn graph_manifest_handler(
    State(state): State<Arc<AppState>>,
    Query(q): Query<GraphBranchQuery>,
) -> Json<Value> {
    let branch = q.branch.unwrap_or_else(|| state.branch.clone());
    let s = state.clone();
    let branch_for_query = branch.clone();
    let result = run_blocking("graph_manifest_handler", move || {
        with_locked_store(&s, |store| {
            let stats = store.graph_stats(&branch_for_query)?;
            let snapshot = store.last_indexed_sha(&branch_for_query)?;
            let readiness = (s.check_readiness)(&s.repo_root, store, &branch_for_query);
            let epoch = store.mutation_epoch(&branch_for_query)?;
            Ok((stats, snapshot, epoch, readiness))
        })
    })
    .await;

    let (stats, snapshot, epoch, readiness) = match result {
        Ok(value) => value,
        Err(error) => return error,
    };
    let repo_name = state
        .repo_root
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("repository")
        .to_owned();
    Json(json!({
        "branch": branch,
        "repo_name": repo_name,
        "snapshot": snapshot,
        "epoch": epoch,
        "readiness": readiness,
        "total_nodes": stats.total_nodes,
        "total_edges": stats.total_edges,
        "nodes_by_kind": stats.nodes_by_kind,
        "edges_by_kind": stats.edges_by_kind,
        "recommended_chunk": DEFAULT_GRAPH_CHUNK,
        "max_chunk": MAX_GRAPH_CHUNK,
    }))
}

#[tracing::instrument(skip(state), fields(offset = q.offset, limit = q.page_limit()))]
async fn graph_nodes_handler(
    State(state): State<Arc<AppState>>,
    Query(q): Query<GraphPageQuery>,
) -> Json<Value> {
    let offset = q.offset;
    let limit = q.page_limit();
    let branch = q.branch.unwrap_or_else(|| state.branch.clone());
    let s = state.clone();
    let branch_for_query = branch.clone();
    let result = run_blocking("graph_nodes_handler", move || {
        with_locked_store(&s, |store| {
            let nodes = store.list_nodes_page(&branch_for_query, offset, limit)?;
            let snapshot = store.last_indexed_sha(&branch_for_query)?;
            let epoch = store.mutation_epoch(&branch_for_query)?;
            Ok((nodes, snapshot, epoch))
        })
    })
    .await;

    let (nodes, snapshot, epoch) = match result {
        Ok(value) => value,
        Err(error) => return error,
    };
    let count = nodes.len();
    Json(json!({
        "branch": branch,
        "snapshot": snapshot,
        "epoch": epoch,
        "offset": offset,
        "count": count,
        "next_offset": (count == limit).then_some(offset.saturating_add(count)),
        "nodes": nodes.iter().map(node_json).collect::<Vec<_>>(),
    }))
}

#[tracing::instrument(skip(state), fields(offset = q.offset, limit = q.page_limit()))]
async fn graph_edges_handler(
    State(state): State<Arc<AppState>>,
    Query(q): Query<GraphPageQuery>,
) -> Json<Value> {
    let offset = q.offset;
    let limit = q.page_limit();
    let branch = q.branch.unwrap_or_else(|| state.branch.clone());
    let s = state.clone();
    let branch_for_query = branch.clone();
    let result = run_blocking("graph_edges_handler", move || {
        with_locked_store(&s, |store| {
            let edges = store.list_edges_page(&branch_for_query, offset, limit)?;
            let snapshot = store.last_indexed_sha(&branch_for_query)?;
            let epoch = store.mutation_epoch(&branch_for_query)?;
            Ok((edges, snapshot, epoch))
        })
    })
    .await;

    let (edges, snapshot, epoch) = match result {
        Ok(value) => value,
        Err(error) => return error,
    };
    let count = edges.len();
    let edge_json = edges
        .iter()
        .map(|edge| {
            json!({
                "src": edge.src.as_str(),
                "dst": edge.dst.as_str(),
                "kind": edge.kind.to_string(),
                "line": edge.line,
                "confidence": edge.confidence.to_string(),
            })
        })
        .collect::<Vec<_>>();
    Json(json!({
        "branch": branch,
        "snapshot": snapshot,
        "epoch": epoch,
        "offset": offset,
        "count": count,
        "next_offset": (count == limit).then_some(offset.saturating_add(count)),
        "edges": edge_json,
    }))
}

#[derive(Debug, Deserialize)]
struct DepthQuery {
    #[serde(default)]
    depth: Option<u8>,
    #[serde(default)]
    branch: Option<String>,
    #[serde(default)]
    include_inferred: bool,
}

#[derive(Debug, Deserialize)]
struct ContextQuery {
    #[serde(default)]
    branch: Option<String>,
    #[serde(default)]
    include_inferred: bool,
}

/// Body for a selector that did not resolve to exactly one symbol.
fn unresolved_json(status: &str, candidates: &[Node]) -> Value {
    json!({
        "status":     status,
        "candidates": candidates.iter().take(MAX_CANDIDATES).map(node_json).collect::<Vec<_>>(),
    })
}

#[tracing::instrument(skip(state), fields(name = %name))]
async fn symbol_context_handler(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
    Query(q): Query<ContextQuery>,
) -> Json<Value> {
    let branch = q.branch.unwrap_or_else(|| state.branch.clone());
    let s = state.clone();
    let result = run_blocking("symbol_context_handler", move || {
        with_locked_store(&s, |store| {
            Ok((s.select_symbol)(
                store,
                &branch,
                &name,
                q.include_inferred,
                SymbolView::Page,
            )?)
        })
    })
    .await;

    Json(match result {
        Ok(SymbolSelection::Resolved {
            context,
            inferred_omitted,
        }) => json!({
            "status":     "ok",
            "definition": node_json(&context.definition),
            "callers":    context.callers.iter().map(node_json).collect::<Vec<_>>(),
            "callees":    context.callees.iter().map(node_json).collect::<Vec<_>>(),
            "used_by":    context.used_by.iter().map(node_json).collect::<Vec<_>>(),
            "inferred_omitted": inferred_omitted,
        }),
        Ok(SymbolSelection::Ambiguous(nodes)) => unresolved_json("ambiguous", &nodes),
        Ok(SymbolSelection::NotFound(nodes)) => unresolved_json("not_found", &nodes),
        Err(error) => return error,
    })
}

#[tracing::instrument(skip(state), fields(name = %name, depth = q.depth.unwrap_or(2)))]
async fn callers_handler(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
    Query(q): Query<DepthQuery>,
) -> Json<Value> {
    let depth = q.depth.unwrap_or(2).min(5);
    let branch = q.branch.unwrap_or_else(|| state.branch.clone());
    let s = state.clone();
    let name_for_closure = name.clone();
    let result = run_blocking("callers_handler", move || {
        with_locked_store(&s, |store| {
            let selection = (s.select_symbol)(
                store,
                &branch,
                &name_for_closure,
                false,
                SymbolView::CallGraph,
            )?;
            Ok(match selection {
                SymbolSelection::Resolved { context, .. } => {
                    let id = context.definition.id.as_str();
                    Ok((
                        id.clone(),
                        caller_evidence(store, &branch, id, depth, q.include_inferred)?,
                    ))
                }
                SymbolSelection::Ambiguous(nodes) => Err(unresolved_json("ambiguous", &nodes)),
                SymbolSelection::NotFound(nodes) => Err(unresolved_json("not_found", &nodes)),
            })
        })
    })
    .await;

    Json(match result {
        Ok(Ok((id, evidence))) => {
            let mut body = callers_json(&id, depth, evidence);
            body["status"] = "ok".into();
            body["name"] = name.into();
            body
        }
        Ok(Err(unresolved)) => unresolved,
        Err(error) => return error,
    })
}

const MAX_AFFECTED: usize = 500;
const MAX_CANDIDATES: usize = 5;

#[derive(Debug, Default)]
struct CallerEvidence {
    hops: Vec<Vec<(Node, EdgeConfidence)>>,
    truncated: bool,
    /// Callers seen only through name-only edges and left out. After a
    /// truncated search some of them may still have a verified path.
    inferred_omitted: usize,
}

fn caller_evidence(
    store: &KuzuGraphStore,
    branch: &str,
    id: String,
    depth: u8,
    include_inferred: bool,
) -> Result<CallerEvidence, anyhow::Error> {
    // Depth 0 never reaches a gated store read; an interrupted graph must not
    // look like an empty, low-risk one.
    store.check_graph_readable(branch)?;
    collect_callers(id, depth, include_inferred, |target| {
        Ok(store.find_callers_by_id_with_confidence(branch, target)?)
    })
}

fn strength(confidence: EdgeConfidence) -> u8 {
    match confidence {
        EdgeConfidence::Extracted => 2,
        EdgeConfidence::Resolved => 1,
        EdgeConfidence::Inferred => 0,
    }
}

fn collect_callers(
    id: String,
    depth: u8,
    include_inferred: bool,
    callers_of: impl Fn(&str) -> Result<Vec<(Node, EdgeConfidence)>, anyhow::Error>,
) -> Result<CallerEvidence, anyhow::Error> {
    use std::collections::{hash_map::Entry, HashMap, HashSet};
    let mut seen = HashSet::from([id.clone()]);
    let mut omitted = HashSet::new();
    let mut frontier = vec![id];
    let mut evidence = CallerEvidence::default();

    for _ in 0..depth {
        let room = MAX_AFFECTED + 1 - seen.len();
        let mut hop: Vec<(Node, EdgeConfidence)> = Vec::new();
        let mut index: HashMap<String, usize> = HashMap::new();
        'targets: for target_id in &frontier {
            for (caller, confidence) in callers_of(target_id)? {
                let caller_id = caller.id.as_str();
                if seen.contains(&caller_id) {
                    continue;
                }
                if confidence == EdgeConfidence::Inferred && !include_inferred {
                    omitted.insert(caller_id);
                    continue;
                }
                match index.entry(caller_id) {
                    // One caller can reach this hop by several edges; keep the
                    // strongest.
                    Entry::Occupied(at) => {
                        let kept: &mut EdgeConfidence = &mut hop[*at.get()].1;
                        if strength(confidence) > strength(*kept) {
                            *kept = confidence;
                        }
                    }
                    Entry::Vacant(_) if hop.len() == room => {
                        evidence.truncated = true;
                        break 'targets;
                    }
                    Entry::Vacant(slot) => {
                        slot.insert(hop.len());
                        hop.push((caller, confidence));
                    }
                }
            }
        }
        // A cut-short hop is kept even when empty: the last hop is the
        // unsettled one, and the hop before it was read in full.
        if hop.is_empty() && !evidence.truncated && !evidence.hops.is_empty() {
            break;
        }
        frontier = hop.iter().map(|(node, _)| node.id.as_str()).collect();
        seen.extend(frontier.iter().cloned());
        evidence.hops.push(hop);
        if evidence.truncated || frontier.is_empty() {
            break;
        }
    }
    evidence.inferred_omitted = omitted.difference(&seen).count();
    Ok(evidence)
}

#[tracing::instrument(skip(state))]
async fn callers_by_id_handler(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Query(q): Query<DepthQuery>,
) -> Json<Value> {
    let depth = q.depth.unwrap_or(2).min(5);
    let branch = q.branch.unwrap_or_else(|| state.branch.clone());
    let s = state.clone();
    let id_for_query = id.clone();
    let result = run_blocking("callers_by_id_handler", move || {
        with_locked_store(&s, |store| {
            caller_evidence(store, &branch, id_for_query, depth, q.include_inferred)
        })
    })
    .await;

    match result {
        Ok(evidence) => Json(callers_json(&id, depth, evidence)),
        Err(error) => error,
    }
}

fn callers_json(id: &str, depth: u8, evidence: CallerEvidence) -> Value {
    let count = |wanted: EdgeConfidence| {
        let rows = evidence.hops.iter().flatten();
        rows.filter(|(_, confidence)| *confidence == wanted).count()
    };
    // Matches gitcortex_mcp::mcp::agent::weighted_risk_band so a risk label
    // means the same thing everywhere GitCortex reports one. Omitted callers
    // still weigh in; a cut-short search only knows a lower bound.
    let (_, band) = weighted_risk_band(
        count(EdgeConfidence::Extracted),
        count(EdgeConfidence::Resolved),
        count(EdgeConfidence::Inferred) + evidence.inferred_omitted,
    );
    let risk_level = if evidence.truncated { "UNKNOWN" } else { band };
    // A search cut short may not have read a caller's strongest edge yet, so
    // neither its name-only label nor the hidden count is settled.
    let last_hop = evidence.hops.len();
    let hop_json = evidence
        .hops
        .iter()
        .enumerate()
        .map(|(index, callers)| {
            let unsettled = evidence.truncated && index + 1 == last_hop;
            let nodes = callers.iter().map(|(node, confidence)| {
                let mut row = node_json(node);
                row["confidence"] = if unsettled && *confidence != EdgeConfidence::Extracted {
                    Value::Null
                } else {
                    confidence.to_string().into()
                };
                row
            });
            json!({ "hop": index + 1, "nodes": nodes.collect::<Vec<_>>() })
        })
        .collect::<Vec<_>>();
    let inferred_omitted = (!evidence.truncated).then_some(evidence.inferred_omitted);
    json!({
        "id": id,
        "depth": depth,
        "risk_level": risk_level,
        "truncated": evidence.truncated,
        "inferred_omitted": inferred_omitted,
        "hops": hop_json,
    })
}

/// Confidence-weighted risk band. Kept in sync with
/// `gitcortex_mcp::mcp::agent::weighted_risk_band` — both implementations must
/// move together so a risk label means the same thing everywhere GitCortex
/// reports one.
///
/// Score = extracted*1.0 + resolved*0.6 + inferred*0.3. Thresholds:
/// LOW < 3.0, MEDIUM < 11.0, HIGH < 350.0, else CRITICAL. See
/// `gitcortex_mcp::mcp::agent::weighted_risk_band`'s doc comment for the
/// full reasoning: this preserves today's LOW/MEDIUM boundary for
/// confidence-uniform extracted evidence, and widens HIGH/CRITICAL so a
/// huge low-confidence-only caller set (e.g. the spike's 1085-caller
/// Django `QuerySet.filter` example) no longer alone reads CRITICAL.
fn weighted_risk_band(extracted: usize, resolved: usize, inferred: usize) -> (f64, &'static str) {
    let score = extracted as f64 + resolved as f64 * 0.6 + inferred as f64 * 0.3;
    let band = if score < 3.0 {
        "LOW"
    } else if score < 11.0 {
        "MEDIUM"
    } else if score < 350.0 {
        "HIGH"
    } else {
        "CRITICAL"
    };
    (score, band)
}

#[derive(Debug, Deserialize)]
struct NeighborhoodQuery {
    #[serde(default)]
    branch: Option<String>,
    #[serde(default)]
    direction: Option<String>,
    #[serde(default)]
    limit: Option<usize>,
}

async fn neighborhood_handler(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Query(q): Query<NeighborhoodQuery>,
) -> Json<Value> {
    const DEFAULT_LIMIT: usize = 500;
    const MAX_LIMIT: usize = 5_000;
    let branch = q.branch.unwrap_or_else(|| state.branch.clone());
    let direction = match q.direction.as_deref() {
        Some("in") => "in",
        Some("out") => "out",
        _ => "both",
    };
    let limit = q.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);
    let s = state.clone();
    let branch_for_query = branch.clone();
    let id_for_query = id.clone();
    let result = run_blocking("neighborhood_handler", move || {
        with_locked_store(&s, |store| {
            Ok(store.get_neighborhood_by_id(&branch_for_query, &id_for_query, direction, limit)?)
        })
    })
    .await;
    let subgraph = match result {
        Ok(value) => value,
        Err(error) => return error,
    };
    let edge_count = subgraph.edges.len();
    Json(json!({
        "seed_id": id,
        "branch": branch,
        "direction": direction,
        "limit": limit,
        "limit_reached": edge_count == limit,
        "nodes": subgraph.nodes.iter().map(node_json).collect::<Vec<_>>(),
        "edges": subgraph.edges.iter().map(|edge| json!({
            "src": edge.src.as_str(),
            "dst": edge.dst.as_str(),
            "kind": edge.kind.to_string(),
            "line": edge.line,
            "confidence": edge.confidence.to_string(),
        })).collect::<Vec<_>>(),
    }))
}

#[tracing::instrument(skip(state))]
async fn branches_handler(State(state): State<Arc<AppState>>) -> Json<Value> {
    let active = state.branch.clone();

    let branches = list_local_branches_async().await.unwrap_or_default();

    let s = state.clone();
    let active_for_closure = active.clone();
    let last_sha = run_blocking("branches_handler", move || {
        with_locked_store(&s, |store| Ok(store.last_indexed_sha(&active_for_closure)?))
    })
    .await
    .ok()
    .flatten();

    Json(json!({
        "active":   active,
        "branches": branches,
        "last_sha": last_sha,
    }))
}

#[derive(Debug, Deserialize)]
struct UnusedQuery {
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    branch: Option<String>,
}

#[tracing::instrument(skip(state), fields(kind = ?q.kind))]
async fn unused_handler(
    State(state): State<Arc<AppState>>,
    Query(q): Query<UnusedQuery>,
) -> Json<Value> {
    let branch = q.branch.unwrap_or_else(|| state.branch.clone());
    let kind = q.kind.as_deref().and_then(parse_node_kind);
    let s = state.clone();
    let result = run_blocking("unused_handler", move || {
        with_locked_store(&s, |store| Ok(store.find_unused_symbols(&branch, kind)?))
    })
    .await;

    let nodes = match result {
        Ok(v) => v,
        Err(j) => return j,
    };

    Json(json!({
        "count": nodes.len(),
        "nodes": nodes.iter().map(node_json).collect::<Vec<_>>(),
    }))
}

#[derive(Debug, Deserialize)]
struct GodNodesQuery {
    /// Minimum inbound call-edges for a node to be considered a hub. Default 5.
    #[serde(default)]
    min_in_degree: Option<u32>,
    #[serde(default)]
    branch: Option<String>,
}

#[tracing::instrument(skip(state), fields(min_in_degree = ?q.min_in_degree))]
async fn god_nodes_handler(
    State(state): State<Arc<AppState>>,
    Query(q): Query<GodNodesQuery>,
) -> Json<Value> {
    let branch = q.branch.unwrap_or_else(|| state.branch.clone());
    let min_in_degree = q.min_in_degree.unwrap_or(5);
    let s = state.clone();
    let result = run_blocking("god_nodes_handler", move || {
        with_locked_store(&s, |store| {
            let nodes = store.list_all_nodes(&branch)?;
            let edges = store.list_all_edges(&branch)?;
            let in_degree = in_degree_by_calls(&edges);
            let mut god_nodes: Vec<(&Node, u32)> = nodes
                .iter()
                .filter_map(|n| {
                    let id = n.id.as_str();
                    let deg = *in_degree.get(&id).unwrap_or(&0);
                    if deg >= min_in_degree {
                        Some((n, deg))
                    } else {
                        None
                    }
                })
                .collect();
            god_nodes.sort_by(|a, b| {
                b.1.cmp(&a.1)
                    .then(a.0.qualified_name.cmp(&b.0.qualified_name))
            });
            let limit = 50usize;
            let result: Vec<Value> = god_nodes
                .iter()
                .take(limit)
                .map(|(n, deg)| {
                    let mut v = node_json(n);
                    v["in_degree"] = (*deg).into();
                    v
                })
                .collect();
            Ok(result)
        })
    })
    .await;

    let nodes = match result {
        Ok(v) => v,
        Err(j) => return j,
    };

    Json(json!({
        "count": nodes.len(),
        "nodes": nodes,
        "min_in_degree": min_in_degree,
    }))
}

#[derive(Debug, Deserialize)]
struct HistoryQuery {
    #[serde(default)]
    branch: Option<String>,
    #[serde(default)]
    commits: Option<usize>,
    #[serde(default)]
    limit: Option<usize>,
}

#[derive(Debug, Default)]
struct FileHistory {
    touches: u64,
    additions: u64,
    deletions: u64,
    last_changed: i64,
}

fn include_history_path(path: &str) -> bool {
    !path.is_empty()
        && !path.starts_with("target/")
        && !path.starts_with("node_modules/")
        && !path.starts_with("dist/")
        && !path.starts_with("vendor/")
        && !path.contains("/node_modules/")
        && !path.contains("/target/")
        && !path.contains("/dist/")
        && !path.contains("/vendor/")
}

async fn hot_files_handler(
    State(state): State<Arc<AppState>>,
    Query(q): Query<HistoryQuery>,
) -> Json<Value> {
    let branch = q.branch.unwrap_or_else(|| state.branch.clone());
    let commit_limit = q.commits.unwrap_or(500).clamp(1, 5_000);
    let result_limit = q.limit.unwrap_or(25).clamp(1, 200);
    let commit_limit_arg = commit_limit.to_string();
    let revision = format!("refs/heads/{branch}");
    let output = tokio::process::Command::new("git")
        .args([
            "log",
            "--no-renames",
            "--numstat",
            "--format=@@%H%x09%ct",
            "-n",
            &commit_limit_arg,
            &revision,
        ])
        .current_dir(&state.repo_root)
        .output()
        .await;
    let output = match output {
        Ok(value) if value.status.success() => value,
        Ok(value) => {
            return Json(json!({
                "error": format!("git log exited with {}", value.status),
            }));
        }
        Err(error) => return Json(json!({ "error": format!("git log failed: {error}") })),
    };
    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut files: std::collections::HashMap<String, FileHistory> =
        std::collections::HashMap::new();
    let mut current_timestamp = 0i64;
    let mut scanned_commits = 0usize;
    for line in stdout.lines() {
        if let Some(header) = line.strip_prefix("@@") {
            let mut fields = header.split('\t');
            let _sha = fields.next();
            current_timestamp = fields
                .next()
                .and_then(|value| value.parse::<i64>().ok())
                .unwrap_or(0);
            scanned_commits += 1;
            continue;
        }
        let mut fields = line.splitn(3, '\t');
        let Some(additions) = fields.next() else {
            continue;
        };
        let Some(deletions) = fields.next() else {
            continue;
        };
        let Some(path) = fields.next() else { continue };
        if !include_history_path(path) {
            continue;
        }
        let entry = files.entry(path.to_owned()).or_default();
        entry.touches += 1;
        entry.additions += additions.parse::<u64>().unwrap_or(0);
        entry.deletions += deletions.parse::<u64>().unwrap_or(0);
        entry.last_changed = entry.last_changed.max(current_timestamp);
    }
    let mut ranked: Vec<_> = files.into_iter().collect();
    ranked.sort_by(|a, b| {
        b.1.touches
            .cmp(&a.1.touches)
            .then_with(|| (b.1.additions + b.1.deletions).cmp(&(a.1.additions + a.1.deletions)))
            .then_with(|| a.0.cmp(&b.0))
    });
    ranked.truncate(result_limit);
    Json(json!({
        "branch": branch,
        "scanned_commits": scanned_commits,
        "commit_limit": commit_limit,
        "files": ranked.into_iter().map(|(path, history)| json!({
            "path": path,
            "touches": history.touches,
            "additions": history.additions,
            "deletions": history.deletions,
            "last_changed": history.last_changed,
        })).collect::<Vec<_>>(),
    }))
}

#[derive(Debug, Deserialize)]
struct BranchDiffQuery {
    base: String,
    head: String,
}

#[tracing::instrument(skip(state), fields(base = %q.base, head = %q.head))]
async fn branch_diff_handler(
    State(state): State<Arc<AppState>>,
    Query(q): Query<BranchDiffQuery>,
) -> Json<Value> {
    let s = state.clone();
    let base = q.base.clone();
    let head = q.head.clone();
    let result = run_blocking("branch_diff_handler", move || {
        with_locked_store(&s, |store| Ok(store.branch_diff(&base, &head)?))
    })
    .await;

    let diff = match result {
        Ok(v) => v,
        Err(j) => return j,
    };

    Json(json!({
        "base":             q.base,
        "head":             q.head,
        "added_nodes":      diff.added_nodes.iter().map(node_json).collect::<Vec<_>>(),
        "removed_node_ids": diff.removed_node_ids.iter().map(|id| id.as_str()).collect::<Vec<_>>(),
        "added_edges": diff.added_edges.iter().map(|edge| json!({
            "src": edge.src.as_str(),
            "dst": edge.dst.as_str(),
            "kind": edge.kind.to_string(),
            "line": edge.line,
            "confidence": edge.confidence.to_string(),
        })).collect::<Vec<_>>(),
        "removed_edges": diff.removed_edges.iter().map(|(src, dst, kind)| json!({
            "src": src.as_str(),
            "dst": dst.as_str(),
            "kind": kind.to_string(),
        })).collect::<Vec<_>>(),
    }))
}

fn parse_node_kind(s: &str) -> Option<NodeKind> {
    Some(match s {
        "folder" => NodeKind::Folder,
        "file" => NodeKind::File,
        "module" => NodeKind::Module,
        "struct" => NodeKind::Struct,
        "enum" => NodeKind::Enum,
        "trait" => NodeKind::Trait,
        "interface" => NodeKind::Interface,
        "type_alias" => NodeKind::TypeAlias,
        "function" => NodeKind::Function,
        "method" => NodeKind::Method,
        "property" => NodeKind::Property,
        "constant" => NodeKind::Constant,
        "macro" => NodeKind::Macro,
        "annotation" => NodeKind::Annotation,
        "enum_member" => NodeKind::EnumMember,
        "section" => NodeKind::Section,
        "route" => NodeKind::Route,
        _ => return None,
    })
}

async fn list_local_branches_async() -> Result<Vec<String>> {
    let out = tokio::process::Command::new("git")
        .args(["for-each-ref", "--format=%(refname:short)", "refs/heads/"])
        .output()
        .await
        .context("git for-each-ref failed")?;
    let stdout = String::from_utf8(out.stdout)?;
    Ok(stdout.lines().map(|s| s.trim().to_owned()).collect())
}

// ─── DOT export (sync — called from `run` before tokio runtime exists) ────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn depth_zero_caller_evidence_fails_closed_on_an_interrupted_graph() {
        let root = tempfile::tempdir().expect("store root");
        std::env::set_var("GCX_STORE_PATH", root.path());
        let repo = tempfile::tempdir().expect("repo");
        let store = KuzuGraphStore::open_for_init(repo.path()).expect("open");
        std::fs::write(
            gitcortex_store::branch::mutation_marker_path(store.repo_id(), "main"),
            b"",
        )
        .expect("mark interrupted");
        let result = caller_evidence(&store, "main", "any-id".into(), 0, false);
        std::env::remove_var("GCX_STORE_PATH");
        let error = result.expect_err("interrupted graph must not yield evidence");
        assert!(error.to_string().contains("unavailable"), "{error}");
    }

    use crate::export::formats::{cypher_id, cypher_str, escape_script_payload, svg_escape};

    #[test]
    fn html_help_discloses_cdn_dependency() {
        use clap::ValueEnum;
        let possible = VizFormat::Html
            .to_possible_value()
            .expect("Html possible value");
        let help = possible
            .get_help()
            .expect("Html help text")
            .to_string()
            .to_ascii_lowercase();
        assert!(help.contains("embedded"), "help: {help}");
        assert!(help.contains("vis-network"), "help: {help}");
        assert!(help.contains("cdn"), "help: {help}");
        assert!(help.contains("not guaranteed"), "help: {help}");
    }

    #[test]
    fn weighted_risk_band_preserves_uniform_extracted_bands() {
        assert_eq!(weighted_risk_band(0, 0, 0).1, "LOW");
        assert_eq!(weighted_risk_band(2, 0, 0).1, "LOW");
        assert_eq!(weighted_risk_band(3, 0, 0).1, "MEDIUM");
        assert_eq!(weighted_risk_band(10, 0, 0).1, "MEDIUM");
        assert_eq!(weighted_risk_band(11, 0, 0).1, "HIGH");
    }

    #[test]
    fn weighted_risk_band_uniform_inferred_needs_far_more_evidence() {
        assert_eq!(weighted_risk_band(0, 0, 2).1, "LOW");
        assert_eq!(weighted_risk_band(0, 0, 10).1, "MEDIUM");
        assert_eq!(weighted_risk_band(0, 0, 40).1, "HIGH");
        assert_eq!(weighted_risk_band(0, 0, 1200).1, "CRITICAL");
    }

    #[test]
    fn weighted_risk_band_mixed_django_worked_example_is_not_critical() {
        let (score, band) = weighted_risk_band(4, 0, 1081);
        assert!((score - 328.3).abs() < 0.01, "score was {score}");
        assert_eq!(band, "HIGH");
    }

    #[test]
    fn embedded_viz_uses_the_canonical_gitcortex_favicon() {
        assert!(String::from_utf8_lossy(VIZ_INDEX).contains("href=\"/favicon.svg\""));
        assert_eq!(VIZ_FAVICON, include_bytes!("../../../assets/icon.svg"));
    }

    #[test]
    fn history_path_filter_excludes_generated_dependency_trees() {
        assert!(include_history_path("src/lib.rs"));
        assert!(include_history_path("docs/guide.md"));
        assert!(!include_history_path("target/debug/build.rs"));
        assert!(!include_history_path("web/node_modules/pkg/index.js"));
        assert!(!include_history_path("dist/main.js"));
        assert!(!include_history_path("vendor/library.rs"));
    }

    #[test]
    fn graph_page_limits_are_bounded() {
        let query = GraphPageQuery {
            branch: None,
            offset: 0,
            limit: None,
        };
        assert_eq!(query.page_limit(), DEFAULT_GRAPH_CHUNK);

        let too_large = GraphPageQuery {
            branch: None,
            offset: 0,
            limit: Some(usize::MAX),
        };
        assert_eq!(too_large.page_limit(), MAX_GRAPH_CHUNK);

        let zero = GraphPageQuery {
            branch: None,
            offset: 0,
            limit: Some(0),
        };
        assert_eq!(zero.page_limit(), 1);
    }

    #[test]
    fn escape_script_payload_breaks_closing_tag() {
        let malicious = r#"{"name":"</script><script>alert(1)</script>"}"#;
        let escaped = escape_script_payload(malicious);
        assert!(
            !escaped.contains("</script>"),
            "escaped payload still contains an unescaped closing script tag: {escaped}"
        );
        assert!(escaped.contains("<\\/script>"));
    }

    #[test]
    fn escape_script_payload_is_noop_without_slash_sequence() {
        let benign = r#"{"name":"validate_token"}"#;
        assert_eq!(escape_script_payload(benign), benign);
    }

    #[test]
    fn svg_escape_covers_html_entities() {
        let s = svg_escape(r#"<script>&"'</script>"#);
        assert_eq!(s, "&lt;script&gt;&amp;&quot;&#39;&lt;/script&gt;");
    }

    #[test]
    fn cypher_str_escapes_quotes_and_backslashes() {
        // Regression test locking in already-correct Cypher injection defenses.
        let malicious = "O'Brien'; DROP TABLE--\\";
        let escaped = cypher_str(malicious);
        assert_eq!(escaped, "O\\'Brien\\'; DROP TABLE--\\\\");
    }

    #[test]
    fn cypher_id_strips_non_alphanumeric() {
        let id = cypher_id("abc-123'; DROP TABLE--");
        assert!(id.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'));
    }
}

#[cfg(test)]
mod callers_json_tests {
    use super::*;
    use gitcortex_core::graph::{NodeId, NodeMetadata, Span};

    fn callers(count: usize) -> Vec<(Node, EdgeConfidence)> {
        (0..count)
            .map(|i| {
                let node = Node {
                    id: NodeId::new(),
                    kind: NodeKind::Function,
                    name: format!("f{i}"),
                    qualified_name: format!("f{i}"),
                    file: "a.rs".into(),
                    span: Span {
                        start_line: 1,
                        end_line: 1,
                    },
                    metadata: NodeMetadata::default(),
                };
                (node, EdgeConfidence::Extracted)
            })
            .collect()
    }

    #[test]
    fn a_verified_edge_beats_an_inferred_one_from_the_same_caller() {
        let mut rows = callers(1);
        rows.insert(0, (rows[0].0.clone(), EdgeConfidence::Inferred));
        for include_inferred in [false, true] {
            let evidence = collect_callers("target".to_owned(), 1, include_inferred, |_| {
                Ok(rows.clone())
            })
            .unwrap();
            assert_eq!(evidence.hops[0].len(), 1);
            assert_eq!(evidence.hops[0][0].1, EdgeConfidence::Extracted);
            assert_eq!(evidence.inferred_omitted, 0);
        }
    }

    #[test]
    fn the_search_stops_reading_once_the_limit_is_passed() {
        let direct = callers(MAX_AFFECTED);
        let reads = std::cell::Cell::new(0);
        let evidence = collect_callers("target".to_owned(), 2, false, |id| {
            reads.set(reads.get() + 1);
            Ok(if id == "target" {
                direct.clone()
            } else {
                callers(1)
            })
        })
        .unwrap();
        assert!(evidence.truncated);
        assert_eq!(reads.get(), 2);
        assert_eq!(evidence.hops.len(), 2);
    }

    #[test]
    fn a_completed_hop_keeps_its_confidence_when_the_next_is_cut() {
        let mut direct = callers(MAX_AFFECTED);
        direct[0].1 = EdgeConfidence::Resolved;
        let evidence = collect_callers("target".to_owned(), 2, false, |id| {
            Ok(if id == "target" {
                direct.clone()
            } else {
                callers(1)
            })
        })
        .unwrap();
        assert!(evidence.truncated);
        let json = callers_json("id", 2, evidence);
        assert_eq!(json["hops"][0]["nodes"][0]["confidence"], "resolved");
    }

    fn collect(count: usize) -> CallerEvidence {
        collect_callers("target".to_owned(), 1, false, |_| Ok(callers(count))).unwrap()
    }

    #[test]
    fn exactly_the_limit_is_complete() {
        let evidence = collect(MAX_AFFECTED);
        assert!(!evidence.truncated);
        assert_eq!(evidence.hops[0].len(), MAX_AFFECTED);
    }

    #[test]
    fn past_the_limit_is_truncated_with_unknown_risk() {
        let evidence = collect(MAX_AFFECTED + 1);
        assert_eq!(evidence.hops[0].len(), MAX_AFFECTED);
        let json = callers_json("id", 1, evidence);
        assert_eq!(json["truncated"], true);
        assert_eq!(json["risk_level"], "UNKNOWN");
        assert!(
            json["inferred_omitted"].is_null(),
            "{}",
            json["inferred_omitted"]
        );
    }

    #[test]
    fn a_truncated_hop_leaves_weak_confidence_unsettled() {
        let mut rows = callers(2);
        rows[1].1 = EdgeConfidence::Inferred;
        for truncated in [false, true] {
            let evidence = CallerEvidence {
                hops: vec![rows.clone()],
                truncated,
                inferred_omitted: 0,
            };
            let json = callers_json("id", 1, evidence);
            let nodes = &json["hops"][0]["nodes"];
            assert_eq!(nodes[0]["confidence"], "extracted");
            assert_eq!(nodes[1]["confidence"].is_null(), truncated);
        }
    }
}
