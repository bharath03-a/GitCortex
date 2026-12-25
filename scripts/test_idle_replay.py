"""Self-tests for idle_replay.py. A fake gcx stands in unless GCX_RUN_REPLAY_TESTS=1."""
import itertools
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest import mock

import idle_replay

FAKE = Path(__file__).resolve().parent / "fake_gcx.py"
LIVE = os.environ.get("GCX_RUN_REPLAY_TESTS") == "1" and os.environ.get("GCX_TEST_BINARY")


def report(state, verified, *symbols):
    return {"evidence": [{"symbol": s} for s in symbols],
            "index": {"state": state, "working_tree_verified": verified}}


class ClassifyTests(unittest.TestCase):
    def test_fresh_requires_marker_and_verified_ready(self):
        self.assertEqual(idle_replay.classify(report("ready", True, "M0"), "M0", ["M1"]), "fresh")

    def test_compact_unchanged_envelope_counts_as_verified(self):
        compact = {"evidence": [{"symbol": "M0"}], "index": {
            "state": "ready", "unchanged": True, "branch": "main", "working_tree_verified": True}}
        self.assertEqual(idle_replay.classify(compact, "M0", []), "fresh")

    def test_marker_under_unverified_state_is_visible_not_fresh(self):
        self.assertEqual(idle_replay.classify(report("unverified", False, "M0"), "M0", []), "visible")

    def test_honest_unverified_without_marker_is_pending(self):
        self.assertEqual(idle_replay.classify(report("unverified", False), "M0", []), "pending")

    def test_verified_ready_without_marker_is_rejected(self):
        with self.assertRaisesRegex(RuntimeError, "ready and verified without M0"):
            idle_replay.classify(report("ready", True, "f0"), "M0", [])

    def test_cross_view_leak_is_rejected(self):
        with self.assertRaisesRegex(RuntimeError, "cross-view"):
            idle_replay.classify(report("ready", True, "M0", "M1"), "M0", ["M1"])

    def test_missing_readiness_is_rejected(self):
        with self.assertRaisesRegex(RuntimeError, "no readiness"):
            idle_replay.classify({"evidence": [{"symbol": "M0"}]}, "M0", [])


class HelperTests(unittest.TestCase):
    def test_daemon_owners_ignores_malformed_locks(self):
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder)
            for name, text in (("a", "pid 11\n"), ("b", "pid 12"), ("c", "pid x"), ("d", "")):
                (root / name).mkdir()
                (root / name / "serve.lock").write_text(text)
            self.assertEqual(idle_replay.daemon_owners(root), {11, 12})

    def test_await_edit_times_out_while_pending(self):
        pending = {"structuredContent": report("unverified", False)}
        with mock.patch.object(idle_replay, "request", return_value=pending), \
                mock.patch.object(idle_replay, "POLL_INTERVAL", 0):
            with self.assertRaisesRegex(RuntimeError, "not fresh"):
                idle_replay.await_edit(None, "M0", [], itertools.count(), deadline=0)

    def test_verify_edits_writes_each_view_and_counts_polls(self):
        with tempfile.TemporaryDirectory() as folder:
            paths = [Path(folder) / f"v{i}" for i in range(2)]
            for path in paths:
                path.mkdir()

            def reply(client, method, params, number):
                text = (client / "f0.rs").read_text()
                marker = text.split()[2].split("(")[0]
                seen = client.name + marker
                if seen not in polled:
                    polled.add(seen)
                    return {"structuredContent": report("unverified", False)}
                return {"structuredContent": report("ready", True, marker)}

            polled = set()
            with mock.patch.object(idle_replay, "request", side_effect=reply), \
                    mock.patch.object(idle_replay, "POLL_INTERVAL", 0):
                result = idle_replay.verify_edits(paths, paths, itertools.count())
            self.assertEqual((result["phases"], result["views"], result["pending_polls"]), (2, 4, 4))
            self.assertIn("MarkerSecondView1End", (paths[1] / "f0.rs").read_text())

    def test_request_round_trip(self):
        echo = ("import json,sys\nfor l in sys.stdin:\n m=json.loads(l)\n"
                " print(json.dumps({'id':m['id'],'result':{'ok':m['method']}}),flush=True)\n")
        child = subprocess.Popen([sys.executable, "-c", echo], stdin=subprocess.PIPE,
                                 stdout=subprocess.PIPE, text=True)
        try:
            self.assertEqual(idle_replay.request(child, "ping", {}, 7), {"ok": "ping"})
        finally:
            child.stdin.close()
            child.wait(timeout=5)
            child.stdout.close()


class FakeReplayTests(unittest.TestCase):
    def run_replay(self, mode):
        with mock.patch.dict(os.environ, {"FAKE_GCX_MODE": mode}):
            return idle_replay.replay(FAKE, 2, 1, 2, verify=True)

    def test_verified_replay_reports_freshness_and_provenance(self):
        result = self.run_replay("ok")
        self.assertEqual((result["daemon_owners"], result["freshness"]["views"]), (2, 4))
        self.assertEqual(result["provenance"]["binary_version"], "gcx 0.0.0-fake")
        self.assertRegex(result["provenance"]["binary_sha256"], "^[0-9a-f]{64}$")
        json.dumps(result)

    def test_stale_ready_claim_fails(self):
        with self.assertRaisesRegex(RuntimeError, "ready and verified without"):
            self.run_replay("stale")

    def test_cross_view_leak_fails(self):
        with self.assertRaisesRegex(RuntimeError, "cross-view"):
            self.run_replay("leak")


@unittest.skipUnless(LIVE, "set GCX_RUN_REPLAY_TESTS=1 and GCX_TEST_BINARY to run a real gcx")
class LiveReplayTests(unittest.TestCase):
    def test_live_verified_replay(self):
        binary = Path(os.environ["GCX_TEST_BINARY"]).absolute()
        result = idle_replay.replay(binary, 2, 5, 10, verify=True)
        self.assertEqual(result["freshness"]["views"], 4)


if __name__ == "__main__":
    unittest.main()
