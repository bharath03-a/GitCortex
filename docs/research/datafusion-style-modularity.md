# DataFusion-style modularity for GitCortex

> **[wip]** marks code in the unmerged storage-redesign work (`arch/storage-redesign-v16`, SQLite v16 store) targeted for 0.9; those paths do not exist on `main` yet.

Research date: 2026-12-24. Code citations are against the v0.8.2 development line (commit `2e92047`) unless marked **[wip]**, meaning the uncommitted `arch/storage-redesign-v16` checkout. External claims come from primary sources listed at the end. Anything I did not verify against a source is marked **[unverified]**.

## TL;DR

1. **DataFusion's real lesson isn't "have many traits".** It is "built-ins use the same extension API users do, and the core only defines narrow contracts plus a session that wires them". The SIGMOD 2024 paper says built-in file formats "are implemented via the exact same API as user defined TableProviders", and the planner "does not distinguish between user-defined and built-in ExecutionPlans" [S1 §5.2.2, §7.7]. GitCortex already has the trait (`GraphStore`), but its consumers don't use it. They name `KuzuGraphStore` directly 115 times outside tests.
2. **Highest-value, lowest-effort move: make the store swappable in fact, not only on paper.** ADR 0001 says the MCP layer "takes any `T: GraphStore`" and that swapping is "one line in `main.rs`". That isn't true today (§3.1). The in-flight SQLite v16 store makes this urgent: without a `StoreFactory`/`SharedStore` seam, the Kuzu→SQLite cutover is a workspace-wide edit.
3. **Second: one `LanguageRegistry` and one `ResolverPass` pipeline.** Language knowledge is copied into at least 7 extension tables across 4 crates. Cross-file resolution is implemented three times: in the indexer, the Kuzu store and the SQLite store. **[wip]** `sqlite/reconcile.rs:1163` says it "Mirrors `kuzu/bulk.rs` … with 100% identical semantics". These are the GitCortex equivalents of DataFusion's `FileFormat` and `OptimizerRule` lists.
4. **Third: split the fat `GraphStore` (39 methods) into a narrow scan/expand "physical" trait with pushdown capabilities, plus query operators that sit above it.** This mirrors `TableProvider::scan` + `supports_filters_pushdown`. The trait already uses this pattern informally ("default filters in-memory; backends should override with push-down", `store.rs:236-238`, `:261-262`). The cost of the fat trait is visible in **[wip]** `overlay.rs`: about 2,200 of its 3,193 lines re-implement all 39 methods twice, for `OverlayView` and `OverlayGraphStore`.
5. **Fourth: a declarative tool/action registry and a single budget/encoder policy.** Today the tool list is maintained in four places, and budgets are spread across 6 functions with per-action `match` tables.
6. **Don't build** dynamic plugin loading (dylib/WASM), user-defined node/edge kinds, a Cypher/SQL query language for agents, or a general cost-based optimizer. None of them has a user asking for it, and each one fights CLAUDE.md's "simplicity first". Third-party extension should be **compile-time**, through a builder. That's DataFusion's model too: it is a library you embed, not a plugin host.

---

## 1. How DataFusion stays small and swappable

### 1.1 Stated philosophy

- The SIGMOD-Companion '24 paper "Apache Arrow DataFusion: a Fast, Embeddable, Modular Analytic Query Engine" (Lamb et al.) [S1] says DataFusion "can be customized using more than 10 major extension APIs". Figure 1 shows system designers implementing "domain-specific features via extension APIs (blue), rather than re-implementing standard OLAP query engine technology (green)".
- §4 "Deconstructed Databases" sets DataFusion against "monolithic 'one size fits all'" systems: "specialized systems … assembled from reusable high-quality components".
- §5.2.1 deliberately **leaves out** complex catalogs: "catalog management is key system design decision and it is unlikely such implementations would be widely usable." The core ships simple defaults and leaves policy to embedders. Apply the same rule to anything GitCortex can't make "widely usable".
- §7 calls its extension list "a blueprint for other modular query engines and follows best practices for the internal boundaries of more tightly integrated systems". That second half matters for GitCortex: internal boundaries are worth having even with zero third-party plugins.

### 1.2 The pipeline and its seams [S1 §5.1, S2]

| Stage | DataFusion contract | What gets swapped |
|---|---|---|
| Catalog / sources | `CatalogProviderList → CatalogProvider → SchemaProvider → TableProvider` | Where data lives |
| Data source | `TableProvider { schema, scan(state, projection, filters, limit), supports_filters_pushdown → [Exact│Inexact│Unsupported] }` [S4] | Storage engine; pushdown is *negotiated*, not assumed |
| Front end | SQL (`SqlToRel`) or DataFrame (`LogicalPlanBuilder`), both producing the same `LogicalPlan` | Query language (PromQL, Vega, … in §7.5) |
| Analysis | `AnalyzerRule` (semantic checks, type coercion) | Correctness passes |
| Logical optimization | `OptimizerRule`, ordered list, user rules equal to built-ins (§7.6: "Users can also specify the order") | Domain rewrites |
| Physical planning | `QueryPlanner` / `ExtensionPlanner` for `UserDefinedLogicalNode` | Custom operators |
| Physical optimization | `PhysicalOptimizerRule` | Layout and resource-aware rewrites |
| Execution | `ExecutionPlan::execute → SendableRecordBatchStream` | Operators (IOx gap-fill and similar, §7.7) |
| Functions | `ScalarUDF`, `AggregateUDF`, `WindowUDF`, table functions | Vocabulary |
| Environment | `MemoryPool`, `DiskManager`, `CacheManager` (§7.4: "comes with simple implementations, and users who require more tailored policies provide their own") | Resource policy |

