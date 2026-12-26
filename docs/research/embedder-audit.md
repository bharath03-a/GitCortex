# Embedder audit: how reusable are GitCortex crates today?

Date: 2026-12-25. Code: commit `37f6ef2` (v0.8.1). No builds run; deps from `cargo tree --offline -e normal,build`.
Context: `docs/research/datafusion-style-modularity.md` (phases P0–P5).

## Verdict

- **core**: embeddable now (15 crates, pure Rust). Weak as a *contract*: no `#[non_exhaustive]`, no diff-format version, language-specific logic leaked in.
- **indexer**: usable for a full index in ~10 lines, but forces libgit2 (C) + 7 tree-sitter grammars (C), requires a git repo, and leaves incremental resolution to the store.
- **store**: Kuzu C++ by default; the only non-C++ backend is a stub returning empty results. Mostly "gcx's storage", not a kit piece.
- **mcp**: an application, not a library (337 crates: tokio, ort/onnx, tokenizers, reqwest, kuzu, git2). Reusable analyses (search, impact, centrality) are trapped here.
- **viz/cli**: apps. viz hard-codes `KuzuGraphStore`; owns the graph-json v1 export contract.

## 1. Dependency weight

| Crate | Unique deps | Native / heavy | Pure-Rust embedder forced to compile |
|---|---|---|---|
| gitcortex-core | 15 | none | serde, thiserror, uuid (v4+v5) |
| gitcortex-indexer | 71 | `git2`→`libgit2-sys`+`libz-sys` (C, via `cc`); 7 tree-sitter grammars (C); rayon | libgit2 always (no feature gate; indexer has no `[features]`) |
| gitcortex-store (default) | 58 | `kuzu` 0.11 → `cxx`, `cxx-build`, `cmake` (full C++ DB build) | Kuzu, unless `--no-default-features --features memory` (37 deps) |
| gitcortex-mcp | 337 | kuzu, libgit2, tokio(full), `fastembed`→`ort`/`ort-sys` (ONNX, downloads binaries at build), `tokenizers`+`onig_sys`+`esaxx-rs` (C/C++), `hf-hub`, `reqwest`, `ureq`, `image`, `ndarray`, rmcp, notify | everything; nothing is feature-gated |
| gitcortex-viz | (not counted) | axum, tokio, kuzu via store, embedded JS bundle (`include_bytes!` of `dist-viz/`) | |

Notes:
- `tokio` is correctly confined to mcp/viz/cli. Indexer/store are sync, as CLAUDE.md promises.
- Workspace pins `tokio = { features = ["full"] }` and `fastembed` with `ort-download-binaries`, `online`; any downstream of mcp inherits network-at-build-time.
- No crate offers a "pure Rust" build. Floor for core+indexer is a C toolchain (tree-sitter is unavoidable; libgit2 is avoidable).

## 2. Public API surface

**core** (`lib.rs`: `error`, `graph`, `resolution`, `schema`, `store`, all `pub mod`)
- Good: `Node`, `Edge`, `GraphDiff`, `NodeKind`, `EdgeKind`, `EdgeConfidence`, `NodeMetadata`, `DefinitionText` are plain serde structs with doc comments. 0 non-test unwrap/expect/panic.
- `GraphStore` (`store.rs:152`): 39 methods, **17 required** (`memory.rs` shows the minimum set). Every method takes `branch: &str`, so git-branch namespacing is baked into the contract.
- Leaks: `resolution.rs` (886 lines) is all `pub fn` with Go/Rust/Python module rules (`go_package_target`, `rust_module_scope`, `python_file_module_segments`). It is internal policy, not shared types.
- `GitCortexError`: String-only variants (`Git(String)`, `Store(String)`), no source chaining, no `Other(Box<dyn Error>)` for a third-party store, not `#[non_exhaustive]`.
- Stale doc: `NodeId` says "UUID v4 assigned at parse time"; the indexer rewrites to UUID v5 (`indexer.rs:770`, key `gitcortex:symbol:v1\0file\0kind\0qname[\0sig\0n]`).
- `CallersDeep.risk_level: &'static str` is stringly typed.

