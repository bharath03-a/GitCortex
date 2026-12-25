# GitCortex v0.8.1 Benchmark Evidence Archive

This directory records the benchmark evidence behind the v0.8.1 release documentation. The agent and competitor traces are committed under [`tools/agent-bench/results/`](../../../tools/agent-bench/results/) and referenced from here by path. The CPU replay outputs are copied into [`cpu-10wt/`](cpu-10wt/). [`provenance.json`](provenance.json) lists the SHA-256 of every referenced file, the binary sha256, the candidate commit and the suite sha256.

> **Read this first.** This is the first archived MCP-transport agent evidence for GitCortex. The v0.8.0 agent trials used the command line (Codex CLI, `codex-graph-cli`), not MCP, so the two sets of numbers are not directly comparable. Over MCP, total-token savings are smaller than in the v0.8.0 CLI lane because every session pays a fixed tool-discovery cost. The larger effects are on answer quality and, for Claude, on uncached tokens.

## Build under test

| Field | Value |
| --- | --- |
| Candidate commit | `321bc8401428469a0b7264ba89f8e60797c57670` |
| `gcx` binary sha256 | `7ecd3f76637e2aaf0a089c1b15760c095895c53192bf2cfcc764e587762570ad` |
| Suite | `tools/agent-bench/suite.toml` (`core-retrieval-v1`, 35 tasks), sha256 `e5754f41f3c4a8b9a0ce20d97894fd7430289174782f4281fcf5ddd94b1a2fb1` |
| Competitor pins | `tools/agent-bench/competitors.toml`, sha256 `b79a1ce91868d40813a2b07f76cd705c215ae29e2fbd80264ae9e0974783701a` |
| Release manifest | [`tools/agent-bench/r1-release-manifest.json`](../../../tools/agent-bench/r1-release-manifest.json) |
| Repositories | ripgrep `227381db`, requests `f361ead0`, hono `cadff88b`, cobra `adbc8813`, gson `c9f3fd55` |
| Rounds | 3 per agent lane (35 tasks x 3 = 105 paired samples); 1 for retrieval |
| Index state | warm index for agent lanes, cold index for retrieval |

All lanes ran on the fixed binary. Results from the earlier binary, before the `get_subgraph` fixes, are not published.

## Trial category separation

| Category | Transport | Trial mode | Artifacts |
| --- | --- | --- | --- |
| Deterministic retrieval | CLI (`gcx query`), model-free | n/a | `r1b-retrieval.jsonl`, `r1b-retrieval.summary.json` |
| Claude Code agent trials | MCP (`tools/list` + `tools/call`) | Forced | `r1b-claude-*.agent.jsonl`, `r1b-claude-code-mcp.summary.json` |
| Antigravity `agy` agent trials | MCP | Forced | `r1b-agy-*.agent.jsonl`, `r1b-agy-mcp.summary.json` |
| Head-to-head competitors | Claude Code (haiku), same harness | Forced | `r1b-graphify.jsonl`, `r1b-graphify-rerun.jsonl`, `r1b-codegraph.jsonl`, `*.summary.json` |
| CPU, ten linked worktrees | daemon replay, model-free | n/a | `cpu-10wt/*.json`, `cpu-10wt/summary.log` |

Each agent sample runs the same task twice: a baseline arm (ordinary shell, grep and file reads) and a GitCortex arm (the same tools plus the GitCortex MCP server, with one forced GitCortex call). Arm order alternates. Quality is the fraction of required files and symbols the final answer names. Token counts are the client-reported usage; "uncached" is input not served from the prompt cache plus output.

## Lane substitution: Codex replaced by Antigravity

The v0.8.0 Codex lane was not repeated because Codex was unavailable for this release. An Antigravity `agy` lane (client 1.6.4, Gemini Helium (Low)) replaces it. The substitution is recorded under `lane_substitutions` in `r1-release-manifest.json`. These results are not comparable to the v0.8.0 Codex numbers.

## Summary

| Lane | Valid | Baseline quality | GitCortex quality | Total tokens | Uncached tokens |
| --- | --- | --- | --- | --- | --- |
| Retrieval (model-free) | 35/35 | 1.000 | 1.000 | n/a | n/a |
| Claude Code, haiku, MCP | 105/105 | 0.838 | **0.981** | 6,157,376 → 5,516,502 (**-10.4%**) | 914,862 → 596,224 (**-34.8%**) |
| `agy`, Gemini Helium (Low), MCP | 105/105 | 0.905 | **0.990** | 2,436,797 → 2,249,340 (**-7.7%**) | 187,483 → 191,339 (**+2.1%**) |

| Head-to-head (Claude Code, haiku) | Valid | Baseline | GitCortex | Competitor | Competitor total tokens vs GitCortex | Competitor uncached vs GitCortex |
| --- | --- | --- | --- | --- | --- | --- |
| graphify 0.9.44 | 105/105 | 0.833 | **0.971** | 0.633 | 5,132,113 vs 5,527,727 (**-7.2%**, graphify cheaper) | 1,079,841 vs 584,920 (+84.6%) |
| CodeGraph 1.5.0 | 105/105 | 0.833 | **0.971** | 0.867 | 6,056,689 vs 5,527,727 (+9.6%) | 1,379,050 vs 584,920 (+135.8%) |