### 1.3 Wiring: `SessionStateBuilder` [S3]

One builder owns every registry: `with_analyzer_rule(s)`, `with_optimizer_rule(s)`, `with_physical_optimizer_rule(s)`, `with_query_planner`, `with_scalar/aggregate/window_functions`, `with_catalog_list`, `with_table_factory`, `with_file_formats`, `with_cache_factory`, `with_runtime_env`, … `with_default_features()` "Adds defaults for table_factories, file formats, expr_planners and builtin scalar, aggregate and windows functions" and "overwrites any previously registered items with the same name".

Takeaways:

- **Defaults are just pre-registered extensions.** No privileged path.
- **Registration is by name.** Later registration overrides earlier.
- **The session is a value.** `SessionState` is passed to `scan` and to rules, so components read config from it rather than from globals or env vars.

### 1.4 Crate split [S2]

`datafusion-common` (types/errors) → `-expr` (LogicalPlan, Expr) → `-optimizer` (rules) → `-physical-expr` / `-physical-plan` / `-physical-optimizer` → `-catalog`, `-datasource`, `-session`, `-execution` → `-functions*` (built-in UDF packages) → `-sql` (front end) → `datafusion` (facade + `SessionContext`). Serialization (`-proto`, `-substrait`) is kept separate.

**Rule:** contracts sit low and implementations sit high. Built-in functions live in their own crates that depend only on the contract crates, exactly as a third party's would.

## 2. Patterns from code-intelligence systems

| System | Pattern | Relevance to gcx |
|---|---|---|
| **rust-analyzer** [S5] | Layered crates: `base-db` (inputs, "knows nothing about cargo"), `hir-*` ("not, and will never be, an api boundary"), `hir`, `ide` ("POD types with public fields"), and `rust-analyzer` ("the only crate that knows about LSP and JSON serialization"). Salsa: "a key-value store, but it can also compute derived values"; edits inside a function body never invalidate global derived data; cancellation through revision bumps. | gcx's query logic (`agent.rs`, `search.rs`, `impact.rs`, all tokio-free) lives in `gitcortex-mcp`, and the CLI imports it from there (`cli/src/cmd/query.rs:5,74`). An `ide`-equivalent crate is missing. Also: **only the server crate should know MCP/JSON.** |
| **SCIP** [S6, S7] | Per-document payloads; human-readable string symbol IDs, because LSIF integer IDs let "off-by-one bugs in indexers cause code navigation to fail repo-wide". Goals: "file-level incrementality", "parallel indexing", indexers in any language. Non-goal: easy consumers ("producers … much higher than consumers"). | gcx's `NodeId::stable(key)` (`graph.rs:24`) is already string-keyed. The **[wip]** v16 `file_blobs` table is per-document and content-addressed, the same shape as SCIP. A SCIP *import* frontend would add languages without writing parsers. |
| **stack-graphs / tree-sitter-graph** [S8, S9] | Name-binding rules written declaratively as tree-sitter query stanzas that emit nodes and edges; host-registered functions. Incremental per file. **The stack-graphs repo was archived on 2025-09-09** [S8]. | Shows declarative per-language rules are feasible. Shows too that a full scope-graph engine is heavy to maintain: GitHub dropped it. Borrow the *idea* (query-file-driven extraction for simple languages), not the dependency. |
| **Glean** [S10] | Language-specific schemas, with a language-neutral layer (`codemarkup`) built from **derived predicates**. Derived predicates are either *stored* (materialized) or *on-demand*. Stacked databases add facts over a base. | Maps to gcx closely: per-language parsers emit facts, a neutral layer answers `find_callers` etc. "Stored vs on-demand derivation" is the right frame for resolution edges (stored) vs centrality and clustering (on-demand). Stacked DBs correspond to gcx's branch delta and dirty overlay. |

---

## 3. GitCortex today: what is pluggable, what is hard-wired

### 3.1 Storage: trait exists, consumers bypass it