**indexer** (`pub mod differ, indexer, parser`; `pub use IncrementalIndexer`)
- Entry points: `IncrementalIndexer::new(root)`, `run(from_sha)`, `run_tree(rev, from_sha)`, `run_tree_unreserved`, `index_files_from_disk(paths)`. All return `GraphDiff` with no store. This is the right shape.
- `run(None)` resolves cross-file edges in memory (`indexer.rs:277-342`), so a full index is self-contained. `run(Some(sha))` defers all name resolution to the store (`:343-353`); a custom store must reimplement Kuzu's resolver (`kuzu/mod.rs:558,633,1243`).
- `deferred_*` vectors are always repopulated with every raw ref, including ones already resolved (`:363-370`). Nothing documents that consumers must not re-resolve them on full runs. This is a semantic trap.
- `parser::parser_for_path` + `LanguageParser` are `pub`, but the stable-ID remap is private. Calling a parser directly yields random v4 IDs. The `match` registry is closed (`parser/mod.rs:62`); no way to add a language.
- `SourceProvider` (git tree vs disk) is `pub(crate)` (`tree_source.rs:85`). No git-free entry point; `Differ::open` needs a repo.
- Env vars read inside library: `GCX_TIMING` (`indexer.rs:156`), parse-cache settings (`parse_cache.rs:92`, called by `run_tree`), cache dir fallback to `/tmp`.
- 1 non-test `expect` (`typescript.rs:1109`, invariant-guarded). 14.4k LOC.

**store** (`branch`, `meta`, `usage`, `kuzu`, `schema`, `memory`)
- `meta`/`usage`/`branch` are gcx app policy (repo registry, GC, data-dir inventory, `GCX_STORE_PATH`/`XDG_*`/`HOME` resolution in `branch.rs:540-634`). They don't belong in a reusable backend crate.
- `MemoryGraphStore` is a no-op stub (apply_diff discards), so it is useless to embedders and as a test oracle.
- 0 non-test panics.

**mcp**: 20 `pub mod`s under `mcp::` (`agent`, `search`, `impact`, `centrality`, `clustering`, `tour`, `wiki`, `planner`, `server`, `tools`, …) plus `embeddings`. Generic analyses exist (`search<S: GraphStore + ?Sized>`, `impact::analyze(&dyn GraphStore)`), but you get them only with the full server dependency set. 35 non-test unwrap/expect, 33 in `cross_branch/eval/mod.rs` (eval harness shipped in the lib crate). 31k LOC. Consumers name `KuzuGraphStore` 115 times in mcp/cli/viz.

**Docs lints**: no `#![deny(missing_docs)]`/`warn` in any crate. No `#[non_exhaustive]` anywhere. No `[package.metadata.docs.rs]`. No `examples/`. Crate READMEs (core/indexer/store) tell users to depend on `"0.2"`; mcp has none.

## 3. Schema as contract

What exists:
- `SCHEMA_VERSION = 15` (`core/schema.rs:7`) is the **store's on-disk** version ("re-index on mismatch"). It conflates storage layout with the interchange model; there is no `GraphDiff`/model format version.
- serde: enums `rename_all = "snake_case"`; `Edge.line`/`confidence` and `GraphDiff.source_hashes` use `#[serde(default)]`, a good start. `NodeKind`/`EdgeKind` lack `#[serde(other)]`/`#[non_exhaustive]`, so a new variant breaks older readers and is a semver break.
- Edge semantics are documented per variant (direction, confidence ladder Extracted > Resolved > Inferred). Several `NodeKind`s (Struct, Enum, Function, …) have no doc.
- A real external contract exists elsewhere: `docs/schemas/gitcortex-graph-v1.schema.json` (`format: "gitcortex.graph"`, `schema_version: 1`), owned by **viz** (`GRAPH_JSON_SCHEMA_VERSION`, `viz/src/export/graph_json.rs:6`). The core types are not tied to it.

SCIP mapping (scip.proto):

| SCIP | GitCortex | Fit / gap |
|---|---|---|
| `Index.metadata` (tool, project_root) | repo/branch/sha (only in export v1 `meta`; `GraphDiff` has no header) | add header |
| `Document` (relative_path, language, occurrences, symbols) | `NodeKind::File` node + nodes grouped by `Node.file` | language not stored; derived from extension in ~7 places |
| `SymbolInformation.symbol` (scheme/package/descriptors) | `qualified_name` + UUIDv5 `NodeId` | need a SCIP symbol formatter; no package/version manager info |
| `SymbolInformation.kind` | `NodeKind` | direct for Module/Struct/Enum/Trait/Interface/TypeAlias/Function/Method/Property/Constant/Macro/EnumMember; Folder/Section/Route/Annotation have no clean equivalent [unverified exact enum names] |
| `display_name`, `documentation`, `signature_documentation` | `name`, `definition.doc_comment`, `definition.signature` | good |
| `enclosing_symbol` | `Contains` edge parent | derivable |
| `Occurrence` (range, symbol_roles=Definition) | `Node.span` (lines only) + `DefinitionText.start_byte/end_byte` | **no column ranges**; SCIP needs line+col |
| `Occurrence` (role Reference/Import) | `Calls` (line only), `Imports`, `References`, `Uses` | only call edges carry a line; others have no location |
| `Relationship.is_implementation` | `Implements`, `Inherits` | good |
| `Relationship.is_type_definition` / `is_reference` | `Uses` (partial) | lossy |
| (none) | `Calls`, `Throws`, `Annotated`, `HandledBy`, `EdgeConfidence` | gcx-only; SCIP is occurrence-based and assumes precise resolution |

