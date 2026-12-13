"""Self-tests for review_fixture.py. Go is used offline when present; gcx only when gated."""
import os
from pathlib import Path
import shutil
import tempfile
import unittest

import review_fixture

LIVE = os.environ.get("GCX_RUN_REPLAY_TESTS") == "1" and os.environ.get("GCX_TEST_BINARY")


def exercise(binary=None):
    with tempfile.TemporaryDirectory() as folder:
        return review_fixture.exercise(Path(folder).resolve(), binary)


@unittest.skipUnless(shutil.which("go"), "requires a local Go toolchain")
class OfflineFixtureTests(unittest.TestCase):
    def test_fixture_without_gcx_records_toolchain_provenance(self):
        result = exercise()
        self.assertEqual(result["clean_merge_break"], "new.go:3")
        self.assertTrue(result["repaired"] and result["negative_control"])
        record = result["provenance"]
        self.assertTrue(record["go"].startswith("go version"))
        self.assertNotIn("binary_sha256", record)
        self.assertNotIn("transport", result)


@unittest.skipUnless(LIVE and shutil.which("go"), "set GCX_RUN_REPLAY_TESTS=1 and GCX_TEST_BINARY")
class LiveFixtureTests(unittest.TestCase):
    def test_live_fixture_matches_cli_and_mcp(self):
        result = exercise(Path(os.environ["GCX_TEST_BINARY"]).absolute())
        self.assertEqual(result["transport"], "compact MCP + CLI")
        self.assertEqual(result["binary_sha256"], result["provenance"]["binary_sha256"])


if __name__ == "__main__":
    unittest.main()