- `GraphStore: Send + Sync` has 39 methods (`crates/gitcortex-core/src/store.rs:152-801`). Backends are feature-gated (`crates/gitcortex-store/src/lib.rs:5-11`). `MemoryGraphStore` is a stub that returns empty results (`memory.rs:15-40`), so it can't serve as a test double for real queries.
- **The concrete type leaks everywhere.** There are 115 non-test references to `KuzuGraphStore` in `gitcortex-mcp`, `gitcortex-cli` and `gitcortex-viz`. Largest: `mcp/watcher.rs` (28), `mcp/readiness.rs` (17), `mcp/tools.rs` (10), `cli/cmd/export.rs` (10). The server struct holds `store: Arc<Mutex<KuzuGraphStore>>` (`mcp/tools.rs:47`) and opens it directly (`tools.rs:91,95`). `WatcherContext.store` is concrete too (`tools.rs:78`).
- The non-trait methods consumers need are small in number: `has_branch_tables`, `repo_id`, `indexed_source_paths`, open modes (`open`, `open_for_daemon`, `open_for_viz`, …), and GC/compaction. **[wip]** `SqliteGraphStore` duplicates the same inherent open-mode family (`sqlite/mod.rs:91-176`). That duplication is the missing `StoreFactory` trait.
- `Arc<Mutex<Store>>` serializes every read, which throws away **[wip]** SQLite's WAL multi-reader design (`sqlite/mod.rs:1-7`, internal `Mutex<Connection>` at `:50`).
- **ADR drift:** `docs/adr/0001-graphstore-trait.md` claims "The MCP layer takes any `T: GraphStore`" and "Swapping backends is one line in `main.rs`". Neither is true.
- **Good seams already present:** `readiness::inspect(…, store: &dyn GraphStore, …)` (`readiness.rs:279`), `impact::analyze(&dyn GraphStore)` (`impact.rs:34`), `search::search<S: GraphStore + ?Sized>` (`search.rs:265`), and `agent::find_callers<S: GraphStore + ?Sized>` (`agent.rs:314`). **[wip]** `OverlayView<S: GraphStore>` (`overlay.rs:341,1048`) is a true decorator, the gcx analogue of wrapping a `TableProvider`.

### 3.2 Fat trait = informal pushdown

Many trait methods ship an in-memory default plus a comment asking backends to "override with push-down": `list_nodes_page` (`store.rs:236-243`), `list_edges_by_kind` (`:261-269`), `search_by_attributes` (`:272-290`), `graph_stats` (`:295`), `module_dependencies` (`:405-462`, a full join written in Rust over `list_all_nodes` + `list_all_edges`), and `find_type_usages` (`:476`). Each one is a *logical operator with a default physical plan*. The costs:

- Every new query adds a trait method, which every backend and every decorator must handle. **[wip]** `overlay.rs` implements the trait twice (`:1048`, `:2140`).
- A backend can't say "I can do this filter exactly, that one approximately". It overrides the whole method or nothing.

### 3.3 Languages: one trait, seven registries

- `LanguageParser { extensions(), parse() }` (`indexer/src/parser/mod.rs:51-59`) is a clean, stateless contract.
- Registration is a closed `match` (`parser/mod.rs:62-76`). Separately, the knowledge "which extensions exist / which family they belong to" is repeated in:
  - `SUPPORTED_EXTENSIONS` (`indexer/src/indexer.rs:40-42`)
  - `language_extensions_for_path` (`indexer.rs:1021-1033`, commented "Mirrors the store-side helper — kept duplicated to avoid pulling kuzu into the indexer")
  - `kuzu/conv.rs:44-55`
  - `grammar_version_for_path` (`parse_cache.rs:297+`)
  - `wiki::file_lang` (`mcp/wiki.rs:159-170`)
  - `watcher::should_watch` (`mcp/watcher.rs:1360-1382`)
  - **[wip]** the `lang_family INTEGER` column in `sqlite/schema.rs`
- Language-specific resolution logic sits in the *generic* layers: `is_go` / `resolve_go_import` in the indexer (`indexer.rs:721,727`), plus Rust, Python and Go module-scope rules in `gitcortex-core` (`core/src/resolution.rs:72,144,229`). Core is supposed to be "shared types, no I/O". It now holds language semantics.
- Parsers are imperative tree walkers (python.rs 1,758 lines, rust.rs 2,029, typescript.rs 1,520, go.rs 1,228, java.rs 1,217). A `parser/queries/rust.scm` exists but only `parse_cache` hashes it. Parsers don't read it.

### 3.4 Resolution: 8 hard-coded edge families, 3 implementations

- `ParseResult` carries 8 parallel `deferred_*` vectors (`parser/mod.rs:22-43`). `GraphDiff` mirrors them (`core/src/graph.rs:223-240`).
- The indexer runs 7 hand-sequenced resolution calls (`indexer.rs:277-344`) through `resolve_deferred` (`:813`) / `resolve_calls` (`:897`), then copies or clears the vectors on three paths (`:348-354`, `:370-377`, `:512-519`).
- The store resolves the remainder again: `kuzu/mod.rs:558` `resolve_deferred_batch`, `:633` `resolve_calls_batch`, `:1243` name-keyed `affected_names` reconciliation. **[wip]** `sqlite/reconcile.rs:1161-1164` re-implements the same semantics a third time.
- Adding an edge kind therefore touches `EdgeKind`, `ParseResult`, `GraphDiff`, the indexer sequencing, two or three store reconcilers, and `SCHEMA_VERSION` (`schema.rs:3`).

### 3.5 MCP tools: one router, four lists

- There are 32 `#[tool]` methods on `GitCortexServer` (`mcp/tools.rs:423-1848`). Each tool name also has to appear in:
  - the compact-mode disable list (`tools.rs:374-417`)
  - the `gcx` dispatch `match` with 28 arms that hand-decode JSON per action (`tools.rs:1848-2270`)
  - `guidance::DISPATCH_ACTIONS` (`guidance.rs:35`)
  - `agent_envelope_budget` (`tools.rs:2440-2468`)
