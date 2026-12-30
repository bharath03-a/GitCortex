import hashlib
import io
import os
import sys
import tarfile
import tempfile
import time
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).parent))

import release_journey as journey  # noqa: E402
import release_sandbox as sandbox  # noqa: E402
import verify_release as verify  # noqa: E402

FORMULA = """
class Gitcortex < Formula
  version "1.2.3"
  if OS.mac?
    if Hardware::CPU.arm?
      url "https://example.test/releases/download/v1.2.3/gitcortex-aarch64-apple-darwin.tar.xz"
      sha256 "%s"
    end
  end
end
""" % ("a" * 64)

WORKFLOW = """
      - name: Install gcx
        run: cargo install gitcortex --version 1.2.3 --locked

      - name: Index exact PR revisions and analyze
        shell: bash
        run: |
          set -euo pipefail
          BASE_KEY="${{ github.event.pull_request.base.sha }}"
          HEAD_KEY="${{ github.event.pull_request.head.sha }}"
          gcx blast-radius > /tmp/blast-radius.md

      - name: Upload
"""


class ReportTests(unittest.TestCase):
    def report(self, *statuses):
        report = sandbox.Report(stream=io.StringIO())
        for index, status in enumerate(statuses):
            report.add(f"check-{index}", status, "why")
        return report

    def test_exit_code_distinguishes_pass_fail_and_skipped(self):
        self.assertEqual(self.report("PASS").exit_code(), 0)
        self.assertEqual(self.report("PASS", "FAIL", "SKIPPED").exit_code(), 1)
        self.assertEqual(self.report("PASS", "SKIPPED").exit_code(), 2)
        self.assertEqual(self.report().exit_code(), 1)

    def test_summary_names_skipped_and_failed_checks(self):
        summary = self.report("PASS", "FAIL", "SKIPPED").summary()
        self.assertIn("1 passed, 1 failed, 1 skipped", summary)
        self.assertIn("check-1", summary)
        self.assertIn("check-2", summary)

    def test_check_turns_exceptions_into_fail(self):
        report = self.report()

        def boom():
            raise sandbox.CheckFailed("broken")

        self.assertFalse(report.check("x", boom))
        self.assertEqual(report.results[0].status, "FAIL")
        self.assertIn("broken", report.results[0].reason)


class SandboxTests(unittest.TestCase):
    def test_environment_is_isolated_from_the_caller(self):
        outer = {
            "HOME": "/real/home",
            "GCX_STORE_PATH": "/real/store",
            "XDG_DATA_HOME": "/real/data",
            "GIT_DIR": "/real/.git",
            "CARGO_HOME": "/real/cargo",
            "PATH": "/real/home/.cargo/bin",
            "KUZU_LIBRARY_DIR": "/real/kuzu",
        }
        with tempfile.TemporaryDirectory() as root:
            env = sandbox.build_env(Path(root), [Path("/tools")], outer)
        for key in ("HOME", "TMPDIR", "CARGO_HOME", "GIT_CONFIG_GLOBAL"):
            self.assertTrue(env[key].startswith(root), key)
        self.assertNotEqual(
            env["npm_config_userconfig"], env["npm_config_globalconfig"]
        )
        for key in ("GCX_STORE_PATH", "XDG_DATA_HOME", "GIT_DIR", "KUZU_LIBRARY_DIR"):
            self.assertNotIn(key, env)
        self.assertNotIn("/real", env["PATH"])

    def test_prebuilt_kuzu_is_passed_only_on_request(self):
        with tempfile.TemporaryDirectory() as root:
            env = sandbox.build_env(
                Path(root), [], {"KUZU_LIBRARY_DIR": "/k"}, prebuilt_kuzu=True
            )
        self.assertEqual(env["KUZU_LIBRARY_DIR"], "/k")

    def test_gcx_is_found_first_by_hooks_that_prepend_cargo_bin(self):
        with tempfile.TemporaryDirectory() as root:
            sb = sandbox.Sandbox(Path(root), [])
            binary = Path(root, "built")
            binary.write_text("")
            sb.use_gcx(binary)
            link = Path(sb.env["HOME"], ".cargo/bin/gcx")
            self.assertEqual(link.resolve(), binary.resolve())

    def test_stragglers_die_and_the_exit_code_is_kept(self):
        with tempfile.TemporaryDirectory() as root:
            result = sandbox.run(
                ["sh", "-c", "sleep 30 & echo $!; exit 7"],
                Path(root),
                dict(os.environ),
                timeout=20,
            )
        self.assertEqual(result.code, 7)
        with self.assertRaises(ProcessLookupError):
            for _ in range(100):
                os.kill(int(result.out), 0)
                time.sleep(0.05)

    def test_nothing_starts_after_cleanup(self):
        self.addCleanup(sandbox._shutting_down.clear)
        sandbox.kill_all()
        with self.assertRaisesRegex(sandbox.CheckFailed, "shutting down"):
            sandbox.run(["true"], Path.cwd(), dict(os.environ))

    def test_timeout_fails_and_kills_the_process_group(self):
        with tempfile.TemporaryDirectory() as root:
            with self.assertRaisesRegex(sandbox.CheckFailed, "timed out"):
                sandbox.run(["sleep", "30"], Path(root), dict(os.environ), timeout=0.2)

    def test_missing_program_is_a_failure(self):
        with tempfile.TemporaryDirectory() as root:
            with self.assertRaises(sandbox.CheckFailed):
                sandbox.run(["no-such-program-x"], Path(root), {"PATH": ""}, timeout=5)


