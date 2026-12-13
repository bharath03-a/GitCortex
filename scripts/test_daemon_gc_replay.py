"""Self-tests for daemon_gc_replay.py. A fake gcx stands in unless GCX_RUN_REPLAY_TESTS=1."""
import os
from pathlib import Path
import tempfile
import unittest
from unittest import mock

import daemon_gc_replay

FAKE = Path(__file__).resolve().parent / "fake_gcx.py"
LIVE = os.environ.get("GCX_RUN_REPLAY_TESTS") == "1" and os.environ.get("GCX_TEST_BINARY")


def check(binary, timeout=60):
    with tempfile.TemporaryDirectory() as folder:
        return daemon_gc_replay.check(str(binary), Path(folder).resolve(), timeout)


class FakeGcReplayTests(unittest.TestCase):
    def test_gc_prunes_deleted_branch_and_records_provenance(self):
        result = check(FAKE)
        self.assertEqual(result["before"], ["deadbeef", "main", "obsolete"])
        self.assertEqual(result["after"], ["deadbeef", "main"])
        record = result["provenance"]
        self.assertEqual(record["binary_version"], "gcx 0.0.0-fake")
        self.assertRegex(record["binary_sha256"], "^[0-9a-f]{64}$")
        self.assertTrue(record["git"].startswith("git version"))
        self.assertNotIn(str(FAKE.parent), str(record))

    def test_missing_gc_fails_after_timeout(self):
        real = daemon_gc_replay.subprocess.Popen

        def popen(args, env, **kwargs):
            # The replay builds its child env from scratch, so inject the fake's mode here.
            return real(args, env=dict(env, FAKE_GCX_MODE="nogc"), **kwargs)

        with mock.patch.object(daemon_gc_replay.subprocess, "Popen", side_effect=popen):
            with self.assertRaisesRegex(RuntimeError, r"after 1s: .*obsolete.*gc_marker=False"):
                check(FAKE, timeout=1)


@unittest.skipUnless(LIVE, "set GCX_RUN_REPLAY_TESTS=1 and GCX_TEST_BINARY to run a real gcx")
class LiveGcReplayTests(unittest.TestCase):
    def test_live_gc(self):
        result = check(Path(os.environ["GCX_TEST_BINARY"]).absolute())
        self.assertEqual(result["after"], ["deadbeef", "main"])


if __name__ == "__main__":
    unittest.main()