Conclusion: gcx → SCIP export is feasible but lossy (needs columns per reference). SCIP → gcx import (ingest scip-rust/scip-typescript output as a high-confidence `Resolved` source) is the more strategic direction, and it needs a public "external facts" input to the resolver (P3).

## 4. Publishing

- All six crates publish to crates.io in lockstep via `.github/workflows/publish.yml` (`cargo publish -p gitcortex-core … gitcortex` with `--no-verify`). No `publish = false` anywhere.
- crates.io now: core 0.8.1 (1,104 downloads, 296 recent), indexer 0.8.1 (646), store 0.8.1 (808), mcp 0.8.1 (438).
- Lockstep 0.x means every app release is a potential semver break for library users. No stability policy or changelog per crate. The `--no-verify` publish means library crates are never built standalone from the packaged tarball.

## 5. Gap list → "core + indexer + your own store in ~30 lines"

Today a full-index embed is about 10 lines (`IncrementalIndexer::new(root)?.run(None)?`, then iterate `diff.added_nodes/added_edges`). It breaks down on: libgit2 required; incremental runs needing your store to resolve `deferred_*`; `GraphStore` needing 17 methods; no language extension.

| # | Gap | Effort | Phase |
|---|---|---|---|
| 1 | Document the model contract: `#[non_exhaustive]` on `NodeKind`/`EdgeKind`/`EdgeConfidence`/`GitCortexError`; add `MODEL_VERSION` separate from store `SCHEMA_VERSION`; document `deferred_*` semantics (raw facts, already resolved on full runs); fix stale `NodeId` doc and "0.2" READMEs | S | P0 |
| 2 | `#![warn(missing_docs)]` on core+indexer; `examples/embed.rs` (index → custom sink) built in CI; `docs.rs` metadata; per-crate stability note; drop `--no-verify` for lib crates | S | P0 |
| 3 | Remove env-var config from library paths (`GCX_TIMING`, parse-cache env, `/tmp` fallback) and move it into an `IndexerConfig`/builder | S | P1 (session builder) |
| 4 | Make `git2` an optional default feature; make `SourceProvider` public; add `Indexer::index_source(&dyn SourceProvider)` / `index_dir(root)` for git-free full indexes | M | P1 (inputs, research §3.8) |
| 5 | Public `LanguageRegistry` so embedders can add a `LanguageParser`; feature-gate each grammar (`lang-rust`, `lang-go`, …); move the stable-ID remap into the parse pipeline so `parse()` yields deterministic IDs | M | P2 |
| 6 | Narrow write seam: `trait GraphSink { apply_diff; last_indexed_sha; set_last_indexed_sha }`, separate from the 39-method query trait, so "your own store" means 3 methods, not 17 | S–M | P1 (seam) → P4 |
| 7 | Public resolver: `resolve(diff, &dyn SymbolIndex) -> Vec<Edge>` so a custom store gets incremental resolution without copying Kuzu/SQLite logic. Move `core::resolution` language rules into the indexer/resolver | M–L | P3 |
| 8 | Real petgraph-backed `MemoryGraphStore` implementing the full query trait (embedder default and test oracle) | M | P4 (research theme #7) |
| 9 | Split store crate: backends behind non-default features (`kuzu`, `sqlite`); move `meta`/`usage`/`branch` path policy to the app via `StoreFactory` | M | P1 |
| 10 | Extract `gitcortex-query` (search, impact, centrality, clustering, tour, wiki, agent) out of mcp, free of tokio/fastembed/rmcp; put `embeddings` behind a feature; move `cross_branch/eval` out of the lib | M | P1 |
| 11 | `GraphStore` → narrow `GraphSource` (scan/expand + pushdown) with query operators as provided methods | L | P4 (gated) |
| 12 | Interop: SCIP ingest (external facts → `Resolved` edges) and export (needs column ranges on occurrences; schema bump) | M–L | after P3 (not in the doc's phases) |
| 13 | Versioning: decouple library semver from app releases, or publish a 0.x stability policy | S | P0 |

The minimum to honestly claim "embed core+indexer+your store in ~30 lines": #1, #2, #4, #6, plus #7 if incremental updates are in scope.
