"""Self-tests for replay_provenance.py."""
import hashlib
from pathlib import Path
import sys
import tempfile
import unittest

import replay_provenance


class ProvenanceTests(unittest.TestCase):
    def test_sha256_matches_hashlib(self):
        with tempfile.TemporaryDirectory() as folder:
            path = Path(folder) / "blob"
            path.write_bytes(b"x" * 3_000_000)
            self.assertEqual(replay_provenance.sha256_file(path),
                             hashlib.sha256(path.read_bytes()).hexdigest())

    def test_missing_or_failing_tool_is_unavailable(self):
        self.assertEqual(replay_provenance.tool_version(["/nonexistent/tool", "-v"]), "unavailable")
        self.assertEqual(replay_provenance.tool_version([sys.executable, "-c", "raise SystemExit(3)"]),
                         "unavailable")

    def test_tool_version_takes_first_line(self):
        command = [sys.executable, "-c", "print('tool 1.2');print('extra')"]
        self.assertEqual(replay_provenance.tool_version(command), "tool 1.2")

    def test_revision_outside_git_is_unavailable(self):
        with tempfile.TemporaryDirectory() as folder:
            self.assertEqual(replay_provenance.script_revision(Path(folder)), "unavailable")

    def test_revision_inside_checkout_is_a_commit(self):
        self.assertRegex(replay_provenance.script_revision(), r"^[0-9a-f]{40}(-dirty)?$")

    def test_record_has_no_absolute_paths(self):
        record = replay_provenance.provenance(Path(sys.executable), tools=[("py", [sys.executable, "-V"])])
        self.assertEqual(set(record) - {"py"}, {"revision", "platform", "python", "git",
                                                "binary_sha256", "binary_version"})
        self.assertNotIn(str(Path.home()), str(record))


if __name__ == "__main__":
    unittest.main()
