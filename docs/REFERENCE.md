# GitCortex Reference

Complete reference for the `gcx` CLI, MCP server tools, configuration, and graph schema.

---

## Table of Contents

- [Installation](#installation)
- [Quick start](#quick-start)
- [CLI reference](#cli-reference)
  - [gcx init](#gcx-init)
  - [gcx deinit](#gcx-deinit)
  - [gcx serve](#gcx-serve)
  - [gcx index](#gcx-index)
  - [gcx hook](#gcx-hook)
  - [gcx query](#gcx-query)
  - [gcx blast-radius](#gcx-blast-radius)
  - [gcx review cross-branch](#gcx-review-cross-branch)
  - [gcx viz](#gcx-viz)
  - [gcx export](#gcx-export)
  - [gcx status](#gcx-status)
  - [gcx storage](#gcx-storage)
  - [gcx clean](#gcx-clean)
  - [gcx doctor](#gcx-doctor)
  - [gcx update](#gcx-update)
- [Recovery](#recovery)
- [MCP server](#mcp-server)
  - [Editor setup](#editor-setup)
  - [Compact mode](#compact-mode)
  - [Tool reference](#tool-reference)
  - [Prompt reference](#prompt-reference)
  - [Slash commands (Claude Code)](#slash-commands-claude-code)
- [Configuration reference](#configuration-reference)
  - [.gitcortex/ignore](#gitcortexignore)
- [Graph schema](#graph-schema)
  - [Node kinds](#node-kinds)
  - [Edge kinds](#edge-kinds)
  - [Node metadata](#node-metadata)
  - [Cyclomatic complexity](#cyclomatic-complexity)
- [Data storage](#data-storage)
- [Environment variables](#environment-variables)

---

## Installation

### Homebrew

```bash
brew install bharath03-a/tap/gitcortex
```

### Cargo (source)

> **`cargo install gitcortex` does not build for 0.7.5, 0.8.0 and 0.8.1.** It is fixed from 0.8.3. For those versions use Homebrew or npm.

```bash
cargo install gitcortex
```

### npm

```bash
npm install -g gitcortex
```

### PyPI

```bash
pip install gitcortex
```

### Pre-built binary

Download from the [releases page](https://github.com/bharath03-a/GitCortex/releases) for macOS (arm64/x86_64) or Linux (x86_64/aarch64).

> **Note:** Windows is not supported. KuzuDB 0.11 does not build under MSVC.

---

## Quick start

```bash
# 1. Go to your repo
cd /path/to/your/repo

# 2. Index and install hooks without configuring any editor (explicit CLI-only setup)
gcx init --editor none
# Or opt into repository-local MCP + rules setup for one editor:
# gcx init --editor codex

# 3. Verify setup
gcx doctor

# 4. Query the graph
gcx query lookup-symbol MyStruct
gcx query find-callers run --depth 2

# 5. Start the MCP server (editors do this automatically)
gcx serve
```

After `gcx init`, every `git commit`, `git pull`, `git rebase`, and `git checkout` keeps the committed graph current automatically.

---

## CLI reference

### Global flags

These flags apply to every subcommand.

| Flag | Values | Default | Description |
|------|--------|---------|-------------|
| `--color` | `auto`, `always`, `never` | `auto` | ANSI colour output. Also respects `NO_COLOR`, `CLICOLOR=0`, `TERM=dumb`. |

---

### gcx init

Install Git hooks and run the initial full index. Use `--editor none` for explicit CLI-only setup everywhere (including interactive terminals).

```
gcx init [OPTIONS]
```

| Flag | Description |
|------|-------------|
| `--ci` | Write `.github/workflows/gcx-blast-radius.yml` (two jobs: read-only `blast-radius` + same-repo `comment`). |
| `--editor <EDITOR>` | Select `none`, `auto`, `claude`, `cursor`, `windsurf`, `copilot`, `antigravity`, `codex`, or `all`. On the **first** interactive TTY run without `--editor`, `gcx init` opens a one-time checkbox chooser (remembered per repo per machine); non-TTY runs without `--editor` default to `none`. |
| `--global-editor-config` | Explicitly allow changes to editor configuration outside the repository (required for `windsurf`, optional for `claude` and `antigravity`). |
| `--shared-git-hooks` | Explicitly allow changes when `core.hooksPath` points outside the repository and Git common directory. |

**What `gcx init` does:**

1. Resolves the active Git hooks directory with `git rev-parse --git-path hooks` and adds managed, non-blocking hook blocks (`post-commit`, `post-merge`, `post-rewrite`, `post-checkout`).
2. Runs a full index of the current `HEAD` and writes `.gitcortex/ignore` and `.gitcortex/AGENT_GUIDE.md`.
3. Writes repository-local MCP configuration, mirrors `.gitcortex/AGENT_GUIDE.md` into the editor's managed rules block, and installs non-blocking `PreToolUse` Read hooks (`gcx __hook-context`) for Claude Code, Codex, and Antigravity when those editors are selected.
4. Writes `.claude/commands/gcx/` slash commands only when Claude is selected.

**Examples:**

```bash
gcx init --editor none          # explicit CLI-only setup (no editor configuration)
gcx init                        # interactive first-TTY chooser (CLI-only in non-TTY / CI)
gcx init --editor claude        # repository-local Claude Code setup + Read hook
gcx init --editor auto          # explicitly request environment detection
gcx init --editor codex         # repository-local Codex setup + Read hook
gcx init --editor windsurf --global-editor-config
gcx init --editor all           # all repository-local integrations
gcx init --ci --editor none     # CLI-only + GitHub Actions blast-radius workflow
```

---

### gcx deinit

Remove GitCortex-owned hooks and repository-local editor integrations without disturbing unrelated configuration.

```bash
gcx deinit --dry-run
gcx deinit
gcx deinit --global-editor-config
gcx deinit --shared-git-hooks
gcx deinit --purge
```

By default, graph data and `.gitcortex/` are retained. `--global-editor-config` explicitly permits removing global MCP entries, and `--purge` also deletes this repository's local graph state.

---

### gcx serve

Start an MCP stdio proxy (the transport used by editor clients). The proxy connects to a repository-scoped local daemon that opens KuzuDB once and multiplexes concurrent editors.

```
gcx serve [OPTIONS]
```

| Flag | Description |
|------|-------------|
| `--full` | Expose all individual tools in addition to the compact `gcx` dispatch tool. Compact mode is the default. |

**Notes:**
- The first client starts the repository daemon; compact and full clients may then run concurrently.
- The daemon socket is local-only, permissioned for the current user, and removed shortly after the final client disconnects.
- The daemon tracks branch changes while running. Tools without an explicit `branch` use the currently checked-out branch.
- Editors launch `gcx serve` automatically via their MCP config. You rarely need to run this manually.

**Examples:**

```bash
gcx serve          # compact single-dispatch surface (default)
gcx serve --full   # compact dispatch plus all individual tools
```

---

### gcx index

```bash
gcx index --branch <name>
gcx index --commit <rev>
```

`--commit` indexes one commit's tree under its full 40-hex SHA, the key that
exact-revision reviews (`gcx review cross-branch`, MCP `review_cross_branch`
and `blast_radius` by SHA) read. `<rev>` goes through the same resolver as
blast-radius, so an ambiguous name exits 2.

Synchronously index a local branch from committed git objects without checking
it out. Prints the branch's total node and edge counts, marked `unchanged` when
the branch was already current. `<name>` must be a local branch; revision syntax
such as `main~1` is refused, and remote-only branches need a local branch first.
While an MCP session owns the graph this command cannot open it, but that session
can index the branch: call any tool with `branch` set to it.

Uses the branch's stored `.gitcortex/ignore`; uncommitted files do not affect the
result. Binary and oversized sources are excluded using the same limits as
checkout indexing. A tracked source symlink is skipped here, since a tree holds
only its target path. Checkout indexing skips it too, logging one warning per
skipped path, and never follows a symlink, so no read can leave the repository.

MCP requests for an unindexed or stale local branch outside the checkout start
a bounded background tree index. Readiness remains under `index`:
`index.state = "indexing"` and `index.next_action` asks the caller to retry.
One job runs at a time; duplicate requests share the pending job. A failed job
reports `missing` with its error and can be retried after 60 seconds. Unknown
local branches report `missing` immediately without scheduling work; a key that
is not a local branch but has an indexed commit, such as a detached short SHA,
answers from that commit without a job. A job never writes the checked-out branch,
whose graph belongs to the watcher: if the branch becomes checked out or its SHA
moves while the job runs, the job stops without applying. An idle daemon waits up
to 10 minutes for active jobs before exiting. While a job writes its result the
store is busy, and requests report `indexing` rather than waiting.

Commit readiness compares the persisted SHA and dirty marker with the requested
commit. Failed applies remain `unverified`; successful tree indexing publishes
`ready` with `working_tree_verified = false`, since it certifies committed blobs.
An empty or stale graph never establishes that dependencies are absent.

#### MCP readiness states and working-tree overlay certification

Every MCP tool response carries an `index` metadata envelope with `state`,
`branch`, `checkout_branch`, `checkout_revision`, `target_revision`,
`indexed_revision`, `working_tree_verified`, and `next_action`. A `degraded` or
`unverified` envelope can also carry `reason`:

| `index.state` | `working_tree_verified` | Meaning |
|---|---|---|
| `ready` | `true` | Checkout branch matches `HEAD` cleanly, **or** the dirty working-tree overlay matches the persisted `.overlay` checkpoint with no pending watcher events. |
| `ready` | `false` | Non-checkout branch (or commit tree index) matches its target commit SHA; working-tree files are not applicable. |
| `unverified` | `false` | Checkout has uncommitted edits not yet certified by a settled `.overlay` checkpoint, pending watcher events exist, hashing caps were exceeded, or a previous apply left `.dirty` without a matching checkpoint. With `reason = "files_not_indexed"`, some files are missing from the graph; see below. |
| `stale` | `false` | Indexed revision differs from the target commit SHA. |
| `missing` | `false` | Branch has not been indexed yet (or background tree indexing failed). |
| `indexing` | `false` | Background tree indexing is currently running for the requested branch. |
| `degraded` | `false` | Live file watcher is unhealthy or reconciling after an error (no `reason`), **or** `reason = "index_derivation_outdated"`: the graph was built by an older extractor, as every store from gcx 0.8.1 or earlier was, and can hold wrong edges. Run `gcx init` on the checkout; a non-checkout branch is rebuilt by a background tree job (or `gcx index --branch`). Reported after `unavailable`, `missing`, and `stale` (a stale graph is refused even when outdated), and before `unverified`. Unlike other `degraded` states, tools still answer, as for `unverified`: responses carry `evidence_complete: false` and a `warning`, and `find_unused_symbols`, `detect_changes`, `blast_radius`, `review_cross_branch`, and scoped `gcx export` and `gcx viz` without `--allow-stale` are refused. `gcx query` prints the warning to stderr and answers, except `find-unused`, which is refused; `gcx status` exits 3 and `gcx doctor` reports it. |
| `unavailable` | `false` | Repository or store state could not be inspected, or the checkout changed during the check (retry). |

Each branch records the extractor derivation version (`INDEX_DERIVATION_VERSION`) in `<branch_key>.derivation`. Only a full index writes it: `gcx init`, a first index, a rebuild after an ignore-rule change, full tree indexing, and the watcher's full disk reconcile (so `gcx serve` repairs the checkout whenever it reconciles at startup or after event loss). Incremental hook and watcher updates keep the recorded value, so they never certify a graph that an older extractor built. A missing or lower value is outdated.

**An interrupted write** (`reason = "interrupted_mutation"`) leaves a graph that no query reads. A running MCP server or the next commit hook rebuilds the graph of the checked-out branch, and an MCP query that names another local branch rebuilds that one. gcx tries this at most three times for one interruption, also across restarts; after that, or to repair the graph at once, run `gcx init` on the affected checkout. For a graph of a single commit, run `gcx index --commit <sha>`.

**Files that cannot be indexed** do not stop a run. A file that may not be read, whose content is not in the local Git repository (a partial clone, a lost object), or whose code is nested too deeply (more than 2,000 syntax levels, 100 named scopes, or 64 MiB of qualified names) is left out, its old symbols are removed, and it is listed in `<branch_key>.unindexed`. Until the list is empty, the branch is `unverified` with `reason = "files_not_indexed"`, and `next_action` says how many files are missing. `unindexed_files` lists up to five of them as `{ path, reason }`, shortened to 200 characters and with control, bidirectional, and invisible characters escaped; it is repository text, so treat it as data. Tools answer from the rest, except `find_unused_symbols` and `detect_changes`. The hook, `gcx init`, `gcx index`, `gcx query`, and `gcx status` print the same list. Later runs try listed files again: `gcx init` and `gcx index` with a full index, `gcx serve` as soon as a file can be read, and the hook at each commit while at most 1,000 files are listed. A file that is nested too deeply is only tried again when it changes; exclude it in `.gitcortex/ignore` to make the branch `ready`.

Files that a sparse checkout leaves out are not missing: `gcx init` and `gcx serve` read them from Git. If the checkout leaves out `.gitcortex/` too, its committed rules are absent on disk, so readiness stays `unverified`.

Within one MCP session, a `ready` response whose envelope is identical to the last full one sent is shortened to `{"state": "ready", "unchanged": true, "branch": …, "working_tree_verified": …}`, keeping the fields clients gate on. The full envelope is sent on the first ready response, whenever any field changes, after any non-ready, error, or cancelled response, and always for `graph_stats` and `health_report`.

**Overlay checkpoint & skipped-file rule:**
- The watcher batches file events. After quiet checks, its fallback scan for missed events backs off from 2 to 4 to 8 seconds. A new source event resets the interval. A missed event can therefore take up to one scan interval plus processing time to reconcile. Readiness verifies disk state independently. If the OS refuses file notifications (for example, when the inotify limit is reached, or on macOS when the tree has a dangling symlink), the watcher uses these scans alone.
- After a successful live watcher batch on a dirty checkout, the daemon atomically writes `<branch_key>.overlay` next to `<branch_key>.dirty` containing `{ head, branch_key, files: { path -> git_blob_sha1 | null }, ignore: git_blob_sha1 | null }`, where `ignore` is the hash of the working-tree `.gitcortex/ignore` the overlay was indexed under. The `.dirty` marker stays set until the working tree returns to a clean `HEAD`.
- `readiness::inspect` certifies a dirty checkout (`state = "ready"`, `working_tree_verified = true`) only when `.dirty` is set, no watcher events are pending, the checkpoint's `head` and `branch_key` match the checkout, its path set exactly equals `changed_sources(root)`, every file's current git-blob SHA-1 on disk matches the checkpoint (`null` for deleted tracked files whose path is absent on disk), and the current `.gitcortex/ignore` hash matches `ignore`.
- **Ignored and unsupported files** (`.gitcortex/ignore` patterns, `.git/`, `.gitcortex/`, `target/`, `node_modules/`, and non-indexed extensions) are excluded by `IncrementalIndexer::includes_path` from both `changed_sources(root)` and the checkpoint: they do not block certification and are never claimed as indexed. When a file already in the graph becomes ignored, its nodes are removed on its next change.
- **Untracked git-ignored files** (for example `.venv/**/*.py` or `.next/**/*.js`) are never indexed by the watcher and any nodes they left behind are removed; Git status never reports them, so they do not block certification. Tracked files matching a `.gitignore` pattern are still indexed.
- **Ignore-rule changes:** editing or deleting a committed `.gitcortex/ignore` keeps the checkout `unverified`, clean or dirty, until the change is committed or reverted. The watcher reconciles the whole graph when the rules file changes, and indexing a commit that changes the rules re-evaluates every path.
- **Source symlinks** are skipped, never followed. A dirty symlinked source has no recorded hash, so it keeps the checkout `unverified`.
- **Deleted tracked source files** remove graph nodes during the watcher batch and record `null` in the checkpoint; `inspect` verifies the path no longer exists on disk.
- **Oversized (`> 512 KiB`) or binary/non-UTF-8 source files** with supported extensions are skipped by the AST parser, so their symbols are absent from the graph while they remain in `changed_sources(root)`. The watcher removes any `.overlay` checkpoint and `inspect` keeps the checkout `unverified` (`working_tree_verified = false`).
- **Inspection bounds:** `inspect` hashes at most 64 changed files, at most 512 KiB per file, and at most 4 MiB total bytes (checkpoint JSON capped at 256 KiB). Exceeding any cap leaves `state = "unverified"`.

---

### gcx hook

Incremental re-index triggered by git hooks. Not normally run by hand.

```
gcx hook [OPTIONS]
```

| Flag | Description |
|------|-------------|
| `--branch-switch` | Called from `post-checkout`. Records the new branch without re-indexing files. |

**Logic:**

```
sha = read last_indexed_sha for current branch
if sha == HEAD: exit (no-op)
diff = git diff sha..HEAD (filtered by .gitcortex/ignore)
apply diff to graph store
write HEAD → last_indexed_sha
```

---

### gcx query

One-shot graph queries from the terminal. Useful for scripts, CI, and manual inspection.

```
gcx query <SUBCOMMAND>
```

All query subcommands accept `--branch <NAME>` (default: current checkout branch, falling back to `main`).

#### gcx query lookup-symbol

```
gcx query lookup-symbol <NAME> [--branch <BRANCH>]
```

Find all nodes whose name exactly matches `<NAME>`. Prints kind, qualified name, file, and line.

```bash
gcx query lookup-symbol AuthConfig
gcx query lookup-symbol run --branch feat/auth
```

#### gcx query find-callers

```
gcx query find-callers <NAME> [--depth <1-5>] [--limit <N>] [--budget-tokens <N>] [--include-inferred] [--format <text|agent-json>] [--branch <BRANCH>]
```

Find callers of a function. `--depth 1` (default) returns direct callers; higher values walk multiple hops. Without `--include-inferred`, name-only callers are shown as [possible matches](#possible-matches).

| Flag | Default | Description |
|------|---------|-------------|
| `--depth` | `1` | Hops to walk up the call graph (`1`–`5`) |
| `--limit` | `25` | Maximum caller rows returned |
| `--include-inferred` | off | Also return and traverse name-only (inferred) callers |
| `--budget-tokens` | `600` | Global response budget used by `agent-json` output |
| `--format` | `text` | `text` (human-readable) or `agent-json` |

```bash
gcx query find-callers validate_token
gcx query find-callers apply_diff --depth 3
gcx query find-callers apply_diff --format agent-json --limit 10
```

#### gcx query find-callees

```
gcx query find-callees <NAME> [--depth <1-5>] [--include-inferred] [--branch <BRANCH>]
```

Find all functions that `<NAME>` calls, tracing forward through the call graph. Without `--include-inferred`, name-only callees are shown as [possible matches](#possible-matches).

```bash
gcx query find-callees handle_request --depth 2
```

#### gcx query list-definitions

```
gcx query list-definitions <FILE> [--branch <BRANCH>]
```

List all symbols in a source file ordered by line number.

```bash
gcx query list-definitions src/auth.rs
gcx query list-definitions src/handlers/user.ts --branch main
```

#### gcx query symbol-context

```
gcx query symbol-context <NAME> [--limit <N>] [--budget-tokens <N>] [--include-inferred] [--format <text|agent-json>] [--branch <BRANCH>]
```

360° view: definition location + callers + callees + type usages. On an ambiguous short name, returns qualified candidates instead of relations. Without `--include-inferred`, name-only relations are shown as [possible matches](#possible-matches).

| Flag | Default | Description |
|------|---------|-------------|
| `--limit` | `25` | Max callers/callees/used_by rows returned per relation |
| `--budget-tokens` | `800` | Global response budget used by `agent-json` output |
| `--include-inferred` | off | Also return name-only (inferred) relations |
| `--format` | `text` | `text` (human-readable) or `agent-json` (structured, for AI clients) |

```bash
gcx query symbol-context apply_diff
gcx query symbol-context apply_diff --format agent-json --limit 10
```

#### gcx query find-implementors

```
gcx query find-implementors <NAME> [--branch <BRANCH>]
```

Find all structs/classes that implement or inherit `<NAME>`.

```bash
gcx query find-implementors GraphStore
gcx query find-implementors Serializable --branch main
```

#### gcx query trace-path

```
gcx query trace-path <FROM> <TO> [--include-inferred] [--format <text|agent-json>] [--branch <BRANCH>]
```

Find the shortest call path between two functions (up to 6 hops). Name-only calls are followed only with `--include-inferred`.

```bash
gcx query trace-path main apply_diff
gcx query trace-path main apply_diff --format agent-json
```

#### gcx query find-unused

```
gcx query find-unused [--kind <KIND>] [--branch <BRANCH>]
```

Find symbols with no callers or type references — dead code candidates.

`--kind` accepts: `function`, `method`, `struct`, `trait`, `interface`, `enum`, `constant`.

```bash
gcx query find-unused
gcx query find-unused --kind function
gcx query find-unused --kind struct --branch feat/cleanup
```

#### gcx query get-subgraph

```
gcx query get-subgraph <NAME> [--depth <1-5>] [--direction <in|out|both>] [--limit <N>] [--budget-tokens <N>] [--include-inferred] [--format <text|agent-json>] [--branch <BRANCH>]
```

Return all nodes and edges within N hops of a seed symbol.

| Flag | Default | Description |
|------|---------|-------------|
| `--depth` | `1` | Hops to expand from seed (`1`–`5`) |
| `--direction` | `both` | `in` (ancestors), `out` (descendants), `both` |
| `--limit` | `20` | Maximum nodes returned |
| `--budget-tokens` | `400` | Global response budget used by `agent-json` output |
| `--include-inferred` | off | Also show and traverse name-only (inferred) edges |
| `--format` | `text` | `text` or `agent-json` |

```bash
gcx query get-subgraph KuzuGraphStore --depth 2
gcx query get-subgraph handle_request --direction out --depth 3
```

#### gcx query wiki

```
gcx query wiki <NAME> [--include-inferred] [--branch <BRANCH>]
```

Render a markdown wiki page for a symbol: signature, doc-comment, top callers/callees, cyclomatic complexity.

`NAME` may be a name, qualified name, or node ID. An ambiguous name lists candidates with their node IDs instead of a page, except that a type wins over its own same-named members. Modules, files, folders and doc sections render when no code symbol matches. Name-only (inferred) edges are omitted unless `--include-inferred` is set.

```bash
gcx query wiki apply_diff
```

#### gcx query search

```
gcx query search <QUERY> [--kind <KIND>] [--file <PATH>] [--limit <N>] [--offset <N>] [--include-details] [--budget-tokens <N>] [--format <text|agent-json>] [--branch <BRANCH>]
```

Fuzzy search over name + qualified path. Ranked: exact → prefix → substring. Functions and structs are ranked higher.

| Flag | Default | Description |
|------|---------|-------------|
| `--kind` | none | Optional node kind filter |
| `--file` | none | Optional file path prefix/substring filter |
| `--limit` | `10` | Maximum results per page |
| `--offset` | `0` | Pagination offset |
| `--include-details` | `false` | Include extra signature/doc detail fields |
| `--budget-tokens` | `600` | Global response budget used by `agent-json` output |
| `--format` | `text` | `text` or `agent-json` |

```bash
gcx query search auth --limit 20
gcx query search auth --limit 10 --format agent-json
gcx query search "graph store" --branch main
```

#### gcx query tour

```
gcx query tour [--seed <NAME>] [--limit <N>] [--branch <BRANCH>]
```

Generate a guided tour through the codebase (`--limit` defaults to `6`).

- Without `--seed`: picks highest-centrality public entry points.
- With `--seed`: BFS-walks outward from that symbol along call edges.

```bash
gcx query tour                      # global tour
gcx query tour --seed main          # tour from main()
gcx query tour --seed Auth --limit 20
```

---

### gcx blast-radius

Show the blast radius of changes between two branches or refs.

```
gcx blast-radius [OPTIONS]
```

| Flag | Default | Description |
|------|---------|-------------|
| `--base <BRANCH>` | current branch (fallback `main`) | Branch or ref to compare against (pass `--base main` explicitly when comparing a feature branch against `main`) |
| `--head <BRANCH>` | `HEAD` | Branch or ref with changes |
| `--depth <N>` | `2` | BFS depth for transitive caller discovery |
| `--format <FORMAT>` | `text` | Output format: `text`, `json`, `github-comment` |

**Formats:**
- `text` — human-readable terminal output
- `json` — machine-readable `{ base, head, risk, changed_count, affected_count, changed_nodes, affected_callers, coverage }` object
- `github-comment` — Markdown suitable for posting as a sticky PR comment (used by the CI workflow)

**`risk`** describes the changed symbols in the graph:

| Value | Meaning |
|-------|---------|
| `NONE` | Nothing changed between the two commits |
| `UNKNOWN` | Files changed, but no indexed symbol did, so nothing was assessed. Not an all-clear. These reports said `NONE` through 0.8.0. |
| `LOW`, `MEDIUM`, `HIGH`, `CRITICAL` | Band for the affected callers. It does not cover the files listed in `coverage`. |

**`coverage`** has the same shape in CLI JSON and the MCP `blast_radius` tool:

| Field | Description |
|-------|-------------|
| `state` | `complete` when every changed file has a changed indexed symbol, otherwise `partial` |
| `unassessed_file_count` | Exact number of changed files in which no indexed symbol changed: unsupported or ignored files, and edits outside any symbol |
| `unassessed_files` | The first 50 of those paths, sorted. A renamed file can appear under both names. |
| `truncated` | Whether `unassessed_files` is shorter than the count |

`complete` is judged per file: an edit outside any symbol is not reported when
the same file also has a changed symbol. Scripts that gate on risk should require
`coverage.state == "complete"` or review the listed files.

**Examples:**

```bash
gcx blast-radius --base main --head HEAD --format text
gcx blast-radius --base main --head feat/auth
gcx blast-radius --base main --head HEAD --format json | jq '{risk, coverage}'
gcx blast-radius --base main --head HEAD --format github-comment > /tmp/comment.md
```

### gcx review cross-branch

> **Experimental.** Output and behavior may change. Known limits:
>
> - Only indexed call edges are joined. Calls the indexer cannot resolve produce
>   no edge and are not reported.
> - Indexing is partial: ignored, oversized (over 512 KiB), binary and
>   unsupported files contribute no definitions or calls.
> - `identified` is an indexed candidate that still needs source verification;
>   some same-file or import matches are name-only.
> - `potential` matches are weak (name-only, ambiguous, moved or edit-hidden).
> - Nothing is compiled or type-checked, so no result proves or rules out a break.
> - Accuracy on production repositories has not been established.

Join the declarations branch A changed with the call sites branch B added, both
measured against their pinned merge base. Neither branch's own comparison can
see this interaction: A's blast radius predates B's caller, and B's predates A's
change. The MCP tool `review_cross_branch` runs the same code and returns the
same JSON for the same inputs.

```
gcx review cross-branch --base <REV> --head-a <REV> --head-b <REV> [OPTIONS]
```

| Flag | Default | Description |
|------|---------|-------------|
| `--base <REV>` | required | The unique merge base of the two heads. A different base, or a criss-cross history with several merge bases, exits 2. |
| `--head-a <REV>` | required | Head whose changed declarations are joined |
| `--head-b <REV>` | required | Head whose new call sites are joined |
| `--worktree-a <PATH>` / `--worktree-b <PATH>` | none | Worktrees of this repository checked out at each head. Given together; enable freshness. Any other path exits 2. |
| `--depth <N>` | `2` | Caller hops per comparison, at most `5` |
| `--max-interactions <N>` | `50` | Interactions and unverified declarations listed, `1`–`200`; counts stay exact |
| `--schema gcx.evidence.v1` | none | Opt-in envelope (below); other values exit 2 |
| `--format <FORMAT>` | `text` | `text` or `json` |

Revisions are resolved once to full commit IDs; full 40-hex IDs are always
exact, and names that could mean more than one commit (a ref that collides
with a short ID, a branch and a tag) are rejected rather than guessed. All three
commits must be indexed under their full SHA (`gcx index --commit <rev>`). That
command and `gcx review cross-branch` each need exclusive ownership of the graph
store: stop active editor MCP sessions and `gcx viz`, and wait for any busy owner
(such as a hook) to exit. After indexing, either rerun the CLI review before
reconnecting, or reconnect and retry the MCP tool.

Every JSON reply, raw or enveloped and ready or not, carries top-level
`stability: "experimental"`.

**Exit codes** (as `gcx blast-radius`): `0` ready; `2` invalid, ambiguous or
unauthorized input; `3` a snapshot is not indexed (with `--format json` the
`not_ready` payload is still printed to stdout); `1` other failures.

**Output (`state = "ready"`):** `base`, `head_a`, `head_b` (full IDs);
`interactions[]` each with `label`, `change` (`removed`, `moved`, `signature`,
`body`), `reason` (`new_call`, `existing_caller_modified`), `confidence`,
`language`, `line`, `declaration`, `caller`; exact `interaction_count`,
`changed_a_count`, `changed_b_count`; and the honesty fields:

- `label`: `identified` is an indexed candidate that still needs source
  verification: the graph links B's call to the declaration A changed (unique
  qualified identity, path and language), but some same-file or import links are
  name-only. No arity or type check is made: not a verified break. `potential`
  covers name-only, ambiguous, moved or edit-hidden evidence. `label_meaning` repeats
  this in every response.
- `freshness.state`: `unknown` without worktrees; `current` when both worktrees
  sit at their heads with clean tracked files; `expired` (with `side`,
  `expected`, `actual`) once either HEAD moves; `dirty` while tracked files
  differ. Untracked files are ignored.
- `truncated` and `truncation` (`interactions`, `unverified`, `depth_a`,
  `depth_b`, `unverified_callers`): any `true` means the evidence is incomplete.
- `unresolved_references`, `unverified_callers`, `unverified_count` /
  `unverified[]`: calls whose endpoints are missing from B's graph, existing
  callers whose empty or capture-limited text hides B's edits, and declarations
  whose captured text cannot show whether A changed them.
  `unresolved_references` counts only stored edges. Calls that never became
  edges are not counted, and indexing drops edges with a missing endpoint, so
  **zero does not mean indexing is complete** or that every call was resolved.
- `note`: unresolved calls produce no edge, so **an empty `interactions` list is
  not a safety verdict**; build the combined checkout. Folder, File, Module and
  Section changes are not tracked.

**Output (`state = "not_ready"`):** `missing` lists the unindexed commits,
`index.{base,head_a,head_b}` carries each snapshot's readiness (`missing`,
`stale`, `degraded`, `unverified`, `unavailable`), and `next_action` says to stop active
sessions, index them from the CLI, then rerun the CLI review or reconnect and
retry the MCP tool. The `next_action` of each snapshot that is not ready points
to those steps.
No interactions are returned; an absent snapshot is never reported as empty.

**`gcx.evidence.v1` envelope:** `{schema, kind: "cross_branch_review",
stability: "experimental", state, base_oid, head_a_oid, head_b_oid, overlay_generation: null, coverage
("partial" when ready, "none" otherwise), limitations[], truncated,
verification: "not_run", evidence}` where `evidence` is the payload above.
Graph evidence is always partial coverage, and nothing is compiled or run.

```bash
# Stop editor MCP sessions and gcx viz first, and reconnect only after the review:
# both commands need exclusive ownership of the graph store.
gcx index --commit "$BASE"; gcx index --commit agent-a; gcx index --commit agent-b
gcx review cross-branch --base "$BASE" --head-a agent-a --head-b agent-b --format json
```

---

### gcx viz

Visualise the knowledge graph in the embedded local web UI or emit graph output.

```
gcx viz [OPTIONS]
```

| Flag | Default | Description |
|------|---------|-------------|
| `--branch <BRANCH>` | current branch (fallback `main`) | Branch to visualise |
| `--format <FORMAT>` | `web` | `web` (embedded interactive UI), `html` (legacy HTML + CDN), `dot` (Graphviz DOT), `svg`, `graphml`, `cypher` |
| `--port <PORT>` | `5678` | HTTP port for `web` mode (if occupied, `gcx viz` reports the port and suggests `gcx viz --port <free-port>`) |
| `--allow-stale` | false | Visualise a graph that would otherwise be refused (warns on stderr; `web` also records the state in its API) |

**Readiness:** `gcx viz` refuses a graph that is `missing`, `stale`, `degraded`, `unverified`, or `unavailable`, and names the recovery command. There is one exception: when uncommitted source edits are the only difference from `HEAD`, `web` mode opens with a warning that says whether the graph includes them. If anything else is also wrong, or a check cannot be completed, the refusal stands. Static formats are always refused unless the graph is `ready`, because the files outlive the session. For `gcx viz`, `ready` means the graph matches `HEAD`.

`gcx serve` indexes uncommitted edits. While those exact edits are still in the working tree, `web` mode opens with a warning that the graph includes them, and static formats are refused. If the files have changed since, or `gcx init` indexed the edits, the graph can match neither `HEAD` nor the working tree, so `gcx viz` refuses it. Commit or revert the edits and run `gcx init`, or pass `--allow-stale`.

With `--allow-stale`, static formats print the same bytes as before, with the warning only on stderr. In `web` mode, `/api/graph/manifest` and `/data` include `readiness: { state, next_action, only_uncommitted_edits, includes_uncommitted_edits }`, and the status bar shows a notice when the state is not `ready`. The state is recomputed on each of those requests, so a server that started on a `ready` graph keeps serving but reports `stale` or `unverified` later. An open page checks it again when it regains focus and every 30 seconds while visible, without reloading the graph, and says so if a check fails. Other `/api/*` responses do not carry the state. Because `gcx viz` holds the graph lock, stop it before running `gcx hook` or `gcx init`.

**Exit codes:** `0` success, `1` operational/store error, `2` argument error, `3` index refused as not ready (see above) unless `--allow-stale` is set.

**Embedded `web` UI vs legacy `html` vs `gcx export`:**
- `gcx viz` (`--format web`) serves the local React/Cosmograph explorer with all JS, CSS, and fonts embedded inside the `gcx` binary and readable typography (body ≥14px, UI text ≥12px, AA contrast). It holds an exclusive lock on the repository graph store while running (press `Ctrl-C` to stop; standalone CLI readers report the active owner PID and retry guidance while it runs).
- `gcx viz --format html` writes a legacy single-file HTML page that embeds graph JSON inline but loads `vis-network` from a remote CDN (offline/cached availability is not guaranteed; a standalone offline static bundle is not shipped in this release).
- For Mermaid diagrams, versioned `graph-json` v1, or scoped exports (`--seed`, `--depth`, `--direction`, `--edge-kinds`), use [`gcx export`](#gcx-export) (for example `gcx export --format mermaid`).

**Examples:**

```bash
gcx viz                         # open embedded UI at http://127.0.0.1:5678 (Ctrl-C to stop)
gcx viz --format dot | dot -Tsvg > graph.svg
gcx viz --format svg > graph.svg
gcx viz --format html > graph.html
gcx viz --branch feat/auth --port 8080
```

---

### gcx export

Export the knowledge graph as a codebase map, versioned graph JSON, Mermaid, DOT/SVG/GraphML/Cypher/HTML, or a `CLAUDE.md` symbol table. See [EXPORT.md](EXPORT.md) for full format examples and the `graph-json` schema.

```
gcx export [OPTIONS]
```

| Flag | Default | Description |
|------|---------|-------------|
| `--branch <BRANCH>` | current branch | Branch to export (validated against Git before opening the store) |
| `--format <FORMAT>` | `markdown` | `markdown`, `json` (legacy), `graph-json` (v1 schema), `mermaid`, `dot`, `svg`, `graphml`, `cypher`, `html` |
| `--seed <SEED>` | none | Scope traversal around one symbol (node ID, exact `qualified_name`, or unique short `name`) |
| `--depth <N>` | `2` | BFS hop depth from `--seed` (`0`–`5`) |
| `--direction <DIR>` | `both` | Traversal direction from `--seed`: `up` (incoming), `down` (outgoing), `both` |
| `--edge-kinds <KINDS>` | all | Comma-separated edge kinds allowed during traversal and output (e.g. `calls,imports`) |
| `--max-nodes <N>` | `5000` (`100` for `mermaid`) | Maximum nodes to emit (seed and closest hops preserved first) |
| `--out <PATH>` | stdout (`.gitcortex/context.md` for `markdown`) | Write output to a file path instead of stdout |
| `--allow-stale` | false | Export even when index readiness is not `ready` (records state in `meta.readiness`) |
| `--force` | false | Overwrite an existing `--out` path |
| `--claude-md` | false | Upsert a top-symbols table into `CLAUDE.md` (overrides `--format`) |
| `--top <N>` | `40` | Number of top-ranked symbols to inject with `--claude-md` |

**Exit codes (scoped graph formats):** `0` success, `1` operational/store error, `2` invalid input (unknown/ambiguous `--seed`, invalid `--branch`, unknown `--edge-kinds`, or argument error), `3` index not ready unless `--allow-stale` is set.

**Format: markdown**

Writes `.gitcortex/context.md` (or `--out`) — a structured Markdown map of all files, structs, and functions.

**Format: json (legacy)**

Emits `{ branch, sha, symbols[], edges[] }` to stdout (or `--out`). Each symbol carries `id`, `name`, `qualified_name`, `kind`, `file`, `line`, `visibility`. Edges reference symbol `id`s.

**Format: graph-json**

Emits a versioned `gitcortex.graph` v1 document conforming to [`docs/schemas/gitcortex-graph-v1.schema.json`](schemas/gitcortex-graph-v1.schema.json) with readiness metadata, scoping parameters, truncation totals, and zero source text.

**Flag: --claude-md**

Upserts a compact, centrality-ranked symbol table between `<!-- gcx:symbols start -->` / `<!-- gcx:symbols end -->` markers in `CLAUDE.md`. AI assistants read the top-N most-referenced symbols (name → `file:line`) with zero tool calls.

**Examples:**

```bash
gcx export                                                            # writes .gitcortex/context.md
gcx export --format graph-json --out graph.json                       # versioned graph v1 JSON
gcx export --format mermaid --seed verify_token --direction up --depth 2
gcx export --format json > symbols.json                               # legacy flat symbols + edges
gcx export --claude-md --top 60                                       # inject top 60 symbols into CLAUDE.md
```

---

### gcx status

Show readiness state and indexed node/edge counts for a branch (defaults to the current checkout branch).

```
gcx status [--branch <BRANCH>]
```

```
state:      ready
branch:     main
last sha:   abc1234...
nodes:      312
  function     80
  method       69
  struct       22
  ...
edges:      847
  calls        514
  contains     246
  ...
note:       Verify source and tests; ignored, oversized, unsupported, and dynamic code can be absent from the static graph.
```

If the data root holds stores with no recorded checkout (written by gcx 0.7 or earlier), a last line gives their count and size:

```
31 stores (996.0 MiB) have no recorded checkout and are never removed automatically; some may be in use. Preview: gcx storage prune --unknown-older-than 30
```

For a week after automatic cleanup removed stores, another line gives their count, their size and the path of the log. Both are also printed when the index is not ready (exit `3`).

**Exit codes:** `0` (`ready` or `unverified` — `unverified` prints a warning that counts are observed only and working-tree coverage is unverified), `1` operational/store/schema error, `2` invalid ref or CLI arguments, `3` not ready (`missing`, `stale`, `indexing`, or `degraded`).

---

### gcx storage

Inspect and maintain machine-local graph storage across the current repository or all repositories under the local data root. All destructive subcommands (`prune`, `gc`, `compact`) run as a **dry-run** unless `--apply` is passed.

```
gcx storage <SUBCOMMAND>
```

| Subcommand | Flags | Description |
|------------|-------|-------------|
| `list` | `[--all] [--json]` | Show disk usage, status, and branch inventory for the current repository (or every local store with `--all`). |
| `summary` | | Emit path-free JSON totals by component across the local data root and model cache. |
| `prune` | `[--orphaned] [--backups] [--unknown-older-than <DAYS>] [--apply]` | Plan or remove orphaned repo stores (those that [automatic cleanup](#automatic-cleanup) removes, without its 7-day wait, and stores of gcx before 0.8.4 with less evidence), historical `*.bak-*` / `graph.kuzu.pre-compact-*` backups, or metadata-less stores whose regular `graph.kuzu` file and WAL are both old. Unrecognized directories without a graph are preserved. A `graph.kuzu.pre-compact-*` backup or `*.bak-*` directory is removed only when its live graph can be read and returns the same rows; otherwise it is kept and the reason is printed. A store that another process has open or is about to open is skipped. `--apply` also deletes what an interrupted removal left behind. |
| `auto-cleanup` | `[on\|off]` | Show what [automatic cleanup](#automatic-cleanup) removes next and why other stores without a checkout are kept, or switch it on or off. |
| `gc` | `[--apply]` | Plan or drop deleted branch tables and stale detached snapshots for the current repository. |
| `compact` | `[--apply] [--if-needed]` | Report the graph payload size, or with `--apply` reclaim unused space inside `graph.kuzu` via atomic payload swap. `--if-needed` requires `--apply` and makes one conditional, nonblocking attempt. |

```bash
gcx storage list --all
gcx storage summary                          # path-free support report
gcx storage prune --orphaned --backups        # dry-run plan
gcx storage prune --orphaned --backups --apply
gcx storage auto-cleanup                      # preview; changes nothing
gcx storage auto-cleanup off
gcx storage gc                                # dry-run plan
gcx storage compact                           # dry-run report
gcx storage compact --apply
gcx storage compact --if-needed --apply       # conditional, for scheduled jobs
```

#### Automatic cleanup

At most once a day, after a git hook, `gcx` starts a background process that removes the stores of deleted checkouts and worktrees. The hook does not wait for it. A store is removed only if all of this holds:

- `repo.json` names its checkout, and nothing exists at that path.
- The folder that held the checkout is still the recorded one, by inode and creation time. An unmounted drive or network share leaves no folder or another one, so its stores are kept.
- Or the checkout was in a temporary folder of the system, on the same volume: `/private/tmp`, `/private/var/tmp` or `/private/var/folders/*/*/T` on macOS, `/tmp` or `/var/tmp` on Linux. The folder that held it may then be gone too. `$TMPDIR` and other folders named `tmp` do not count. On Linux the temporary folder must itself be the recorded one, so stores are kept if it is recreated at every start (`tmpfs`). Nothing else may be mounted between the two.
- It was not used for 7 days, and daily runs found the checkout missing for 7 days. Any use starts the wait again. A gap of more than 3 days between two runs counts as 3 days, so that a wrong clock cannot use up the wait.
- No process has it open. This includes daemons of gcx 0.7 and later, which hold `serve.lock` while they run.
- Its worktree is not locked with `git worktree lock`, and the repository of the worktree can be read or was in the same deleted folder.
- It holds no files that `gcx` does not know.

All of it is checked again while the store is locked. The store is then moved to `.lifecycle/trash/` and deleted there. Any doubt keeps the store, including a folder that does not answer within 5 seconds. Stores without a recorded checkout are never removed automatically. Nothing is removed in containers, or if the data folder is on a network share or (on macOS) on another volume than `/Users`, because another machine could use it.

The first run comes a day after the first hook. `gcx storage auto-cleanup` shows what the next run removes and why it keeps other stores without a checkout. `gcx storage auto-cleanup off` switches it off for the whole data root; `on` starts the 7 days again. Each removal is logged in `.lifecycle/cleanup.log`. A checkout that was moved has a new store at its new path, so the old one is removed. If a store is removed and its checkout comes back, the next index run builds it again.

The backup comparison scans graph tables. It does not check Kuzu's index pages,
so it cannot detect every kind of damage. Some damaged graphs also make Kuzu
exhaust memory while opening them, which `gcx` cannot limit. That ends the prune
run early, and the backup being compared is kept.

`summary` reports apparent file length and, on Unix, filesystem blocks allocated.
Allocated bytes reflect per-file accounting, which can count shared blocks more
than once on copy-on-write filesystems. It groups graph files, WAL, embeddings,
backups and compaction artifacts, models under the data and cache roots, and other files. Overlapping roots
are counted once.
It skips symlinks and works without opening or locking the graph database.

The editor daemon checks daily for deleted branch indexes and stale detached
snapshots. It waits until startup has settled and retries if the store is busy.
Commit snapshots remain available. Older Git versions that reject NUL-delimited worktree listings retain all detached snapshots. An unreadable worktree inventory aborts cleanup. Retired branch tables free space inside
`graph.kuzu` for reuse. The file returns space to the filesystem only through
`gcx storage compact --apply` or `gcx storage compact --if-needed --apply`.

`gcx storage compact` without `--apply` reads file metadata and the branch
registry without opening the graph. It prints the apparent size of `graph.kuzu`
and its WAL and does not estimate savings.

```
dry-run: payload <size> (<n> registered branch(es)) at <data-dir>/graph.kuzu. Re-run with `--apply` to compact.
```

`gcx storage compact --apply` takes the repository lock, verifies the compacted
graph, publishes it with one rename, and verifies it again. It restores the
previous graph if that verification fails.

`gcx storage compact --if-needed --apply` suits a scheduled job. It never waits
for the repository lock. It copies the graph, builds the compacted graph from
the copy, and checks branch tables, registered branches, and per-branch row
fingerprints before one rename publishes it. It checks again after the swap and
restores the previous graph on failure. A completed run reports allocated bytes
on Unix.

```
compact: <before> -> <after> (<saved> reclaimed).
```

It skips in these cases, prints `Skipped compaction: <reason>.`, and exits with
status 0.

- The repository has no local graph.
- Another process holds the graph store.
- Files that recovery could not resolve sit next to the graph. These include
  `graph.kuzu.pre-compact-*` backups that differ from the graph, a nonempty
  `graph.kuzu.shadow`, and other `graph.kuzu.*` files apart from the WAL.
- An interrupted write left the graph incomplete.
- Allocated graph and WAL bytes total less than 16 MiB.
- The graph is unchanged since the last finished attempt.
- The previous attempt started less than 24 hours ago and did not compact the
  graph.
- Free space is below twice the apparent graph and WAL size plus 64 MiB.
- The verified copy would free less than 16 MiB or less than one fifth of the
  allocated bytes. The live graph stays untouched.

A schema mismatch or a graph change detected before publication ends with an
error and leaves the live graph in place.

#### Automatic compaction

Git hooks, `gcx init`, `gcx index`, and the editor daemon at startup run the same
conditional compaction by themselves once the graph has grown to three times its
last compacted size. That limit is at least 32 MiB above the compacted size, and at
most 256 MiB or a third above it, whichever is larger. A graph whose compacted
size was never recorded is compacted once. Otherwise they only read file sizes. A hook indexes the commit
first and then prints `compacting graph store…`; `git commit` waits a few seconds
for it. A running daemon does not compact until its next start.

A hook that finds the store in use by anything but a daemon prints a warning.
The next hook indexes the missed commit.

#### Interrupted compaction

The next command that opens the graph finishes or undoes a compaction, restore,
or prune that was killed. If the graph is missing, it restores the newest
backup. If both exist, it compares them, deletes the backup when they hold the
same rows, and otherwise keeps both. Review a kept backup with
`gcx storage prune --backups`. Leftover `compact-<timestamp>` directories only
hold copies and are deleted.

A `graph.kuzu.pre-compact-<timestamp>.wal` file without its database can be left
by gcx 0.8.x. The graph next to it may be missing rows, so queries, hooks, and
`gcx init` refuse it and change nothing. Run `gcx clean && gcx init` to rebuild.

---

### gcx clean

Wipe the graph store for this repo. The next `gcx init --editor none` (or `gcx init`) triggers a fresh full index.

```
gcx clean
```

> **Irreversible.** All branch graphs for this repo are deleted. Before running `gcx clean` after an upgrade or schema mismatch, inspect `gcx --version`, `gcx doctor`, and `gcx storage list`, stop active owners, and back up the store directory if needed.

---

### gcx doctor

Diagnose setup issues: hooks installed, store accessible, index readiness, and MCP registration. Exits non-zero when required checks fail.

```
gcx doctor
```

```
  [ok] gcx on PATH (/usr/local/bin/gcx)
  [ok] git repository detected
  [ok] post-commit hook installed
  [ok] post-merge hook installed
  [ok] post-rewrite hook installed
  [ok] post-checkout hook installed
  [ok] graph store accessible  (1842 nodes, 4217 edges on main)
  [ok] index is current  (HEAD abc1234)
  [ok] MCP Claude Code: registration found (.mcp.json — reload editor; registration alone does not confirm an active connection)
  [--] MCP Cursor: not configured (run: gcx init --editor cursor)
```

`gcx doctor` checks the six supported editors (`claude`, `codex`, `cursor`, `antigravity`, `windsurf`, `copilot`). Agy CLI is omitted/unsupported.

---

### gcx update

Check for a newer release and print the right update command for your install method.

```
gcx update
```

---

## Recovery

`gcx deinit` only removes hooks and editor files — it does **not** repair or restore a graph store. Git hooks only update the graph on committed Git operations (`post-commit`, `post-merge`, `post-rewrite`, `post-checkout`); they do **not** verify uncommitted working-tree edits.

| Symptom / state | Safe check | Exact command | Expected state after recovery |
| --- | --- | --- | --- |
| Outside a Git repository (`exit 1`) | Confirm repository path (`pwd`) | `cd <repository> && gcx doctor` | Repository detected; `gcx doctor` exits `0` once initialized and clean (no store created outside repo) |
| Existing valid unindexed branch (`status` exits `3`, `missing`) | Validate local branch exists (`git show-ref --verify refs/heads/<branch>`) | `gcx index --branch <branch>` | Branch indexed from committed objects without checkout; `index.state = "ready"` (`working_tree_verified = false`) |
| Missing or deleted graph store (`status` exits `3`, `missing`) | Check active owners (`gcx doctor` / `gcx storage list`) and stop editor MCP sessions or `gcx viz` | `gcx init --editor none` | Local store rebuilt from `HEAD`; `gcx status` exits `0` (`state: ready` on clean tree) |
| Stale committed index (`status` exits `3`, `stale`) | Compare indexed SHA vs `HEAD` (`gcx doctor`) | `gcx hook && gcx doctor` | Incremental diff applied to `HEAD`; `gcx status` and `gcx doctor` exit `0` (`state: ready`) |
| Working-tree `unverified` (`status` exits `0` warning; `doctor` exits `1`) | Inspect dirty code/doc files (`git status`); verify changes in source and tests | Commit intended changes (no automatic commit or blanket ignore), or let live `gcx serve` settle its `.overlay` checkpoint | Clean checkout or settled overlay returns `index.state = "ready"` (`working_tree_verified = true`) |
| Incompatible schema / upgrade failure (`status` or `query` exits `1`, store preserved) | Record `gcx --version`, run `gcx doctor` and `gcx storage list`, stop active owners (editor MCP / `gcx viz`), and back up the store directory if needed | `gcx init --editor none` (or explicitly destructive `gcx clean && gcx init --editor none` only when rebuilding local graph data is intended — never blindly delete stores) | Fresh store created at current schema version; `gcx status` exits `0` (`state: ready`) |

---

## MCP server

The MCP server exposes the knowledge graph to AI coding assistants via the [Model Context Protocol](https://modelcontextprotocol.io).

### Editor setup

`gcx init --editor <name>` writes repository-local configuration for the selected editor and mirrors `.gitcortex/AGENT_GUIDE.md` into that editor's managed rules file. Global configuration requires `--global-editor-config`. **Agy CLI** (`agy-cli`) is unsupported and omitted from both `gcx init --editor` and `gcx doctor`.

| Editor | `--editor` token | MCP config path (scope) | Read hook / rules | Trust / reload step | Verification status |
| --- | --- | --- | --- | --- | --- |
| Claude Code | `claude` | `.mcp.json` (local; `~/.claude.json` with `--global-editor-config`) | `CLAUDE.md` + `PreToolUse` `Read` (`gcx __hook-context`, non-blocking) | Trust workspace MCP / reconnect (`/mcp`) | Generated config + MCP protocol + Read-hook automated; real client discovery not exercised |
| Codex | `codex` | `.codex/config.toml` (local) | `AGENTS.md` + `PreToolUse` `view_file` (`gcx __hook-context`, non-blocking) | Restart / reload Codex session | Generated config + MCP protocol + Read-hook automated; real client discovery not exercised |
| Cursor | `cursor` | `.cursor/mcp.json` (local) | `.cursor/rules/gitcortex.mdc` (MCP-only) | Enable / reload `gitcortex` in Cursor MCP settings | Generated config + MCP protocol automated; real client discovery not exercised |
| Antigravity | `antigravity` | `.agents/plugins/gitcortex/mcp_config.json` (local plugin; `~/.antigravity/mcp.json` with `--global-editor-config`) | `.agents/plugins/gitcortex/rules/AGENTS.md` + `PreToolUse` `Read` (`gcx __hook-context`, non-blocking) | Trust / reload local plugin in Antigravity | Generated config + MCP protocol + Read-hook automated; real client discovery not exercised |
| Windsurf | `windsurf` | `~/.codeium/windsurf/mcp_config.json` (global; requires `--global-editor-config`) | `.windsurfrules` (MCP-only) | Reload Windsurf MCP servers | Generated config + MCP protocol automated; real client discovery not exercised |
| GitHub Copilot | `copilot` | `.vscode/mcp.json` (local) | `.github/copilot-instructions.md` (MCP-only) | Trust workspace and start `gitcortex` in VS Code MCP panel | Generated config + MCP protocol automated; real client discovery not exercised |

#### Claude Code

Project `.mcp.json`, plus optional `~/.claude.json` with `--global-editor-config`:

```json
{
  "mcpServers": {
    "gitcortex": {
      "command": "gcx",
      "args": ["serve"]
    }
  }
}
```

#### Cursor

Repository-local `.cursor/mcp.json` uses the same `mcpServers` entry as Claude (MCP-only; no Read hook).

#### Antigravity

Repository-local plugin at `.agents/plugins/gitcortex/mcp_config.json` (plus optional `~/.antigravity/mcp.json` when `--global-editor-config` is supplied) and a non-blocking `PreToolUse` `Read` hook.

#### Windsurf

Windsurf requires a global MCP file (`~/.codeium/windsurf/mcp_config.json`). GitCortex writes it only when `--global-editor-config` is supplied (MCP-only; no Read hook).

#### GitHub Copilot in VS Code

Repository-local `.vscode/mcp.json` (MCP-only; no Read hook):

```json
{
  "servers": {
    "gitcortex": {
      "type": "stdio",
      "command": "gcx",
      "args": ["serve"]
    }
  }
}
```

#### Codex (OpenAI)

Repository-local `.codex/config.toml` (plus `AGENTS.md` rules and a non-blocking `PreToolUse` `view_file` hook):

```toml
[mcp_servers.gitcortex]
command = "gcx"
args = ["serve"]
startup_timeout_sec = 30
```

---

### Compact mode

`gcx serve` exposes the compact `gcx` dispatch tool by default. `gcx serve --full` additionally exposes every individual tool.

- Reduces per-turn MCP schema overhead ~95%
- All queries still work via the single `gcx` tool with tool arguments nested under `params`
- Every tool response includes an `index` readiness envelope (`index.state`, `index.working_tree_verified`, `index.next_action`)
- MCP prompts may not be available in clients that only load exposed tools

All generated editor configurations use compact mode. Add `--full` only for clients that require individual tool schemas.

**Compact MCP smoke call:**

```json
{
  "name": "gcx",
  "arguments": {
    "action": "lookup_symbol",
    "params": { "name": "MySymbol" }
  }
}
```

Inspect the returned `index.state` (`ready` vs `unverified` / `stale` / `missing`) before trusting an empty symbol or caller result.

---

### Tool reference

All tools accept an optional `branch` parameter. When omitted, the server follows the currently checked-out branch.

---

#### `gcx` — single dispatch

The compact server exposes only this tool. Use it to keep per-turn schema overhead minimal.

**Parameters:**

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| `action` | `string` | yes | One of: `lookup_symbol`, `find_callers`, `pre_edit_impact`, `find_callees`, `find_unused_symbols`, `get_subgraph`, `search_code`, `start_tour`, `wiki_symbol`, `trace_path`, `list_definitions`, `symbol_context`, `list_symbols_in_range`, `graph_stats`, `ast_search`, `type_hierarchy`, `find_importers`, `find_type_usages`, `module_dependencies`, `get_call_sites`, `find_god_nodes`, `find_clusters`, `find_cycles`, `health_report`, `answer_query`, `plan_query`, `blast_radius`, `review_cross_branch` |
| `params` | `object` | yes | Same fields as the individual tool for the chosen action |

**Example:**

```json
{
  "action": "find_callers",
  "params": { "function_name": "apply_diff", "depth": 2 }
}
```

---

#### `review_cross_branch`

**Experimental.** Cross-branch review evidence; the MCP form of
[`gcx review cross-branch`](#gcx-review-cross-branch), sharing its code path,
JSON and limits. Listed as an individual tool under `gcx serve --full`; in compact mode call
it through `gcx` with `action: "review_cross_branch"`.

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| `base` | `string` | yes | Unique merge base of the heads (full 40-hex ID or unambiguous ref) |
| `head_a` | `string` | yes | Head whose changed declarations are joined |
| `head_b` | `string` | yes | Head whose new call sites are joined |
| `worktree_a`, `worktree_b` | `string` | no | Absolute paths of worktrees of the served repository, given together; enable freshness. Other paths are refused. |
| `depth` | `integer` | no | Caller hops, default `2`, at most `5` |
| `max_interactions` | `integer` | no | Listed items, default `50`, `1`–`200`; counts stay exact |
| `schema` | `string` | no | `"gcx.evidence.v1"` opts into the envelope |

Invalid, ambiguous or unauthorized input returns a tool error with no evidence.
An unindexed snapshot returns `state: "not_ready"` with `missing`, never an empty
result. A connected session owns the graph store, so stop active sessions and wait
for busy owners to exit before running `gcx index --commit`, then reconnect and
retry. A ready result carries `label`, `freshness`, `truncation` and `note`;
an empty `interactions` list does not mean the branches are safe to combine.

---

#### `lookup_symbol`

Find all nodes matching a name.

**Parameters:**

| Parameter | Type | Required | Default | Description |
|-----------|------|----------|---------|-------------|
| `name` | `string` | yes | — | Unqualified symbol name to search for |
| `fuzzy` | `boolean` | no | `false` | When `true`, returns all symbols whose name *contains* `name`. When `false`, exact match only. |
| `branch` | `string` | no | current | Branch name |

**Returns:** array of node objects.

| Field | Type | Description |
|-------|------|-------------|
| `id` | `string` | Stable UUID for this node |
| `kind` | `string` | Node kind (see [node kinds](#node-kinds)) |
| `name` | `string` | Unqualified name |
| `qualified_name` | `string` | Fully qualified path |
| `file` | `string` | Repo-relative source file path |
| `start_line` | `integer` | Definition start line (1-indexed) |
| `end_line` | `integer` | Definition end line |
| `visibility` | `string` | `Pub`, `PubCrate`, or `Private` |
| `is_async` | `boolean` | — |
| `is_unsafe` | `boolean` | — |

**Example:**

```json
{ "name": "AuthConfig", "fuzzy": false }
```

---

#### Possible matches

Some links are only a shared name: `x.go()` may or may not call `Target.go`. `find_callers`, `pre_edit_impact`, `find_callees`, `symbol_context` and `get_subgraph` (in `gcx query`: `find-callers`, `find-callees`, `symbol-context`, `get-subgraph`) keep these out of the confirmed rows and counts. They still raise `risk_level`, at a lower weight than confirmed callers.

While such matches are hidden, a response has:

| Field | Description |
|-------|-------------|
| `possible_matches` | Unverified rows, up to 5, or as many as bring a list of fewer than 5 confirmed rows to 10 in total: `relation` (`possible_called_by`, `possible_calls`, …), `qualified_name`, `file`, `line`, `hop`, `via` past hop 1, and `is_test` for tests. Production code before tests, spread over files; direct matches alternate with ones farther away. At least one is listed whenever it fits next to a confirmed row, see [what a full answer leaves out](#what-a-full-answer-leaves-out) |
| `coverage.confidence_mix.inferred_omitted` | How many name-only matches are hidden. For `get_subgraph` this also counts edges further from the symbol than the direct ones listed |
| `evidence_complete` | `false` |

With `depth` above 1, only confirmed links are followed. A row at hop 2 or more therefore rests on one unverified link, the last one; `via` names the confirmed symbol it was reached through. Matches behind another possible match are not listed.

In Rust, a call on a value (`x.m()`, `self.field.m()`) is confirmed when the source states the type: a parameter, an annotated `let`, a struct literal, or a field of a struct in the same file. The path of the type must lead to exactly one method, through imports, and for another crate of the workspace through a path dependency and `pub use` in its `src/lib.rs`. It stays a possible match when a type of the same name has the method in another `impl`, for generic types, `dyn` and `impl Trait`, wrappers such as `Box` and `Rc`, `let x = T::new()`, a variable that is bound twice in the function, method names of std traits, and `crate::T` named outside the root files of a package with both `src/lib.rs` and `src/main.rs`. Calls inside macros such as `debug_assert!` are not recorded. A confirmed call can still be wrong when the method of that name in the type's own file does not apply at the call (it is private, takes no `self` or another kind of `self`, belongs to a trait that is not in scope, or to an `impl` for one value of a defaulted type parameter) and another one does: through `Deref`, a trait default, a blanket impl, or an `impl` under an alias of the type. The same goes for a private field that hides one reached through `Deref`, a module moved with `#[path]`, a module written inline in `src/lib.rs` or `src/main.rs` when the other one has a module of that name, a macro from another file that has the name of a logging or std macro and binds its argument, a pre-2021 trait object without `dyn`, an `extern crate … as` that gives an external crate the name of a workspace dependency, a module of a 2015-edition crate that has the name of a workspace dependency, and for a directory without `Cargo.toml` that has the name and the module path of a workspace library.

In Java, a call on a value (`x.m()`, `this.field.m()`) is confirmed when the source states the type: a parameter, a local variable, a field of the same class, or a record component. The type is looked up through the class, its imports and its package, and must have exactly one method of that name, with as many parameters as the call has arguments. Type arguments do not matter. The method confirmed is the one of the stated type. Methods of the same name on other types stay possible matches, because an override may run instead. The call itself stays a possible match for overloads and variadic methods, a method that only a base class defines, `var`, arrays, type parameters, a type imported with `*`, static calls (`Type.m()`), call chains (`a().m()`), a field that a base class or a pattern variable may hide, and a type with two copies in the repository. A confirmed call can still be wrong when a base class has an overload with the same number of parameters that fits better (`LinkedMap.get(int)` for a call to `get(Object)`), when the class inherits a member type with the name of the stated type, and for a package directory that is not below a usual source root such as `src` or `java`.

A call on the object itself (`self.m()`, `this.m()`, a Go method's receiver) is confirmed when its own type defines the method in the same file and nothing in that file leaves the target open. It stays a possible match when the method comes from a base class, a trait impl or default method, an embedded type, or another file, when several definitions fit (Python `@overload`, `cfg` variants), or when `self` is bound again. For Rust, a trait defined in another file is not checked: its method can win when it takes `self` differently from the type's own.

Check a possible match in source before relying on it. `include_inferred=true` (CLI: `--include-inferred`) returns them as rows with `confidence: "inferred"` instead, within the usual row and token limits. `trace_path` sets `inferred_excluded: true` when it found no path without name-only edges.

---

#### What a full answer leaves out

Answers of `find_callers`, `pre_edit_impact`, `find_callees`, `symbol_context` and `get_subgraph`, and the `agent-json` output of `gcx query find-callers`, `symbol-context` and `get-subgraph`, have a token limit. An answer that is over it is shortened in this order, and only as far as needed:

1. General advice in `next`.
2. Second copies about the index: `checkout_revision` and `target_revision` when they equal `indexed_revision`, `checkout_branch` and the top-level `branch` when they equal `index.branch`, and `index.next_action` when the index is `ready` or `warning` says the same.
3. `id` (unless you asked by ID), `name` and `visibility` in `symbol`, and `query` or `function` when it equals `symbol.qualified_name`.
4. In each row: `symbol` or `name`, `direction`, and `is_test` when it is `false`; then `signature` and `kind`.
5. `body`.
6. Rows. Possible matches go down to 3, confirmed rows to 5, possible matches to 1, confirmed rows to 1. The last row to go is a confirmed one.

So a missing `is_test` means `false`, and a missing `checkout_revision` or `target_revision` means the same as `indexed_revision`. When rows are missing, `coverage.truncated` is `true`, and `next_action` says how many and which `gcx query` command lists them. `coverage.omitted_files` names up to three files that only missing confirmed rows name, nearest first.

---

#### `find_callers`

Find all callers of a function, with optional multi-hop depth.

**Parameters:**

| Parameter | Type | Required | Default | Description |
|-----------|------|----------|---------|-------------|
| `function_name` | `string` | yes | — | Name, qualified name, or node ID of the function |
| `depth` | `integer` | no | `1` | Hops to walk up the call graph. Range: 1–5. |
| `include_inferred` | `boolean` | no | `false` | Also return and traverse name-only callers. When off, see [possible matches](#possible-matches). |
| `branch` | `string` | no | current | Branch name |

**Returns:** `{ status, answer, query, branch, depth, risk_level, symbol, candidates, evidence[], possible_matches, coverage, next_action }`. `status` is `ok`, `ambiguous`, or `not_found`; empty or absent values are omitted. Each `evidence` row has `hop`, `symbol`, `qualified_name`, `kind`, `file`, `line`, `signature`, `confidence`, and `is_test`.

`risk_level` is `LOW`, `MEDIUM`, `HIGH`, or `CRITICAL` by a score that weighs each caller by confidence (extracted 1.0, resolved 0.6, inferred 0.3, hidden name-only matches included), or `UNKNOWN` when the symbol or the index cannot support it.

**Example:**

```json
{ "function_name": "apply_diff", "depth": 2 }
```

---

#### `pre_edit_impact`

Blast radius check to run *before* editing, renaming, or removing a function or method's signature or behavior — same response shape as `find_callers`, called with the same parameters. Wraps `find_callers` behind a tool identity whose description nudges pre-edit use, so the assistant checks impact before writing the edit instead of only after.

**Parameters:** same as [`find_callers`](#find_callers).

**Returns:** same as [`find_callers`](#find_callers).

**Example:**

```json
{ "function_name": "apply_diff", "depth": 2 }
```

---

#### `find_callees`

Find all functions that `function_name` calls, tracing forward.

**Parameters:**

| Parameter | Type | Required | Default | Description |
|-----------|------|----------|---------|-------------|
| `function_name` | `string` | yes | — | Name, qualified name, or node ID of the starting function |
| `depth` | `integer` | no | `1` | Hops to walk forward. Range: 1–5. |
| `include_inferred` | `boolean` | no | `false` | Also return and traverse name-only callees. When off, see [possible matches](#possible-matches). |
| `branch` | `string` | no | current | — |

**Returns:** `{ status, answer, function, branch, depth, symbol, candidates, hops[], possible_matches, coverage, next_action }`, where `status` is `ok`, `ambiguous`, or `not_found`. Empty or absent values are omitted.

---

#### `symbol_context`

Get a 360° view of a symbol in one call.

**Parameters:**

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| `name` | `string` | yes | Name, qualified name, or node ID |
| `include_inferred` | `boolean` | no | Also return name-only relations (default `false`). When off, see [possible matches](#possible-matches). |
| `branch` | `string` | no | — |

**Returns:**

| Field | Type | Description |
|-------|------|-------------|
| `status` | `string` | `ok`, `ambiguous`, or `not_found` |
| `symbol` | `object \| null` | Resolved symbol (present when `status` is `ok`) |
| `body` | `string \| null` | Source of a small resolved symbol |
| `candidates` | `array` | Qualified candidates to disambiguate, populated when `status` is `ambiguous` |
| `callers` | `array` | Nodes that call this symbol |
| `callees` | `array` | Nodes this symbol calls |
| `used_by` | `array` | Nodes that reference this symbol as a type |
| `coverage` | `object` | `total`, `returned`, `truncated`, `confidence_mix` |

On `ambiguous`, `callers`/`callees`/`used_by` are empty — resolve to a qualified name via `candidates` and re-query.

**Example:**

```json
{ "name": "apply_diff" }
```

---

#### `list_definitions`

List all symbols in a source file, ordered by line number.

**Parameters:**

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| `file` | `string` | yes | Repo-relative path to the source file |
| `branch` | `string` | no | — |

**Returns:** array of `{ kind, name, qualified_name, start_line, end_line, loc, visibility, is_async }`.

**Example:**

```json
{ "file": "crates/gitcortex-store/src/kuzu/mod.rs" }
```

---

#### `branch_diff_graph`

Show which nodes were added or removed between two branches.

**Parameters:**

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| `from_branch` | `string` | yes | Base branch (merge target) |
| `to_branch` | `string` | yes | Head branch with changes |

**Returns:** `{ from, to, added_nodes[], removed_nodes[] }`.

**Example:**

```json
{ "from_branch": "main", "to_branch": "feat/auth" }
```

---

#### `detect_changes`

Map current staged changes (or, if nothing is staged, all changes against HEAD) to affected symbols + their callers. Git diff settings such as `diff.noprefix`, `color.ui` and `diff.external` have no effect.

**Parameters:**

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| `branch` | `string` | no | Branch to query indexed graph against |

**Returns:** `{ risk_level, total_affected, changed_symbols[] }`. Each symbol includes its direct callers. A deleted symbol or file has `deleted: true`; its lines refer to `HEAD`, and its callers are those that still name it. Returns a text message if no changes are detected, and an error if git changes cannot be read.

Risk levels: `LOW` (≤5 affected), `MEDIUM` (6–20), `HIGH` (21–50), `CRITICAL` (51+).

---

#### `find_implementors`

Find all concrete types that implement a trait or interface.

**Parameters:**

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| `trait_name` | `string` | yes | Trait, interface, or abstract class name |
| `branch` | `string` | no | — |

**Returns:** `{ trait, implementors[] }`.

**Example:**

```json
{ "trait_name": "GraphStore" }
```

---

#### `trace_path`

Find the shortest call path between two symbols (up to 6 hops).

**Parameters:**

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| `from` | `string` | yes | Starting function/method: name, qualified name, or node ID |
| `to` | `string` | yes | Target function/method: name, qualified name, or node ID |
| `include_inferred` | `boolean` | no | Also follow name-only calls (default `false`) |
| `branch` | `string` | no | — |

**Returns:** `{ from, to, found, path[] }`. `path` is an ordered array of nodes. Empty array if no path was found within 6 hops; `inferred_excluded: true` then means that name-only calls were not followed.

**Example:**

```json
{ "from": "main", "to": "apply_diff" }
```

---

#### `list_symbols_in_range`

Find all symbols whose span overlaps a file + line range.

**Parameters:**

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| `file` | `string` | yes | Repo-relative file path |
| `start_line` | `integer` | yes | Range start (1-indexed, inclusive) |
| `end_line` | `integer` | yes | Range end (1-indexed, inclusive) |
| `branch` | `string` | no | — |

**Returns:** `{ file, range: { start, end }, symbols[] }`.

Use this to map a stack trace, diff hunk, or grep result to the symbols responsible.

**Example:**

```json
{ "file": "src/auth.rs", "start_line": 42, "end_line": 85 }
```

---

#### `find_unused_symbols`

Find symbols with zero callers or type references — dead code candidates.

A name with more than 8 same-language definitions gets no edges. Such definitions are left out if any stored call or type reference may target them, so some that are really unused can be missing.

**Parameters:**

| Parameter | Type | Required | Default | Description |
|-----------|------|----------|---------|-------------|
| `kind` | `string` | no | all | Filter by node kind: `function`, `method`, `struct`, `trait`, `interface`, `enum`, `constant` |
| `limit` | `integer` | no | `30` | Max results (capped at 200). `count` always reports the true total. |
| `branch` | `string` | no | current | — |

**Returns:** `{ branch, unused_symbols[], count, returned, truncated }`.

**Example:**

```json
{ "kind": "function", "limit": 50 }
```

---

#### `get_subgraph`

Return the neighbourhood subgraph centred on a seed symbol.

**Parameters:**

| Parameter | Type | Required | Default | Description |
|-----------|------|----------|---------|-------------|
| `seed_name` | `string` | yes | — | Name, qualified name, or node ID of the seed symbol |
| `depth` | `integer` | no | `1` | Hops to expand (1–5). Depth 2+ on high-degree nodes can return large graphs — raise deliberately. |
| `direction` | `string` | no | `"both"` | `"in"` (ancestors/callers), `"out"` (descendants/callees), `"both"` |
| `limit` | `integer` | no | `20` | Max relations returned (capped at 100). |
| `include_inferred` | `boolean` | no | `false` | Also show and traverse name-only (inferred) edges. When off, nodes reachable only through them are absent; see [possible matches](#possible-matches). |
| `branch` | `string` | no | current | — |

**Returns:** `{ status, answer, query, branch, depth, direction, symbol, body, candidates, relation_counts, evidence[], possible_matches, coverage, next_action }`. Each `evidence` row has `relation`, `direction`, `symbol`, `qualified_name`, `kind`, `file`, `line`, `confidence`, and `is_test`. Empty or absent values are omitted.

**Example:**

```json
{ "seed_name": "KuzuGraphStore", "depth": 2, "direction": "both" }
```

---

#### `wiki_symbol`

Render a Markdown wiki page for a symbol.

**Parameters:**

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| `name` | `string` | yes | Name, qualified name, or node ID |
| `include_inferred` | `bool` | no | Also list name-only (inferred) neighbors (default `false`) |
| `branch` | `string` | no | — |

**Returns:** `{ status, symbol, branch, markdown, candidates, coverage, next_action }`. `status` is `ok`, `ambiguous`, or `not_found`; `candidates` carry node IDs.

The Markdown includes: kind + file + line, cyclomatic complexity (for functions/methods), visibility, doc-comment (if any), signature, top callers, top callees.

**Example:**

```json
{ "name": "apply_diff" }
```

---

#### `search_code`

Ranked fuzzy search over name + qualified path.

**Parameters:**

| Parameter | Type | Required | Default | Description |
|-----------|------|----------|---------|-------------|
| `query` | `string` | yes | — | Substring matched against `name` and `qualified_name` |
| `limit` | `integer` | no | `10` | Max results (capped at 200) |
| `branch` | `string` | no | current | — |

**Returns:** `{ query, branch, count, hits[] }`. Ranked: exact match → prefix match → substring match. Functions and structs ranked higher than structural nodes.

**Example:**

```json
{ "query": "auth", "limit": 20 }
```

---

#### `start_tour`

Generate a guided tour through the codebase's most important symbols.

**Parameters:**

| Parameter | Type | Required | Default | Description |
|-----------|------|----------|---------|-------------|
| `seed` | `string` | no | — | When given, BFS-walks outward from this symbol along call edges. When omitted, picks highest-centrality entry points. |
| `limit` | `integer` | no | `12` | Tour steps (capped at 50) |
| `branch` | `string` | no | current | — |

**Returns:** `{ branch, seed, steps[], markdown }`. Each step includes the symbol name, kind, file, rationale, and complexity.

**Example:**

```json
{ "seed": "main", "limit": 20 }
```

---

#### `graph_stats`

Aggregate counts for the graph — orientation before drilling in.

**Parameters:**

| Parameter | Type | Required | Default | Description |
|-----------|------|----------|---------|-------------|
| `branch` | `string` | no | current | — |

**Returns:** `{ branch, total_nodes, total_edges, nodes_by_kind[], edges_by_kind[] }`. Each `*_by_kind` entry is `{ kind, count }`, sorted by count descending.

**Example:**

```json
{}
```

---

#### `ast_search`

Find symbols by structural attributes rather than name. At least one filter is required.

**Parameters:**

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| `kind` | `string` | no | NodeKind: `function`, `method`, `struct`, `trait`, `interface`, `enum`, `constant`, `type_alias`, `property`, `macro`, `annotation`, `enum_member`, `module`, `file`, `folder` |
| `is_async` | `boolean` | no | Match only async (`true`) or only non-async (`false`) symbols |
| `visibility` | `string` | no | `pub`, `pub_crate`, or `private` |
| `min_complexity` | `integer` | no | Inclusive lower bound on cyclomatic complexity (symbols without complexity excluded) |
| `max_complexity` | `integer` | no | Inclusive upper bound on cyclomatic complexity |
| `name_contains` | `string` | no | Case-insensitive name substring |
| `annotation` | `string` | no | Annotation/decorator name substring: `Test` → `@Test`, `route` → `@app.route`, `derive` → `#[derive(...)]` |
| `limit` | `integer` | no | Max results (default 30, capped at 200) |
| `branch` | `string` | no | — |

**Returns:** `{ branch, results[], returned }`. Each result includes kind, name, qualified_name, file, start_line, visibility, is_async, complexity.

**Example:** all async methods:

```json
{ "kind": "method", "is_async": true }
```

complex functions:

```json
{ "kind": "function", "min_complexity": 10 }
```

---

#### `type_hierarchy`

Map both directions of a type's relationships in one call.

**Parameters:**

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| `name` | `string` | yes | Type name (struct/class/trait/interface) |
| `branch` | `string` | no | — |

**Returns:** `{ type, supertypes[], subtypes[] }`. `supertypes` = types it implements/extends; `subtypes` = types that implement/extend it.

**Example:**

```json
{ "name": "GraphStore" }
```

---

#### `find_importers`

Find which files/modules import a given symbol (follows `Imports` edges). Useful before renaming or moving a symbol.

**Parameters:**

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| `name` | `string` | yes | Imported symbol name (unqualified) |
| `branch` | `string` | no | — |

**Returns:** `{ symbol, importers[] }`. Importers are the importing module nodes.

> Resolves in-repo imports only; imports of external/stdlib symbols are not graphed.

**Example:**

```json
{ "name": "GraphStore" }
```

---

#### `find_type_usages`

Find functions/methods that reference a type as a parameter or return type (follows `Uses` edges). The type-level analogue of `find_callers`.

**Parameters:**

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| `name` | `string` | yes | Type name (struct/class/trait/interface/enum) |
| `branch` | `string` | no | — |

**Returns:** `{ type, usages[] }`. Usages are the using functions/methods.

**Example:**

```json
{ "name": "Node" }
```

---

#### `module_dependencies`

List the in-repo modules a given module depends on, resolved by following its imports to the defining module of each imported symbol.

**Parameters:**

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| `name` | `string` | yes | Module name (file stem, e.g. `tools` for `tools.rs`) |
| `branch` | `string` | no | — |

**Returns:** `{ module, depends_on[] }`. Each dependency is `{ name, file }`. Self-dependencies are excluded.

> Only intra-repo dependencies appear; imports of external/stdlib modules are not graphed.

**Example:**

```json
{ "name": "indexer" }
```

---

#### `get_call_sites`

Find every call site of a function: the calling symbol **and** the source line of each call. Where `find_callers` returns only the calling functions, this pinpoints the exact line each call happens on.

**Parameters:**

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| `name` | `string` | yes | Function/method name |
| `branch` | `string` | no | — |

**Returns:** `{ function, call_sites[], count }`. Each call site is `{ caller, caller_kind, file, line, caller_start_line }` where `line` is the 1-indexed line of the call expression.

**Example:**

```json
{ "name": "apply_diff" }
```

---

### Prompt reference

Prompts are multi-step workflows your AI assistant executes automatically using the tools above. Available in full server mode.

In Claude Code, invoke them with `/mcp__gitcortex__<prompt_name>`.

#### `detect_impact`

Pre-commit blast radius analysis. Maps changed files to affected callers and scores risk.

**Parameters:**

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| `changed_files` | `string` | yes | Comma-separated list of repo-relative file paths |
| `branch` | `string` | no | Branch to query (default `main`) |

**What the assistant does:** calls `list_definitions` on each file, then `find_callers` on changed symbols, then summarises with a risk level (LOW / MEDIUM / HIGH / CRITICAL) and recommended actions.

#### `generate_map`

Generates an architecture diagram from the knowledge graph.

**Parameters:**

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| `branch` | `string` | no | Branch to document (default `main`) |

**Output:** Architecture overview prose + Mermaid `graph TD` module map + key types table + core execution flows + dependency notes.

---

### Slash commands (Claude Code)

`gcx init --editor claude` installs four slash commands into `.claude/commands/gcx/`:

| Command | Description |
|---------|-------------|
| `/gcx-lookup <name>` | Find all definitions matching a name |
| `/gcx-callers <name>` | Find all callers of a function |
| `/gcx-file <path>` | List all definitions in a file |
| `/gcx-blast-radius` | Show blast radius of changes vs main |

---

## Configuration reference

### .gitcortex/ignore

`.gitignore`-syntax exclusion patterns for files and directories to skip during indexing. Committed to the repo.

```gitignore
# always skip build artifacts
target/
build/
dist/
vendor/

# skip generated files
**/*.generated.rs
**/*.pb.rs
**/*.min.js
```

The file is read by the [`ignore` crate](https://docs.rs/ignore) and supports the full `.gitignore` pattern syntax including negation (`!`), directory anchors, and double-star globs.

Rule changes apply to files already in the graph: a commit that changes this file re-evaluates every path, and a running `gcx serve` reconciles when the working-tree copy changes. While a committed copy has uncommitted edits, checkout readiness stays `unverified`.

The file can be a symlink, for example to rules shared by several repositories: the checkout is indexed under the rules it leads to, and a change to them re-indexes the checkout once. Other branches and commits are indexed from Git objects, where the link's target is not available, so no exclusions apply there. If the rules cannot be read (a directory, no permission, or over 16 MiB), each commit re-indexes all files, the hook prints a warning, and the branch stays `unverified` until a run can read them.

---

## Graph schema

### Node kinds

Every named, referenceable syntactic entity becomes a node.

| Kind | Languages | Description |
|------|-----------|-------------|
| `folder` | all | Directory node |
| `file` | all | Source file |
| `module` | all | `mod foo { }`, Python module, Go package |
| `struct` | Rust/Go/TS/Java | `struct Foo`, `class Foo` |
| `enum` | all | `enum Bar` |
| `trait` | Rust | `trait Baz` |
| `interface` | TS/Go/Java/Python | `interface Foo`, `Protocol` subclass |
| `type_alias` | Rust/TS/Python | `type Alias = ...` |
| `function` | all | Free-standing function |
| `method` | all | Method inside a class / impl block |
| `property` | TS/Python | Class property, `@property` |
| `constant` | all | `const` / `static` |
| `macro` | Rust | `macro_rules!` or proc-macro |
| `annotation` | Java | `@interface` annotation type |
| `enum_member` | all | Variant inside an enum |

### Edge kinds

| Kind | Description |
|------|-------------|
| `contains` | Parent–child: `File→Module`, `Module→Struct`, `Struct→Method` |
| `calls` | Resolved call site: `Function→Function` or `Method→Method` |
| `implements` | `impl Trait for Struct`, `class Foo implements Bar` |
| `inherits` | `class Foo extends Bar`, embedded struct in Go |
| `uses` | Type appears as a parameter or return type |
| `imports` | `use path::to::Thing`, `import` |
| `throws` | Java `throws ExceptionType` — method → exception class |
| `annotated` | Node decorated by `#[attr]`, `@decorator`, `@annotation` |

**Go package calls.** A call such as `auth.Check()` is `resolved` only when
committed `go.mod` files map its import to one repository directory holding one
function of that name. An import without an alias is assumed to be named after
its path; its package declaration is not read. These cases are not `resolved`:

- Imports without an alias whose paths imply the same package name (`a/util` and
  `b/util`, or `util` and `go-util`) give `inferred` name matches. An explicit
  alias settles the name.
- `go.work` is not used to resolve imports. An import covered by one of its
  `replace` directives gives `inferred` name matches.
- A `replace` in `go.mod` that points to another module or outside the repository
  makes the import external: only a copy under `vendor/` is linked.
- Standard library imports are external, except inside a Go source tree, where
  `module std` has `module cmd` in its `cmd` directory.

### Node metadata

Every node carries the following metadata:

| Field | Type | Description |
|-------|------|-------------|
| `loc` | `u32` | Lines of code in the node's body |
| `visibility` | `Pub \| PubCrate \| Private` | Symbol visibility |
| `is_async` | `bool` | `async fn`, `async def`, `async function` |
| `is_unsafe` | `bool` | Rust `unsafe fn` |
| `is_static` | `bool` | Java `static`, Python `@staticmethod`, Go package-level fn |
| `is_abstract` | `bool` | Java/TS `abstract`, Python `NotImplemented` stubs |
| `is_final` | `bool` | Java `final`, TS `readonly` |
| `is_property` | `bool` | Python `@property`, TS getter/setter |
| `is_generator` | `bool` | Python `yield`, TS `function*` |
| `is_const` | `bool` | Rust `const fn`, TS `const` assertion |
| `generic_bounds` | `string[]` | e.g. `["T: Send", "T: 'static"]` |
| `annotations` | `string[]` | Decorator/annotation names, e.g. `["dataclass"]`, `["Override"]`, `["derive", "Serialize"]`. Captured even when the decorator is external/undefined in-repo. Query via `ast_search`'s `annotation` filter. |

### Cyclomatic complexity

Cyclomatic complexity is computed during Pass 1 (synchronous parse) for all function and method nodes across all 5 supported languages. The formula is:

```
complexity = 1 + (number of decision points in the function body)
```

Decision points by language:

| Language | Counted nodes |
|----------|--------------|
| Rust | `if_expression`, `while_expression`, `for_expression`, `match_expression`, `match_arm`, `&&`, `\|\|`, `?` (try) |
| Python | `if_statement`, `elif_clause`, `while_statement`, `for_statement`, `except_clause`, `with_statement`, `boolean_operator` |
| TypeScript/JS | `if_statement`, `else_clause`, `while_statement`, `for_statement`, `for_in_statement`, `catch_clause`, `ternary_expression`, `&&`, `\|\|`, `??` |
| Go | `if_statement`, `else_clause`, `for_statement`, `case_clause`, `communication_case`, `&&`, `\|\|` |
| Java | `if_statement`, `else`, `while_statement`, `for_statement`, `enhanced_for_statement`, `catch_clause`, `&&`, `\|\|`, `ternary_expression` |

Complexity is exposed in:
- `wiki_symbol` markdown header
- `gcx query wiki <name>` terminal output

A function with no branching has complexity `1`. Each decision point adds `1`.

---

## Data storage

All graph data is machine-local and never committed.

```
<platform-data>/gitcortex/{repo_id}/
    graph.kuzu           # KuzuDB database (all branches, table-namespaced)
    schema_version       # graph schema version marker (mismatch refuses open without deleting)
    repo.json            # repository metadata & identity_version (1 = path-based store)
    branches.json        # tracked branch & detached snapshot metadata
    last_branch_gc       # timestamp of last branch garbage-collection pass
    main.sha             # last indexed commit SHA for branch "main"
    main.dirty           # present while the graph contains an uncommitted overlay or unverified apply
    main.overlay         # atomic JSON checkpoint { head, branch_key, files: path -> blob_hash | null, ignore }
    feat__auth.sha       # last indexed SHA for branch "feat/auth"
<platform-data>/gitcortex/.lifecycle/
    locks/{repo_id}.lock # shared while the store is open, exclusive while it is removed; never deleted
    trash/               # stores that are being deleted
    missing/{repo_id}    # for how long daily runs have found the checkout missing
    last_run, run.lock   # automatic cleanup runs at most once a day, one at a time
    cleanup.log          # one JSON line per step of a removal; cleanup.log.1 is the previous log
    off                  # present while automatic cleanup is switched off
```

`repo.json` also records the inode and creation time of the folder that held the checkout (`checkout_parent`), so that a deleted checkout can be told from an unmounted drive. It is absent if the checkout is itself a mount point, if the filesystem has no creation times, in containers, and on Windows. For a checkout in a temporary folder of the system, `temp_volume` identifies its volume in the same way. [Automatic cleanup](#automatic-cleanup) uses both.

`{repo_id}` is a stable BLAKE3 digest of the absolute repository path (`identity_version: 1`, so each checkout or linked worktree maintains its own store; shared worktree store identity is not enabled in this release). Linux uses `$XDG_DATA_HOME` (default `~/.local/share`); macOS uses `~/Library/Application Support`. Existing macOS stores under `~/.local/share/gitcortex` remain supported.

Use `gcx storage list [--all]`, `gcx storage prune`, `gcx storage gc`, and `gcx storage compact` to inspect or reclaim disk usage safely (dry-run by default unless `--apply` is passed).

A running daemon applies the same branch GC rules once `last_branch_gc` is older than 24 hours. It first checks 30 s after startup and then every 5 minutes. If the store is busy serving a request, it skips that check and logs it. After a failed run it waits twice as long each time, up to 6 hours, and goes back to 5 minutes after a success. Each log line gives the last attempt time, the number of failures in a row and the seconds until the next try. Log lines do not include repository paths. GC aborts without deleting anything when the worktree list is unreadable, malformed or has a detached record with no path or HEAD. Git releases that reject `worktree list -z` keep every detached snapshot.

Branch names are sanitised for use as KuzuDB table prefixes: `/` → `__`, `-` → `_`, leading digits escaped.

---

## Environment variables

| Variable | Description |
|----------|-------------|
| `RUST_LOG` | Tracing log filter for `gcx`. E.g. `RUST_LOG=gitcortex_store=debug gcx serve`. |
| `NO_COLOR` | Disable ANSI colour output (same effect as `--color never`). |
| `CLICOLOR=0` | Disable colour (same as above). |
| `TERM=dumb` | Disable colour (same as above). |
| `GCX_STORE_PATH` | Override the platform data directory used for graph state. |
| `GCX_CACHE_PATH` | Override the platform cache directory used for model weights. |
| `GCX_ENABLE_SEMANTIC` | Set to `1` to opt in to background semantic vector prewarming (embedding-model download, graph vector refreshes, vector file writes). Off by default. CLI/MCP search is lexical either way and its results do not change. Read from the repository daemon's startup environment; stop/restart an already-running daemon for a new setting to apply. |
| `GCX_DISABLE_SEMANTIC` | Disable local embedding-model initialization and vector prewarming. Any set value enables this mode and overrides `GCX_ENABLE_SEMANTIC`. Read from the repository daemon's startup environment; stop/restart an already-running daemon for a new setting to apply. |
| `XDG_DATA_HOME` | Linux/XDG durable data root when `GCX_STORE_PATH` is unset. |
| `XDG_CACHE_HOME` | Linux/XDG cache root when `GCX_CACHE_PATH` is unset. |
