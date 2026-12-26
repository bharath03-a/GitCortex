# ADR 0005 — Component kit: compile-time extension, versioned schema contract, stability tiers

**Status:** Accepted (direction); roadmap phases are proposals, each gated on its own PR
**Date:** 2026-12-25

## Context

The goal is for GitCortex crates to be the component kit anyone building a code graph reaches for, the way Apache DataFusion is for query engines: built-ins use the same extension API that users do, the core defines narrow contracts, and a builder wires them together.

The libraries are already published (core, indexer, store, mcp on crates.io, lockstep with app releases), and they get real downloads. The audit ([`embedder-audit.md`](../research/embedder-audit.md)) shows they are not yet a kit:

- `gitcortex-core` is light (15 deps, pure Rust) but weak as a contract: no `#[non_exhaustive]`, no interchange-format version, language rules leaked into `resolution.rs`.
- The only store seam on paper (`GraphStore`, [ADR 0001](0001-graphstore-trait.md)) is bypassed by every consumer.
- Languages, resolver passes and MCP tools sit in closed `match` tables duplicated across crates.
- `SCHEMA_VERSION` (15) versions the store's on-disk layout; nothing versions `GraphDiff`/`Node`/`Edge` as an interchange model.
- Lockstep 0.x versioning makes every app release a potential semver break for library users.

Research: [`datafusion-style-modularity.md`](../research/datafusion-style-modularity.md).

## Decision

1. **Compile-time extension only.** Third parties extend GitCortex by depending on the crates and registering components through a builder (`GcxSession::builder()`: store factory, languages, resolver passes, budget policy). Built-ins register through the same builder. No dylib, WASM or other runtime plugin loading. No user-defined node/edge kinds.
2. **Versioned model contract.** `gitcortex-core` gets a `MODEL_VERSION` for the interchange model (`Node`, `Edge`, `GraphDiff`, enums), separate from the store's `SCHEMA_VERSION`. A store layout change bumps `SCHEMA_VERSION` only; a model change bumps `MODEL_VERSION` and is a semver event for core. Public enums become `#[non_exhaustive]`; serde stays additive (`#[serde(default)]` on new fields).
3. **Stability tiers per public item.**
   - *Stable*: changes follow semver; documented; covered by an example built in CI.
   - *Unstable*: public for use, may change in any minor release; marked in rustdoc (and behind an `unstable` feature where practical).
   Everything starts unstable except the model types once P0 lands.
4. **Decouple library versions from app releases** once P0 lands. Library crates version on their own API changes; the `gcx` app keeps its release train. Library crates publish with verification (no `--no-verify`).
5. **SCIP is an interop format, not a competitor.** Import SCIP indexes as high-confidence external facts feeding resolution; export gcx graphs to SCIP where lossless enough. GitCortex's value stays in branch-aware incremental graphs, confidence-scored edges and agent-facing queries.
6. **Refactor before advertising.** Do not market crates as components until P0–P1 land in 0.9.

## Consequences

**Good**
- One extension path: anything a user can add, a built-in proves works.
- Store backends (Kuzu, SQLite v16, in-memory) become swappable in fact, which the SQLite cutover needs anyway.
- Embedders get a stable, versioned data model and can depend on core without tracking app releases.
- No plugin ABI, loader or sandbox to maintain.

**Bad**
- Extending requires a Rust build; no drop-in plugins for non-Rust users.
- Two version numbers (model vs storage) and per-item tiers add release bookkeeping.
- `#[non_exhaustive]` and tier markings are a one-time breaking change for current library users.
- The P1 store seam conflicts with the in-flight storage-redesign branch; it must land on top of it.

## Roadmap

Ordered; each phase ships alone. Gap numbers refer to the audit's §5 table.

| Phase | Target | Scope | Audit gaps |
|---|---|---|---|
| **P0** Fix the record | 0.9 | This ADR + ADR 0001 update; `#[non_exhaustive]`; `MODEL_VERSION`; document `deferred_*` semantics; fix stale docs; `missing_docs` lint; `examples/embed.rs` in CI; docs.rs metadata; stability policy; verified publish | #1, #2, #13 |
| **P1** Store seam + session skeleton | 0.9 (before SQLite cutover) | `StoreFactory`/`SharedStore`; `GcxSession::builder()`; narrow `GraphSink` write trait; library config via builder, not env vars; git-free `SourceProvider` input, `git2` optional; split store backends behind features and move app path policy out; extract `gitcortex-query` from mcp | #3, #4, #6, #9, #10 |
| **P2** Registries | after P1 | Public `LanguageRegistry` with per-grammar features and deterministic IDs from `parse()`; declarative MCP action registry; one budget/encoder policy | #5 |
| **P3** Resolution library | after P2 | Public `ResolverPass` + `SymbolIndex`; one resolver shared by indexer and all stores; edge provenance; SCIP import as external facts | #7, #12 |
| **P4** Narrow `GraphSource` (gated) | when P1–P3 cost still hurts | Scan/expand trait with pushdown; query operators as provided methods; real petgraph `MemoryGraphStore` | #8, #11 |

P5 (logical query plan + rules) stays speculative; see research §6.

## Alternatives considered

- **Runtime plugins (dylib/WASM):** rejected. No user is asking, Rust has no stable ABI, and a host/sandbox fights "simplicity first". DataFusion is also a library you embed, not a plugin host.
- **Keep lockstep versioning:** rejected for libraries; it turns every app release into a possible semver break downstream.
- **Adopt SCIP as the internal model:** rejected. SCIP is occurrence-based and assumes precise resolution; it has no confidence ladder, branch scope or gcx edge kinds (`Calls`, `Throws`, `HandledBy`).
- **Advertise components now:** rejected; the audit shows embedders would hit Kuzu/libgit2 build weight, a 17-method store trait and closed registries.

## See also

- `docs/research/datafusion-style-modularity.md` — DataFusion mapping, trait sketches, phase risks
- `docs/research/embedder-audit.md` — per-crate reusability, SCIP mapping, gap list
- [ADR 0001](0001-graphstore-trait.md) — `GraphStore` trait and its 2026-12 status update
- [ADR 0002](0002-tokio-async-boundary.md) — async stays at the boundary; the builder and core remain sync
