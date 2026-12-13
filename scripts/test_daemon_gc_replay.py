"""Self-tests for daemon_gc_replay.py. A fake gcx stands in unless GCX_RUN_REPLAY_TESTS=1."""
import os
from pathlib import Path
import tempfile
import unittest
from unittest import mock

import daemon_gc_replay

FAKE = Path(__file__).resolve().parent / "fake_gcx.py"
LIVE = os.environ.get("GCX_RUN_REPLAY_TESTS") == "1" and os.environ.get("GCX_TEST_BINARY")


def check(binary, timeout=60, **fake_env):
    real = daemon_gc_replay.subprocess.Popen

    def popen(args, *rest, env=None, **kwargs):
        # The replay builds its child env from scratch, so inject the fake's settings here.
        if env is not None and list(args[1:2]) == ["serve"]:
            env = dict(env, **fake_env)
        return real(args, *rest, env=env, **kwargs)

    with tempfile.TemporaryDirectory() as folder, \
            mock.patch.object(daemon_gc_replay.subprocess, "Popen", side_effect=popen):
        return daemon_gc_replay.check(str(binary), Path(folder).resolve(), timeout)


class FakeGcReplayTests(unittest.TestCase):
    def test_shutdown_gc_prunes_deleted_branch_and_records_provenance(self):
        result = check(FAKE, FAKE_GCX_GC="shutdown")
        self.assertEqual(result["before"], ["deadbeef", "main", "obsolete"])
        self.assertEqual(result["after"], ["deadbeef", "main"])
        self.assertLess(result["elapsed"], 15)
        record = result["provenance"]
        self.assertEqual(record["binary_version"], "gcx 0.0.0-fake")
        self.assertRegex(record["binary_sha256"], "^[0-9a-f]{64}$")
        self.assertTrue(record["git"].startswith("git version"))
        self.assertNotIn(str(FAKE.parent), str(record))

    def test_gc_delayed_past_the_session_is_reported_missing(self):
        # A replay that polls only while connected would pass here and miss shutdown GC.
        with self.assertRaisesRegex(RuntimeError, r"after 2s: .*obsolete.*gc_marker=False"):
            check(FAKE, timeout=2, FAKE_GCX_GC="delayed", FAKE_GCX_GC_DELAY="1")

    def test_missing_gc_fails_after_timeout(self):
        with self.assertRaisesRegex(RuntimeError, r"after 1s: .*obsolete.*gc_marker=False"):
            check(FAKE, timeout=1, FAKE_GCX_GC="none")


@unittest.skipUnless(LIVE, "set GCX_RUN_REPLAY_TESTS=1 and GCX_TEST_BINARY to run a real gcx")
class LiveGcReplayTests(unittest.TestCase):
    def test_live_gc(self):
        result = check(Path(os.environ["GCX_TEST_BINARY"]).absolute())
        self.assertEqual(result["after"], ["deadbeef", "main"])


if __name__ == "__main__":
    unittest.main()
