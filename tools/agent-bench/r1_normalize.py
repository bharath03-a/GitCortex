#!/usr/bin/env python3
"""Derive R1 normalized result summaries (docs/benchmarks/R1-RELEASE-GATE.md)
from retained harness traces.

Every number comes from the traces: retrieval from bench.py, native lanes from
agent_run.py (re-scored with agent_report.replay), and competitor lanes from
graphify_compare.py / codegraph_compare.py --suite. When several traces cover
the same (task, round), the later file wins, as in agent_report.py; every
replaced sample is listed under `superseded_samples` and every trace stays a
checksummed artifact.
"""

from __future__ import annotations

import argparse
import json
import sys
import tomllib
from collections import defaultdict
from pathlib import Path
from typing import Any

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))

from agent_report import classify_lane, replay, summarize  # noqa: E402
from bench import BenchError, compare_traces, load_suite, read_trace, sha256  # noqa: E402

ROOT = HERE.parent.parent
NATIVE_LANES = {"agy-mcp", "claude-code-mcp", "codex-graph-cli"}
COMPETITOR_TOOLS = {"graphify", "codegraph"}


def read_jsonl(path: Path) -> list[dict[str, Any]]:
    return [json.loads(line) for line in path.read_text(encoding="utf-8").splitlines() if line.strip()]


def relative(path: Path, root: Path) -> str:
    resolved = path.resolve()
    try:
        return str(resolved.relative_to(root.resolve()))
    except ValueError as error:
        raise BenchError(f"{path} is outside the repository") from error


def artifacts(paths: list[Path], root: Path) -> list[dict[str, str]]:
    return [{"path": relative(path, root), "sha256": sha256(path)} for path in dict.fromkeys(paths)]


def single(values: set[Any], name: str) -> Any:
    if len(values) != 1:
        raise BenchError(f"traces disagree on {name}: {sorted(map(str, values))}")
    return next(iter(values))


def check_suite(suite_path: Path, metas: list[dict[str, Any]]) -> tuple[list[Any], dict[str, str], str]:
    _, repos, tasks = load_suite(suite_path)
    suite_sha = sha256(suite_path)
    expected_repos = {name: repo.commit for name, repo in repos.items()}
    commits: dict[str, str] = {}
    for meta in metas:
        if meta.get("suite_sha256") != suite_sha:
            raise BenchError("trace suite_sha256 differs from the pinned suite")
        for name, commit in (meta.get("repo_commits") or {}).items():
            if commits.setdefault(name, commit) != commit or expected_repos.get(name) != commit:
                raise BenchError(f"repo {name}: trace commit {commit} differs from the pinned suite")
    if commits != expected_repos:
        raise BenchError(f"traces cover repos {sorted(commits)}, suite pins {sorted(expected_repos)}")
    return tasks, expected_repos, suite_sha


def require_coverage(tasks: list[Any], keys: set[tuple[str, int]], rounds: int) -> None:
    missing = sorted((task.id, n) for task in tasks for n in range(1, rounds + 1) if (task.id, n) not in keys)
    extra = sorted(key for key in keys if key[0] not in {task.id for task in tasks} or not 1 <= key[1] <= rounds)
    if missing or extra:
        raise BenchError(f"incomplete round coverage: missing={missing[:10]} extra={extra[:10]}")


def latest_samples(traces: list[tuple[Path, dict[str, Any], list[dict[str, Any]]]]) -> tuple[dict[tuple[str, int], dict[str, Any]], list[dict[str, Any]]]:
    chosen: dict[tuple[str, int], tuple[Path, dict[str, Any]]] = {}
    superseded = []
    for path, _, rows in traces:
        for row in rows:
            key = (row["task_id"], row["round"])
            if key in chosen:
                old_path, old = chosen[key]
                superseded.append({"task_id": key[0], "round": key[1], "trace": str(old_path.name), "valid": bool(old.get("valid"))})
            chosen[key] = (path, row)
    return {key: row for key, (_, row) in chosen.items()}, superseded


def base_result(args: argparse.Namespace, lane: str, gcx_sha: str, suite_sha: str, repos: dict[str, str]) -> dict[str, Any]:
    return {
        "id": args.id,
        "lane": lane,
        "candidate_commit": args.candidate_commit,
        "binary_sha256": gcx_sha,
        "suite_sha256": suite_sha,
        "repo_commits": repos,
    }


