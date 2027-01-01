# Changelog

All notable changes to GitCortex are documented here.

Entries for 0.2.0, 0.2.1, 0.2.2, 0.4.0, 0.6.2, and 0.6.3 were reconstructed
from release tags and commit history after the fact, so they summarise what
shipped rather than what was written at release time. Dates for those entries
are tag dates.

## [Unreleased]

### Added
- **Stores of deleted checkouts and worktrees are removed automatically (GCX-139):** once a day after a git hook, in the background, `gcx` removes a store whose recorded checkout was deleted, once it has been unused and its checkout missing for 7 days. The folder that held the checkout must still be the recorded one, except in the system's temporary folders, where it may be gone too. Stores on unmounted drives and network shares, of locked worktrees, in use, or without a recorded checkout are kept. `gcx storage auto-cleanup` shows what will be removed and why the rest is kept; `gcx storage auto-cleanup off` switches it off. Removals are logged, and `gcx status` mentions them for a week. The first run comes a day after the first hook. Only stores that this version or 0.8.3 has opened carry the needed evidence; for temporary folders, only this version.

### Changed
- **`gcx storage prune --orphaned` offers every store that automatic cleanup removes**, without the 7-day wait. New are checkouts in the system's temporary folders whose parent folder is gone too. No longer offered are checkouts whose parent folder was replaced by another one, as after ejecting a drive, and locked worktrees.

## [0.8.3]

More precise answers for same-name symbols, fewer silent gaps in the graph, safer recovery after interrupted writes and compaction, smaller MCP responses, and a dependency and minimum Rust version update. Includes everything in 0.8.2, which was never published.

### Upgrade note
1. Update every `gcx` on the machine (Cargo, npm, PyPI, Homebrew). gcx 0.8.1 and earlier can open the same stores but do not know the new list of files that could not be indexed, so they can report an incomplete graph as `ready`.
2. Restart running `gcx serve` daemons and editor or MCP client sessions.
3. Run `gcx init` once in each repository (`gcx init --editor none` for CLI-only). Until then a graph built by gcx 0.8.1 or earlier reports `degraded` (reason `index_derivation_outdated`): answers are marked incomplete, and dead-code, change, blast-radius and cross-branch review checks are refused, as are `gcx viz` and scoped `gcx export` without `--allow-stale`. A store built by 0.7.x has an older schema and is refused until `gcx init` rebuilds it.

Answers that change:

- **Name-only matches are no longer counted as callers, callees or relations:** in callers, pre-edit impact, callees, `symbol_context` and `get_subgraph`, some appear separately in `possible_matches` (at most ten), `evidence_complete` is `false` (in JSON output; `find-callees` has none) while any are hidden, and `include_inferred` (CLI: `--include-inferred`) returns them as rows. `trace-path`, `wiki` and the viz symbol endpoints leave them out without listing them; the same option, `include_inferred` in the viz HTTP API, includes them.
- **Ambiguous short names return candidates** instead of a merged or arbitrary answer. Pass a qualified name or node ID.
- **`detect_changes` and `find_unused_symbols` answer differently:** deleted symbols are now reported and uncertain dead code is no longer listed. There is no option for the old result.

If `gcx` refuses a graph as possibly missing rows, run `gcx clean && gcx init`. Building from source now needs Rust 1.89 or newer.

**Stores of deleted checkouts and worktrees are not removed automatically yet.** `gcx storage prune --orphaned` previews the ones whose folder is gone while its parent folder still exists; add `--apply` to delete them. For stores with no recorded checkout, preview with `gcx storage prune --unknown-older-than 30`.