class ArtifactTests(unittest.TestCase):
    def test_checksum_mismatch_fails(self):
        with tempfile.TemporaryDirectory() as root:
            path = Path(root, "a")
            path.write_bytes(b"data")
            verify.verify_sha256(path, hashlib.sha256(b"data").hexdigest())
            with self.assertRaisesRegex(sandbox.CheckFailed, "sha256"):
                verify.verify_sha256(path, "0" * 64)

    def test_formula_parsing(self):
        version, assets = verify.parse_formula(FORMULA)
        self.assertEqual(version, "1.2.3")
        self.assertEqual(
            assets["gitcortex-aarch64-apple-darwin.tar.xz"][1], "a" * 64
        )

    def test_archive_with_escaping_path_is_rejected(self):
        with tempfile.TemporaryDirectory() as root:
            archive = Path(root, "bad.tar")
            with tarfile.open(archive, "w") as handle:
                handle.addfile(tarfile.TarInfo("../escape"), io.BytesIO(b""))
            with self.assertRaisesRegex(sandbox.CheckFailed, "unsafe"):
                verify.safe_extract(archive, Path(root, "out"))

    def test_packaged_lockfile_drops_registry_source_of_siblings_only(self):
        lock = (
            '[[package]]\nname = "gitcortex-core"\nversion = "1.0.0"\n'
            'source = "registry+x"\nchecksum = "abc"\n\n'
            '[[package]]\nname = "serde"\nversion = "1.0.0"\n'
            'source = "registry+x"\nchecksum = "def"\n'
        )
        out = verify.unregister_siblings(lock, {"gitcortex-core"})
        self.assertNotIn("abc", out)
        self.assertIn("def", out)
        self.assertEqual(out.count("source ="), 1)


class WorkflowTests(unittest.TestCase):
    def test_install_command_and_script_come_from_the_workflow(self):
        self.assertEqual(
            journey.workflow_install_command(WORKFLOW),
            ["cargo", "install", "gitcortex", "--version", "1.2.3", "--locked"],
        )
        script = journey.workflow_analysis_script(WORKFLOW, "aaa", "bbb", "/s/r.md")
        self.assertIn('BASE_KEY="aaa"', script)
        self.assertIn('HEAD_KEY="bbb"', script)
        self.assertIn("> /s/r.md", script)
        self.assertNotIn("Upload", script)

    def test_unknown_expression_fails(self):
        with self.assertRaises(sandbox.CheckFailed):
            journey.workflow_analysis_script(
                WORKFLOW.replace("base.sha", "base.ref"), "a", "b", "/s"
            )

    def test_viz_asset_references(self):
        html = '<script src="/assets/main.js"></script><link href="/assets/main.css">'
        self.assertEqual(
            journey.html_assets(html), ["/assets/main.css", "/assets/main.js"]
        )
        js = 'import("./CosmosCanvas.js");new Worker("/assets/viewWorker.js")'
        self.assertEqual(
            journey.script_assets(js),
            ["/assets/CosmosCanvas.js", "/assets/viewWorker.js"],
        )


if __name__ == "__main__":
    unittest.main()