def normalize_retrieval(args: argparse.Namespace) -> dict[str, Any]:
    meta, rows, _ = read_trace(args.trace[0])
    if len(args.trace) != 1:
        raise BenchError("retrieval takes exactly one deterministic trace")
    tasks, repos, suite_sha = check_suite(args.suite, [meta])
    comparison = compare_traces(args.baseline_trace, args.trace[0])
    by_task = {item["task_id"]: item for item in comparison["comparisons"]}
    rows_by_task = {row["task_id"]: row for row in rows}
    require_coverage(tasks, {(task_id, 1) for task_id in rows_by_task}, 1)
    normalized = []
    for task in tasks:
        row = rows_by_task[task.id]
        item = by_task.get(task.id)
        non_inferior = item is not None and item["quality_after"] >= item["quality_before"] and (
            "mrr_after" not in item or item["mrr_after"] >= item["mrr_before"]
        )
        sample = {"round": 1, "valid": bool(row["valid"]), "quality_non_inferior": non_inferior,
                  "quality_score": row["quality_score"], "baseline_quality_score": item["quality_before"] if item else None}
        normalized.append({"id": task.id, "valid": sample["valid"], "quality_non_inferior": non_inferior, "samples": [sample]})
    baseline_meta, _, _ = read_trace(args.baseline_trace)
    return {
        **base_result(args, "retrieval", meta["gcx_sha256"], suite_sha, repos),
        "client": "none",
        "model": "none",
        "rounds": 1,
        "cache_state": "cold-index",
        "baseline": {"label": baseline_meta.get("label"), "gcx_version": baseline_meta.get("gcx_version"),
                     "gcx_sha256": baseline_meta.get("gcx_sha256")},
        "tasks": normalized,
        "possible_match_only_tasks": [task.id for task in tasks if rows_by_task[task.id].get("passes_only_via_possible")],
        "relevance_non_inferior": bool(comparison["relevance_non_inferior"]),
        "aggregate": {key: comparison[key] for key in comparison if key not in {"comparisons", "left", "right"}},
        "artifacts": artifacts([args.trace[0], args.baseline_trace, *args.artifact], args.root),
    }


def normalize_native(args: argparse.Namespace) -> dict[str, Any]:
    traces = []
    for path in args.trace:
        rows = read_jsonl(path)
        metas = [row for row in rows if row.get("type") == "meta"]
        if len(metas) != 1:
            raise BenchError(f"{path}: expected one meta line")
        traces.append((path, metas[0], [row for row in rows if row.get("type") == "sample"]))
    metas = [meta for _, meta, _ in traces]
    lane = single({meta.get("lane") for meta in metas}, "lane")
    if lane not in NATIVE_LANES or (args.lane and lane != args.lane):
        raise BenchError(f"unexpected native lane {lane}")
    tasks, repos, suite_sha = check_suite(args.suite, metas)
    chosen, superseded = latest_samples(traces)
    rounds = max(key[1] for key in chosen)
    require_coverage(tasks, set(chosen), rounds)
    for row in chosen.values():
        row["_lane"] = lane
    replayed = {(row["task_id"], row["round"]): row for row in replay(list(chosen.values()), {task.id: task for task in tasks})}
    normalized = []
    for task in tasks:
        samples = [{
            "round": n,
            "valid": bool(replayed[(task.id, n)]["valid"]),
            "quality_non_inferior": bool(replayed[(task.id, n)]["quality_non_inferior"]),
            "baseline_quality_score": replayed[(task.id, n)]["baseline"]["quality_score"],
            "gcx_quality_score": replayed[(task.id, n)]["gcx"]["quality_score"],
            "token_ratio": replayed[(task.id, n)]["token_ratio"],
            "uncached_token_ratio": replayed[(task.id, n)]["uncached_token_ratio"],
        } for n in range(1, rounds + 1)]
        normalized.append({"id": task.id, "valid": all(s["valid"] for s in samples),
                           "quality_non_inferior": all(s["quality_non_inferior"] for s in samples), "samples": samples})
    trial_mode, transport = classify_lane(lane, metas[0])
    return {
        **base_result(args, lane, single({meta.get("gcx_sha256") for meta in metas}, "gcx_sha256"), suite_sha, repos),
        "client": single({meta.get("client") for meta in metas}, "client"),
        "client_version": single({meta.get("client_version") for meta in metas}, "client_version"),
        "model": single({meta.get("model") for meta in metas}, "model"),
        "trial_mode": trial_mode,
        "transport": transport,
        "rounds": rounds,
        "cache_state": "warm-index",
        "tasks": normalized,
        "superseded_samples": superseded,
        "aggregate": summarize(list(replayed.values())),
        "artifacts": artifacts([*args.trace, *args.artifact], args.root),
    }