### Changed
- **Smaller MCP responses:** the readiness index block is sent in full only when it changes (#205); compact search hits carry signature, doc line and span (#208); `symbol_context` and `get_subgraph` inline the body of small targets (#209), never a body the indexer may have truncated.
- **Hidden name-only matches are listed as possible matches:** callers, pre-edit impact, callees, `symbol_context` and `get_subgraph` add a separate `possible_matches` list with unverified name matches, never among the confirmed rows or counts: up to five, or as many as bring a shorter confirmed list to ten rows. `evidence_complete` is `false` while matches are hidden. `get_subgraph` also no longer traverses inferred edges by default. `trace-path` marks an answer without a path as `inferred_excluded` when name-only calls were not followed, and `answer_query` accepts `include_inferred` (GCX-148).
- **Deep caller and callee answers show possible matches past the first hop:** five direct matches used to fill the list, so `--depth 2` showed nothing from the second hop. Direct matches now alternate with ones farther away, and each row past hop 1 names in `via` the confirmed symbol it was reached through. Only confirmed links are followed (GCX-154).
- **Full answers drop repeated metadata before rows:** a caller, impact, callee, `symbol_context` or `get_subgraph` answer over its token limit first leaves out second copies of names, revisions and branches, `is_test: false`, signatures and kinds. Possible matches in other files used to go before any of that, so an impact answer could show none of 115. Now a few always stay when they fit, and `next_action` says how many confirmed rows are missing and how to list them; `coverage.omitted_files` names up to three files that only those rows mention (GCX-151). The limits are the same, except that `find_callees` over MCP now keeps to the general response limit (2,000 tokens) instead of having none (GCX-156).
- **The graph store stays small by itself:** hooks, `gcx init`, `gcx index`, and the daemon at startup compact the graph once it reaches about three times its compacted size. The commit that triggers it takes a few seconds longer. Small writes now stay in the WAL until it reaches 1 MB, which slows file growth.
- **`gcx storage compact --if-needed`** needs 16 MiB of savings instead of 32 MiB and no longer waits 24 hours after a successful compaction.
- **Cheaper freshness checks:** an MCP call no longer starts `git` about seven times to check that the graph is current. On httpx the check fell from about 50 ms to 5 ms per call. HEAD and the working tree are still read from disk before and after every query (GCX-10).
- **Groundwork for cleaning up stores of deleted checkouts (GCX-134):** opening a store now also takes a shared lock in `.lifecycle/` in the data root and records which folder held the checkout (`checkout_parent` in `repo.json`). Nothing is removed automatically.
- **`gcx status` reports stores without a recorded checkout:** it prints their count, their size, and the command that previews their removal.
- **Dependencies and MSRV:** rmcp upgraded to 2.2 with security dependency bumps; MSRV raised to 1.89 (#203, #204). RUSTSEC-2026-0457 documented as not applicable.

### Fixed
- **`cargo install gitcortex` can build from crates.io:** the published `gitcortex-viz` crate did not contain the web bundle it embeds, so the install failed to compile (GCX-143).
- **Deeply nested code no longer crashes indexing:** a source file with thousands of nested blocks, parentheses, or chained calls overflowed the stack and ended `gcx` or the MCP daemon. Up to 2,000 syntax levels and 100 nested named scopes are now indexed; a deeper file is left out, and answers name it as missing. Files with thousands of functions side by side or in nested blocks also parse much faster (GCX-8).
- **One unreadable file no longer stops indexing:** `gcx init` failed in a sparse checkout or on a file without read permission, and a Git object missing from the repository made every later hook fail. Such files are now left out, and each answer says which ones are missing (`unverified`, `files_not_indexed`) until they are indexed. Files outside a sparse checkout are read from Git (GCX-8).
- **Same-name symbols:** `trace-path`, deep callers and callees follow node IDs, accept them as input, and return candidates for ambiguous names; a symbol is no longer listed as its own caller or callee. Deep caller searches are bounded and report `truncated`, with risk `UNKNOWN` (GCX-7).
- `wiki` (CLI and MCP) and the viz symbol endpoints no longer merge or silently pick between same-name symbols; ambiguous names return candidates with node IDs (a type still wins over its own same-named members in wiki and viz symbol context), and wiki omits name-only edges unless opted in (GCX-132).
- **Rust calls through `self` are confirmed:** every `self.method()` was only a name match, so callers, impact and `trace-path` missed calls inside a type. It is now a confirmed call when the type's own `impl` in the same file defines the method and no trait method could be meant instead. Trait methods and methods in other files stay possible matches (GCX-154).
- **Rust calls on a value of a stated type are confirmed:** `x.method()` and `self.field.method()` were name matches unless the receiver was `self`, so callers outside a type were missing from callers, impact and `trace-path`. They are now confirmed when the source states the type (a parameter, a struct field, an annotated `let`, or a struct literal), its path leads to exactly one method, and the variable has one binding in the function. Types of other crates in the workspace are found through path dependencies in `Cargo.toml` and `pub use` in `src/lib.rs`. It stays a possible match when another file has an `impl` with the same method for a type of the same name. Generic and `dyn` or `impl Trait` receivers, `Box`, `Rc` and similar wrappers, `let x = T::new()`, and method names of std traits stay possible matches; calls inside macros such as `debug_assert!` are still not recorded (GCX-151).
- **Java calls on a value of a stated type are confirmed:** `x.method()` and `this.field.method()` were name matches, so most callers in other classes were missing from callers, impact and `trace-path`. They are now confirmed when the source states the type (a parameter, a local variable, a field or a record component) and that type has exactly one method of the name with the right number of parameters. Overrides in other classes stay possible matches. Overloads, `var`, static calls and call chains are not confirmed (GCX-151).
- **Queries no longer read or delete the wrong row:** a list filter in the graph database could take the row of an earlier batch when a batch held one row. A lookup by ID or name then returned another symbol, and a commit hook could remove another file's stored calls or fail with `invalid NodeId` (GCX-151).
- **Fewer wrong confirmed calls through `self`:** a Go receiver or Python `self` that is declared again, a Java call that an inherited overload could take instead, and a static against an instance method in TypeScript are no longer confirmed (GCX-154).
- **Method IDs:** same-name methods get owner-scoped IDs in Python, TypeScript, Go and Java; receiver calls never bind to ambiguous or rebound owners (#216).
- `detect_changes` reports deleted functions and files (`deleted: true`) with the callers that still name them. It no longer lists unchanged neighbours of an edit, gives the same answer under any git diff configuration, handles paths with spaces or non-ASCII characters, and returns an error instead of "no changes" when git cannot be read (GCX-9).
- `find_unused_symbols` (MCP, CLI, viz, health report) no longer lists called functions and used types whose name has too many definitions to resolve, such as `get` or `new` (GCX-9).
- **An interrupted index run is refused, then repaired:** if `gcx` or the MCP daemon is killed while it writes the graph, queries, MCP tools and viz no longer serve the half-written graph. The next commit hook or a running MCP server rebuilds the graph of the checked-out branch, and an MCP query that names another local branch rebuilds that one. The repair is a full rebuild, so it can hold up a commit. gcx tries at most three times for one interruption; then run `gcx init` (for a single-commit snapshot, `gcx index --commit <sha>`) (GCX-2, GCX-140).
- **Hooks no longer get stuck:** untracked Markdown no longer creates a saved working-tree overlay, and the post-commit hook rebuilds from HEAD instead of failing with `unverified working-tree overlay` (GCX-3).
- **A hook no longer skips a commit silently:** when another gcx command holds the graph store, the hook prints a warning, and the next hook indexes the commit.
- **Commits are indexed when file notifications fail:** if the OS refused file notifications (one dangling symlink is enough on macOS), a running MCP daemon stayed `degraded` and indexed nothing, while hooks still left commits to it. It now polls for changes instead, restarts its watcher after a crash, and exits if it can no longer write to the graph (GCX-135).
- **A commit or checkout during a freshness check is no longer missed:** the check could report `ready` for the commit that was just replaced; it now reports `unavailable` and asks for a retry. A `GIT_DIR` in the environment no longer decides which branch the graph is checked against (GCX-10).
- **Starting the MCP daemon no longer rebuilds a graph that is up to date:** with the untracked `.gitcortex/ignore` that `gcx init` writes, every daemon start indexed the whole repository again. It now reuses a graph that was built under the same rules (GCX-8).
- **A symlinked or large `.gitcortex/ignore` no longer re-indexes everything on each commit:** rules behind a symlink or over 256 KiB could not be compared with the indexed ones, so every hook run indexed all files again and readiness stayed `unverified`. If the rules cannot be read at all, the hook now says so (GCX-8).
- **Interrupted compaction no longer loses rows or blocks later compaction:** the next open finishes or undoes a compaction, restore, or prune killed at any step, and removes its leftovers. Manual compaction now verifies the new graph before publishing it. A graph that gcx 0.8.x may have left with missing rows is refused with the command to rebuild it (`gcx clean && gcx init`).
- **An interrupted `gcx storage prune` no longer leaves a half-deleted store:** the store is moved aside before it is deleted, and the next `gcx storage prune --apply` deletes what is left.
- **`gcx storage prune --unknown-older-than` checks the WAL:** a store whose WAL changed recently is no longer treated as old, and its age is checked again before it is deleted. A process waiting for the store while it is deleted no longer ends up with a lock that excludes nobody.
- **Opening a repository no longer touches a store it has not locked:** if its store was pruned at the same moment, `gcx init`, `gcx clean`, or compaction could wipe or change the new store of another process. They now work only on the store they locked (GCX-134).
- **Hooks:** `gcx init` refreshes an existing managed hook block and refuses an unterminated one; `gcx doctor` flags stale hook blocks and the gcx hooks actually run; hook gcx resolution no longer evaluates hook text as shell (#206, #207).
- **Stores built by an older extractor are no longer reported `ready`:** Each branch now records the extractor derivation version (`INDEX_DERIVATION_VERSION`, currently 4) in a `<branch>.derivation` file when it is fully indexed. A branch with no recorded version, which includes every store built by gcx 0.8.1 or earlier, or with an older one, reports `state = "degraded"` with `reason = "index_derivation_outdated"`. MCP tools still answer, with `evidence_complete: false` and a warning (dead-code, change, blast-radius and cross-branch review checks are refused), `gcx query` warns on stderr (`find-unused` is refused), and `gcx status` and `gcx doctor` report it. Incremental hook and watcher updates keep the recorded value, so a store that may still hold wrong edges in unchanged files is never certified. Run `gcx init` to rebuild the checkout's graph and clear the state; a full watcher reconcile under `gcx serve` also clears it. Non-checkout branches are rebuilt by a background tree job. A golden-fixture test fails CI when extractor output changes without a version bump.
- **Compact ready envelope** keeps `working_tree_verified`.

### Internal
- Release gate and benchmark policy updated (#210, #362, #363, #365); MCP per-session overhead measured (#211); ten-worktree CPU replay harness (#212); component-kit research, embedder audit, ADR 0005 (#214).

## [0.8.1] - 2026-12-24

Storage reclamation, verified startup reuse, and lower save-path CPU. The graph schema stays at v15; no rebuild is needed after upgrading from 0.8.0.

### Added
- **Conditional compaction for scheduled jobs:** `gcx storage compact --if-needed --apply` makes one nonblocking attempt and replaces `graph.kuzu` only when a verified compacted copy frees at least 32 MiB and at least one fifth of the allocated bytes. Attempts start at most once per 24 hours and skip an unchanged graph. Skips print their reason and exit 0.
- **Cross-branch review:** `gcx review cross-branch` and the MCP tool `review_cross_branch` compare two heads against a pinned merge base for exact-revision review.
- **Import-path call resolution:** Rust and Python calls resolve through their `use`/`import` paths, and Go package calls resolve by `go.mod` import path.
- **Opt-in parse cache:** `GCX_PARSE_CACHE_DIR` (bounded by `GCX_PARSE_CACHE_MAX_BYTES`) reuses verified parse results for committed files across linked worktrees. Reuse is disabled when build provenance is unavailable.

### Changed
- **Lower save-path CPU:** In ten-worktree replays, average CPU for body edits fell from 55.4% to about 19-22% of one core and for renames from 61.4% to about 24-29%, depending on machine load. Git process spawns per replay fell from about 238 to 0. Incremental writes reuse one connection and prepared statements, create branch tables once per process, and skip redundant status walks. The busiest single second can still be higher than in 0.8.0.
- **Background semantic vector prewarming is now opt-in:** The daemon no longer downloads the embedding model, refreshes graph vectors, or writes vector files unless `GCX_ENABLE_SEMANTIC=1` is set. `GCX_DISABLE_SEMANTIC` still overrides it. CLI and MCP search stay lexical and their results are unchanged.
- **`gcx blast-radius --format json` and MCP `blast_radius` no longer report unassessed files as safe:** A new `coverage` object lists changed files in which no indexed symbol changed. When only such files changed, `risk` is `UNKNOWN` instead of `NONE`.
- **Storage reclamation keeps recoverable data:** `gcx storage prune`, `gc`, and compaction keep backups unless the live graph verifies against them, keep indexes that share storage or a tag name with a live branch, and the daemon prunes stale branches.

### Fixed
- **Verified startup reuse:** During cold editor startup, pathless macOS watcher errors with no source change no longer force a full reconciliation. Startup re-verifies a clean, unchanged checkout once and answers from the certified graph; other event loss still triggers recovery.
- **Fewer wrong `resolved` Go package calls:** Same-name imports, `go.work` replacements, and `replace` directives no longer link to a local namesake as proven.
- **git2 audit:** Linked worktrees verify their Git common directory and worktree identity, and callers were adapted to git2 0.22.
- **Persistent writer recovery:** A writer left broken by a failed transaction is replaced before the next write, and the watcher follows every hop of a chained symbolic `HEAD`.
- **`get_subgraph` keeps callers in other files:** Evidence now alternates incoming and outgoing relations and takes one row per file before repeating any, with production rows ahead of test files, so a symbol's own calls no longer crowd out callers elsewhere when the result is trimmed.
- **`get_subgraph` fits more relations:** The response budget is 800 tokens instead of 400, so used types and callers in other files are no longer cut to one or two rows (a Hono `dispatch` query returned 2 of 8 relations and a Gson `peek` query 1 of 44).
- **Git hooks no longer let fallback directories shadow your `PATH`:** Hooks append `~/.cargo/bin`, `~/.local/bin`, and `/usr/local/bin` after your `PATH` instead of before it, so a stale `gcx` or an old `git` there cannot override yours. `gcx init` keeps an existing managed hook block unchanged; to refresh a hook, run `gcx deinit` and then `gcx init`.

### Evidence
- **First archived MCP-transport benchmark evidence:** [`docs/benchmarks/v0.8.1/`](docs/benchmarks/v0.8.1/README.md) archives Claude Code (haiku) and Antigravity `agy` (Gemini Helium Low) agent trials over MCP, graphify 0.9.44 and CodeGraph 1.5.0 head-to-head lanes, and the ten-worktree CPU replay. Claude: quality 0.838 → 0.981, total tokens -10.4%, uncached -34.8%. `agy`: quality 0.905 → 0.990, total tokens -7.7%, uncached +2.1%. Head-to-head quality: GitCortex 0.971 vs graphify 0.633 and CodeGraph 0.867. v0.8.0's archived agent evidence used the command line (Codex), not MCP. Total-token savings over MCP are smaller than in v0.8.0's CLI lane because every MCP session pays a fixed tool-discovery cost; the larger gains are in answer quality and, for Claude, uncached tokens. The Codex lane is replaced by `agy` because Codex was unavailable for this release. Three invalid samples were rerun once on the same binary; the originals are retained.

## [0.8.0] - 2026-11-25

**Upgrade note (schema v15):** Existing pre-0.8.0 stores require a one-time rebuild via `gcx init` (or `gcx init --editor none` for CLI-only).

### Added
- **Storage lifecycle & compaction commands (`gcx storage`):** Inspect store ownership and disk footprint with `gcx storage list` (`--all`, `--json`), preview and remove orphaned stores or backups with `gcx storage prune`, reclaim deleted local branches and stale detached snapshots with `gcx storage gc`, and compact `graph.kuzu` payloads via atomic swap with `gcx storage compact`. All destructive operations are dry-run by default and require `--apply`. Verified **83.4–84.6%** disk reclaim across 10 real repositories after 5 deleted feature branches (e.g. `django` `676.2 → 104.1 MiB`, `moby` `852.6 → 139.2 MiB`).
- **Branch indexing from git objects without checkout:** Index any local branch directly from git objects (`a5b790e`), enabling branch-aware comparisons and exact-revision PR impact workflows without mutating the working tree.
- **Persisted uncommitted-edit overlay checkpoint & trust readiness contract:** Every query and export reports explicit index readiness (`ready`, `stale`, `missing`, `degraded`), tracks dirty/overlay state across uncommitted edits, and refuses silent false-fresh or empty-as-safe results. Verified across live MCP and commit-path rebuild-equivalence suites.
- **Token-efficient progressive code search & typed question planning:** Compact/full modes, structured filters, pagination, and envelope token-budget enforcement across deterministic search and graph traversal (`45/45` pass across 10 repos; **Hit@1 = 100%**, **MRR = 1.000**, **NDCG@10 = 0.971**, **File Recall = 1.000**).
- **Portable graph exports (`gcx export`):** Readiness-checked, scoped exports in versioned GitCortex JSON (`--format graph-json`, schema v1) and Mermaid (`--format mermaid`) with shared exit codes and `docs/EXPORT.md` guide.
- **Shared cross-editor Agent Guide & bounded MCP onboarding:** `gcx init` installs a single shared guide across Claude Code, Codex CLI, Cursor, Windsurf, Copilot, and Antigravity, sends bounded server instructions on MCP `initialize`, and emits bounded teaching hints with a long-path daemon socket fallback. In the 48-run unforced adoption study, installing the guide lifted voluntary graph adoption from `40%` to `100%` (`16/16` pass) with `0` false graph calls on restraint tasks.
- **Hardened PR blast-radius workflow (`gcx init --ci`):** Exact-SHA base/head indexing via `GCX_BRANCH_OVERRIDE`, pinned action SHAs, read-only analysis job with `persist-credentials: false`, and same-repo sticky PR comments.
- **Benchmark harness & release evidence archive:** Added Codex CLI adapters across deterministic, paired-agent, competitor (Graphify `0.9.44`, CodeGraph `1.5.0`), unforced adoption, and continuous-coding lanes, archived with SHA-256 provenance under `docs/benchmarks/v0.8.0/`.

### Changed
- **Up to >118× faster cold full indexing & sub-second incremental updates:** Reconciling fresh full-index edges in memory and bulk-copying reference facts cut `ripgrep` cold indexing from `22.07s → 1.68s` (**13.1× faster**) and `django` (3,049 files, 48.5k nodes, 267.5k edges) from `>600s` timeout to `5.06s` (**>118× faster**). Fast incremental reference reconciliation and in-place surviving node updates brought single-file `gcx hook` updates to a **821 ms** median across 10 real repos.
- **Readable `gcx viz` typography & computed-style tests:** Tokenized typography across the Explorer shell, rail, header, graph labels, and detail panels with automated computed-style regression gates.
- **Redesigned GitHub Pages & collapsible release log:** Unified navigation bar with live GitHub star badge, six light-theme self-hosted SVG benchmark charts with plain-English reader's guides, a 30-second 1080p light-theme realistic workflow demo, and a collapsible changelog with only the latest release expanded by default.

### Fixed
- **Cross-file evidence diversity in `find_callers` and `symbol_context`:** Diversified returned relation evidence across files so large hub symbols no longer starve callers from other modules.
- **Python class instantiation edges & envelope token budgets:** Fixed missing Python constructor/instantiation call edges and strictly enforced MCP response token budgets.
- **Truthful startup, status, and editor diagnostics:** `gcx serve` surfaces the actual startup cause instead of opaque `CONNECTION_CLOSED` failures; `gcx status`, `gcx doctor`, and `gcx blast-radius` accurately resolve symbolic refs, distinguish commit currency from working-tree edits, explain busy-graph recovery steps, and diagnose installed editor registrations reliably.
- **`gcx viz` asset and manifest loading:** Fixed font-route registration, stuck `"Reading graph manifest..."` state, and false `"No indexed symbols"` empty-state display.
- **Security advisories & dependency hygiene:** Updated `url` (`RUSTSEC-2026-0592`), `minimatch`, `eslint`, `typescript-eslint`, and `pytest`, added CodeQL scanning across Rust/JS/TS/Python/Actions, and added advisory-ignore drift checks.

## [0.7.6] - 2026-08-25

### Fixed
- **`gcx init --editor antigravity` never registered the MCP server without `--global-editor-config`**, leaving the assistant with no tool access by default even though skills, rules, and hooks were written. Antigravity's real customization format is a self-contained plugin bundle (`.agents/plugins/gitcortex/{plugin.json,mcp_config.json,hooks.json,rules/AGENTS.md,skills/}`), confirmed against the `agy` CLI's own embedded docs; MCP config is now written project-locally and unconditionally. `gcx deinit` cleans up the new bundle. Global config (`~/.antigravity/mcp.json`, `~/.gemini/config/mcp_config.json` for the standalone `agy` CLI) remains opt-in behind `--global-editor-config`.
- **The interactive editor prompt asked every single `gcx init` run**, including runs that only rebuild the graph store after a schema bump. The choice (including "none") is now persisted per repo per machine, so it only asks once; add an assistant later with `gcx init --editor <name>`.
- **The prompt only let you pick one assistant**, even though using more than one at once (e.g. Claude Code and Antigravity together) is common. Switched from single-select to a checkbox multi-select (space to toggle, enter to confirm).

### Changed
- `gcx init` with no `--editor` in a real terminal now shows a `[GCX]` banner and a checkbox editor picker instead of a typed free-text prompt; a spinner covers the initial index (previously a silent terminal for several seconds); the closing summary is colorized. All of it respects `--color never` / `NO_COLOR` like the rest of the CLI.
- README and GitHub Pages install instructions updated to describe the one-time interactive setup instead of "editor config is a separate opt-in step."

## [0.7.5] - 2026-08-23

### Fixed
- **Claude Code skills were never actually discoverable.** `gcx init --editor claude` wrote them to `.claude/skills/gcx/<name>.md`, but Claude Code only discovers skills at `.claude/skills/<name>/SKILL.md` with YAML frontmatter — none of the four shipped skills (exploring, debugging, impact-analysis, refactoring) were ever picked up. Fixed, and the same corrected skill set is now shared with Antigravity's onboarding (see Added).
- **Bulk indexing crashed on files containing multiline quoted string literals** (e.g. TypeScript template literals, multi-line docstrings) — KuzuDB's `COPY` doesn't default its CSV `ESCAPE` character to match our RFC-4180 quoting, so `csv_quote()`'s doubled-quote escaping was rejected on the first full index of any repo with this kind of source.
- **Risk labels (`find_callers`, `blast-radius`, and the viz UI) didn't distinguish call-graph confidence.** A symbol with 1000+ low-confidence "inferred" callers (common on generic method names like `filter` or `get` in large repos) and one with the same count of high-confidence "extracted" callers both reported the same risk band — misleadingly inflating risk on exactly the kind of common, overloaded names most likely to trip it. Risk is now confidence-weighted (extracted × 1.0, resolved × 0.6, inferred × 0.3) at all three call sites, kept in sync.

### Added
- **Antigravity now gets full onboarding**, not just an MCP config entry: `.agents/rules/AGENTS.md`, four `.agents/skills/<name>/SKILL.md` skills, and a `.agents/hooks.json` PreToolUse hook that injects call-graph context on file reads — matching what Claude Code already had.
- **Codex gets a PreToolUse hook** (`.codex/hooks.json`) doing the same file-read context injection, alongside its existing `AGENTS.md` and MCP config.
- **`gcx blast-radius` reports per-item risk** for every affected caller, not just one aggregate risk band for the whole change.
- **Express.js route detection**: `app.get()`/`app.post()`-style registrations are now indexed as `Route` nodes linked to their handlers via a `HandledBy` edge, surfaced through `ast_search`.
- **Java**: enum and record annotations are now extracted; `static final` fields are indexed as `Constant` nodes (previously invisible to the graph).
- Release artifacts are now signed with cosign (keyless).

### Performance
- The viz UI's graph filter/decode pipeline moved off the main thread into a Web Worker, reusing one worker instance for the component's lifetime instead of re-instantiating per filter toggle.
- Route detection's AST walk is now skipped entirely for files with no Express-style verb-call patterns, avoiding a redundant full-file traversal on non-route files.

## [0.7.3] - 2026-08-20

### Fixed
- **Every CLI command defaulted `--branch`/`--base` to the literal string
  `"main"`**, hardcoded at the clap arg level, instead of detecting the
  repo's actual current branch. On any repo whose default branch is named
  something else (`master`, `trunk`, `develop`, ...) — extremely common —
  `gcx viz`, `gcx status`, `gcx query *`, and `gcx blast-radius` all
  silently queried a branch with zero data and reported empty results,
  even immediately after a successful `gcx init`. The MCP server already
  did this correctly (`detect_current_branch`); the CLI's 16 affected
  flags now use the same git-detected default. Reported by a user who ran
  `gcx init` in a fresh project and got "No indexed symbols on this
  branch" in `gcx viz`; reproduced (repo on `master`, indexed fine,
  viz's `/api/branches` reported `active: "main"` regardless) and
  verified fixed before releasing.

## [0.7.2] - 2026-08-20

### Fixed
- **`gcx viz` (installed via pip) threw a Python traceback on Ctrl-C** instead
  of exiting cleanly. The PyPI wrapper's `subprocess.call` didn't catch
  `KeyboardInterrupt`; the Rust binary itself already exits fine on SIGINT.
  Now exits quietly at the conventional 128+SIGINT code. Reported by a user
  hitting it in a fresh, unindexed project.

## [0.7.1] - 2026-08-12

### Security
- **`dompurify` XSS advisory** (GHSA-55q2-fjhq-7xh7, medium severity):
  pinned via an npm override to 3.4.13 — the transitive dependency (through
  `@cosmograph/react`) was on the vulnerable 3.4.12. Requires a non-default
  `IN_PLACE` + element-removal-hook configuration to exploit; viz doesn't use
  that pattern, but patched regardless.
- Two unrelated high-severity `npm audit` findings (`brace-expansion` DoS,
  `nanoid` DoS) resolved via `npm audit fix`.

## [0.7.0] - 2026-08-12

Release driven by a full 3-client (Codex, Claude Code, Agy/Antigravity) live-agent
benchmark against 15 new harder task types (deep blast-radius, cross-file
architecture, refactor-safety) across 5 pinned repos. Measured token savings:
3.27x (Codex), 3.26x (Claude Code), 1.89x (Agy), with quality held or improved
on nearly every task.

### Fixed
- **`symbol_context` (MCP + CLI) had no ambiguity handling.** A common short
  name (e.g. `beginArray`, matching 4 methods in one benchmark repo) could be
  silently resolved to the wrong symbol. It now goes through the same
  `resolve_symbol` candidate-surfacing path as `find_callers`/`get_subgraph`,
  and its response is built from `get_subgraph_by_id` so callers/callees/
  used_by are scoped to the exact resolved node rather than by name.
- CLI `symbol-context`/`trace-path` gained `--format agent-json
  --budget-tokens`, matching every other `gcx query` subcommand.

### Added
- `agy` (Antigravity CLI) MCP handshake compatibility, plus `gcx init`/
  `deinit`/`doctor` support for its config path (shipped as #66/#67, first
  release to include it).
- `docs/benchmarks.html`: real, measured benchmark numbers on the public site.
- Benchmark harness: a working `agy` client, 15 new task definitions (impact/
  architecture/refactor x 5 repos), and per-arm failure isolation so one slow
  or hung client call no longer aborts an entire run.
- Viz: the repository name is now shown in the header instead of a generic
  "Local code atlas" label; a loading indicator now covers Cosmograph's
  multi-second init so a slow first paint doesn't look like a broken canvas.

## [0.6.3] - 2026-07-12

Pure refactor release. No behaviour change from 0.6.2.

### Changed
- **`tools.rs` split** into `params`, `helpers`, and `git_helpers` modules —
  the MCP tool surface had outgrown a single file.
- Canonical `FromStr` implementations for `NodeKind` and `Visibility` moved
  into `gitcortex-core`.
- Versions bumped across `Cargo.toml`, the npm packages, and the Python sdist.

## [0.6.2] - 2026-07-07

Released from `main` without its own tag; recorded here for completeness.

### Fixed
- **Section nodes no longer pollute graph traversal.** A README heading sharing
  a name with a class (for example a `Gson` section) dragged 2,000+ extra nodes
  into `get_subgraph` responses and triggered 20+ turn exploration spirals.
  `get_subgraph` now strips `Section` nodes from both traversal and seed
  resolution, and `lookup_symbol` filters them from results.
- **Definitive stop-searching responses.** A missing `get_subgraph` seed
  returned an empty result, which models read as "try again". `get_subgraph`
  and `find_callers` now return an explicit terminal message, so a leaf
  function no longer costs 20–33 turns of exploration.
- **Benchmark symbol selection.** `pick_symbols()` used a regex that never
  matched the markdown tour format, so every session silently fell back to the
  symbols `Main` and `init`, which exist in none of the benchmark repos. This
  was the root cause of benchmark regressions previously attributed to product
  changes.

### Added
- Pre-traction versioning rule in `RELEASING.md`.

## [0.6.0] - 2026-06-30

### Added
- **Structural Markdown ingestion (no LLM).** `.md`/`.markdown` files are now
  indexed: headings become `Section` nodes (nested via `Contains` edges), and
  inline code-spans/link text matching identifier shape produce `References`
  edges from the section to the referenced code symbol. Cross-language by
  design — a README can reference any language's symbols. SCHEMA_VERSION
  bumped to 12 (triggers a one-time full re-index).
- **`find_god_nodes` MCP tool + `gcx query find-god-nodes` CLI.** Surfaces
  high-fan-in hub symbols ranked by inbound `Calls` in-degree, deterministic
  across re-runs. Refactors the existing `tour.rs` centrality into a shared
  `centrality.rs` helper.
- **`find_clusters` MCP tool + `gcx query find-clusters` CLI.** Synchronous
  label-propagation community detection over `Contains`+`Calls` undirected
  adjacency. Deterministic (fixed visiting order by qualified_name, lowest-
  qualified_name tie-break). Members per cluster capped at 25; `size` stays
  honest. Zero new dependencies, no LLM calls.
- **Viz accessibility.** `F`/`Space` keyboard shortcuts now wired (were
  documented but not implemented). Icon-only canvas-control buttons have
  `aria-label`. `SearchPalette` uses a proper ARIA combobox pattern
  (role=combobox, role=listbox, role=option, aria-selected). `Inspector` tabs
  have role=tablist/tab/tabpanel/aria-selected; depth selector has
  role=radiogroup/radio/aria-checked. `CosmosCanvas` has an `sr-only`
  description pointing screen-reader users to the search palette.
- **Hub-node overlay in `gcx viz`.** Press `G` (or click the Hubs button in
  the header) to highlight high-fan-in symbols in cyan. Powered by a new
  `/api/god_nodes` endpoint that computes `Calls` in-degree server-side.
  Pairs with the `find_god_nodes` MCP tool — both expose the same centrality
  analysis, one for AI assistants, one for visual exploration.
- **pip-first install path.** README reordered — pip/pipx/uv now leads the
  Installation section ahead of binary downloads. Infrastructure unchanged.
- **Windows (via WSL2) documentation.** README now clearly states that native
  Windows is blocked (KuzuDB MSVC linker bug, upstream archived), and that
  WSL2 + the Linux binary is the supported Windows path today.

### Changed
- `NodeKind::Section` and `EdgeKind::References` added to the graph schema.
  `section` color in the viz: Catppuccin pink (`#f5c2e7`).
- `--color-text-dim` in the viz dark theme corrected from `#5a5a72` (~3:1 WCAG
  AA fail) to `#7e7e99` (~5.1:1, passes WCAG AA).
- Dead `.gitcortex/config.toml` documentation removed from README — the file
  was documented but never parsed anywhere in the codebase.

### Fixed
- **HTML viz export XSS.** `gcx viz --format html` embedded graph JSON into a
  `<script>` block without escaping `</` sequences. A node name or file path
  from an untrusted cloned repo containing `</script>` would break out and
  inject HTML/JS into the exported file when opened in a browser. Fixed with a
  one-line `</` → `<\/` escape. Regression tests added for this and the
  Cypher/DOT/SVG/GraphML export paths (all already correctly escaped).
- `branch_esc` in `build_html` upgraded from ad-hoc `"` escaping to a full
  HTML-safe escape via the existing `svg_escape` helper (defense-in-depth).

## [0.5.1] - 2026-06-21

### Fixed
- **fastembed cache leak (P0):** model weights (`.fastembed_cache/`, ~23 MB) were
  written into the developer's repo root on every `gcx serve`. Cache now lives at
  `$XDG_DATA_HOME/gitcortex/models` — fully machine-local, invisible to developers.
  Added `.fastembed_cache/` to `.gitignore` and `.gitcortex/ignore` as a backstop.
- **Semantic index version check:** format version was silently ignored on load, so
  changing the node text representation had no effect. Version mismatches now force
  a clean rebuild. Format version bumped to 2.

### Changed
- **Richer semantic embeddings:** `node_text` now appends identifier-tokenised words
  (CamelCase/snake_case split into lowercase tokens) alongside the qualified name and
  signature. NL queries like "validate token" now match `validate_token` without
  relying on the model to unsplit glued identifiers.
- **Scaled semantic scoring:** semantic hits are scored by actual cosine similarity
  mapped to `[40‥70]` instead of a fixed 45. A cosine-0.95 hit ranks near a prefix
  match; a cosine-0.51 hit ranks below token matches — proportional confidence.
- **Dedup by node ID:** semantic hits were previously deduplicated by symbol name,
  silently dropping same-named symbols from different modules. Dedup is now by
  qualified name, so all variants surface.

## [0.5.0] - 2026-06-18

### Added
- **7 new MCP tools** (15 → 22): `graph_stats` (per-kind node/edge counts),
  `ast_search` (structural filter by kind/async/visibility/complexity/annotation),
  `type_hierarchy` (supertypes + subtypes), `find_importers`, `find_type_usages`,
  `module_dependencies`, and `get_call_sites` (caller + exact call line).
- **Semantic search** — local embeddings (AllMiniLM-L6-v2 via fastembed),
  merged into `search_code` with graceful text-only fallback.
- **Richer graph data:** cyclomatic complexity (all 5 languages),
  decorator/annotation metadata (queryable even for external decorators),
  exact call-site lines, and **edge confidence** (extracted vs inferred).
- **Configurable response token budget** (`GCX_RESPONSE_BUDGET`, default 2000) —
  every list tool truncates to fit, so a high-fan-out symbol never out-costs grep.
- No-seed `start_tour` now emits a component-level **architecture summary**
  (files grouped by directory, key symbols with `file:line`, cross-component deps).

### Changed
- **Search rewrite:** CamelCase/snake_case tokenisation, token-overlap scoring,
  Levenshtein typo tolerance, revised ranking ladder (exact > prefix > semantic
  > substring).
- Rust files now get a file-level module node (consistent with the other 4
  languages) so imports attach to a real node.
- Schema version 6 → 11 (auto-wipes + re-indexes on first run).
- **Honest benchmark methodology:** median-of-N with rate-limit retries,
  throttling, and errored-session exclusion. Reported result is a net
  **+7.7 % token saving** (geomean 1.06×), with `search_code` at 1.30× and ~half
  the turns of grep — replacing earlier single-run numbers that were too noisy.

### Fixed
- Rust `Imports` edges were silently dropped (placeholder source id → dangling
  edge); they now attach to the file module node and persist.
- Search handled neither space-separated multi-token queries nor typos.
- Semantic search hits were resolved by name instead of id, dropping every hit.

## [0.4.0] - 2026-06-06

### Added
- **New `gcx viz --format` targets.** `html` writes a self-contained
  vis-network page that opens offline and can be shared or embedded in docs;
  `svg` writes a static kind-grouped concentric layout for pasting into
  Markdown, PRs, and issues; `graphml` imports into Gephi, yEd, and Cytoscape;
  `cypher` emits Neo4j bulk `CREATE` statements. The existing `web`
  (Cosmograph WebGL) and `dot` (Graphviz) formats are unchanged.
- **Token-savings benchmark harness** asking seven realistic developer
  questions per repository.

### Fixed
- **TypeScript and Go interfaces are `NodeKind::Interface`**, not `Trait`.
  Rust keeps `Trait`. The store's `deferred_uses` Cypher filter matches the
  `interface` kind, and tour scoring ranks `Interface` in the same tier as
  `Trait`.
- **Java nested records are indexed** — `visit_record_nested` now runs in both
  class and nested-class bodies.

### Changed
- PyPI and npm publishing auto-trigger from the release workflow, using
  `manylinux2014` platform tags for Linux wheels.

## [0.3.0] - 2026-05-27

### Added
- **Discovery surface:** `gcx query wiki` (markdown symbol page), `search`
  (ranked fuzzy), and `tour` (centrality-ranked or seeded codebase walk),
  exposed as MCP tools (`wiki_symbol`, `search_code`, `start_tour`) and slash
  commands.
- **Two more languages:** Go and Java parsers (now Rust, Python, TS/JS, Go,
  Java) with a documented coverage matrix in the README.
- **Cosmograph visualizer** (`gcx viz`) — GPU graph viewer with search,
  inspector, density modes, branch-diff overlay; Host-header allowlist guards
  against DNS rebinding.
- **`gcx export --format json`** — committable, CI-consumable symbols+edges.
- **`gcx export --claude-md`** — idempotent top-symbol table injected into
  CLAUDE.md for zero-tool-call context.
- `DefinitionText` (signature, body, doc-comment, byte range) captured per node.

### Changed
- **Full index ~100× faster** — CSV `COPY` bulk load, O(E) edge dedup, and a
  call-resolution fan-out cap. Django (520k LOC): 413s → ~4s.
- Symbol resolution is kind-ranked (a type wins over a same-named method/file),
  so `wiki <Type>` resolves correctly on Go/Java.
- Schema version bumped to 6 (auto-wipes + re-indexes on first run).

### Fixed
- MCP server stayed up only for the `initialize` response (missing
  `.waiting()`) — all subsequent tool calls now work.
- Multi-line docstrings collapsed in storage (Kuzu escape round-trip).
- TypeScript visibility now reflects `export`; Python captures all module-level
  bindings (not just ALL_CAPS); Java `find-implementors` resolves generic
  `extends Foo<T>`.

### Distribution
- Published to crates.io (6 crates), npm, and PyPI on tag; pre-built binaries
  for macOS (arm64/x86_64) and Linux (x86_64/aarch64). Windows dropped
  (KuzuDB/MSVC link incompatibility).

> 0.2.x was an internal iteration line; its changes are folded into 0.3.0.

## [0.2.2] - 2026-05-05

### Fixed
- Pinned `Cargo.lock` to restore a working `cxx-build` version.

## [0.2.1] - 2026-05-05

### Changed
- Added the `readme` field to the crates.io manifest.

## [0.2.0] - 2026-05-04

### Added
- **MCP depth.** `find_callers` takes a `depth` parameter (1–5) for multi-hop
  BFS call-graph traversal, and `lookup_symbol` takes `fuzzy` for substring
  matching. Two new tools: `context` returns definition, callers, callees, and
  used-by in one call; `detect_changes` maps a staged or `HEAD` diff to the
  affected symbols and a risk assessment.
- **Language parity — every parser now emits `Uses`, `Implements`, and
  `Imports` edges.** Python gains type annotations, base-class `Implements`,
  import statements, and decorators. TypeScript/JavaScript gain
  `extends`/`implements` clauses, type annotations, named imports, and
  decorators. Go gains parameter and return types, structural interface
  assertions, import declarations, and interface method signatures. Java is a
  new parser covering classes, interfaces, enums, records, `extends` and
  `implements`, field types, annotations, and imports.

### Changed
- Published crate renamed from `gitcortex-mcp` to `gitcortex`.
- Crate descriptions and keywords reworked for crates.io discoverability.
- `Cargo.lock` and the generated `context.md` are tracked; local Claude
  settings are ignored.

## [0.1.0] - 2026-04-30

Initial release.

### Features

**Incremental indexing**
- tree-sitter AST parsing for Rust, TypeScript, Python, and Go
- Indexes only changed files on every commit — <500ms on typical diffs
- Branch-namespaced graph: switching branches instantly gives you that branch's graph

**Graph schema**
- Node kinds: File, Folder, Module, Struct, Enum, Trait, TypeAlias, Function, Method, Constant, Macro
- Edge kinds: Contains, Calls, Implements, Uses, Imports
- Cross-file edge resolution for all edge kinds

**Git hooks (drift-proof)**
- `post-commit`, `post-merge`, `post-rewrite`, `post-checkout` installed by `gcx init`
- Hook prints a live graph summary after each commit

**CLI commands**
- `gcx init` — install hooks, run initial index, register MCP server globally
- `gcx hook` — incremental update triggered by git hooks
- `gcx serve` — MCP server on stdio
- `gcx query` — one-shot CLI queries (lookup-symbol, find-callers, list-definitions)
- `gcx viz` — interactive force-directed graph in the browser; DOT export
- `gcx blast-radius` — BFS transitive caller risk report (text / github-comment / json)
- `gcx export` — writes `.gitcortex/context.md` codebase map
- `gcx status` — node and edge counts by kind
- `gcx clean` — wipe graph store for fresh re-index

**MCP server**
- 4 tools: `lookup_symbol`, `find_callers`, `list_definitions`, `branch_diff_graph`
- Registered globally in `~/.claude.json` — works across all Claude Code sessions
- 4 agent skills and 4 slash commands installed into `.claude/`

**CI integration**
- `gcx init --ci` writes `.github/workflows/gcx-blast-radius.yml`
- Posts blast-radius report as a sticky PR comment on every pull request
