"""Tests for the free check of MCP answers, against a stand-in for gcx."""

from __future__ import annotations

import contextlib
import io
import json
import os
import sys
import tempfile
import unittest
from dataclasses import replace
from pathlib import Path
from unittest import mock

import mcp_precheck
from agent_run import claude_dispatch
from bench import DEFAULT_SUITE, BenchError, load_suite

SERVER = """#!{python}
import json, pathlib, sys
calls = pathlib.Path(__file__).with_name("calls.jsonl")
replies = json.loads({replies!r})
for line in sys.stdin:
    message = json.loads(line)
    if message["method"] == "tools/call":
        with calls.open("a") as log:
            log.write(json.dumps(message["params"]) + "\\n")
        nth = len(calls.read_text().splitlines()) - 1
        result = replies[min(nth, len(replies) - 1)]
        if result is None:
            sys.exit(0)
    elif "id" in message:
        result = {{}}
    else:
        continue
    print(json.dumps({{"jsonrpc": "2.0", "method": "notifications/message"}}))
    print(json.dumps({{"jsonrpc": "2.0", "id": message["id"], "result": result}}), flush=True)
"""


def reply(state: str = "ready", is_error: bool = False, **payload: object) -> dict:
    answer = {"index": {"state": state}, "evidence": [{"file": "a.rs"}], **payload}
    return {"content": [{"type": "text", "text": json.dumps(answer)}], "isError": is_error}


class McpPrecheckTests(unittest.TestCase):
    def setUp(self) -> None:
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.dir = Path(tmp.name)
        self.tasks = load_suite(DEFAULT_SUITE)[2]
        wait = mock.patch.object(mcp_precheck, "RETRY_WAIT_S", 0)
        wait.start()
        self.addCleanup(wait.stop)

    def server(self, *replies: dict | None) -> Path:
        path = self.dir / "gcx"
        text = json.dumps(replies or (reply(),))
        path.write_text(SERVER.format(python=sys.executable, replies=text), encoding="utf-8")
        path.chmod(0o755)
        return path

    def calls(self) -> list[dict]:
        return [json.loads(line) for line in (self.dir / "calls.jsonl").read_text().splitlines()]

    def check(self, *replies: dict | None, required: tuple[str, ...] = ("a.rs",)) -> mcp_precheck.Check:
        task = replace(self.tasks[0], required=required)
        return mcp_precheck.check(self.server(*replies), self.dir, task)

    def test_every_task_is_sent_as_the_paid_lane_sends_it(self) -> None:
        rows = list(mcp_precheck.check_repo(self.server(), self.dir, self.tasks))
        self.assertEqual([row.task_id for row in rows], [task.id for task in self.tasks])
        expected = [{"name": "gcx", "arguments": claude_dispatch(task)} for task in self.tasks]
        self.assertEqual(self.calls(), expected)

    def test_reports_the_required_items_that_are_missing(self) -> None:
        row = self.check(required=("a.rs", "b.rs"))
        self.assertEqual((row.missing, row.problem), (["b.rs"], None))
        self.assertIn("missing: b.rs", mcp_precheck.line(row))

    def test_a_tour_must_name_the_full_path(self) -> None:
        tour = next(task for task in self.tasks if task.id == "gson-tour")
        row = mcp_precheck.check(self.server(reply(report="gson/extras")), self.dir, tour)
        self.assertEqual(row.missing, list(tour.required))

    def test_asks_again_while_the_index_is_checked_or_changes(self) -> None:
        busy = reply("degraded", is_error=True, status="index_not_ready")
        changed = reply(is_error=True, status="index_changed")
        self.assertIsNone(self.check(busy, reply("unverified"), changed, reply()).problem)
        self.assertEqual(len(self.calls()), 4)

    def test_an_index_that_never_gets_ready_is_reported(self) -> None:
        self.assertEqual(self.check(reply("unverified")).problem, "index: unverified")

    def test_an_answer_that_is_not_ok_is_reported_at_once(self) -> None:
        self.assertEqual(self.check(reply(status="ambiguous")).problem, "status: ambiguous")
        failed = {"content": [{"type": "text", "text": "query failed"}], "isError": True}
        self.assertEqual(self.check(failed).problem, "not JSON")

    def test_a_server_that_ends_early_or_hangs_is_an_error(self) -> None:
        with self.assertRaises(BenchError):
            self.check(None)
        hangs = self.dir / "gcx"
        hangs.write_text(f"#!{sys.executable}\nimport time; time.sleep(60)\n", encoding="utf-8")
        with mock.patch.object(mcp_precheck, "CALL_TIMEOUT_S", 0.2), self.assertRaises(BenchError):
            mcp_precheck.check(hangs, self.dir, self.tasks[0])

    def test_exit_status_and_results_file(self) -> None:
        out = self.dir / "new" / "out.json"
        gcx = self.server(reply("ready"))
        argv = ["mcp_precheck.py", "--gcx", str(gcx), "--work", str(self.dir), "--output", str(out)]
        with (
            mock.patch.object(mcp_precheck, "prepare_repo", return_value=(self.dir, 0.0)),
            mock.patch.object(sys, "argv", [*argv, "--task", self.tasks[0].id]),
            mock.patch.dict("os.environ"),
            contextlib.redirect_stdout(io.StringIO()) as printed,
        ):
            self.assertEqual(mcp_precheck.main(), 1)
            self.assertEqual(os.environ["GCX_STORE_PATH"], str(self.dir.resolve() / "store"))
        self.assertIn("0/1 answers", printed.getvalue())
        self.assertEqual(json.loads(out.read_text())[0]["missing"], list(self.tasks[0].required))


if __name__ == "__main__":
    unittest.main()