Per-sample geometric means of baseline/GitCortex token ratios, as computed by the gate (`aggregate` in each summary): Claude 1.062x total, 1.331x uncached; `agy` 1.072x total, 1.036x uncached. The `agy` uncached geomean is above 1 while the summed total is +2.1%: the typical sample was slightly cheaper and a few were much more expensive (for example `hono-tour`, 6,746 → 23,959 uncached over 3 rounds).

## 1. Model-free retrieval

- Artifacts: `r1b-retrieval.jsonl`, `r1b-retrieval.summary.json`. Baseline: `gcx 0.7.6` results in [`../v0.8.0/det-35.jsonl`](../v0.8.0/det-35.jsonl).
- 35/35 PASS, quality 1.000 (unchanged from baseline). File recall 1.000, MRR 1.000 and Precision@5 0.68 on the 5 ranked tasks, all equal to baseline. Median payload ratio 0.994.

## 2. Claude Code over MCP

- Client `claude` 2.1.356 (Claude Code), model haiku, low reasoning, forced trial.
- 105/105 valid after two reruns (see [Superseded samples](#superseded-samples)).

By task type:

| Task type | n | baseline quality | gcx quality | baseline total | gcx total | baseline uncached | gcx uncached |
|---|---|---|---|---|---|---|---|
| search | 15 | 1.000 | 1.000 | 525,460 | 771,954 | 42,625 | 71,143 |
| callers | 15 | 0.767 | 1.000 | 874,186 | 782,186 | 123,718 | 76,458 |
| impact | 15 | 0.667 | 1.000 | 1,193,166 | 805,507 | 184,070 | 85,516 |
| subgraph | 15 | 1.000 | 1.000 | 896,685 | 755,345 | 130,181 | 77,628 |
| refactor | 15 | 0.767 | 1.000 | 984,391 | 823,839 | 179,555 | 97,630 |
| architecture | 15 | 0.833 | 0.900 | 923,377 | 784,005 | 144,920 | 83,540 |
| tour | 15 | 0.833 | 0.967 | 760,111 | 793,666 | 109,793 | 104,309 |
| **all** | 105 | **0.838** | **0.981** | 6,157,376 | 5,516,502 | 914,862 | 596,224 |

Search tasks cost more with GitCortex: total tokens 525,460 → 771,954 (+46.9%) and uncached 42,625 → 71,143, at equal quality. The agent opens the files behind each hit to verify them. Tour tasks cost 4.4% more in total tokens.

<details><summary>Per-task table (sums over 3 rounds)</summary>

| Task | baseline Q | gcx Q | baseline total | gcx total | baseline uncached | gcx uncached |
|---|---|---|---|---|---|---|
| `cobra-architecture-parse-flags` | 1.00 | 1.00 | 138,182 | 155,440 | 15,470 | 16,725 |
| `cobra-callers-add-command` | 1.00 | 1.00 | 173,802 | 154,153 | 21,344 | 14,874 |
| `cobra-impact-add-command` | 1.00 | 1.00 | 254,123 | 154,899 | 43,941 | 16,613 |
| `cobra-neighborhood-add-command` | 1.00 | 1.00 | 164,732 | 153,738 | 19,545 | 14,768 |
| `cobra-refactor-add-command` | 1.00 | 1.00 | 192,545 | 184,754 | 32,251 | 18,049 |
| `cobra-search-parse-flags` | 1.00 | 1.00 | 84,234 | 152,250 | 3,976 | 14,667 |
| `cobra-tour` | 0.50 | 0.83 | 131,230 | 151,079 | 20,013 | 14,970 |
| `gson-architecture-peek` | 0.67 | 0.67 | 189,344 | 158,519 | 39,089 | 21,318 |
| `gson-callers-begin-array` | 1.00 | 1.00 | 178,315 | 153,329 | 26,824 | 15,634 |
| `gson-impact-begin-array` | 0.00 | 1.00 | 307,517 | 170,237 | 40,848 | 17,003 |
| `gson-neighborhood-begin-array` | 1.00 | 1.00 | 190,859 | 122,003 | 25,834 | 15,991 |
| `gson-refactor-begin-array` | 0.33 | 1.00 | 180,007 | 156,661 | 42,440 | 25,145 |
| `gson-search-json-reader` | 1.00 | 1.00 | 134,572 | 154,142 | 10,626 | 15,631 |
| `gson-tour` | 1.00 | 1.00 | 176,758 | 164,779 | 17,892 | 23,922 |
| `hono-architecture-dispatch` | 0.83 | 1.00 | 166,547 | 153,942 | 23,135 | 9,439 |
| `hono-callers-compose` | 0.50 | 1.00 | 153,746 | 150,899 | 20,190 | 13,394 |
| `hono-impact-compose` | 1.00 | 1.00 | 244,302 | 166,596 | 35,936 | 15,342 |
| `hono-neighborhood-compose` | 1.00 | 1.00 | 153,444 | 155,778 | 23,376 | 16,228 |
| `hono-refactor-compose` | 1.00 | 1.00 | 173,841 | 152,140 | 25,326 | 14,848 |
| `hono-search-dispatch` | 1.00 | 1.00 | 85,986 | 161,600 | 6,288 | 12,659 |
| `hono-tour` | 1.00 | 1.00 | 155,672 | 156,349 | 23,814 | 18,003 |
| `requests-architecture-session` | 1.00 | 1.00 | 186,767 | 158,762 | 30,721 | 18,659 |
| `requests-callers-send` | 1.00 | 1.00 | 164,706 | 168,311 | 19,533 | 15,016 |
| `requests-impact-send` | 0.67 | 1.00 | 205,737 | 156,809 | 27,241 | 18,273 |
| `requests-neighborhood-send` | 1.00 | 1.00 | 135,130 | 155,924 | 12,334 | 16,858 |
| `requests-refactor-session` | 1.00 | 1.00 | 242,037 | 170,460 | 42,450 | 19,030 |
| `requests-search-session` | 1.00 | 1.00 | 134,200 | 151,438 | 14,801 | 13,641 |
| `requests-tour` | 1.00 | 1.00 | 136,373 | 160,463 | 21,921 | 24,812 |
| `ripgrep-architecture-searcher` | 0.67 | 0.83 | 242,537 | 157,342 | 36,505 | 17,399 |
| `ripgrep-callers-line-number` | 0.33 | 1.00 | 203,617 | 155,494 | 35,827 | 17,540 |
| `ripgrep-impact-line-number` | 0.67 | 1.00 | 181,487 | 156,966 | 36,104 | 18,285 |
| `ripgrep-neighborhood-line-number` | 1.00 | 1.00 | 252,520 | 167,902 | 49,092 | 13,783 |
| `ripgrep-refactor-searcher` | 0.50 | 1.00 | 195,961 | 159,824 | 37,088 | 20,558 |
| `ripgrep-search-searcher` | 1.00 | 1.00 | 86,468 | 152,524 | 6,934 | 14,545 |
| `ripgrep-tour` | 0.67 | 1.00 | 160,078 | 160,996 | 26,153 | 22,602 |
</details>

## 3. Antigravity `agy` over MCP

- Client `agy` 1.6.4, model Gemini Helium (Low), forced trial.
- 105/105 valid; no reruns.

By task type:

| Task type | n | baseline quality | gcx quality | baseline total | gcx total | baseline uncached | gcx uncached |
|---|---|---|---|---|---|---|---|
| search | 15 | 1.000 | 1.000 | 296,463 | 299,991 | 14,211 | 14,695 |
| callers | 15 | 0.700 | 1.000 | 313,937 | 319,513 | 21,022 | 24,860 |
| impact | 15 | 0.833 | 1.000 | 427,617 | 323,178 | 36,190 | 27,405 |
| subgraph | 15 | 1.000 | 1.000 | 326,992 | 312,774 | 24,389 | 21,384 |
| refactor | 15 | 1.000 | 1.000 | 348,661 | 333,120 | 28,028 | 31,431 |
| architecture | 15 | 0.900 | 1.000 | 359,365 | 330,130 | 32,041 | 27,169 |
| tour | 15 | 0.900 | 0.933 | 363,762 | 330,634 | 31,602 | 44,395 |
| **all** | 105 | **0.905** | **0.990** | 2,436,797 | 2,249,340 | 187,483 | 191,339 |

Uncached tokens rose 2.1% overall. Search, callers, refactor and tour tasks used more uncached tokens with GitCortex; `hono-tour` alone added 17,213. Uncached tokens are 7.7% of the baseline total for `agy` and 14.9% for Claude, so there is less uncached input to save.

<details><summary>Per-task table (sums over 3 rounds)</summary>

| Task | baseline Q | gcx Q | baseline total | gcx total | baseline uncached | gcx uncached |
|---|---|---|---|---|---|---|
| `cobra-architecture-parse-flags` | 1.00 | 1.00 | 68,022 | 60,676 | 5,398 | 4,832 |
| `cobra-callers-add-command` | 1.00 | 1.00 | 62,116 | 67,225 | 4,661 | 4,731 |
| `cobra-impact-add-command` | 1.00 | 1.00 | 113,612 | 68,769 | 8,708 | 5,865 |
| `cobra-neighborhood-add-command` | 1.00 | 1.00 | 67,507 | 62,911 | 5,051 | 4,152 |
| `cobra-refactor-add-command` | 1.00 | 1.00 | 75,091 | 62,635 | 5,274 | 6,126 |
| `cobra-search-parse-flags` | 1.00 | 1.00 | 54,283 | 58,404 | 1,650 | 2,288 |
| `cobra-tour` | 0.50 | 0.67 | 70,682 | 65,434 | 6,599 | 4,614 |
| `gson-architecture-peek` | 0.83 | 1.00 | 70,326 | 63,844 | 6,662 | 5,952 |
| `gson-callers-begin-array` | 1.00 | 1.00 | 62,241 | 62,243 | 4,466 | 5,124 |
| `gson-impact-begin-array` | 0.67 | 1.00 | 92,369 | 64,156 | 9,418 | 5,893 |
| `gson-neighborhood-begin-array` | 1.00 | 1.00 | 63,939 | 60,389 | 6,078 | 3,879 |
| `gson-refactor-begin-array` | 1.00 | 1.00 | 66,170 | 62,154 | 5,280 | 5,145 |
| `gson-search-json-reader` | 1.00 | 1.00 | 58,431 | 60,531 | 3,139 | 3,409 |
| `gson-tour` | 1.00 | 1.00 | 71,087 | 61,808 | 5,797 | 6,139 |
| `hono-architecture-dispatch` | 1.00 | 1.00 | 64,802 | 66,301 | 5,141 | 4,520 |
| `hono-callers-compose` | 0.50 | 1.00 | 58,282 | 59,224 | 4,463 | 3,152 |
| `hono-impact-compose` | 1.00 | 1.00 | 72,572 | 63,694 | 6,202 | 4,860 |
| `hono-neighborhood-compose` | 1.00 | 1.00 | 59,676 | 62,223 | 4,684 | 3,930 |
| `hono-refactor-compose` | 1.00 | 1.00 | 59,302 | 59,855 | 5,832 | 3,804 |
| `hono-search-dispatch` | 1.00 | 1.00 | 55,684 | 57,170 | 2,195 | 2,425 |
| `hono-tour` | 1.00 | 1.00 | 71,539 | 75,165 | 6,746 | 23,959 |
| `requests-architecture-session` | 1.00 | 1.00 | 74,877 | 73,992 | 8,097 | 6,010 |
| `requests-callers-send` | 1.00 | 1.00 | 64,467 | 67,073 | 3,059 | 5,765 |
| `requests-impact-send` | 0.67 | 1.00 | 73,331 | 63,025 | 6,319 | 4,944 |
| `requests-neighborhood-send` | 1.00 | 1.00 | 62,647 | 62,127 | 4,079 | 4,020 |
| `requests-refactor-session` | 1.00 | 1.00 | 82,399 | 82,533 | 5,987 | 9,132 |
| `requests-search-session` | 1.00 | 1.00 | 62,002 | 59,577 | 3,051 | 3,143 |
| `requests-tour` | 1.00 | 1.00 | 80,281 | 63,341 | 6,192 | 4,342 |
| `ripgrep-architecture-searcher` | 0.67 | 1.00 | 81,338 | 65,317 | 6,743 | 5,855 |
| `ripgrep-callers-line-number` | 0.00 | 1.00 | 66,831 | 63,748 | 4,373 | 6,088 |
| `ripgrep-impact-line-number` | 0.83 | 1.00 | 75,733 | 63,534 | 5,543 | 5,843 |
| `ripgrep-neighborhood-line-number` | 1.00 | 1.00 | 73,223 | 65,124 | 4,497 | 5,403 |
| `ripgrep-refactor-searcher` | 1.00 | 1.00 | 65,699 | 65,943 | 5,655 | 7,224 |
| `ripgrep-search-searcher` | 1.00 | 1.00 | 66,063 | 64,309 | 4,176 | 3,430 |
| `ripgrep-tour` | 1.00 | 1.00 | 70,173 | 64,886 | 6,268 | 5,341 |
</details>

## 4. Head-to-head competitors

Both lanes use Claude Code (haiku) on the same 35 tasks x 3 rounds. Each sample has a baseline arm, a GitCortex arm and a competitor arm. Competitor arms get one forced call to the competitor's CLI.

- graphify: `uv tool install graphifyy==0.9.44` (commit `4fca6215`, Python 3.11.15).
- CodeGraph: `npm install -g @colbymchenry/codegraph@1.5.0` (commit `ea72e1b1`, Node v20.20.0).

The baseline and GitCortex arms in these lanes come from the original Claude lane traces (`baseline_sources` in each trace's meta row). The two Claude reruns were not applied there, so the GitCortex arm reads 0.971 here and 0.981 in the Claude lane. The superseded `gson-refactor-begin-array` round 1 sample, where both arms scored 0.0, is counted in both competitor lanes.

### graphify 0.9.44

| Task type | n | baseline quality | gcx quality | graphify quality | baseline total | gcx total | graphify total | baseline uncached | gcx uncached | graphify uncached |
|---|---|---|---|---|---|---|---|---|---|---|
| search | 15 | 1.000 | 1.000 | 1.000 | 525,460 | 771,954 | 959,856 | 42,625 | 71,143 | 214,853 |
| callers | 15 | 0.767 | 1.000 | 0.300 | 874,186 | 782,186 | 723,184 | 123,718 | 76,458 | 131,217 |
| impact | 15 | 0.667 | 1.000 | 0.300 | 1,193,166 | 805,507 | 665,723 | 184,070 | 85,516 | 143,845 |
| subgraph | 15 | 1.000 | 1.000 | 1.000 | 896,685 | 755,345 | 584,621 | 130,181 | 77,628 | 142,639 |
| refactor | 15 | 0.700 | 0.933 | 0.600 | 1,001,939 | 824,092 | 705,705 | 168,494 | 89,341 | 137,586 |
| architecture | 15 | 0.867 | 0.900 | 0.500 | 915,994 | 794,977 | 630,741 | 137,159 | 80,525 | 122,723 |
| tour | 15 | 0.833 | 0.967 | 0.733 | 760,111 | 793,666 | 862,283 | 109,793 | 104,309 | 186,978 |
| **all** | 105 | **0.833** | **0.971** | **0.633** | 6,167,541 | 5,527,727 | 5,132,113 | 896,040 | 584,920 | 1,079,841 |

<details><summary>Per-task table (sums over 3 rounds)</summary>

| Task | baseline Q | gcx Q | graphify Q | baseline total | gcx total | graphify total | baseline uncached | gcx uncached | graphify uncached |
|---|---|---|---|---|---|---|---|---|---|
| `cobra-architecture-parse-flags` | 1.00 | 1.00 | 0.50 | 138,182 | 155,440 | 165,421 | 15,470 | 16,725 | 24,991 |
| `cobra-callers-add-command` | 1.00 | 1.00 | 1.00 | 173,802 | 154,153 | 182,109 | 21,344 | 14,874 | 22,290 |
| `cobra-impact-add-command` | 1.00 | 1.00 | 0.50 | 254,123 | 154,899 | 166,330 | 43,941 | 16,613 | 26,416 |
| `cobra-neighborhood-add-command` | 1.00 | 1.00 | 1.00 | 164,732 | 153,738 | 142,455 | 19,545 | 14,768 | 31,290 |
| `cobra-refactor-add-command` | 1.00 | 1.00 | 1.00 | 192,545 | 184,754 | 166,524 | 32,251 | 18,049 | 26,280 |
| `cobra-search-parse-flags` | 1.00 | 1.00 | 1.00 | 84,234 | 152,250 | 203,068 | 3,976 | 14,667 | 49,670 |
| `cobra-tour` | 0.50 | 0.83 | 0.50 | 131,230 | 151,079 | 175,032 | 20,013 | 14,970 | 42,789 |
| `gson-architecture-peek` | 0.83 | 0.67 | 0.50 | 181,961 | 169,491 | 100,134 | 31,328 | 18,303 | 27,210 |
| `gson-callers-begin-array` | 1.00 | 1.00 | 0.00 | 178,315 | 153,329 | 98,102 | 26,824 | 15,634 | 25,409 |
| `gson-impact-begin-array` | 0.00 | 1.00 | 0.00 | 307,517 | 170,237 | 98,401 | 40,848 | 17,003 | 18,188 |
| `gson-neighborhood-begin-array` | 1.00 | 1.00 | 1.00 | 190,859 | 122,003 | 99,575 | 25,834 | 15,991 | 26,783 |
| `gson-refactor-begin-array` | 0.00 | 0.67 | 0.00 | 197,555 | 156,914 | 99,964 | 31,379 | 16,856 | 19,461 |
| `gson-search-json-reader` | 1.00 | 1.00 | 1.00 | 134,572 | 154,142 | 207,132 | 10,626 | 15,631 | 31,932 |
| `gson-tour` | 1.00 | 1.00 | 1.00 | 176,758 | 164,779 | 172,530 | 17,892 | 23,922 | 40,320 |
| `hono-architecture-dispatch` | 0.83 | 1.00 | 0.50 | 166,547 | 153,942 | 98,535 | 23,135 | 9,439 | 18,424 |
| `hono-callers-compose` | 0.50 | 1.00 | 0.50 | 153,746 | 150,899 | 164,338 | 20,190 | 13,394 | 24,605 |
| `hono-impact-compose` | 1.00 | 1.00 | 1.00 | 244,302 | 166,596 | 123,467 | 35,936 | 15,342 | 22,817 |
| `hono-neighborhood-compose` | 1.00 | 1.00 | 1.00 | 153,444 | 155,778 | 144,012 | 23,376 | 16,228 | 31,361 |
| `hono-refactor-compose` | 1.00 | 1.00 | 1.00 | 173,841 | 152,140 | 169,693 | 25,326 | 14,848 | 36,856 |
| `hono-search-dispatch` | 1.00 | 1.00 | 1.00 | 85,986 | 161,600 | 215,520 | 6,288 | 12,659 | 57,557 |
| `hono-tour` | 1.00 | 1.00 | 1.00 | 155,672 | 156,349 | 169,188 | 23,814 | 18,003 | 29,880 |
| `requests-architecture-session` | 1.00 | 1.00 | 0.50 | 186,767 | 158,762 | 167,903 | 30,721 | 18,659 | 33,509 |
| `requests-callers-send` | 1.00 | 1.00 | 0.00 | 164,706 | 168,311 | 98,035 | 19,533 | 15,016 | 18,027 |
| `requests-impact-send` | 0.67 | 1.00 | 0.00 | 205,737 | 156,809 | 95,391 | 27,241 | 18,273 | 22,417 |
| `requests-neighborhood-send` | 1.00 | 1.00 | 1.00 | 135,130 | 155,924 | 98,854 | 12,334 | 16,858 | 26,078 |
| `requests-refactor-session` | 1.00 | 1.00 | 1.00 | 242,037 | 170,460 | 170,576 | 42,450 | 19,030 | 36,109 |
| `requests-search-session` | 1.00 | 1.00 | 1.00 | 134,200 | 151,438 | 154,541 | 14,801 | 13,641 | 26,703 |
| `requests-tour` | 1.00 | 1.00 | 1.00 | 136,373 | 160,463 | 171,212 | 21,921 | 24,812 | 39,036 |
| `ripgrep-architecture-searcher` | 0.67 | 0.83 | 0.50 | 242,537 | 157,342 | 98,748 | 36,505 | 17,399 | 18,589 |
| `ripgrep-callers-line-number` | 0.33 | 1.00 | 0.00 | 203,617 | 155,494 | 180,600 | 35,827 | 17,540 | 40,886 |
| `ripgrep-impact-line-number` | 0.67 | 1.00 | 0.00 | 181,487 | 156,966 | 182,134 | 36,104 | 18,285 | 54,007 |
| `ripgrep-neighborhood-line-number` | 1.00 | 1.00 | 1.00 | 252,520 | 167,902 | 99,725 | 49,092 | 13,783 | 27,127 |
| `ripgrep-refactor-searcher` | 0.50 | 1.00 | 0.00 | 195,961 | 159,824 | 98,948 | 37,088 | 20,558 | 18,880 |
| `ripgrep-search-searcher` | 1.00 | 1.00 | 1.00 | 86,468 | 152,524 | 179,595 | 6,934 | 14,545 | 48,991 |
| `ripgrep-tour` | 0.67 | 1.00 | 0.17 | 160,078 | 160,996 | 174,321 | 26,153 | 22,602 | 34,953 |
</details>

### CodeGraph 1.5.0

| Task type | n | baseline quality | gcx quality | codegraph quality | baseline total | gcx total | codegraph total | baseline uncached | gcx uncached | codegraph uncached |
|---|---|---|---|---|---|---|---|---|---|---|
| search | 15 | 1.000 | 1.000 | 1.000 | 525,460 | 771,954 | 834,701 | 42,625 | 71,143 | 121,279 |
| callers | 15 | 0.767 | 1.000 | 0.700 | 874,186 | 782,186 | 859,887 | 123,718 | 76,458 | 156,520 |
| impact | 15 | 0.667 | 1.000 | 0.833 | 1,193,166 | 805,507 | 915,695 | 184,070 | 85,516 | 212,244 |
| subgraph | 15 | 1.000 | 1.000 | 1.000 | 896,685 | 755,345 | 685,499 | 130,181 | 77,628 | 166,456 |
| refactor | 15 | 0.700 | 0.933 | 0.833 | 1,001,939 | 824,092 | 906,545 | 168,494 | 89,341 | 195,439 |
| architecture | 15 | 0.867 | 0.900 | 0.800 | 915,994 | 794,977 | 827,977 | 137,159 | 80,525 | 266,867 |
| tour | 15 | 0.833 | 0.967 | 0.900 | 760,111 | 793,666 | 1,026,385 | 109,793 | 104,309 | 260,245 |
| **all** | 105 | **0.833** | **0.971** | **0.867** | 6,167,541 | 5,527,727 | 6,056,689 | 896,040 | 584,920 | 1,379,050 |

<details><summary>Per-task table (sums over 3 rounds)</summary>

| Task | baseline Q | gcx Q | codegraph Q | baseline total | gcx total | codegraph total | baseline uncached | gcx uncached | codegraph uncached |
|---|---|---|---|---|---|---|---|---|---|
| `cobra-architecture-parse-flags` | 1.00 | 1.00 | 1.00 | 138,182 | 155,440 | 117,691 | 15,470 | 16,725 | 44,853 |
| `cobra-callers-add-command` | 1.00 | 1.00 | 1.00 | 173,802 | 154,153 | 164,977 | 21,344 | 14,874 | 24,030 |
| `cobra-impact-add-command` | 1.00 | 1.00 | 1.00 | 254,123 | 154,899 | 189,730 | 43,941 | 16,613 | 48,301 |
| `cobra-neighborhood-add-command` | 1.00 | 1.00 | 1.00 | 164,732 | 153,738 | 102,001 | 19,545 | 14,768 | 21,164 |
| `cobra-refactor-add-command` | 1.00 | 1.00 | 1.00 | 192,545 | 184,754 | 182,815 | 32,251 | 18,049 | 41,518 |
| `cobra-search-parse-flags` | 1.00 | 1.00 | 1.00 | 84,234 | 152,250 | 159,079 | 3,976 | 14,667 | 19,955 |
| `cobra-tour` | 0.50 | 0.83 | 0.50 | 131,230 | 151,079 | 172,652 | 20,013 | 14,970 | 38,262 |
| `gson-architecture-peek` | 0.83 | 0.67 | 0.50 | 181,961 | 169,491 | 228,837 | 31,328 | 18,303 | 65,247 |
| `gson-callers-begin-array` | 1.00 | 1.00 | 0.00 | 178,315 | 153,329 | 193,828 | 26,824 | 15,634 | 37,301 |
| `gson-impact-begin-array` | 0.00 | 1.00 | 0.33 | 307,517 | 170,237 | 193,863 | 40,848 | 17,003 | 37,177 |
| `gson-neighborhood-begin-array` | 1.00 | 1.00 | 1.00 | 190,859 | 122,003 | 114,203 | 25,834 | 15,991 | 30,177 |
| `gson-refactor-begin-array` | 0.00 | 0.67 | 0.67 | 197,555 | 156,914 | 193,137 | 31,379 | 16,856 | 36,507 |
| `gson-search-json-reader` | 1.00 | 1.00 | 1.00 | 134,572 | 154,142 | 186,759 | 10,626 | 15,631 | 32,457 |
| `gson-tour` | 1.00 | 1.00 | 1.00 | 176,758 | 164,779 | 237,009 | 17,892 | 23,922 | 55,914 |
| `hono-architecture-dispatch` | 0.83 | 1.00 | 1.00 | 166,547 | 153,942 | 123,818 | 23,135 | 9,439 | 51,004 |
| `hono-callers-compose` | 0.50 | 1.00 | 0.50 | 153,746 | 150,899 | 164,948 | 20,190 | 13,394 | 25,572 |
| `hono-impact-compose` | 1.00 | 1.00 | 1.00 | 244,302 | 166,596 | 176,325 | 35,936 | 15,342 | 43,434 |
| `hono-neighborhood-compose` | 1.00 | 1.00 | 1.00 | 153,444 | 155,778 | 102,543 | 23,376 | 16,228 | 29,912 |
| `hono-refactor-compose` | 1.00 | 1.00 | 1.00 | 173,841 | 152,140 | 173,901 | 25,326 | 14,848 | 33,610 |
| `hono-search-dispatch` | 1.00 | 1.00 | 1.00 | 85,986 | 161,600 | 161,315 | 6,288 | 12,659 | 21,996 |
| `hono-tour` | 1.00 | 1.00 | 1.00 | 155,672 | 156,349 | 241,254 | 23,814 | 18,003 | 74,761 |
| `requests-architecture-session` | 1.00 | 1.00 | 1.00 | 186,767 | 158,762 | 151,567 | 30,721 | 18,659 | 51,669 |
| `requests-callers-send` | 1.00 | 1.00 | 1.00 | 164,706 | 168,311 | 168,127 | 19,533 | 15,016 | 35,391 |
| `requests-impact-send` | 0.67 | 1.00 | 0.83 | 205,737 | 156,809 | 174,938 | 27,241 | 18,273 | 41,195 |
| `requests-neighborhood-send` | 1.00 | 1.00 | 1.00 | 135,130 | 155,924 | 188,640 | 12,334 | 16,858 | 46,350 |
| `requests-refactor-session` | 1.00 | 1.00 | 1.00 | 242,037 | 170,460 | 175,340 | 42,450 | 19,030 | 40,200 |
| `requests-search-session` | 1.00 | 1.00 | 1.00 | 134,200 | 151,438 | 163,181 | 14,801 | 13,641 | 22,954 |
| `requests-tour` | 1.00 | 1.00 | 1.00 | 136,373 | 160,463 | 184,584 | 21,921 | 24,812 | 41,155 |
| `ripgrep-architecture-searcher` | 0.67 | 0.83 | 0.50 | 242,537 | 157,342 | 206,064 | 36,505 | 17,399 | 54,094 |
| `ripgrep-callers-line-number` | 0.33 | 1.00 | 1.00 | 203,617 | 155,494 | 168,007 | 35,827 | 17,540 | 34,226 |
| `ripgrep-impact-line-number` | 0.67 | 1.00 | 1.00 | 181,487 | 156,966 | 180,839 | 36,104 | 18,285 | 42,137 |
| `ripgrep-neighborhood-line-number` | 1.00 | 1.00 | 1.00 | 252,520 | 167,902 | 178,112 | 49,092 | 13,783 | 38,853 |
| `ripgrep-refactor-searcher` | 0.50 | 1.00 | 0.50 | 195,961 | 159,824 | 181,352 | 37,088 | 20,558 | 43,604 |
| `ripgrep-search-searcher` | 1.00 | 1.00 | 1.00 | 86,468 | 152,524 | 164,367 | 6,934 | 14,545 | 23,917 |
| `ripgrep-tour` | 0.67 | 1.00 | 1.00 | 160,078 | 160,996 | 190,886 | 26,153 | 22,602 | 50,153 |
</details>

### Fairness notes

- graphify used 7.2% fewer total tokens than GitCortex overall and fewer on 16 of 35 tasks. On 7 of those it matched GitCortex quality: all five `neighborhood` (subgraph) tasks, `cobra-refactor-add-command` and `hono-impact-compose`. On the other 9 it scored lower. Its lower totals on callers, impact and architecture tasks come with answers that miss required files.
- graphify used fewer uncached tokens than GitCortex on one task (`ripgrep-refactor-searcher`, 18,880 vs 20,558), where it scored 0.00 against 1.00.
- CodeGraph used fewer total tokens than GitCortex on 9 of 35 tasks, all at equal quality (1.00): `cobra-architecture-parse-flags`, `cobra-neighborhood-add-command`, `cobra-refactor-add-command`, `gson-neighborhood-begin-array`, `hono-architecture-dispatch`, `hono-neighborhood-compose`, `hono-search-dispatch`, `requests-architecture-session`, `requests-callers-send`. On subgraph tasks it was cheaper overall (685,499 vs 755,345 total tokens). It used more uncached tokens than GitCortex on every task.
- No competitor scored higher than GitCortex on any task (per-task quality averaged over 3 rounds).
- On search tasks both competitors and GitCortex cost more total tokens than the baseline arm.

## 5. CPU, ten linked worktrees

- Artifacts: [`cpu-10wt/`](cpu-10wt/) (`body-1.json`, `body-2.json`, `rename-1.json`, `rename-2.json`, `heavyrename-1.json`, `latency.json`, `summary.log`).
- Workload: 10 linked worktrees, one daemon each, synchronized saves at 4 per second per worktree for 30 s (1,200 saves), on a synthetic 1,000-file Rust repository. Every run verified all 10 final graph views.
- Build: commit `1c4b460`, binary sha256 `73911f59ae7013419442c9f45cf0f5972324b8952e51b13c9f52fbef3e5d17a9`. This predates the candidate: the persistent-writer recovery fix, the `get_subgraph` fixes and the hook `PATH` fix landed afterwards. CPU was not re-measured on the candidate binary. The replay harness is not in this repository.

| Workload | v0.8.0 mean CPU (% of one core) | v0.8.1 mean CPU | Peak rolling second | Git processes spawned |
| --- | --- | --- | --- | --- |
| Body edits (2 runs) | 55.4 | 21.4, 20.7 | 136, 104 | 0 |
| Symbol renames (2 runs) | 61.4 | 29.7, 27.2 | 147, 155 | 0 |
| Symbol renames, heavier reference fixture (1 run) | not measured | 64.6 | 421 | 0 |

- Save-to-visible latency over 20 trials: p50 0.71 s, p95 0.90 s, max 0.91 s.
- The v0.8.0 figures (55.4 / 61.4) are from the v0.8.0 release measurements and are not re-archived here.
- Peak rolling-second CPU is 104-155% of one core on the standard workloads and 421% on the heavier fixture. The heavier fixture's mean (64.6%) is well above the 25% target.

## Superseded samples

Three samples were invalid in the first run. Each was rerun once on the same binary, and the rerun replaced it in the lane summary. The original traces are retained unchanged, and each summary lists the replaced samples under `superseded_samples`.

| Lane | Task | Round | Original | Rerun | Reason |
| --- | --- | --- | --- | --- | --- |
| Claude Code | `gson-refactor-begin-array` | 1 | baseline 0.0, GitCortex 0.0 (invalid) | baseline 1.0, GitCortex 1.0 | Both arms missed `ArrayTypeAdapter.java` |
| Claude Code | `gson-architecture-peek` | 3 | baseline 1.0, GitCortex 0.5 (invalid) | baseline 0.5, GitCortex 0.5 | GitCortex arm scored below baseline |
| graphify | `ripgrep-impact-line-number` | 3 | graphify 0.5 (invalid) | baseline 0.5, GitCortex 1.0, graphify 0.0 | The graphify session made a non-graphify Bash call |

Original traces: `r1b-claude-gson-20261224T085001Z.agent.jsonl`, `r1b-graphify.jsonl`. Reruns: `r1b-claude-gson-rerun1-20261224T212157Z.agent.jsonl`, `r1b-claude-gson-rerun3-20261224T212247Z.agent.jsonl`, `r1b-graphify-rerun.jsonl`.

## Known limitations

- Total-token savings over MCP are modest (-10.4% Claude, -7.7% `agy`). On search tasks GitCortex costs more than the baseline for Claude (+46.9% total tokens), because the agent verifies hits by reading files.
- `agy` uncached tokens rose 2.1%.
- Agent lanes use small models (haiku, Gemini Helium (Low)) and 3 rounds. Per-task results are noisy: a task's mean moves by 0.17 to 0.33 when one round changes.
- Architecture tasks after the fix: Claude 0.833 → 0.900, `agy` 0.900 → 1.000, all 15 samples valid in each lane. `gson-architecture-peek` stays at 0.67 for Claude on both arms.
- The Codex lane was not run (see above). Voluntary (unforced) adoption was not re-measured for v0.8.1.
- CPU was measured on a pre-candidate build (see section 5).
- Token counts are client-reported and not comparable across clients. `agy` and Claude Code account for cache differently.
