"""Tests for suite parsing and relevance wiring in the retrieval lane."""

from __future__ import annotations

import json
import subprocess
import tempfile
import unittest
from dataclasses import replace
from pathlib import Path

from bench import (
    BenchError,
    compare_traces,
    load_suite,
    run_with_lock_retry,
    score_task,
    summarize,
    write_trace,
)

SUITE = """
suite = "test-suite"
version = 1

[[repos]]
name = "requests"
url = "https://github.com/psf/requests"
commit = "f361ead047be5cb873174218582f7d8b9fcd9f49"

[[tasks]]
id = "requests-search-session"
repo = "requests"
action = "search"
query = "Session"
required = ["src/requests/sessions.py"]
max_bytes = 5000
relevant_files = ["src/requests/sessions.py", "src/requests/adapters.py"]
relevant_symbols = ["Session"]

[[tasks]]
id = "requests-callers-send"
repo = "requests"
action = "callers"
query = "SessionRedirectMixin.send"
required = ["src/requests/sessions.py"]
max_bytes = 4000
"""


def write_suite(body: str) -> Path:
    handle = tempfile.NamedTemporaryFile(
        "w", suffix=".toml", delete=False, encoding="utf-8"
    )
    handle.write(body)
    handle.close()
    return Path(handle.name)


#: Symbol reported for each file, so only pinned files/symbols score as relevant.
SYMBOL_BY_FILE = {
    "src/requests/sessions.py": "requests.sessions.Session",
    "src/requests/adapters.py": "requests.adapters.HTTPAdapter",
    "src/requests/models.py": "requests.models.Response",
}


def search_payload(*files: str) -> str:
    return json.dumps(
        {
            "status": "ok",
            "evidence": [
                {
                    "symbol": SYMBOL_BY_FILE[file].rsplit(".", 1)[-1],
                    "qualified_name": SYMBOL_BY_FILE[file],
                    "file": file,
                    "line": 1,
                }
                for file in files
            ],
        }
    )


class SuiteRelevanceParsingTest(unittest.TestCase):
    def setUp(self) -> None:
        self.path = write_suite(SUITE)
        _, _, tasks = load_suite(self.path)
        self.tasks = {task.id: task for task in tasks}

    def tearDown(self) -> None:
        self.path.unlink(missing_ok=True)

    def test_parses_relevance_ground_truth(self) -> None:
        task = self.tasks["requests-search-session"]
        self.assertEqual(
            task.relevant_files,
            ("src/requests/sessions.py", "src/requests/adapters.py"),
        )
        self.assertEqual(task.relevant_symbols, ("Session",))

    def test_tasks_without_ground_truth_default_to_empty(self) -> None:
        task = self.tasks["requests-callers-send"]
        self.assertEqual(task.relevant_files, ())
        self.assertEqual(task.relevant_symbols, ())


class ScoreTaskRelevanceTest(unittest.TestCase):
    def setUp(self) -> None:
        self.path = write_suite(SUITE)
        _, _, tasks = load_suite(self.path)
        self.tasks = {task.id: task for task in tasks}

    def tearDown(self) -> None:
        self.path.unlink(missing_ok=True)

    def score(self, task_id: str, stdout: str):
        return score_task(
            self.tasks[task_id],
            ["gcx", "query", "search"],
            0,
            12,
            stdout,
            "",
            require_contract=True,
        )

    def test_reports_relevance_for_search_tasks(self) -> None:
        result = self.score(
            "requests-search-session",
            search_payload("src/requests/sessions.py", "src/requests/models.py"),
        )
        self.assertEqual(result.mrr, 1.0)
        self.assertAlmostEqual(result.precision_at_5, 1 / 5)
        self.assertAlmostEqual(result.file_recall, 0.5)

    def test_ranking_change_moves_mrr(self) -> None:
        """Same files, worse order — bytes identical, ranking metric must react."""
        good = self.score(
            "requests-search-session",
            search_payload("src/requests/sessions.py", "src/requests/models.py"),
        )
        bad = self.score(
            "requests-search-session",
            search_payload("src/requests/models.py", "src/requests/sessions.py"),
        )
        self.assertEqual(good.payload_bytes, bad.payload_bytes)
        self.assertGreater(good.mrr, bad.mrr)

    def test_tasks_without_ground_truth_report_no_relevance(self) -> None:
        result = self.score("requests-callers-send", search_payload("src/requests/sessions.py"))
        self.assertIsNone(result.mrr)
        self.assertIsNone(result.precision_at_5)
        self.assertIsNone(result.file_recall)


