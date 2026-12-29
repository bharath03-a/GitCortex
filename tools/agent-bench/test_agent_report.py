"""Tests for forced CLI vs MCP lane separation in agent_report.py."""

from __future__ import annotations

import io
import json
import sys
import tempfile
import unittest
from contextlib import redirect_stdout
from pathlib import Path
from types import SimpleNamespace
from unittest import mock

import agent_report
from bench import DEFAULT_SUITE, sha256


def _arm(answer: str, *, gcx_calls: int, total: int, uncached: int) -> dict:
    return {
        "answer": answer,
        "commands": 2,
        "error": False,
        "error_messages": [],
        "gcx_calls": gcx_calls,
        "gcx_errors": 0,
        "input_tokens": total - 100,
        "cached_input_tokens": total - uncached,
        "output_tokens": 100,
        "total_tokens": total,
        "uncached_tokens": uncached,
    }


def _write_agent_trace(path: Path, *, lane: str, client: str, model: str, gcx_uncached: int) -> Path:
    meta = {
        "type": "meta",
        "suite": "core-retrieval-v1",
        "suite_sha256": sha256(DEFAULT_SUITE),
        "lane": lane,
        "client": client,
        "model": model,
    }
    sample = {
        "type": "sample",
        "task_id": "cobra-callers-add-command",
        "repo": "cobra",
        "action": "callers",
        "round": 1,
        "arm_order": "baseline-gcx",
        "baseline": _arm("command.go and completions.go", gcx_calls=0, total=1000, uncached=400),
        "gcx": _arm("command.go and completions.go", gcx_calls=1, total=500, uncached=gcx_uncached),
        "token_ratio": 2.0,
        "uncached_token_ratio": round(400 / gcx_uncached, 3),
        "quality_non_inferior": True,
        "command_budget_met": True,
        "valid": True,
    }
    path.write_text(json.dumps(meta) + "\n" + json.dumps(sample) + "\n", encoding="utf-8")
    return path


class AgentReportSeparationTests(unittest.TestCase):
    def test_classify_lane_separates_cli_mcp_and_voluntary(self) -> None:
        self.assertEqual(agent_report.classify_lane("codex-graph-cli"), ("forced", "cli"))
        self.assertEqual(agent_report.classify_lane("claude-code-mcp"), ("forced", "mcp"))
        self.assertEqual(agent_report.classify_lane("agy-mcp"), ("forced", "mcp"))
        self.assertEqual(agent_report.classify_lane("claude-code-unforced"), ("voluntary", "mcp"))
        self.assertEqual(agent_report.classify_lane("codex-unforced"), ("voluntary", "cli_or_mcp"))

    def test_mixed_cli_and_mcp_traces_do_not_clobber_and_render_separate_tables(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            cli_trace = _write_agent_trace(
                root / "codex.agent.jsonl",
                lane="codex-graph-cli",
                client="codex",
                model="gpt-6.1-sol",
                gcx_uncached=200,
            )
            mcp_trace = _write_agent_trace(
                root / "claude.agent.jsonl",
                lane="claude-code-mcp",
                client="claude",
                model="haiku",
                gcx_uncached=250,
            )
            md_path = root / "report.md"
            buf = io.StringIO()
            argv = ["agent_report.py", str(cli_trace), str(mcp_trace), "--markdown", str(md_path)]
            with mock.patch.object(sys, "argv", argv), redirect_stdout(buf):
                rc = agent_report.main()
            self.assertEqual(rc, 0)
            report = json.loads(buf.getvalue())
            self.assertTrue(report["mixed_transports"])
            self.assertEqual(report["overall"]["samples"], 2)
            self.assertEqual(report["lanes"], ["claude-code-mcp", "codex-graph-cli"])
            self.assertEqual(report["transports"], ["cli", "mcp"])
            self.assertEqual(report["trial_modes"], ["forced"])
            self.assertEqual(report["by_transport"]["cli"]["samples"], 1)
            self.assertEqual(report["by_transport"]["mcp"]["samples"], 1)
            self.assertAlmostEqual(report["by_lane"]["codex-graph-cli"]["uncached_token_geomean"], 2.0)
            self.assertAlmostEqual(report["by_lane"]["claude-code-mcp"]["uncached_token_geomean"], 1.6)

            md = md_path.read_text(encoding="utf-8")
            self.assertIn("CLI and MCP traces were passed together", md)
            self.assertIn("## By lane and transport", md)
            self.assertIn("| `codex-graph-cli` | forced | cli |", md)
            self.assertIn("| `claude-code-mcp` | forced | mcp |", md)

class ReplayValidityTests(unittest.TestCase):
    """`valid` means both arms ran without error; quality is judged by the release gate."""

    def replay(self, gcx_answer: str, **gcx_overrides: object) -> dict:
        task = SimpleNamespace(action="callers", required=["command.go", "completions.go", "args.go"])
        sample = {"task_id": "t",
                  "baseline": _arm("command.go completions.go args.go", gcx_calls=0, total=1000, uncached=400),
                  "gcx": _arm(gcx_answer, gcx_calls=1, total=500, uncached=200) | gcx_overrides}
        return agent_report.replay([sample], {"t": task})[0]

    def test_lower_quality_is_valid_but_not_non_inferior(self) -> None:
        for answer in ["command.go completions.go", "no evidence"]:
            with self.subTest(answer=answer):
                row = self.replay(answer)
                self.assertTrue(row["valid"])
                self.assertFalse(row["quality_non_inferior"])

    def test_errored_arm_is_invalid(self) -> None:
        self.assertFalse(self.replay("command.go", error_messages=["network"])["valid"])
        self.assertFalse(self.replay("command.go", gcx_calls=2)["valid"])


if __name__ == "__main__":
    unittest.main()