- `planner::PlannedAction` (7 variants, `planner.rs:14-22`) is a fifth, partial list. It is an NL→typed-action front end, a tiny `SqlToRel`.

### 3.6 Budgets and encoding: scattered policy

- The global budget comes from the `GCX_RESPONSE_BUDGET` env var, read in the constructor (`tools.rs:99-103`). Size is estimated as bytes/4 (`tools.rs:327-342`).
- Per-action overrides are a string `match` (`tools.rs:2440-2468`). Four bespoke truncators live in `agent.rs` (`apply_symbol_context_budget` `:925`, `apply_search_budget` `:1160`, `apply_subgraph_budget` `:1463`, `apply_budget` `:1476`), plus `enforce_envelope_budget` (`:1282`).
- Separate research (`docs/research/tool-result-token-efficiency.md`) shows the encoding choice (JSON vs text, `structuredContent`) is client-dependent. Today nothing abstracts that choice.

### 3.7 Search, embeddings, analyses

- Ranking is a fixed scoring function built from constants (`search.rs:164-247`: `EXACT_CASE_BONUS`, `TEST_FILE_PENALTY`, `kind_boost`).
- `Embedder` is a concrete fastembed AllMiniLM-L6-v2 (`embeddings.rs:132-152`) with `DIM = 384` and `SIMILARITY_THRESHOLD = 0.50` hard-coded (`:25-26`). `SemanticIndex` is a flat-file brute-force top-k (`:36`, `:99`).
- Centrality, clustering, impact and tour are free functions generic over `GraphStore` (`centrality.rs:37`, `clustering.rs:57`, `impact.rs:34`). That's already the right shape for on-demand derived analyses, Glean-style.

### 3.8 Inputs

- `SourceProvider` (`tree_source.rs:85`, `pub(crate)`) already abstracts disk vs git-tree input, as in rust-analyzer's `base-db`. `ParseCache` (`parse_cache.rs`) is a content-addressed memo of parse output keyed by bytes + grammar fingerprint. That is salsa's input/derived split, in miniature.

---

## 4. Proposed component model

### 4.1 Mapping

| DataFusion | GitCortex component | Status | Keep / build |
|---|---|---|---|
| `FileFormat` / `TableProviderFactory` | `LanguageFrontend` + `LanguageRegistry` | trait exists, registry hard-coded ×7 | **Build** registry (P2) |
| `AnalyzerRule` / `OptimizerRule` | `ResolverPass` (cross-file edge derivation) | 3 copies, hard-coded sequence | **Build** (P3) |
| `TableProvider` (+ pushdown negotiation) | `GraphSource` (scan/expand) | fat `GraphStore` | **Build narrow trait under the existing one** (P4) |
| `CatalogProviderList` | `StoreFactory` (repo → branch snapshot) | inherent `open_for_*` ×2 | **Build** (P1) |
| `LogicalPlan` + `LogicalPlanBuilder` | `GraphQuery` plan (Seek/Expand/Filter/Rank/Limit) | implicit in 39 methods + 32 tools | **Defer**: build only if P4 shows wins |
| `ExecutionPlan` | store-native vs in-memory operator | implicit in default trait methods | Comes with P4 |
| `SqlToRel` (front end) | `planner::plan_question`, MCP params, CLI args | 3 front ends, 1 shared core (`agent.rs`) | **Extract** core crate (P1) |
| UDF registries | `ToolRegistry` of `Action`s | 4 parallel lists | **Build** (P2) |
| `MemoryPool` / env policy | `BudgetPolicy` + `ResultEncoder` | 6 functions + env var | **Build** (P2) |
| `CacheManager` | `ParseCache`, embedding index | concrete, fine | Keep |
| `SessionStateBuilder` | `GcxSessionBuilder` | absent (env vars + constructors) | **Build** (P1, grows each phase) |
| Extension node | Decorator store (`OverlayView`) | **[wip]** exists | Becomes cheap after P4 |

### 4.2 Crate layout (target)

```
gitcortex-core        types, schema, GraphDiff, contracts only (traits below); no language rules
gitcortex-lang        LanguageFrontend impls + LanguageRegistry::with_defaults(); language resolution rules (moved from core/resolution.rs, indexer go_modules)
gitcortex-indexer     differ, SourceProvider, ParseCache, ResolverPass pipeline (backend-agnostic)
gitcortex-store       KuzuStore, SqliteStore, MemoryStore (real in-memory impl), StoreFactory impls
gitcortex-query  NEW  agent.rs/search/impact/centrality/clustering/tour/wiki/planner; BudgetPolicy; sync, no tokio, no rmcp  (≈ rust-analyzer `ide`)
gitcortex-mcp         rmcp server, ToolRegistry → Actions in gitcortex-query, watcher, daemon; only crate that knows MCP/JSON wire
gitcortex-cli         clap front end over gitcortex-query + GcxSessionBuilder
gitcortex-viz         unchanged
```

