"""Tests for deriving R1 normalized summaries from raw harness traces."""

from __future__ import annotations

import json
import tempfile
import unittest
from pathlib import Path

import r1_normalize
from bench import sha256

COMMIT = "a" * 40
GCX = "b" * 64
SUITE = """suite = "fixture"
version = 1
[[repos]]
name = "repo"
url = "https://example.invalid/repo"
commit = "%s"
[[tasks]]
id = "repo-callers"
repo = "repo"
action = "callers"
query = "pkg.Thing"
required = ["thing.go"]
""" % ("c" * 40)
PINS = """[graphify]
url = "https://github.com/Graphify-Labs/graphify"
commit = "%s"
install_command = "uv tool install graphifyy==0.9.44"
runtime_versions = { graphifyy = "0.9.44" }
""" % ("d" * 40)


def arm(answer: str = "see thing.go", gcx_calls: int = 0, error: bool = False) -> dict:
    return {"input_tokens": 10, "cached_input_tokens": 0, "output_tokens": 5, "reasoning_output_tokens": 0,
            "total_tokens": 15, "uncached_tokens": 15, "commands": 1, "gcx_calls": gcx_calls, "gcx_errors": 0,
            "answer": answer, "required_found": [], "required_missing": [], "quality_score": 0.0,
            "error": error, "error_messages": ["failed"] if error else []}


class NormalizeTest(unittest.TestCase):
    def setUp(self) -> None:
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.suite = self.root / "suite.toml"
        self.suite.write_text(SUITE)
        self.pins = self.root / "competitors.toml"
        self.pins.write_text(PINS)

    def write(self, name: str, rows: list[dict]) -> Path:
        path = self.root / name
        path.write_text("".join(json.dumps(row) + "\n" for row in rows))
        return path

    def native_meta(self) -> dict:
        return {"type": "meta", "lane": "agy-mcp", "client": "agy", "client_version": "1.6.3", "model": "Gemini Helium (Low)",
                "suite_sha256": sha256(self.suite), "gcx_sha256": GCX, "repo_commits": {"repo": "c" * 40},
                "trial_mode": "forced", "transport": "mcp"}

    def native_sample(self, n: int, gcx_answer: str = "see thing.go") -> dict:
        return {"type": "sample", "task_id": "repo-callers", "repo": "repo", "action": "callers", "round": n,
                "baseline": arm(), "gcx": arm(gcx_answer, gcx_calls=1), "token_ratio": 1.0, "uncached_token_ratio": 1.0}

    def run_kind(self, *argv: str) -> tuple[int, dict | None]:
        out = self.root / "out.json"
        code = r1_normalize.main([*argv, "--id", "result", "--candidate-commit", COMMIT, "--out", str(out),
                                  "--suite", str(self.suite), "--root", str(self.root), "--competitors", str(self.pins)])
        return code, json.loads(out.read_text()) if code == 0 else None

    def test_native_three_rounds_with_provenance(self) -> None:
        trace = self.write("agy.jsonl", [self.native_meta(), *[self.native_sample(n) for n in (1, 2, 3)]])
        code, result = self.run_kind("native", "--trace", str(trace), "--lane", "agy-mcp")
        self.assertEqual(code, 0)
        self.assertEqual((result["lane"], result["client"], result["model"], result["rounds"]), ("agy-mcp", "agy", "Gemini Helium (Low)", 3))
        self.assertEqual(result["binary_sha256"], GCX)
        self.assertEqual(result["candidate_commit"], COMMIT)
        self.assertEqual(result["artifacts"], [{"path": "agy.jsonl", "sha256": sha256(trace)}])
        task = result["tasks"][0]
        self.assertTrue(task["valid"] and task["quality_non_inferior"])
        self.assertEqual([s["round"] for s in task["samples"]], [1, 2, 3])

    def test_native_scores_are_recomputed_not_trusted(self) -> None:
        sample = self.native_sample(1, gcx_answer="no evidence")
        sample["valid"] = True
        trace = self.write("agy.jsonl", [self.native_meta(), sample])
        _, result = self.run_kind("native", "--trace", str(trace))
        self.assertTrue(result["tasks"][0]["valid"])
        self.assertFalse(result["tasks"][0]["quality_non_inferior"])
        self.assertEqual(result["tasks"][0]["samples"][0]["gcx_quality_score"], 0.0)

    def test_rerun_replaces_round_and_records_superseded_sample(self) -> None:
        first = self.write("first.jsonl", [self.native_meta(), self.native_sample(1, "no evidence") | {"valid": False}])
        rerun = self.write("rerun.jsonl", [self.native_meta(), self.native_sample(1)])
        _, result = self.run_kind("native", "--trace", str(first), "--trace", str(rerun))
        self.assertTrue(result["tasks"][0]["valid"])
        self.assertEqual(result["superseded_samples"], [{"task_id": "repo-callers", "round": 1, "trace": "first.jsonl", "valid": False}])
        self.assertEqual(len(result["artifacts"]), 2)

    def test_missing_round_or_foreign_suite_is_refused(self) -> None:
        trace = self.write("agy.jsonl", [self.native_meta(), self.native_sample(1), self.native_sample(3)])
        self.assertEqual(self.run_kind("native", "--trace", str(trace))[0], 2)
        meta = self.native_meta() | {"suite_sha256": "e" * 64}
        trace = self.write("agy.jsonl", [meta, self.native_sample(1)])
        self.assertEqual(self.run_kind("native", "--trace", str(trace))[0], 2)

    def test_traces_must_agree_on_binary(self) -> None:
        first = self.write("first.jsonl", [self.native_meta(), self.native_sample(1)])
        other = self.write("other.jsonl", [self.native_meta() | {"gcx_sha256": "f" * 64}, self.native_sample(1)])
        self.assertEqual(self.run_kind("native", "--trace", str(first), "--trace", str(other))[0], 2)

    def competitor_trace(self, version: str = "graphify 0.9.44", competitor_quality: float = 1.0, error: bool = False) -> Path:
        meta = {"type": "meta", "tool": "graphify", "lane": "graphify", "tool_version": version, "client": "claude",
                "client_version": "x", "model": "haiku", "suite_sha256": sha256(self.suite), "gcx_sha256": GCX,
                "repo_commits": {"repo": "c" * 40}}
        rows = [meta]
        for n in (1, 2, 3):
            gcx = arm() | {"quality_score": 1.0}
            competitor = arm(error=error) | {"quality_score": competitor_quality}
            rows.append({"type": "sample", "task_id": "repo-callers", "round": n, "command": ["graphify", "affected", "Thing"],
                         "baseline": arm(), "gcx": gcx, "graphify": competitor})
        return self.write("graphify.jsonl", rows)

    def test_competitor_carries_pin_and_reports_wins(self) -> None:
        code, result = self.run_kind("competitor", "--tool", "graphify", "--trace", str(self.competitor_trace(competitor_quality=0.5)))
        self.assertEqual(code, 0)
        self.assertEqual(result["competitor"]["commit"], "d" * 40)
        self.assertEqual(result["tasks"][0]["outcome"], "non_inferior")
        self.assertEqual(result["aggregate"], {"gcx": 1.0, "graphify": 0.5})

    def test_competitor_loss_is_kept_as_loss(self) -> None:
        trace = self.competitor_trace(competitor_quality=1.0)
        rows = [json.loads(line) for line in trace.read_text().splitlines()]
        for row in rows[1:]:
            row["gcx"]["quality_score"] = 0.5
        trace = self.write("graphify.jsonl", rows)
        _, result = self.run_kind("competitor", "--tool", "graphify", "--trace", str(trace))
        self.assertEqual(result["tasks"][0]["outcome"], "loss")
        self.assertTrue(result["tasks"][0]["valid"])

    def test_competitor_error_is_invalid(self) -> None:
        _, result = self.run_kind("competitor", "--tool", "graphify", "--trace", str(self.competitor_trace(error=True)))
        self.assertFalse(result["tasks"][0]["valid"])

    def test_unpinned_competitor_version_is_refused(self) -> None:
        self.assertEqual(self.run_kind("competitor", "--tool", "graphify", "--trace", str(self.competitor_trace("graphify 0.9.50")))[0], 2)

    def test_artifact_outside_repository_is_refused(self) -> None:
        trace = self.write("agy.jsonl", [self.native_meta(), self.native_sample(1)])
        with tempfile.NamedTemporaryFile() as outside:
            self.assertEqual(self.run_kind("native", "--trace", str(trace), "--artifact", outside.name)[0], 2)

    def test_short_candidate_commit_is_refused(self) -> None:
        trace = self.write("agy.jsonl", [self.native_meta(), self.native_sample(1)])
        out = self.root / "out.json"
        code = r1_normalize.main(["native", "--trace", str(trace), "--id", "r", "--candidate-commit", "abc",
                                  "--out", str(out), "--suite", str(self.suite), "--root", str(self.root)])
        self.assertEqual(code, 2)


