"""Regression checks for CLI vs MCP vs voluntary benchmark labeling and provenance."""

from __future__ import annotations

import hashlib
import json
from pathlib import Path
import unittest

REPO_ROOT = Path(__file__).resolve().parent.parent
V080_DIR = REPO_ROOT / "docs" / "benchmarks" / "v0.8.0"


def _sha256(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for chunk in iter(lambda: handle.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


class BenchmarkLabelTests(unittest.TestCase):
    def test_v080_provenance_separates_cli_mcp_and_voluntary_and_preserves_digests(self) -> None:
        prov = json.loads((V080_DIR / "provenance.json").read_text(encoding="utf-8"))

        # agent-codex-35.jsonl is recorded as codex-graph-cli, never MCP.
        first_line = json.loads(
            (V080_DIR / "agent-codex-35.jsonl").read_text(encoding="utf-8").splitlines()[0]
        )
        self.assertEqual(first_line["lane"], "codex-graph-cli")

        codex_desc = prov["suites"]["codex_35"]
        self.assertIn("codex-graph-cli", codex_desc)
        self.assertIn("not MCP", codex_desc)
        self.assertNotIn("baseline vs GitCortex MCP", codex_desc)

        for key in ("vs_graphify_15", "vs_codegraph_10", "unforced_48", "continuous_episodes"):
            self.assertIn("not MCP", prov["suites"][key], f"{key} should explicitly state not MCP")

        categories = prov["trial_categories"]
        self.assertEqual(categories["deterministic_cli"], ["det_35", "det_big_10"])
        self.assertEqual(categories["forced_cli"], ["codex_35", "vs_graphify_15", "vs_codegraph_10"])
        self.assertEqual(categories["voluntary_cli"], ["unforced_48", "continuous_episodes"])
        self.assertEqual(categories["mcp"], [])

        # Every archived artifact digest must still match disk.
        for name, expected in prov["artifacts"].items():
            path = V080_DIR / name
            self.assertTrue(path.is_file(), f"missing archived artifact: {name}")
            self.assertEqual(path.stat().st_size, expected["bytes"], f"byte size drift: {name}")
            self.assertEqual(_sha256(path), expected["sha256"], f"sha256 drift: {name}")

    def test_v080_readme_and_public_benchmark_docs_separate_transports_and_modes(self) -> None:
        v080_readme = (V080_DIR / "README.md").read_text(encoding="utf-8")
        self.assertIn("Trial Category Separation", v080_readme)
        self.assertIn("Forced CLI Agent Trial", v080_readme)
        self.assertIn("Voluntary (Unforced) CLI Trials", v080_readme)
        self.assertIn("MCP-Transport Trials", v080_readme)
        self.assertIn("codex-graph-cli", v080_readme)

        bench_html = (REPO_ROOT / "docs" / "benchmarks.html").read_text(encoding="utf-8")
        self.assertNotIn("real CLI/MCP runs", bench_html)
        self.assertIn("codex-graph-cli", bench_html)
        self.assertIn("Forced CLI agent trial", bench_html)
        self.assertIn("Voluntary (unforced) CLI trials", bench_html)
        self.assertIn("forced MCP", bench_html)

        readme = (REPO_ROOT / "README.md").read_text(encoding="utf-8")
        self.assertIn("Trial Type / Transport", readme)
        self.assertIn("Forced CLI (`codex-graph-cli`, not MCP)", readme)
        self.assertIn("Voluntary CLI (Codex CLI, not MCP)", readme)
        self.assertIn("scripts/cline_smoke.py", readme)
        self.assertNotIn("bench.py unforced", readme)

    def test_local_replay_documents_opt_in_cline_smoke(self) -> None:
        doc = (REPO_ROOT / "docs" / "benchmarks" / "local-replay.md").read_text(encoding="utf-8")
        self.assertIn("scripts/cline_smoke.py", doc)
        self.assertIn("GCX_RUN_CLINE_SMOKE=1", doc)
        self.assertIn("CLI fallback", doc)
        self.assertIn("tools/list", doc)
        self.assertIn("tools/call", doc)


if __name__ == "__main__":
    unittest.main()