`gitcortex-lang` is optional. Keeping the frontends in `gitcortex-indexer` is fine if the crate count is a concern. The non-negotiable part is "core has no language rules".

### 4.3 Trait sketches

The contracts live in `gitcortex-core` and are sync, per ADR 0002.

```rust
// ── Languages (≈ FileFormat) ─────────────────────────────────────────────
pub struct LanguageId(pub &'static str);          // "rust", "python", ... ; string, not enum

pub trait LanguageFrontend: Send + Sync {
    fn id(&self) -> LanguageId;
    fn extensions(&self) -> &'static [&'static str];
    /// Resolution scope: languages whose symbols may satisfy this one's references.
    fn family(&self) -> &'static str { self.id().0 }
    /// Fingerprint for ParseCache invalidation (replaces grammar_version_for_path match).
    fn grammar_fingerprint(&self) -> [u8; 32];
    fn parse(&self, path: &Path, source: &str) -> Result<ParseResult>;
    /// Optional language-specific name scoping used by resolver passes
    /// (Rust module paths, Go import paths, Python packages).
    fn scope(&self) -> Option<&dyn ScopeRules> { None }
}

pub struct LanguageRegistry { by_ext: HashMap<&'static str, Arc<dyn LanguageFrontend>> }
impl LanguageRegistry {
    pub fn empty() -> Self;
    pub fn with_defaults() -> Self;               // rust, python, ts/js, go, java, markdown
    pub fn register(self, f: Arc<dyn LanguageFrontend>) -> Self;   // later wins, like DataFusion
    pub fn for_path(&self, p: &Path) -> Option<&dyn LanguageFrontend>;
    pub fn extensions(&self) -> impl Iterator<Item = &str>;        // replaces SUPPORTED_EXTENSIONS, should_watch
    pub fn same_family(&self, a: &Path, b: &Path) -> bool;         // replaces 2 language_extensions copies
}
```

```rust
// ── Deferred references: one shape instead of 8 vectors ─────────────────
pub struct RawRef { pub src: NodeId, pub kind: EdgeKind, pub target: String, pub line: Option<u32> }
// ParseResult { nodes, edges, refs: Vec<RawRef> }, and GraphDiff { ..., unresolved: Vec<RawRef> }
// ([wip] sqlite already models exactly this as OverlayRawRef / raw_refs_deflate.)

// ── Resolution (≈ OptimizerRule; ordered, user rules equal to built-ins) ─
pub trait SymbolIndex {                             // implemented by diff-local maps AND by stores
    fn candidates(&self, name: &str, family: &str) -> Vec<CandidateRef>;
    fn imported_names(&self, file: &Path) -> &HashSet<String>;
}
pub trait ResolverPass: Send + Sync {
    fn name(&self) -> &'static str;
    fn handles(&self, kind: &EdgeKind) -> bool;
    /// Pure: refs + index in, edges + leftovers out. No I/O, so one impl serves indexer, Kuzu and SQLite.
    fn resolve(&self, refs: &[RawRef], idx: &dyn SymbolIndex, langs: &LanguageRegistry)
        -> Resolved;                                // { edges: Vec<Edge>, unresolved: Vec<RawRef> }
}
// Built-ins: CallResolver (qualifier + import confidence), NameResolver (Uses/Implements/Inherits/Throws/Annotated),
// DocRefResolver (cross-family). The store's job shrinks to "provide a SymbolIndex over persisted facts".
```

```rust
// ── Storage (≈ CatalogProvider + TableProvider) ──────────────────────────
pub trait StoreFactory: Send + Sync {
    type Store: GraphStore + StoreAdmin;
    fn open(&self, repo_root: &Path, mode: OpenMode) -> Result<Self::Store>;  // Hook|Daemon|ReadOnly|Viz|Init
}
pub trait StoreAdmin {                               // the 5–6 inherent methods consumers actually call
    fn repo_id(&self) -> &str;
    fn has_branch(&self, branch: &str) -> Result<bool>;
    fn indexed_source_paths(&self, branch: &str) -> Result<Vec<PathBuf>>;
    fn maintenance(&mut self, budget: MaintenanceBudget) -> Result<MaintenanceReport>;  // gc/compact/reclaim
}
pub type SharedStore = Arc<dyn GraphStoreSync>;      // reads &self; writes via internal lock (sqlite already does this)

// Narrow physical trait (P4). Existing GraphStore methods become provided methods / operators over it.
pub trait GraphSource: Send + Sync {
    fn scan_nodes(&self, b: &str, pred: &NodePredicate, limit: Option<usize>) -> Result<Vec<Node>>;
    fn expand(&self, b: &str, from: &[NodeId], spec: &ExpandSpec) -> Result<Vec<(Edge, Node)>>; // kinds, dir, min_confidence, hops
    fn supports(&self, pred: &NodePredicate) -> Pushdown;   // Exact | Inexact | Unsupported
    fn supports_expand(&self, spec: &ExpandSpec) -> Pushdown { Pushdown::Unsupported } // e.g. native var-length paths
    fn stats(&self, b: &str) -> Result<GraphStats>;
}
```

