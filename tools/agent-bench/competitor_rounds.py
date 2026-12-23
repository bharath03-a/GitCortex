"""Pinned-suite, multi-round competitor runs shared by graphify_compare.py and
codegraph_compare.py.

The competitor arm runs fresh for every (task, round); the baseline and gcx
arms come from the same client's agent_run.py traces for that exact round, so
the LLM stays constant and only the retrieval tool changes. Each sample row is
appended as soon as it finishes, so an interrupted run keeps its evidence.
"""

from __future__ import annotations

import json
import subprocess
import sys
import time
from dataclasses import asdict
from datetime import UTC, datetime
from pathlib import Path
from typing import Any, Callable

from agent_run import ArmResult
from bench import BenchError, load_suite, sha256


def load_round_arms(paths: list[Path], suite_sha: str, gcx_sha: str) -> dict[tuple[str, int], dict[str, ArmResult]]:
    """Baseline/gcx arms keyed by (task, round); later traces replace earlier ones."""
    arms: dict[tuple[str, int], dict[str, ArmResult]] = {}
    for path in paths:
        meta = None
        for line in path.read_text(encoding="utf-8").splitlines():
            if not line.strip():
                continue
            row = json.loads(line)
            if row.get("type") == "meta":
                meta = row
                if row.get("suite_sha256") != suite_sha or row.get("gcx_sha256") != gcx_sha:
                    raise BenchError(f"{path}: baseline trace was captured for a different suite or gcx binary")
            elif row.get("type") == "sample":
                if meta is None:
                    raise BenchError(f"{path}: sample before metadata")
                arms[(row["task_id"], row["round"])] = {
                    "baseline": ArmResult(**row["baseline"]),
                    "gcx": ArmResult(**row["gcx"]),
                }
    return arms


def prepare_worktrees(repos: dict[str, Any], source_dir: Path, dest_dir: Path, index_command: Callable[[Path], list[str]]) -> dict[str, float]:
    """Detached worktrees at the pinned commits, indexed by the competitor.

    Worktrees are separate from the gcx checkouts so one tool's index files
    never appear in another arm's repository."""
    seconds: dict[str, float] = {}
    for name, repo in repos.items():
        target = dest_dir / name
        if not target.exists():
            dest_dir.mkdir(parents=True, exist_ok=True)
            subprocess.run(["git", "-C", str(source_dir / name), "worktree", "add", "--detach", str(target), repo.commit],
                           check=True, capture_output=True, text=True)
        head = subprocess.run(["git", "rev-parse", "HEAD"], cwd=target, check=True, capture_output=True, text=True).stdout.strip()
        if head != repo.commit:
            raise BenchError(f"{name}: expected {repo.commit}, checked out {head}")
        command = index_command(target)
        started = time.perf_counter()
        result = subprocess.run(command, cwd=target, capture_output=True, text=True, timeout=1800, check=False)
        if result.returncode != 0:
            raise BenchError(f"{name}: {' '.join(command)} failed: {result.stdout[-2000:]}{result.stderr[-2000:]}")
        seconds[name] = round(time.perf_counter() - started, 3)
    return seconds


def tool_version(command: list[str]) -> str:
    result = subprocess.run(command, capture_output=True, text=True, timeout=60, check=False)
    return (result.stdout or result.stderr).strip()


def run_rounds(
    *,
    tool: str,
    suite_path: Path,
    baseline_sources: list[Path],
    gcx_sha: str,
    repos_dir: Path,
    output: Path,
    rounds: list[int],
    task_filter: list[str] | None,
    command_for: Callable[[Any], list[str]],
    run_arm: Callable[[Any, Path, Path], ArmResult],
    meta: dict[str, Any],
) -> dict[str, Any]:
    raw_suite, repos, tasks = load_suite(suite_path)
    suite_sha = sha256(suite_path)
    selected = [task for task in tasks if not task_filter or task.id in task_filter]
    if not selected:
        raise BenchError("no suite tasks selected")
    existing = load_round_arms(baseline_sources, suite_sha, gcx_sha)
    missing = [(task.id, n) for n in rounds for task in selected if (task.id, n) not in existing]
    if missing:
        raise BenchError(f"baseline traces lack (task, round) pairs: {missing}")
    logs = output.with_suffix("").with_name(output.stem + "-logs")
    logs.mkdir(parents=True, exist_ok=True)
    header = {
        "type": "meta",
        "tool": tool,
        "suite": raw_suite["suite"],
        "suite_sha256": suite_sha,
        "gcx_sha256": gcx_sha,
        "repo_commits": {name: repos[name].commit for name in dict.fromkeys(task.repo for task in selected)},
        "rounds": rounds,
        "baseline_sources": [{"path": str(path), "sha256": sha256(path)} for path in baseline_sources],
        "created_at": datetime.now(UTC).isoformat(),
        **meta,
    }
    counts = {"samples": 0, "valid": 0, "invalid": 0}
    with output.open("w", encoding="utf-8") as handle:
        handle.write(json.dumps(header, sort_keys=True) + "\n")
        handle.flush()
        for round_number in rounds:
            for index, task in enumerate(selected, 1):
                print(f"[r{round_number} {index}/{len(selected)}] {task.id}", file=sys.stderr)
                arm = run_arm(task, repos_dir / task.repo, logs / f"r{round_number}-{task.id}-{tool}.jsonl")
                prior = existing[(task.id, round_number)]
                row = {
                    "type": "sample",
                    "round": round_number,
                    "task_id": task.id,
                    "repo": task.repo,
                    "action": task.action,
                    "command": command_for(task),
                    "baseline": asdict(prior["baseline"]),
                    "gcx": asdict(prior["gcx"]),
                    tool: asdict(arm),
                    "valid": not arm.error,
                }
                handle.write(json.dumps(row, sort_keys=True) + "\n")
                handle.flush()
                counts["samples"] += 1
                counts["valid" if row["valid"] else "invalid"] += 1
                print(
                    f"  gcx={prior['gcx'].quality_score:.2f} {tool}={arm.quality_score:.2f} "
                    f"{'ERR:' + '; '.join(arm.error_messages) if arm.error else 'ok'}",
                    file=sys.stderr,
                )
        handle.write(json.dumps({"type": "summary", **counts}, sort_keys=True) + "\n")
    return {"output": str(output), **counts}


def parse_rounds(rounds: int, only: list[int] | None) -> list[int]:
    if rounds < 1:
        raise BenchError("--rounds must be at least 1")
    selected = sorted(set(only)) if only else list(range(1, rounds + 1))
    if any(not 1 <= n <= rounds for n in selected):
        raise BenchError("--round values must be within 1..--rounds")
    return selected