# The v0.8.0 trace was recorded against version 1 of the suite.
SUITE_V1 = Path(__file__).resolve().parent / "fixtures/suite-core-retrieval-v1.toml"


class RetrievalNormalizeTest(unittest.TestCase):
    def test_real_v080_baseline_against_itself_is_non_inferior(self) -> None:
        trace = Path(r1_normalize.ROOT / "docs/benchmarks/v0.8.0/det-35.jsonl")
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp) / "out.json"
            code = r1_normalize.main(["retrieval", "--trace", str(trace), "--baseline-trace", str(trace), "--id", "r",
                                      "--candidate-commit", COMMIT, "--out", str(out), "--suite", str(SUITE_V1)])
            self.assertEqual(code, 0)
            result = json.loads(out.read_text())
        self.assertEqual(len(result["tasks"]), 35)
        self.assertTrue(result["relevance_non_inferior"])
        self.assertTrue(all(task["quality_non_inferior"] for task in result["tasks"]))
        self.assertEqual(result["rounds"], 1)
        # The old trace predates the possible-match fields.
        self.assertEqual(result["possible_match_only_tasks"], [])

    def test_names_tasks_that_pass_only_via_possible_matches(self) -> None:
        source = Path(r1_normalize.ROOT / "docs/benchmarks/v0.8.0/det-35.jsonl")
        rows = [json.loads(line) for line in source.read_text(encoding="utf-8").splitlines()]
        marked = next(row for row in rows if row["type"] == "task")
        head = [{**row, "passes_only_via_possible": True} if row is marked else row for row in rows]
        with tempfile.TemporaryDirectory() as tmp:
            trace = Path(tmp) / "head.jsonl"
            trace.write_text("".join(json.dumps(row) + "\n" for row in head), encoding="utf-8")
            out = Path(tmp) / "out.json"
            code = r1_normalize.main(["retrieval", "--trace", str(trace), "--baseline-trace", str(source), "--id", "r",
                                      "--candidate-commit", COMMIT, "--out", str(out), "--root", "/",
                                      "--suite", str(SUITE_V1)])
            self.assertEqual(code, 0)
            result = json.loads(out.read_text())
        self.assertEqual(result["possible_match_only_tasks"], [marked["task_id"]])


if __name__ == "__main__":
    unittest.main()