```rust
// ── Tools / actions (≈ UDF registry) ─────────────────────────────────────
pub struct ActionSpec {
    pub name: &'static str,
    pub when: &'static str,             // feeds DISPATCH_ACTIONS + descriptions
    pub compact_visible: bool,          // replaces disable list
    pub budget: BudgetClass,            // replaces agent_envelope_budget match
    pub params: fn() -> schemars::Schema,
}
pub trait Action: Send + Sync {
    fn spec(&self) -> &ActionSpec;
    fn call(&self, ctx: &QueryContext, params: serde_json::Value) -> Result<ActionOutput>; // sync; mcp wraps in spawn_blocking
}
// The MCP layer builds both the full router and the `gcx` dispatch from one Vec<Arc<dyn Action>>.
// rmcp's #[tool] macros can stay for the full-mode schema, generated from the same specs, if the macro is kept.

// ── Output policy (≈ MemoryPool: simple default, replaceable) ────────────
pub trait BudgetPolicy: Send + Sync {
    fn budget_for(&self, action: &str, class: BudgetClass) -> TokenBudget;
    fn estimate(&self, v: &serde_json::Value) -> usize { v.to_string().len() / 4 }
}
pub trait ResultEncoder: Send + Sync {          // JSON-structured | compact text | both (client-dependent)
    fn encode(&self, out: &ActionOutput, budget: TokenBudget) -> EncodedResult;
}

// ── Embeddings ───────────────────────────────────────────────────────────
pub trait Embedder: Send + Sync {
    fn model_id(&self) -> &str;                  // part of index fingerprint (FORMAT_VERSION today)
    fn dim(&self) -> usize;
    fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>>;
}
```

```rust
// ── Session (≈ SessionStateBuilder) ──────────────────────────────────────
let session = GcxSession::builder(repo_root)
    .with_default_features()                 // default languages, resolvers, actions, Kuzu/SQLite factory, JSON encoder
    .with_language(Arc::new(KotlinFrontend))  // third-party crate
    .with_resolver_pass(Arc::new(SpringRouteResolver))
    .with_action(Arc::new(MyOrgOwnershipAction))
    .with_store_factory(SqliteStoreFactory)
    .with_budget_policy(FixedBudget::from_env_or(2000)) // env read once here, not in constructors
    .build()?;
gitcortex_mcp::serve(session).await
```

How third parties extend: they write a binary crate depending on `gitcortex-mcp`, register components through the builder, and ship their own `gcx`. That is DataFusion's model (InfluxDB IOx, Comet and others embed it; they don't load plugins into it). No ABI, no dylib, no WASM.

### 4.4 What NOT to abstract (simplicity guardrails)

| Temptation | Why not | Do instead |
|---|---|---|
| Runtime plugins (dylib/WASM/subprocess) | No stable Rust ABI. Security surface in a git hook. Zero demand. | Compile-time builder. Revisit if someone ships an out-of-tree language. |
| Open-ended `NodeKind`/`EdgeKind` (strings) | Schema evolution, the Kuzu DDL and tool semantics all depend on a closed set. `SCHEMA_VERSION` bumps are the safety net. | Keep the enums. Only `LanguageId` becomes a string. |
| A Cypher/SQL/Datalog surface for agents | The planner already "fails closed"; no free-form queries is a safety feature (`tools.rs` `plan_query` description). Agents do worse with open query languages than with typed tools [unverified for gcx; see the efficiency research doc]. | Typed actions over a plan, internally only. |
| Cost-based optimizer | Graph sizes are small. Rules + pushdown capture almost all the value. | Rule list plus `supports()` negotiation. |
| Async traits | ADR 0002: tokio only in mcp. DataFusion is async because of object stores, and gcx isn't. | Sync traits; mcp uses `spawn_blocking`. |
| Pluggable watcher/readiness | One correct implementation that depends on git semantics. Its complexity is about correctness, not variation. | Make it take `SharedStore` + `LanguageRegistry`. Nothing more. |
| Pluggable ranking via trait | One scorer with constants. A trait adds indirection with no second impl. | Move constants into a `RankConfig` struct on the session; add a trait only once a second ranker exists (e.g. embeddings fusion). |
| `GraphSource` + logical plan in one go | Large rewrite risk across 30 tools. | P4 is gated: do it only if the overlay and SQLite work demonstrate the fat-trait tax. |

---

## 5. Themes and improvement ideas (beyond modularity)

Ranked by impact ÷ effort. Effort: S < 1 week, M 1–3 weeks, L > 3 weeks, for one developer.

