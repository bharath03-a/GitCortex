# Benchmark release gate

The metrics, margin, rounds and token guardrail a release candidate must meet.
They are fixed before the first run of a candidate. Changing one after results
exist discards those results.

Manifest, result format and lane substitution:
[R1-RELEASE-GATE.md](R1-RELEASE-GATE.md). Harness:
[tools/agent-bench/README.md](../../tools/agent-bench/README.md).

```bash
python3 scripts/r1_release_gate.py
```

No CI or release workflow runs this command. The maintainer runs it before
tagging. Agent and competitor lanes cost money or quota, so every run needs the
maintainer's approval and a spending cap.

## Metrics

- **Quality**, per sample: share of the task's required files and symbols that
  appear in the answer, from 0 to 1.
- **Tokens**, per arm: `total_tokens` is input plus output. `uncached_tokens` is
  input not served from the prompt cache plus output.
- **Retrieval relevance**: MRR on the tasks with ranked ground truth.

Each agent sample runs one task twice: a baseline arm without GitCortex and a
`gcx` arm with exactly one GitCortex call.

## Enforced by the script

| Rule | Value |
|---|---|
| Lanes | `retrieval`, `codex-graph-cli` (or declared substitute `agy-mcp`), `claude-code-mcp`, `graphify`, `codegraph` |
| Suite | every task and repository commit of `tools/agent-bench/suite.toml` (35 tasks) |
| Rounds, agent and competitor lanes | at least 3, at most 100 |
| Rounds, retrieval | at least 1; `r1_normalize.py` writes 1 (deterministic, no model) |
| `QUALITY_MARGIN` | 0.05 |
| Agent lanes, per task | mean `gcx` quality >= mean baseline quality - 0.05 |
| Agent lanes, per task | `gcx >= baseline - 0.05` in a strict majority of rounds |
| `QUALITY_FLOOR`, agent lanes, per task | mean `gcx` quality >= 0.5 and `gcx` >= 0.5 in a strict majority of rounds, whatever the baseline scored |
| Agent lanes, per lane | mean `gcx` quality >= mean baseline quality (no margin) |
| All lanes | every supported sample is `valid` (ran without error) |
| Retrieval | the summary says quality and relevance are non-inferior; `r1_normalize.py` computes this from quality and MRR against the baseline trace |
| Competitor lanes | losses are recorded and do not fail the gate |

It also checks checksums, the candidate commit, binary and source-tree hashes,
package versions, a clean worktree and that each claim names valid tasks. See
[R1-RELEASE-GATE.md](R1-RELEASE-GATE.md).

### What `valid` means

In an agent lane a sample is `valid` when both arms ran without error: no
client or network error, a non-empty answer with token usage, exactly one
successful GitCortex call in the `gcx` arm and none in the baseline arm. A task
is `valid` when all its samples are. Quality is not part of `valid`; the quality
rules above judge it. One lower sample therefore passes when its task holds the
margin and the majority and the lane mean is not below the baseline mean. The
lane mean has no margin, so a single loss with every other sample tied still
fails the gate.

On the current suite the margin absorbs no lone loss. Every task has 1 or 2
required items, so one lower sample moves a 3-round task mean by at least 0.167.
It passes only if another round of the same task makes that up.

The floor covers what a comparison cannot: a task where both arms miss most of
the required evidence. Like the margin rules it needs the task mean and a strict
majority of rounds, so one bad sample does not trip it.

A claim may cite an agent-lane task only if none of its samples is below
baseline.

Summaries written before this rule marked lower-quality samples invalid.
Regenerate them from their traces with `r1_normalize.py`.

## Checked by the reviewer

The script does not check these.

### Token guardrail

In each agent lane, summed over all samples:

- `gcx` uncached tokens <= **1.10** x baseline uncached tokens
- `gcx` total tokens <= **1.10** x baseline total tokens

```bash
python3 -c 'import json,sys
for f in sys.argv[1:]:
    a = json.load(open(f))["aggregate"]
    for k in ("uncached_tokens", "tokens"):
        print(f, k, round(a["gcx_" + k] / a["baseline_" + k], 3))' \
  <agent lane summaries>
```

For reference, v0.8.1 ([evidence](v0.8.1/README.md)):

| Lane | Uncached ratio | Total ratio |
|---|---|---|
| `claude-code-mcp` | 0.65 | 0.90 |
| `agy-mcp` | 1.02 | 0.92 |

A lane over the limit blocks the release, unless the maintainer accepts it in
writing and the release notes state the number.

### Reruns

- Rerun a sample at most once, and only when an arm ended in a client, tool or
  network error. A low quality score is not a reason.
- Write the rerun to a new trace file, keep the original and name both in the
  release report. The latest sample for a (task, round) is the one scored.

### Retrieval baseline

The retrieval trace of the latest published release. For 0.8.3 that is
`tools/agent-bench/results/r1b-retrieval.jsonl` (v0.8.1).

## Limits of this gate

35 tasks, 3 rounds and one model per lane, with no significance test. Passing
shows no observed regression on this suite. It does not show general
non-inferiority, and it does not replace tests, security review or install
checks.

## Other gates

`scripts/eval_release_gate.py` checks claims from the unforced and continuous
lanes. It is not part of this release gate.

## Record a run

Archive each candidate run under `docs/benchmarks/v<version>/` with a README and
`provenance.json`. State the commit of this file that was in force, the script
result, the token ratios, every rerun and any accepted exception.