class SummarizeRelevanceTest(unittest.TestCase):
    def setUp(self) -> None:
        self.path = write_suite(SUITE)
        _, _, tasks = load_suite(self.path)
        self.tasks = {task.id: task for task in tasks}

    def tearDown(self) -> None:
        self.path.unlink(missing_ok=True)

    def score(self, task_id: str, stdout: str):
        return score_task(
            self.tasks[task_id], ["gcx"], 0, 12, stdout, "", require_contract=True
        )

    def test_reports_mean_relevance_for_scored_actions(self) -> None:
        summary = summarize(
            [
                self.score(
                    "requests-search-session",
                    search_payload("src/requests/sessions.py"),
                ),
                self.score(
                    "requests-search-session",
                    search_payload("src/requests/models.py", "src/requests/sessions.py"),
                ),
            ]
        )
        search = summary["by_action"]["search"]
        self.assertAlmostEqual(search["mrr_mean"], 0.75)
        self.assertEqual(search["relevance_tasks"], 2)

    def test_omits_relevance_for_actions_without_ground_truth(self) -> None:
        summary = summarize(
            [self.score("requests-callers-send", search_payload("src/requests/sessions.py"))]
        )
        self.assertNotIn("mrr_mean", summary["by_action"]["callers"])


class CompareRelevanceTest(unittest.TestCase):
    def setUp(self) -> None:
        self.path = write_suite(SUITE)
        _, _, tasks = load_suite(self.path)
        self.tasks = {task.id: task for task in tasks}
        self.directory = tempfile.TemporaryDirectory()

    def tearDown(self) -> None:
        self.path.unlink(missing_ok=True)
        self.directory.cleanup()

    def trace(self, name: str, *files: str) -> Path:
        result = score_task(
            self.tasks["requests-search-session"],
            ["gcx"],
            0,
            12,
            search_payload(*files),
            "",
            require_contract=True,
        )
        path = Path(self.directory.name) / f"{name}.jsonl"
        write_trace(path, {"label": name, "suite_sha256": "test"}, [result])
        return path

    def test_reports_ranking_improvement(self) -> None:
        base = self.trace("main", "src/requests/models.py", "src/requests/sessions.py")
        head = self.trace("head", "src/requests/sessions.py", "src/requests/models.py")
        report = compare_traces(base, head)
        row = report["comparisons"][0]
        self.assertAlmostEqual(row["mrr_before"], 0.5)
        self.assertEqual(row["mrr_after"], 1.0)
        self.assertTrue(report["relevance_non_inferior"])

    def test_flags_ranking_regression(self) -> None:
        base = self.trace("main", "src/requests/sessions.py", "src/requests/models.py")
        head = self.trace("head", "src/requests/models.py", "src/requests/sessions.py")
        report = compare_traces(base, head)
        self.assertFalse(report["relevance_non_inferior"])


def possible(relation: str | None = "possible_called_by") -> dict:
    row = {"file": "src/requests/sessions.py", "line": 1}
    if relation is not None:
        row["relation"] = relation
    return row