def normalize_competitor(args: argparse.Namespace) -> dict[str, Any]:
    pins_path = args.competitors
    pins = tomllib.loads(pins_path.read_text()) if pins_path.suffix == ".toml" else json.loads(pins_path.read_text())
    pin = pins[args.tool]
    traces = []
    for path in args.trace:
        rows = read_jsonl(path)
        metas = [row for row in rows if row.get("type") == "meta"]
        if len(metas) != 1 or metas[0].get("tool") != args.tool:
            raise BenchError(f"{path}: expected one {args.tool} meta line")
        version = str(metas[0].get("tool_version", ""))
        if not any(value in version for value in pin["runtime_versions"].values()):
            raise BenchError(f"{path}: tool version {version!r} does not match pinned runtime versions")
        traces.append((path, metas[0], [row for row in rows if row.get("type") == "sample"]))
    metas = [meta for _, meta, _ in traces]
    tasks, repos, suite_sha = check_suite(args.suite, metas)
    chosen, superseded = latest_samples(traces)
    rounds = max(key[1] for key in chosen)
    require_coverage(tasks, set(chosen), rounds)
    normalized = []
    per_tool = defaultdict(list)
    for task in tasks:
        samples = []
        for n in range(1, rounds + 1):
            row = chosen[(task.id, n)]
            competitor, gcx = row[args.tool], row["gcx"]
            samples.append({
                "round": n,
                "valid": not competitor["error"] and not gcx["error"],
                "quality_non_inferior": gcx["quality_score"] >= competitor["quality_score"],
                "gcx_quality_score": gcx["quality_score"],
                "competitor_quality_score": competitor["quality_score"],
                "gcx_uncached_tokens": gcx["uncached_tokens"],
                "competitor_uncached_tokens": competitor["uncached_tokens"],
            })
            per_tool["gcx"].append(gcx["quality_score"])
            per_tool[args.tool].append(competitor["quality_score"])
        non_inferior = all(s["quality_non_inferior"] for s in samples)
        normalized.append({"id": task.id, "valid": all(s["valid"] for s in samples), "quality_non_inferior": non_inferior,
                           "outcome": "non_inferior" if non_inferior else "loss", "command": chosen[(task.id, 1)]["command"],
                           "samples": samples})
    return {
        **base_result(args, args.tool, single({meta.get("gcx_sha256") for meta in metas}, "gcx_sha256"), suite_sha, repos),
        "client": single({meta.get("client") for meta in metas}, "client"),
        "client_version": single({meta.get("client_version") for meta in metas}, "client_version"),
        "model": single({meta.get("model") for meta in metas}, "model"),
        "tool_version": single({meta.get("tool_version") for meta in metas}, "tool_version"),
        "competitor": pin,
        "rounds": rounds,
        "cache_state": "warm-index",
        "tasks": normalized,
        "superseded_samples": superseded,
        "aggregate": {name: round(sum(values) / len(values), 3) for name, values in per_tool.items()},
        "artifacts": artifacts([*args.trace, *args.artifact], args.root),
    }


def parser() -> argparse.ArgumentParser:
    root = argparse.ArgumentParser(description=__doc__)
    root.add_argument("kind", choices=["retrieval", "native", "competitor"])
    root.add_argument("--trace", type=Path, action="append", required=True)
    root.add_argument("--id", required=True)
    root.add_argument("--candidate-commit", required=True)
    root.add_argument("--out", type=Path, required=True)
    root.add_argument("--suite", type=Path, default=HERE / "suite.toml")
    root.add_argument("--root", type=Path, default=ROOT)
    root.add_argument("--artifact", type=Path, action="append", default=[], help="extra raw artifacts to checksum")
    root.add_argument("--baseline-trace", type=Path, help="retrieval: earlier bench.py trace for non-inferiority")
    root.add_argument("--lane", help="native: expected lane")
    root.add_argument("--tool", choices=sorted(COMPETITOR_TOOLS), help="competitor: tool name")
    root.add_argument("--competitors", type=Path, default=HERE / "competitors.toml")
    return root


def main(argv: list[str] | None = None) -> int:
    args = parser().parse_args(argv)
    try:
        if len(args.candidate_commit) != 40:
            raise BenchError("--candidate-commit must be a full 40-character commit")
        if args.kind == "retrieval":
            if args.baseline_trace is None:
                raise BenchError("retrieval requires --baseline-trace")
            result = normalize_retrieval(args)
        elif args.kind == "native":
            result = normalize_native(args)
        else:
            if args.tool is None:
                raise BenchError("competitor requires --tool")
            result = normalize_competitor(args)
    except (BenchError, KeyError, OSError, ValueError) as error:
        print(f"r1-normalize: {error}", file=sys.stderr)
        return 2
    args.out.parent.mkdir(parents=True, exist_ok=True)
    args.out.write_text(json.dumps(result, indent=2, sort_keys=True) + "\n", encoding="utf-8")
    invalid = [task["id"] for task in result["tasks"] if not task["valid"]]
    print(json.dumps({"out": str(args.out), "lane": result["lane"], "rounds": result["rounds"],
                      "tasks": len(result["tasks"]), "invalid_tasks": invalid}, indent=2))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