| # | Idea | Impact | Effort | Notes |
|---|---|---|---|---|
| 1 | **`StoreFactory` + `SharedStore` (dyn) everywhere.** Delete concrete `KuzuGraphStore` from mcp/cli/viz. | High: unblocks the SQLite v16 cutover and concurrent reads | S–M | Mostly type-signature churn (`watcher.rs`, `readiness.rs`, `tools.rs`). Mechanical. |
| 2 | **Single resolution library** (`RawRef` + `ResolverPass` + `SymbolIndex`) shared by indexer, Kuzu and SQLite | High: removes a 3-way semantic drift risk on the core correctness path | M | Back it with a differential test: same fixture through all three paths gives identical edges. The `reconcile_fault_tests` style already exists. |
| 3 | **`LanguageRegistry`** (one table) | Medium-high: adding a language goes from ~8 files to 1 | S | Pure refactor, easily verified. |
| 4 | **Provenance on edges**: extend `EdgeConfidence` (`schema.rs:151`) with `resolver` name + reason (`same_file`/`imported`/`qualified`/`name_only`) | High for agent trust: answers can explain *why* an edge exists. Supports cross-branch "evidence" (`cross_branch/mod.rs:62`) | S–M | Falls out of #2: each `ResolverPass` stamps its name. Stored as a small int. |
| 5 | **Action registry + budget/encoder policy** | Medium: removes 4-list drift; makes the token experiments (#195–#198) single-point changes | M | Tests already assert compact list size (`guidance.rs:287`) and that the action list stays consistent with the router (`guidance.rs:347-370`); keep them. |
| 6 | **Extract `gitcortex-query`** (sync `ide` layer) | Medium: CLI stops depending on the MCP server crate; cleaner tests | S–M | `agent.rs`, `search.rs` and `impact.rs` have no tokio, so this is a move, not a rewrite. |
| 7 | **Real `MemoryGraphStore`** (petgraph-backed) | Medium: fast unit tests for query logic without a native DB; doubles as an oracle for differential tests | M | Easier after P4 (only `GraphSource` to implement). |
| 8 | **Early cutoff in incremental resolution** (salsa-style) | Medium: re-resolve other files only when a changed file's *exported symbol set* changes, not on body-only edits | S–M | Name-keyed `affected_names` already exists (`kuzu/mod.rs:1243`). Verify whether it already skips body-only edits before building. |
| 9 | **Narrow `GraphSource` + pushdown negotiation** | Medium-high long term: new queries stop costing N backend impls; overlay shrinks by ~2k lines | L | Gate on #1, #2 and #7. Do it incrementally: re-express default methods on `GraphSource` one by one. |
| 10 | **Unified eval harness as a component**: one `EvalCase { repo, question, expected_ids }` runner across `search_eval.rs`, `cross_branch/eval/*`, `docs/benchmarks/*` | High for release decisions (memory: "release only after eval metrics") | M | Make evals run against any `GcxSession` so ablations (resolver on/off, ranker A/B) are one builder line. |
| 11 | **Graph-query plan + rule optimizer** (Seek→Expand→Filter→Rank→Budget) | Medium: budget-aware limit pushdown, file-diversification as a rule (#146), uniform `truncated`/cursor semantics | L | Speculative until #9 lands. Main payoff is token efficiency, by pushing `Limit(budget)` to the source. |
| 12 | **SCIP import frontend** | Medium: compiler-accurate edges for languages with SCIP indexers (Java, TS, Python, Rust, C++) | M–L | A `LanguageFrontend` that emits `Resolved` edges directly. Opt-in; would need an external indexer at index time, which conflicts with the near-instant hook path, so run it in background only. |
| 13 | **Query-file (tree-sitter `.scm`) frontends for simple languages** | Low-medium: cheap breadth (e.g. Kotlin, C#, Ruby definitions only) | M | Inspired by tree-sitter-graph [S9]. Don't adopt stack-graphs (archived [S8]). |
| 14 | **Pluggable `Embedder`** | Low today | S | Only if users ask for a different model or an API. Must fold `model_id` into the index fingerprint. |

Further themes worth naming:

- **Stored vs on-demand derivation** (Glean [S10]): resolution edges are *stored*; centrality, clusters, god nodes and tours are *on-demand*. Make that explicit. On-demand analyses should memoize per `mutation_epoch` (`store.rs:793`) and not recompute on every call.
- **The session as value, config not from env**: `GCX_RESPONSE_BUDGET` (`tools.rs:99`), parse-cache settings (`parse_cache::settings_from_env`, `:88`) and others should be read once in the builder. That makes tests deterministic.
- **The API boundary owns serialization** (rust-analyzer [S5]): `gitcortex-query` returns typed structs, and only `gitcortex-mcp`/`cli` pick JSON vs text. This is where `ResultEncoder` lives.

---

## 6. Phased migration (each phase shippable alone)

**P0: fix the record (S).** Update ADR 0001 to describe reality and the target. Add an ADR for "compile-time extension via `GcxSessionBuilder`; no runtime plugins".
*Risk:* none.

**P1: Store seam + session skeleton (S–M).** Ideally lands *before* the SQLite cutover.
- Add `StoreFactory`, `StoreAdmin` and `OpenMode`. Implement them for Kuzu and **[wip]** SQLite.
- Replace `Arc<Mutex<KuzuGraphStore>>` with `SharedStore` in `tools.rs`, `watcher.rs`, `readiness.rs`, `tree_jobs.rs`, `server.rs`, cli and viz.
- Add `GcxSession::builder()` holding only the store factory + budget.
- Extract `gitcortex-query`, a file move of `agent`, `search`, `impact`, `centrality`, `clustering`, `tour`, `wiki` and `planner`.
- *Verify:* `rg KuzuGraphStore crates/gitcortex-{mcp,cli,viz}/src` hits only the factory registration. All existing tests pass on both backends via a feature flag.
- *Risks:* (a) Lock semantics change. Today one `Mutex` serializes writes and reads, and moving to internal locking could expose races in watcher/apply paths, so keep an outer write lock at first. (b) Object safety: `GraphStore` default methods with generics need care (ADR 0001 already notes this). (c) It conflicts with the uncommitted v16 branch, so do it on top of that branch after rebasing on `main`, as the handoff requires.

**P2: Registries (S–M).**
- Add `LanguageRegistry` and delete the 6 duplicate extension tables. The **[wip]** `lang_family` column maps from `LanguageFrontend::family()`.
- Add the `ActionSpec` registry: compact list, dispatch table, `DISPATCH_ACTIONS` and budget classes all derived from one `Vec`.
- Add `BudgetPolicy` and a JSON-only `ResultEncoder` default (behaviour-identical).
- *Verify:* golden tests on `tools/list` output (bytes identical) and on 2–3 tool responses. Re-run the token benchmark with zero delta expected.
- *Risks:* the rmcp `#[tool]` macro wants literal descriptions (comment at `tools.rs:376`), so keep the macro for schemas and generate only the derived lists. Possible parse-cache invalidation if the fingerprint computation changes, so keep the bytes identical.

**P3: Resolution library + provenance (M).**
- Collapse the 8 `deferred_*` vectors into `Vec<RawRef>`. This is a `GraphDiff` serde change, so check whether any persisted or cached form exists: `ParseCache` stores `ParseResult` and needs a version bump.
- Add the `ResolverPass` built-ins and `SymbolIndex` implemented by the diff-local maps, the Kuzu store and the SQLite store.
- Stamp the resolver name and reason into edges as the provenance column.
- *Verify:* differential test (indexer-only full index vs store-side incremental vs SQLite) over the cross-branch eval corpora gives an identical edge set. `search_eval` and the benchmark show no regression.
- *Risks:* the largest correctness risk in the plan, because resolution is the precision/recall core. A performance regression is possible too: #145/#147 made resolution bulk and in-memory, so `SymbolIndex` must allow batch lookups, not per-ref round-trips. Needs a `SCHEMA_VERSION` bump for the provenance column.

**P4: Narrow `GraphSource` with pushdown (L, gated).**
- Introduce `GraphSource`. Re-implement `GraphStore` provided methods as operators over it, one query at a time. Backends advertise `supports()`.
- `OverlayView` reimplements only `GraphSource`.
- Implement a real `MemoryGraphStore`.
- *Gate:* go only if P1–P3 are done and the overlay/SQLite maintenance cost is still hurting.
- *Risks:* query latency regressions where Kuzu or SQLite had hand-tuned whole-query implementations. Mitigate by keeping a method-level override as an escape hatch: the DataFusion "Exact pushdown" equivalent is "backend claims the whole operator".

**P5: Query plan + rules (L, speculative).** `GraphQuery` logical plan, a small rule list (limit/budget pushdown, file diversification, confidence filter pushdown) and `plan_question` compiling to it. Do this only if P4 lands and the token-efficiency work shows that limit pushdown is the bottleneck.

**Ongoing:** eval harness as a session-parameterized runner (#10), shippable at any time. It is the yardstick for P3–P5.

---

## Sources

- [S1] Lamb, Shen, Heres, Chakraborty, Kabak, Hsieh, Sun. "Apache Arrow DataFusion: a Fast, Embeddable, Modular Analytic Query Engine." SIGMOD-Companion '24. https://doi.org/10.1145/3626246.3653368 (PDF: https://andrew.nerdnetworks.org/pdf/SIGMOD-2024-lamb.pdf). Cited §4, §5.1–5.2, §7.1–7.7.
- [S2] DataFusion crate docs (crate split, extension points, planning pipeline): https://docs.rs/datafusion/latest/datafusion/
- [S3] `SessionStateBuilder`: https://docs.rs/datafusion/latest/datafusion/execution/session_state/struct.SessionStateBuilder.html
- [S4] `TableProvider` and `TableProviderFilterPushDown`: https://docs.rs/datafusion/latest/datafusion/catalog/trait.TableProvider.html
- [S4b] DataFusion extensions overview: https://datafusion.apache.org/library-user-guide/extensions.html
- [S5] rust-analyzer architecture: https://rust-analyzer.github.io/book/contributing/architecture.html
- [S6] SCIP repository: https://github.com/sourcegraph/scip
- [S7] SCIP design doc: https://github.com/scip-code/scip/blob/main/docs/DESIGN.md
- [S8] GitHub stack-graphs (archived 2025-09-09): https://github.com/github/stack-graphs
- [S9] tree-sitter-graph DSL reference: https://docs.rs/tree-sitter-graph/latest/tree_sitter_graph/reference/index.html
- [S10] Glean derived predicates: https://glean.software/docs/derived/
- Internal: `docs/adr/0001-graphstore-trait.md`, `docs/adr/0002-tokio-async-boundary.md`, `docs/ARCHITECTURE.md`, `docs/research/tool-result-token-efficiency.md`, `docs/plans/v0.8.2-handoff.md`.
