#!/usr/bin/env python3
"""Free check of the MCP answers that the paid lanes hand to an agent.

Sends the MCP call of every task, as agent_run.py prescribes it, to `gcx serve`
and reports the required items that the answer does not contain. It starts no
model and scores nothing.
"""

from __future__ import annotations

import argparse
import contextlib
import json
import os
import subprocess
import sys
import threading
import time
from collections.abc import Iterator
from dataclasses import asdict, dataclass
from pathlib import Path
from typing import Any

from agent_run import claude_dispatch
from bench import DEFAULT_SUITE, DEFAULT_WORK, BenchError, Task, load_suite, prepare_repo

CALL_TIMEOUT_S = 120
RETRIES = 30
RETRY_WAIT_S = 2
# Go away by themselves while a daemon checks the index after its start.
PASSING_PROBLEMS = ("index:", "status: index_")


@dataclass
class Check:
    task_id: str
    action: str
    payload_bytes: int
    missing: list[str]
    problem: str | None


@dataclass(frozen=True)
class Answer:
    text: str
    is_error: bool

    @property
    def problem(self) -> str | None:
        """Why this is not a full answer from a ready index, if it is not."""
        try:
            payload = json.loads(self.text)
        except json.JSONDecodeError:
            return "not JSON"
        if not isinstance(payload, dict):
            return "not a JSON object"
        # Tours have no status.
        status = payload.get("status", "ok")
        if self.is_error or status != "ok":
            return f"status: {status}" if status != "ok" else "tool error"
        index = payload.get("index")
        state = index.get("state") if isinstance(index, dict) else None
        return None if state == "ready" else f"index: {state}"


class Session:
    """One stdio session of `gcx serve`."""

    def __init__(self, gcx: Path, repo_dir: Path) -> None:
        self.process = subprocess.Popen(
            [str(gcx), "serve"],
            cwd=repo_dir,
            text=True,
            encoding="utf-8",
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
        )
        self.last_id = 0

    def __enter__(self) -> Session:
        try:
            self.request(
                "initialize",
                {
                    "protocolVersion": "2025-06-18",
                    "capabilities": {},
                    "clientInfo": {"name": "mcp-precheck", "version": "1"},
                },
            )
            self.send({"method": "notifications/initialized", "params": {}})
        except BaseException:
            self.__exit__()
            raise
        return self

    def __exit__(self, *_: object) -> None:
        with contextlib.suppress(BrokenPipeError):
            self.process.stdin.close()
        try:
            self.process.wait(20)
        except subprocess.TimeoutExpired:
            self.process.kill()
            self.process.wait()
        self.process.stdout.close()

    def send(self, message: dict[str, Any]) -> None:
        self.process.stdin.write(json.dumps({"jsonrpc": "2.0", **message}) + "\n")
        self.process.stdin.flush()

    def request(self, method: str, params: dict[str, Any]) -> dict[str, Any]:
        self.last_id += 1
        timer = threading.Timer(CALL_TIMEOUT_S, self.process.kill)
        timer.start()
        try:
            self.send({"id": self.last_id, "method": method, "params": params})
            for line in self.process.stdout:
                reply = json.loads(line)
                if reply.get("id") != self.last_id:
                    continue
                if "error" in reply:
                    raise BenchError(f"{method}: {reply['error']}")
                return reply["result"]
        except (BrokenPipeError, json.JSONDecodeError) as exc:
            raise BenchError(f"{method}: {exc}") from exc
        finally:
            timer.cancel()
        raise BenchError(f"{method}: gcx serve ended without an answer")


    def ask(self, task: Task) -> Answer:
        result = self.request("tools/call", {"name": "gcx", "arguments": claude_dispatch(task)})
        text = "".join(block.get("text", "") for block in result.get("content", []))
        return Answer(text, bool(result.get("isError")))


def first_answer(gcx: Path, repo_dir: Path, task: Task) -> Answer:
    """The first answer of a new session, as an agent gets it."""
    with Session(gcx, repo_dir) as session:
        return session.ask(task)


def check(gcx: Path, repo_dir: Path, task: Task) -> Check:
    answer = first_answer(gcx, repo_dir, task)
    for _ in range(RETRIES):
        if not (answer.problem or "").startswith(PASSING_PROBLEMS):
            break
        time.sleep(RETRY_WAIT_S)
        answer = first_answer(gcx, repo_dir, task)
    return Check(
        task_id=task.id,
        action=task.action,
        payload_bytes=len(answer.text.encode("utf-8")),
        missing=[item for item in task.required if item not in answer.text],
        problem=answer.problem,
    )


def check_repo(gcx: Path, repo_dir: Path, tasks: list[Task]) -> Iterator[Check]:
    # The daemon ends with its last session. This one keeps it, and the index
    # check that it does at its start, alive between the tasks.
    with Session(gcx, repo_dir):
        for task in tasks:
            yield check(gcx, repo_dir, task)


def line(row: Check) -> str:
    problems = [f"missing: {', '.join(row.missing)}"] if row.missing else []
    if row.problem:
        problems.append(row.problem)
    return f"{row.task_id:40} {row.payload_bytes:6} bytes  {'; '.join(problems) or 'ok'}"


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--gcx", type=Path, required=True)
    parser.add_argument("--suite", type=Path, default=DEFAULT_SUITE)
    parser.add_argument("--work", type=Path, default=DEFAULT_WORK)
    parser.add_argument("--repo", action="append")
    parser.add_argument("--task", action="append")
    parser.add_argument("--reuse-index", action="store_true")
    parser.add_argument("--output", type=Path, help="also write the results as JSON")
    args = parser.parse_args()

    gcx, work = args.gcx.resolve(), args.work.resolve()
    # As in bench.py: never the store of the user's own repositories.
    os.environ["GCX_STORE_PATH"] = str(work / "store")
    _, repos, tasks = load_suite(args.suite)
    selected = [
        task
        for task in tasks
        if (not args.repo or task.repo in args.repo) and (not args.task or task.id in args.task)
    ]
    if not selected:
        raise BenchError("no tasks selected")
    rows: list[Check] = []
    for name in dict.fromkeys(task.repo for task in selected):
        repo_dir, _ = prepare_repo(repos[name], work, gcx, args.reuse_index)
        for row in check_repo(gcx, repo_dir, [task for task in selected if task.repo == name]):
            rows.append(row)
            print(line(row), flush=True)

    failed = [row for row in rows if row.missing or row.problem]
    total = sum(row.payload_bytes for row in rows)
    print(f"{len(rows) - len(failed)}/{len(rows)} answers contain every required item, {total} bytes in all")
    if args.output:
        args.output.parent.mkdir(parents=True, exist_ok=True)
        args.output.write_text(json.dumps([asdict(row) for row in rows], indent=2) + "\n", encoding="utf-8")
    return 1 if failed else 0


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except BenchError as exc:
        print(f"error: {exc}", file=sys.stderr)
        raise SystemExit(2)
