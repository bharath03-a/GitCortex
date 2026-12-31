# GitCortex Agent Bench

A pinned, replayable benchmark around the real `gcx` binary. The first lane is model-free so retrieval correctness and response contracts can be fixed before spending provider credits.

## Run

```bash
cargo build --release --bin gcx
python3 tools/agent-bench/bench.py run \
  --gcx target/release/gcx \
  --label head
```

Run a cheap subset or reuse an already-built index:

```bash
python3 tools/agent-bench/bench.py run --gcx target/release/gcx --label smoke \
  --repo cobra --task cobra-callers-add-command
python3 tools/agent-bench/bench.py run --gcx target/release/gcx --label smoke-2 \
  --repo cobra --reuse-index
```

Replay and compare without running tools:

```bash
python3 tools/agent-bench/bench.py replay tools/agent-bench/results/head.jsonl
python3 tools/agent-bench/bench.py compare base.jsonl head.jsonl
```

## Search relevance

Payload bytes and evidence presence cannot tell a correct top hit from a correct
tenth hit, so ranking changes are invisible to the byte-oriented gate. Search
tasks additionally pin ranked ground truth:

```toml
relevant_files = ["src/requests/sessions.py"]
relevant_symbols = ["Session", "SessionRedirectMixin"]
```

Ground truth is read from the pinned repository source, never from `gcx` output.
Each search task then reports:

- **MRR** — reciprocal rank of the first relevant hit;
- **precision@5** — relevant share of the top five, divided by the fixed cut-off
  so a short result cannot buy precision by withholding candidates;
- **file recall** — pinned files found anywhere in the ranked list.

These are reported, not gated: a task stays valid on contract and evidence
grounds. `compare` reports `relevance_non_inferior` so a ranking regression fails
a base/head comparison even when the payload shrank.

Run the tests for the scorer and harness wiring:

```bash
python3 -m pip install -r tools/agent-bench/requirements-test.txt
cd tools/agent-bench && python3 -m unittest discover -p "test_*.py"
```

## Validity rules

A task fails when:

- the command exits non-zero;
- agent JSON is malformed or has a non-`ok` status;
- required source evidence is missing;
- forbidden evidence appears;
- the payload exceeds its task budget.

Every JSONL trace records the suite hash, binary hash/version, exact repo commits, command, stdout/stderr, latency, payload size, contract status, and evidence checks.

## Check the MCP answers before a paid lane

The retrieval lane above calls the CLI with its own, often larger, limits. In
the MCP lanes below, an agent gets the MCP answer instead. Run this free check
before every paid MCP lane:

```bash
python3 tools/agent-bench/mcp_precheck.py --gcx target/release/gcx
```

It sends the call that `agent_run.py` prescribes for each task to `gcx serve`,
each in a new session, and lists the required items that the answer does not
contain. Paths must match in full; the shorter form that the agent lanes accept
for a tour does not count. It exits with 1 when an item is missing, an answer is
not `ok` or the index is not ready. It starts no model and changes no score. `--repo`, `--task`, `--work`,
and `--reuse-index` work as in `bench.py run`; `--output` writes the results as
JSON.

A missing item is a question about the product, not about the task: the agent
can still find it with other tools, but not from the answer.

## Codex agent-loop lane

The Codex lane alternates baseline/graph arm order, enforces exactly one successful
GitCortex command with no fallback, captures cached and uncached usage, and scores
required source evidence in the final answer:

```bash
python3 tools/agent-bench/agent_run.py \
  --gcx target/release/gcx \
  --model gpt-5.4-mini --reasoning low \
  --label codex-smoke --repo cobra --rounds 1
```

This lane is explicitly reported as `codex-graph-cli`, not MCP. Current
ChatGPT-account `codex exec` sessions list configured ad-hoc MCP servers but do
not expose their tools to the model. A missing MCP capability is never silently
reported as an MCP result.

## Claude Code MCP lane

Claude Code runs the same pinned tasks through a strict per-session MCP config.
The graph arm exposes `Read` and the compact `mcp__gcx` single-dispatch tool;
the baseline exposes normal read/search tools and an empty MCP config:

```bash
python3 tools/agent-bench/agent_run.py --client claude \
  --gcx target/release/gcx --model haiku --reasoning low \
  --label claude-smoke --repo cobra --rounds 1
```

Streamed native-client events are used to enforce exactly one successful MCP
call, count follow-up tools, capture client-reported cache usage, and score the
same required final-answer evidence. Claude total tokens include cache reads;
uncached tokens exclude cache reads.

## Agy MCP lane

Agy has no per-invocation MCP config flag — it only reads its global
`~/.gemini/config/mcp_config.json`. The harness swaps that file around each
arm's run and restores whatever was there before, so a benchmark run never
leaves the user's own `agy` setup altered:

```bash
python3 tools/agent-bench/agent_run.py --client agy \
  --gcx target/release/gcx --model "Gemini Helium (Low)" --reasoning low \
  --label agy-smoke --repo cobra --rounds 1
```

This lane is reported as `agy-mcp` and scores the same required
final-answer evidence as the Codex and Claude Code lanes.

## Competitor lanes (R1)

`graphify_compare.py` and `codegraph_compare.py` run every task of a pinned
suite for N rounds when given `--suite`. The competitor arm runs fresh per
(task, round); the baseline and gcx arms come from the same round of the
Claude Code lane's `agent_run.py` traces, so only the retrieval tool changes.
`--prepare-from` makes detached worktrees at the pinned commits (one set per
tool) and indexes them (`graphify update .`, `codegraph init .`):

```bash
python3 tools/agent-bench/graphify_compare.py --suite tools/agent-bench/suite.toml \
  --baseline-trace results/<claude-code-mcp>.agent.jsonl --gcx target/release/gcx \
  --prepare-from <gcx work>/repos --repos-dir <graphify worktrees> \
  --rounds 3 --out results/r1-graphify.jsonl
```

Each sample is appended as it finishes. A competitor arm that errors is kept
as an invalid sample; rerun it with `--round N --task ID` into a new file.
Pins live in `competitors.toml`.

## Fixed per-session MCP overhead

`scripts/mcp_overhead.py <gcx>` measures, model-free, what every session pays
before any result: server instructions from `initialize` and tool schemas from
`tools/list`, per tool, for compact and `--full` mode (tokens ≈ bytes / 4).
Use it to separate transport cost from result size when comparing lanes.

## R1 normalized summaries

`r1_normalize.py` turns retained traces into the result format that
`scripts/r1_release_gate.py` checks. Native samples are re-scored with
`agent_report.replay`; when traces overlap on a (task, round) the later file
wins and the replaced sample is listed under `superseded_samples`. Every trace
becomes a checksummed artifact, and incomplete round or task coverage is an
error rather than a partial summary:

