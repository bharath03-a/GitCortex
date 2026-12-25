# CPU, ten linked worktrees: v0.8.2 stack

Produced with [`scripts/cpu_replay.py`](../../../../scripts/cpu_replay.py) `repeat --repeats 5` (see [`local-replay.md`](../../local-replay.md#active-save-cpu-ten-linked-worktrees)). Workload as in [v0.8.1](../../v0.8.1/README.md#5-cpu-ten-linked-worktrees): 10 linked worktrees, one daemon each, 1,000-file synthetic Rust repository, synchronized saves at 4 per second per worktree for 30 s (1,200 saves). Every run verified all 10 final views, and every `heavyrename` run all 10 reference views.

**Provisional.** The host was busy (desktop apps, Spotlight). The 1-minute load average was 33 at the start, fell to about 5 by the third round, and never got below 4. Mean CPU% is therefore load-contaminated. The primary metric here is CPU time per save, and the baseline binary was re-run in the same session.

## Builds

| | Binary sha256 | Source |
| --- | --- | --- |
| v0.8.2 stack | `d6165cb24b853adcd2235214eaccfc86135e64d6ff4a5bd030c3c84248333163` | `chore/mcp-session-overhead` at `2ea9648` (PR #211, top of the stack), release profile, `gcx 0.8.1` |
| Baseline | `73911f59ae7013419442c9f45cf0f5972324b8952e51b13c9f52fbef3e5d17a9` | the binary behind the archived v0.8.1 `cpu-10wt` numbers (commit `1c4b460`, `gcx 0.8.0`) |

The `provenance.revision` in each JSON reads `2ea9648…-dirty` because the harness was not yet committed when it ran.

## CPU time per save (load-robust)

`settled_cpu_seconds` (user+system CPU of all daemons, proxies and reaped children, from the first save until every final view verified) divided by 1,200 saves. Median and IQR over 5 interleaved runs; outliers use Tukey fences (beyond 1.5 IQR).

| Scenario | v0.8.2 median ms/save (IQR) | Baseline median ms/save (IQR) | Delta |
| --- | --- | --- | --- |
| body | 6.91 (6.49–7.31) | 6.80 (6.78–6.88) | +1.6% |
| rename | 8.51 (8.22–8.95) | 8.62 (8.22–8.68) | -1.3% |
| heavyrename | 19.89 (19.44–20.14) | 19.20 (18.94–19.91) | +3.6% |

All deltas fall inside the IQRs: no measurable change. That is expected, because the v0.8.2 stack changes the MCP response layer, not the indexing or store path. Outliers: v0.8.2 `rename` run 1 (10.21 ms, load 28.8, the loudest run); baseline `body` runs 2 and 5 (7.22, 6.55; the baseline body IQR is very narrow), `rename` run 3 (10.20), `heavyrename` run 2 (17.38). Per-run values and loads are in [`stats.json`](stats.json) and [`baseline-v0.8.1-binary/stats.json`](baseline-v0.8.1-binary/stats.json).

Settled CPU is 19–40% above the CPU measured inside the 30 s burst window. It adds the catch-up after the last save and the final-view verification polls.

## Comparison with the v0.8.1 archive (CPU% only, load-contaminated)

The v0.8.1 archive records only wall-clock CPU% and peak rolling-second CPU, with no CPU time, so only those columns can be compared. Its load was 5–10.

| Scenario | v0.8.1 archive mean CPU% | v0.8.2 median CPU% (5 runs) | Baseline re-run median CPU% | v0.8.2 peak, median (range) |
| --- | --- | --- | --- | --- |
| body | 21.4, 20.7 | 21.1 | 21.0 | 108 (98–115) |
| rename | 29.7, 27.2 | 26.9 | 27.2 | 140 (128–170) |
| heavyrename | 64.6 | 66.3 | 64.5 | 397 (363–440) |

Git processes spawned during the burst: 0 in every run, as in v0.8.1.

Save-to-verified latency ([`latency.json`](latency.json), 20 trials): p50 0.79 s, p95 0.90 s, max 1.07 s. The v0.8.1 archive had p50 0.71 s, p95 0.90 s, max 0.91 s.

## Hotspots, heavyrename

One daemon was sampled with `/usr/bin/sample` for 25 s of a `heavyrename` burst. The binary was unstripped, built with `CARGO_PROFILE_RELEASE_DEBUG=line-tables-only CARGO_PROFILE_RELEASE_STRIP=none`. Percentages are of 1,474 on-CPU samples, with idle waits excluded. Kuzu runs queries on its own worker threads, so the Kuzu worker time is not nested under the Rust caller frames.

| Inclusive | Frame |
| --- | --- |
| 55% | Kuzu `TaskScheduler` worker threads (query execution) |
| 28% | `kuzu::storage::StringColumn::scanInternal` via `ScanNodeTable` (full node-table string-column scans) |
| 42% | `watcher::run_watcher` → `apply_disk_batch_inner` (35%) |
| 28% | `KuzuGraphStore::apply_diff` → `apply_incremental` (27%) |
| 17% | `kuzu::Connection::executeWithParams` |
| 14% | `kuzu::ClientContext::prepareNoLock`, including `Connection::prepare` 10.5% and `parseQuery` 9.6% |
| 9% | `readiness::changed_sources` → `git2::Repository::statuses` (8.7%) |
| 7% | `TransactionManager::commit` → `WAL::logCommittedWAL` (6.2%) |
| 5% | `reconcile_reference_facts` (`load_reference_facts` 3.7%) |

Top self frames: `__fcntl` 7.5%, `lstat` 4.5% (mostly from the `git2` status walk), `__open` 1.6%, and Kuzu column reads (`readCompressedValues`, `getPageCursorForOffsetInGroup`).

Candidates, not yet verified:

- About 10–14% goes to re-parsing and re-planning Cypher on every batch. Caching prepared statements per connection in the incremental writer should recover most of it.
- About 28% goes to full node-table string scans. That points to an incremental query that filters a node table by a string property (for example a file path) without a primary-key lookup. It needs per-query attribution, such as `GCX_TIMING` or `EXPLAIN`.
- About 9% goes to a `git2` working-tree status walk per readiness check during bursts (`fcntl`/`lstat`). It could be skipped when the watcher already holds the changed set.

All three hotspots are in the Kuzu backend and the watcher. If the storage redesign replaces Kuzu, re-profile on that backend before acting on the Kuzu items.
