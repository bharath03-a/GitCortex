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

## Possible matches and `min_evidence`

Since 2026-12-30 (approved by the maintainer, GCX-148), `min_evidence` in a
retrieval task counts confirmed `evidence` rows plus `possible_matches` rows.
A possible match counts only if its `relation` starts with `possible_` and the
answer says `evidence_complete: false`. Required and forbidden strings, byte
limits, contract status, ranking metrics and quality are unchanged.

Why: gcx no longer presents name-only guesses as confirmed. v0.8.1 passed
`ripgrep-callers-line-number` and `gson-callers-begin-array` with such guesses.

`min_evidence` is enforced on `search`, `callers` and `subgraph` tasks only. The
release report must state this rule and name the tasks that pass only because of
it. The retrieval summary lists them in `possible_match_only_tasks`.

That list does not show every task that depends on possible matches: `required`
strings are matched against the whole answer, `possible_matches` included.

## Enforced by the script

| Rule | Value |
|---|---|
| Lanes | `retrieval`, `codex-graph-cli` (or declared substitute `agy-mcp`), `claude-code-mcp`, `graphify`, `codegraph` |
| Suite | every task and repository commit of `tools/agent-bench/suite.toml` (35 tasks) |
| Rounds, agent and competitor lanes | at least 3, at most 100 |
| Rounds, retrieval | at least 1; `r1_normalize.py` writes 1 (deterministic, no model) |
| Agent lanes, per task | `gcx >= baseline` in a strict majority of rounds |
| `QUALITY_FLOOR`, agent lanes, per task | mean `gcx` quality >= 0.5 and `gcx` >= 0.5 in a strict majority of rounds, whatever the baseline scored |
| Loss limit, agent lanes, per lane | `sum(max(0, baseline - gcx)) / samples` <= [chance loss](#chance-loss) of the lane |
| All lanes | every supported sample is `valid` (ran without error) |
| Retrieval | the summary says quality and relevance are non-inferior; `r1_normalize.py` computes this from quality and MRR against the baseline trace |
| Competitor lanes | losses are recorded and do not fail the gate |

It also checks checksums, the candidate commit, binary and source-tree hashes,
package versions, a clean worktree and that each claim names valid tasks. See
[R1-RELEASE-GATE.md](R1-RELEASE-GATE.md).

### Chance loss

A model does not answer the same question equally well every time. The chance
loss is what the baseline arm loses against itself: per task, the mean of
`max(0, score in one round - score in another)` over all ordered pairs of
different rounds, averaged over the lane's tasks. It is the gross loss to expect
from an arm that is exactly as good as the baseline. It comes from the same run
as the loss it limits, uses no `gcx` score, and is 0 when the baseline never
varies.

### What `valid` means

In an agent lane a sample is `valid` when both arms ran without error: no
client or network error, a non-empty answer with token usage, exactly one
successful GitCortex call in the `gcx` arm and none in the baseline arm. A task
is `valid` when all its samples are. Quality is not part of `valid`; the quality
rules above judge it.

### How these thresholds differ from v0.8.1

They are **looser** than the rules in force before. Those failed on any agent
sample below its baseline or below 0.5 (v0.8.1), or on any lone loss that no
other round of the task made up (GCX-142). Now one lower sample in a task passes,
and a lane may lose as much as chance explains.

Why: every task has 1 or 2 required items, so one lower sample moves a 3-round
task mean by at least 0.167. No small task margin can absorb that, and reruns
for a low score are forbidden. A loss that repeats within a task still fails.

The lane limit counts losses in full: gains elsewhere do not offset them. There
is no task mean margin.

The per-task rules were set on 2026-12-29, before any 0.8.3 results (GCX-144).

### Change of the loss limit after four failed candidates

Until 2026-12-30 the lane limit was a fixed 0.02. The maintainer replaced it
after seeing the results of four 0.8.3 candidates, so it does not count for any
of them: the release needs a new candidate run with new samples in every lane.

Why: 0.02 was below chance. An arm as good as the baseline would usually have
failed it with Claude.

| Candidate | Lane | Gross loss | Chance loss | Limit 0.02 | New limit | Per-task rules |
|---|---|---|---|---|---|---|
| 1 | Claude | 0.0048 | 0.0381 | pass | pass | pass |
| 1 | agy | 0.0143 | 0.0190 | pass | pass | fail |
| 2 | Claude | 0.0238 | 0.0524 | fail | pass | fail |
| 2 | agy | 0 | 0.0333 | pass | pass | pass |
| 3 | Claude | 0.0381 | 0.0429 | fail | pass | fail |
| 4 | Claude | 0.0381 | 0.0381 | fail | pass, exactly at the limit | fail |
| 4 | agy | 0.0095 | 0.0143 | pass | pass | pass |

All four candidates also failed a per-task rule, which did not change, so none
passes because of the new limit. It is looser than 0.02 for Claude and stricter
for agy in two of three runs. The v0.8.1 native traces
pass it as well: no loss with their two low-quality reruns, 0.0048 against 0.0429
in the Claude lane without them.

### What these rules miss

- They compare with the baseline arm of the same run, not with the previous
  release. A `gcx` quality drop stays invisible while `gcx` is still at or above
  the baseline, including on tasks where the baseline is weak.
- Losses up to the chance loss pass, wherever they fall, if no task repeats one.
  An unsteady baseline allows more of them.
- A `gcx` arm exactly as good as the baseline passes the loss limit only about
  half the time, because its loss scatters around the chance loss.
- `lower_samples` compares with the baseline, so a sample where both arms score
  0 is not listed.

The gate prints every agent sample below its baseline under `lower_samples`,
whether it passes or not. Put that list in the release report and compare `gcx`
quality with the previous release's evidence.

The floor covers what a comparison cannot: a task where both arms miss most of
the required evidence. It needs the task mean and a strict majority of rounds, so
one bad sample does not trip it.

A claim may cite an agent-lane task only if none of its samples is below
baseline.

Summaries from v0.8.1 and earlier harnesses mark lower-quality samples invalid.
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

The retrieval trace of the latest published release, recorded on the suite
version under test. For 0.8.3 that is
`tools/agent-bench/results/r083c-v081-retrieval.jsonl`: the published v0.8.1
binary on `core-retrieval-v2`. The suite was corrected on 2026-12-30, after two
0.8.3 candidates had failed this gate (#378); no threshold changed with it.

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
result, its `lower_samples`, the retrieval `possible_match_only_tasks`, the
token ratios, every rerun and any accepted exception.