Quality rule for native agent lanes
([why](../../docs/benchmarks/RELEASE-GATE.md#how-these-thresholds-differ-from-v081)):

- Per task, `gcx_quality_score >= baseline_quality_score` in a strict majority
  of rounds.
- Per task, gcx quality must be at least `QUALITY_FLOOR = 0.5`, both as the
  mean and in a strict majority of rounds, even when the baseline scores no
  higher.
- Per lane, `sum(max(0, baseline - gcx)) / samples` must not exceed the chance
  loss: what the baseline loses in the same way against its own other rounds.
  Gains do not offset losses.
- The gate lists every sample below its baseline under `lower_samples`.
- Non-inferiority is derived from the scores. Each score must be a finite
  number in [0, 1], and a `quality_non_inferior` flag that disagrees with
  `gcx >= baseline` is an error.

A native sample is `valid` when both arms ran without error; quality does not
enter into it (see [RELEASE-GATE.md](../../docs/benchmarks/RELEASE-GATE.md)).
`agent_run.py` and `agent_report.py` use the same meaning, so their exit status
reports errored samples, not quality losses. The rule is evaluated on the
latest sample for each (task, round), after reruns replace superseded samples.
Retrieval stays strict per sample, and competitor lanes keep their losses as
recorded outcomes.


```bash
python3 tools/agent-bench/r1_normalize.py native --lane agy-mcp \
  --trace results/<agy>.agent.jsonl [--trace results/<rerun>.agent.jsonl] \
  --candidate-commit <sha> --id r1-agy-mcp --out results/r1-agy-mcp.summary.json
python3 tools/agent-bench/r1_normalize.py retrieval --trace results/<bench>.jsonl \
  --baseline-trace docs/benchmarks/v0.8.0/det-35.jsonl --candidate-commit <sha> \
  --id r1-retrieval --out results/r1-retrieval.summary.json
python3 tools/agent-bench/r1_normalize.py competitor --tool graphify \
  --trace results/<graphify>.jsonl --candidate-commit <sha> --id r1-graphify \
  --out results/r1-graphify.summary.json
```

Rerun an invalid native sample with `agent_run.py --rounds 3 --round N --task ID`.

## Unforced lane (do agents choose gcx?)

The lanes above force exactly one gcx call, which proves value *when used*. The
unforced lane removes the requirement: the prompt never mentions GitCortex, the
agent keeps its normal read tools, and the gcx MCP server is merely available.

```bash
python3 tools/agent-bench/agent_run.py --unforced \
  --gcx /path/to/gcx-under-test \
  --model sonnet --reasoning low --label v1-smoke \
  --arms baseline,gcx-bare --rounds 1 --seed 20261111 \
  --max-total-usd 15 --max-run-usd 1.5 \
  --task cobra-impact-add-command --task cobra-restraint-unknown-command
python3 tools/agent-bench/agent_run.py --unforced --gcx ... --label x --max-total-usd 15 --dry-run
```

`--gcx` is a parameter, so the same command runs the published baseline binary
and the release candidate. Arms (`unforced_client.ARMS`):

| Arm | gcx MCP server | Guide |
|---|---|---|
| `baseline` | no | no |
| `gcx-bare` | yes | no guidance |
| `gcx-guide` | yes | the files `gcx init --editor claude` writes (`.claude/CLAUDE.md`, `.gitcortex/AGENT_GUIDE.md`), installed for the run and removed after |

Every arm gets the same model, effort, read-only tool allowlist, pinned repo
checkout, and per-run cap. The operator's own Claude settings, skills, hooks,
and auto-memory are excluded (`--setting-sources project,local`,
`--disable-slash-commands`, `CLAUDE_CODE_DISABLE_AUTO_MEMORY=1`). Arm order is a
seeded permutation per task, rotated each round.

Tasks (`unforced-suite.toml`) are `graph` (callers/impact; inherit ground truth
from `suite.toml`) or `restraint` (exact-string/config questions that grep
answers directly; ground truth read from pinned source). Per run the JSONL
records outcome against required evidence, total/uncached tokens, cost, wall
time, turns, tool calls, gcx adoption, first gcx call position, tokens before
the first gcx call, gcx error rate, `index.state` handling, and repeat reads.
`index.state` exists only on binaries with the readiness contract; older
binaries record no state and the not-ready metric stays empty rather than guessed.

**Spend control.** `--max-total-usd` is required. Each run is handed
`min(--max-run-usd, remaining)` as the client's own `--max-budget-usd`; the
runner refuses to start a run it cannot afford, and a run with no reported cost
(timeout, crash) is charged its full cap. `--max-runs` bounds run count.
`--dry-run` prints the plan and spends nothing. Only `--client claude` is
supported: `codex exec` does not expose ad-hoc MCP tools.

## Continuous-coding episodes (does gcx help finish multi-step work?)

Multi-step episodes on pinned repos, one persistent Claude Code session each,
scored by hidden behavioral tests. Details, the verification matrix, and
caveats: `docs/benchmarks/continuous-episodes-v1.md`.

```bash
python3 tools/agent-bench/continuous_verify.py          # free; proves tests fail at start, pass on reference
python3 tools/agent-bench/continuous_run.py --gcx /path/to/gcx --label ep \
  --verification tools/agent-bench/results/continuous-verify-<ts>.json \
  --arms baseline,gcx-guide --rounds 3 --max-total-usd 20
```

`continuous_run.py` refuses to run without a passing, digest-matching
verification record, and shares the spend cap with the unforced lane.

## Report and release gate

```bash
python3 tools/agent-bench/eval_report.py <trace.jsonl>... --id <result-id>
python3 scripts/eval_release_gate.py            # reads tools/agent-bench/eval-release-manifest.json
```

`eval_report.py` turns retained traces (unforced and continuous) into
`results/<id>.summary.json` and `<id>.report.md`: the section 4A outcome and
paired tables and the 4B discoverability tables, each by overall, repo,
language, workflow, client, model, lane, trial mode (`forced` vs `voluntary`),
and observed transport (`cli` vs `mcp` vs `mixed`). Discoverability separates
`mcp_adoption` from `cli_adoption`, and any CLI fallback inside an unforced or
continuous lane is surfaced under "Negative and inconclusive results". Ratios are baseline/arm per paired
(task, round) with a seeded 95% bootstrap interval and per-round spread;
`variance_ok` needs 3+ rounds. Every failed, timed-out, or aborted run stays in
the denominators, and every loss, regression, unused tool, and inconclusive
interval is listed under "Negative and inconclusive results"; nothing is
filtered. Raw traces and client logs stay local (`results/` is git-ignored
except `*.summary.json` and `*.report.md`); the summary carries their sha256.

`scripts/eval_release_gate.py` is fail-closed (no manifest means `ready: false`).
The manifest pins the candidate and baseline `gcx` sha256 and lists result
summaries by path and sha256, with a `role` of `candidate` or `baseline`, plus
the `claims` the release will make:

```json
{
  "candidate": {"gcx_sha256": "<64 hex>"},
  "baseline": {"gcx_sha256": "<64 hex>"},
  "min_rounds": 3,
  "results": [{"path": "tools/agent-bench/results/<id>.summary.json", "role": "candidate", "sha256": "<64 hex>"}],
  "claims": [{"id": "uncached-overall", "result_id": "<id>", "group": "overall/all",
              "arm": "gcx-guide", "metric": "uncached_tokens_ratio", "op": ">=", "value": 1.0}],
  "docs": ["docs/benchmarks.html"]
}
```

It rejects: checksum mismatches on summaries, raw traces, or logs; a binary
hash that differs from the manifest; missing provenance; a dirty harness;
incomplete or under-replicated runs; any false-safe claim; success that is not
non-inferior overall and in every workflow, lane, language, and repo group;
overall uncached tokens below 1.0x; claims that do not recompute from the cited
result; and, in the listed docs, any ratio or percentage claim without a
`[result: <id>]` citation. Workflow-level uncached losses are printed under
`losses` for the release notes. Candidate results need both the unforced and the
continuous lanes, and a baseline result needs the unforced lane (the before/after
for section 4B).

## Lanes

Keep **deterministic CLI**, **forced CLI**, **forced MCP**, and **voluntary (unforced)** trials strictly separated in labels, reports, and release claims:

1. **Retrieval** (`retrieval`, model-free CLI): deterministic, free contract/evidence gate.
2. **Codex graph CLI** (`codex-graph-cli`, forced CLI, not MCP): native autonomous baseline vs forced graph-first CLI loop.
3. **Controlled answer**: fixed baseline or GitCortex context, one provider call.
4. **Provider tool loop**: equivalent single dispatch schema through OpenAI/Anthropic APIs.
5. **Native forced MCP clients** (`claude-code-mcp`, `agy-mcp`, forced MCP): real local MCP discovery and invocation without CLI fallback.
6. **Voluntary (unforced) trials & continuous episodes** (`claude-code-unforced`, `codex-unforced`, `claude-code-continuous`, `codex-continuous`): neutral prompts with no mention of GitCortex; observed `gcx_mcp_calls` and `gcx_cli_calls` are tracked separately so CLI fallback is never reported as MCP adoption.

For model-free host MCP interoperability checks without paid LLMs (OpenCode and opt-in Cline CLI with explicit CLI-fallback rejection), see `docs/benchmarks/local-replay.md`.

Provider lanes must consume the same pinned manifest and emit provenance-rich JSONL (`trial_mode` + `transport` / `configured_transport`). A missing client capability is `unsupported`, never a silent CLI fallback.
