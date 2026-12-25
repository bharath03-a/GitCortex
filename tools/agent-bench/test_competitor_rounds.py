"""Tests for pinned-suite, multi-round competitor runs."""

from __future__ import annotations

import json
import tempfile
import unittest
from dataclasses import asdict
from pathlib import Path

import codegraph_compare
import competitor_rounds
import graphify_compare
from agent_run import ArmResult
from bench import BenchError, sha256


def arm(quality: float = 1.0, error: bool = False) -> ArmResult:
    return ArmResult(10, 0, 5, 0, 15, 15, 1, 1, 0, "answer", [], [], quality, error, ["boom"] if error else [])


SUITE = """suite = "fixture"
version = 1
[[repos]]
name = "repo"
url = "https://example.invalid/repo"
commit = "%s"
[[tasks]]
id = "repo-search"
repo = "repo"
action = "search"
query = "pkg.Thing"
required = ["thing.go"]
[[tasks]]
id = "repo-tour"
repo = "repo"
action = "tour"
required = ["main.go"]
""" % ("a" * 40)


class RunRoundsTest(unittest.TestCase):
    def setUp(self) -> None:
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.suite = self.root / "suite.toml"
        self.suite.write_text(SUITE)
        self.gcx_sha = "b" * 64

    def baseline(self, rounds: list[int], name: str = "base.jsonl", gcx_quality: float = 1.0) -> Path:
        path = self.root / name
        rows = [{"type": "meta", "suite_sha256": sha256(self.suite), "gcx_sha256": self.gcx_sha}]
        for n in rounds:
            for task in ("repo-search", "repo-tour"):
                rows.append({"type": "sample", "task_id": task, "round": n,
                             "baseline": asdict(arm(0.5)), "gcx": asdict(arm(gcx_quality))})
        path.write_text("".join(json.dumps(row) + "\n" for row in rows))
        return path

    def run_rounds(self, sources: list[Path], rounds: list[int], results: dict[tuple[str, int], ArmResult] | None = None):
        calls = []

        def run_arm(task, repo_dir, log_path):
            calls.append((task.id, log_path.name))
            return (results or {}).get((task.id, int(log_path.name[1])), arm(0.75))

        out = self.root / "out.jsonl"
        report = competitor_rounds.run_rounds(
            tool="graphify", suite_path=self.suite, baseline_sources=sources, gcx_sha=self.gcx_sha,
            repos_dir=self.root, output=out, rounds=rounds, task_filter=None,
            command_for=graphify_compare.graphify_command, run_arm=run_arm,
            meta={"lane": "graphify", "client": "claude", "model": "haiku"},
        )
        lines = [json.loads(line) for line in out.read_text().splitlines()]
        return report, lines, calls

    def test_every_task_runs_every_round_with_matching_baseline_round(self) -> None:
        source = self.baseline([1, 2, 3])
        report, lines, calls = self.run_rounds([source], [1, 2, 3])
        self.assertEqual(report["samples"], 6)
        self.assertEqual(lines[0]["type"], "meta")
        self.assertEqual(lines[0]["repo_commits"], {"repo": "a" * 40})
        self.assertEqual(lines[0]["baseline_sources"][0]["sha256"], sha256(source))
        samples = [line for line in lines if line["type"] == "sample"]
        self.assertEqual({(s["task_id"], s["round"]) for s in samples},
                         {(t, n) for t in ("repo-search", "repo-tour") for n in (1, 2, 3)})
        self.assertEqual(samples[0]["command"], ["graphify", "query", "Thing"])
        self.assertEqual(lines[-1], {"type": "summary", "samples": 6, "valid": 6, "invalid": 0})
        self.assertEqual(len(calls), 6)

    def test_competitor_error_is_recorded_invalid_not_dropped(self) -> None:
        report, lines, _ = self.run_rounds([self.baseline([1])], [1], {("repo-tour", 1): arm(error=True)})
        self.assertEqual(report["invalid"], 1)
        tour = next(line for line in lines if line.get("task_id") == "repo-tour")
        self.assertFalse(tour["valid"])
        self.assertEqual(tour["graphify"]["error_messages"], ["boom"])

    def test_missing_baseline_round_is_refused(self) -> None:
        with self.assertRaises(BenchError):
            self.run_rounds([self.baseline([1])], [1, 2])

    def test_later_baseline_trace_replaces_earlier_round(self) -> None:
        first = self.baseline([1], "first.jsonl", gcx_quality=0.0)
        second = self.baseline([1], "second.jsonl", gcx_quality=1.0)
        _, lines, _ = self.run_rounds([first, second], [1])
        self.assertTrue(all(line["gcx"]["quality_score"] == 1.0 for line in lines if line["type"] == "sample"))

    def test_baseline_for_other_binary_or_suite_is_refused(self) -> None:
        source = self.baseline([1])
        with self.assertRaises(BenchError):
            competitor_rounds.load_round_arms([source], sha256(self.suite), "c" * 64)
        with self.assertRaises(BenchError):
            competitor_rounds.load_round_arms([source], "d" * 64, self.gcx_sha)

    def test_round_selection(self) -> None:
        self.assertEqual(competitor_rounds.parse_rounds(3, None), [1, 2, 3])
        self.assertEqual(competitor_rounds.parse_rounds(3, [2, 2]), [2])
        with self.assertRaises(BenchError):
            competitor_rounds.parse_rounds(3, [4])
        with self.assertRaises(BenchError):
            competitor_rounds.parse_rounds(0, None)


class Task:
    def __init__(self, action: str, query: str | None = "pkg.Thing") -> None:
        self.action = action
        self.query = query


class SuiteCommandCoverageTest(unittest.TestCase):
    ACTIONS = ["search", "tour", "callers", "subgraph", "impact", "architecture", "refactor"]

    def test_graphify_maps_every_suite_action(self) -> None:
        expected = {
            "search": ["graphify", "query", "Thing"],
            "tour": ["graphify", "god-nodes"],
            "callers": ["graphify", "affected", "Thing", "--depth", "1"],
            "subgraph": ["graphify", "explain", "Thing"],
            "impact": ["graphify", "affected", "Thing"],
            "architecture": ["graphify", "explain", "Thing"],
            "refactor": ["graphify", "explain", "Thing"],
        }
        for action in self.ACTIONS:
            self.assertEqual(graphify_compare.graphify_command(Task(action, None if action == "tour" else "pkg.Thing")), expected[action])

    def test_codegraph_maps_every_suite_action(self) -> None:
        expected = {
            "search": ["codegraph", "query", "Thing"],
            "tour": ["codegraph", "files"],
            "callers": ["codegraph", "callers", "Thing"],
            "subgraph": ["codegraph", "node", "Thing"],
            "impact": ["codegraph", "impact", "Thing"],
            "architecture": ["codegraph", "explore", "Thing"],
            "refactor": ["codegraph", "impact", "Thing"],
        }
        for action in self.ACTIONS:
            self.assertEqual(codegraph_compare.codegraph_command(Task(action)), expected[action])

    def test_codegraph_index_command_initializes_once(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            target = Path(tmp)
            self.assertEqual(codegraph_compare.codegraph_index_command(target), ["codegraph", "init", "."])
            (target / ".codegraph").mkdir()
            self.assertEqual(codegraph_compare.codegraph_index_command(target), ["codegraph", "index", "."])


if __name__ == "__main__":
    unittest.main()