class PossibleMatchesTest(unittest.TestCase):
    """min_evidence counts labelled possible matches in an incomplete answer."""

    def setUp(self) -> None:
        self.path = write_suite(SUITE)
        _, _, tasks = load_suite(self.path)
        task = {task.id: task for task in tasks}["requests-callers-send"]
        self.task = replace(task, min_evidence=1)

    def tearDown(self) -> None:
        self.path.unlink(missing_ok=True)

    def score(self, rows: object, complete: object = False, evidence: int = 0, task=None):
        payload = {
            "status": "ok",
            "evidence": [{"file": "src/requests/sessions.py"}] * evidence,
            "answer": "see src/requests/sessions.py",
            "possible_matches": rows,
        }
        if complete is not None:
            payload["evidence_complete"] = complete
        return score_task(
            task or self.task, ["gcx"], 0, 12, json.dumps(payload), "", require_contract=True
        )

    def test_labelled_possible_match_meets_min_evidence(self) -> None:
        result = self.score([possible()])
        self.assertTrue(result.valid)
        self.assertEqual(result.evidence_count, 0)
        self.assertEqual(result.possible_count, 1)
        self.assertTrue(result.passes_only_via_possible)

    def test_rows_that_must_not_count(self) -> None:
        cases = {
            "unlabelled": self.score([possible(None)]),
            "confirmed relation": self.score([possible("called_by")]),
            "label not at start": self.score([possible("not_possible_called_by")]),
            "non-string relation": self.score([{"relation": 1}]),
            "non-object row": self.score(["possible_called_by"]),
            "not a list": self.score({"relation": "possible_called_by"}),
            "claims complete": self.score([possible()], complete=True),
            "completeness unstated": self.score([possible()], complete=None),
            "completeness not boolean": self.score([possible()], complete=0),
        }
        for name, result in cases.items():
            with self.subTest(name):
                self.assertFalse(result.valid)
                self.assertEqual(result.possible_count, 0)
                self.assertFalse(result.passes_only_via_possible)

    def test_confirmed_and_possible_rows_add_up(self) -> None:
        result = self.score(
            [possible(), possible(None)], evidence=1, task=replace(self.task, min_evidence=2)
        )
        self.assertTrue(result.valid)
        self.assertEqual((result.evidence_count, result.possible_count), (1, 1))
        self.assertTrue(result.passes_only_via_possible)

    def test_enough_confirmed_evidence_is_not_a_possible_only_pass(self) -> None:
        result = self.score([possible()], evidence=1)
        self.assertTrue(result.valid)
        self.assertFalse(result.passes_only_via_possible)

    def test_required_files_and_byte_limit_still_apply(self) -> None:
        for task in (
            replace(self.task, required=("src/requests/absent.py",)),
            replace(self.task, max_bytes=10),
        ):
            result = self.score([possible()], task=task)
            self.assertFalse(result.valid)
            self.assertFalse(result.passes_only_via_possible)

    def test_possible_matches_do_not_enter_ranking_metrics(self) -> None:
        task = replace(self.task, relevant_files=("src/requests/sessions.py",))
        self.assertEqual(self.score([possible()], task=task).mrr, 0.0)

    def test_summary_names_tasks_that_pass_only_via_possible(self) -> None:
        summary = summarize([self.score([possible()]), self.score([], evidence=1)])
        self.assertEqual(summary["possible_match_only_tasks"], ["requests-callers-send"])


class RunWithLockRetryTest(unittest.TestCase):
    def test_retries_transient_lock_error_then_succeeds(self) -> None:
        calls: list[list[str]] = []
        results = [
            subprocess.CompletedProcess(["gcx", "clean"], 1, "", "repository graph is active (pid 123)"),
            subprocess.CompletedProcess(["gcx", "clean"], 1, "", "repository graph is active (pid 123)"),
            subprocess.CompletedProcess(["gcx", "clean"], 0, "ok", ""),
        ]

        def fake_run(command: list[str], cwd: Path | None) -> subprocess.CompletedProcess[str]:
            calls.append(command)
            return results.pop(0)

        sleeps: list[float] = []
        out = run_with_lock_retry(
            ["gcx", "clean"],
            None,
            "clean test",
            run_fn=fake_run,
            sleep=sleeps.append,
        )

        self.assertEqual(out, "ok")
        self.assertEqual(len(calls), 3)
        self.assertEqual(sleeps, [2, 4])

    def test_non_lock_error_fails_immediately_without_retry(self) -> None:
        calls: list[list[str]] = []

        def fake_run(command: list[str], cwd: Path | None) -> subprocess.CompletedProcess[str]:
            calls.append(command)
            return subprocess.CompletedProcess(command, 1, "", "some other error")

        with self.assertRaises(BenchError):
            run_with_lock_retry(
                ["gcx", "clean"],
                None,
                "clean test",
                run_fn=fake_run,
                sleep=lambda _: None,
            )
        self.assertEqual(len(calls), 1)

    def test_gives_up_after_exhausting_retries(self) -> None:
        calls: list[list[str]] = []

        def fake_run(command: list[str], cwd: Path | None) -> subprocess.CompletedProcess[str]:
            calls.append(command)
            return subprocess.CompletedProcess(command, 1, "", "repository graph is active")

        sleeps: list[float] = []
        with self.assertRaises(BenchError):
            run_with_lock_retry(
                ["gcx", "clean"],
                None,
                "clean test",
                run_fn=fake_run,
                sleep=sleeps.append,
            )
        self.assertEqual(len(calls), 4)
        self.assertEqual(sleeps, [2, 4, 8])


if __name__ == "__main__":
    unittest.main()
