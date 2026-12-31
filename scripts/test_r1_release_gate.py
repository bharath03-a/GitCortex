import copy
import importlib.util
import io
import json
from pathlib import Path
import tempfile
import subprocess
import re
import shutil
import sys
import unittest
from contextlib import redirect_stdout


spec = importlib.util.spec_from_file_location("r1_release_gate", Path(__file__).with_name("r1_release_gate.py"))
gate = importlib.util.module_from_spec(spec)
spec.loader.exec_module(gate)

sys.path.insert(0, str(Path(__file__).resolve().parent.parent / "tools/agent-bench"))
import r1_normalize  # noqa: E402


class ReleaseGateTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name)
        (self.root / "suite.toml").write_text('suite="fixture"\n[[repos]]\nname="fixture"\ncommit="' + 'd' * 40 + '"\n[[tasks]]\nid="task"\n')
        (self.root / "gcx").write_bytes(b"fixture candidate")
        competitors = {name: {"url": url, "commit": "e" * 40, "install_command": "fixture-install", "runtime_versions": {"runtime": "fixture-version"}}
                       for name, url in gate.COMPETITOR_URLS.items()}
        (self.root / "competitors.json").write_text(json.dumps(competitors))
        self.manifest = {"candidate_commit": "a" * 40, "binary_sha256": gate.sha256(self.root / "gcx"),
                         "suite_sha256": gate.sha256(self.root / "suite.toml"),
                         "suite_path": "suite.toml", "binary_path": "gcx",
                         "source_tree_sha256": "f" * 64,
                         "competitors_path": "competitors.json", "competitors_sha256": gate.sha256(self.root / "competitors.json"),
                         "required_lanes": ["retrieval", "codex-graph-cli", "claude-code-mcp", "graphify", "codegraph"],
                         "results": [], "claims": []}
        for lane in self.manifest["required_lanes"]:
            path = self.root / (lane + ".json")
            raw = self.root / (lane + ".jsonl")
            raw.write_text('{"type":"fixture"}\n')
            data = {"id": lane + "-candidate", "lane": lane,
                    "candidate_commit": "a" * 40, "binary_sha256": self.manifest["binary_sha256"],
                    "suite_sha256": self.manifest["suite_sha256"], "repo_commits": {"fixture": "d" * 40},
                    "client": {"codex-graph-cli":"codex", "claude-code-mcp":"claude"}.get(lane, "none"),
                    "model": "none" if lane == "retrieval" else "pinned-model",
                    "rounds": 1 if lane == "retrieval" else 3, "cache_state": "warm-index",
                    "tasks": [{"id": "task", "valid": True, "quality_non_inferior": True,
                               "samples": [{"round": n, "valid": True, "quality_non_inferior": True,
                                            "gcx_quality_score": 1.0, "baseline_quality_score": 1.0}
                                           for n in range(1, 2 if lane == "retrieval" else 4)]}],
                    "relevance_non_inferior": True,
                    "artifacts": [{"path": raw.name, "sha256": gate.sha256(raw)}]}
            if lane in competitors:
                data["competitor"] = competitors[lane]
            path.write_text(json.dumps(data))
            self.manifest["results"].append({"path": path.name, "sha256": gate.sha256(path)})

    def check(self, dirty=False, versions=None):
        return gate.validate(self.root, self.manifest, versions or {"cargo": "0.8.0", "npm": "0.8.0"}, dirty)

    def mutate(self, lane, change):
        entry = self.manifest["results"][lane]
        path = self.root / entry["path"]
        data = json.loads(path.read_text())
        change(data)
        path.write_text(json.dumps(data))
        entry["sha256"] = gate.sha256(path)

    def test_valid_evidence(self):
        self.assertEqual(self.check(), [])

    def test_missing_file_or_lane(self):
        (self.root / self.manifest["results"][0]["path"]).unlink()
        self.assertTrue(self.check())
        self.manifest["results"] = []
        self.assertTrue(self.check())

    def test_every_provenance_field_is_required(self):
        original = copy.deepcopy(self.manifest)
        original_data = (self.root / self.manifest["results"][1]["path"]).read_text()
        for field in ["binary_sha256", "suite_sha256", "candidate_commit", "repo_commits", "client", "model", "rounds", "cache_state"]:
            with self.subTest(field=field):
                self.manifest = copy.deepcopy(original)
                (self.root / self.manifest["results"][1]["path"]).write_text(original_data)
                self.mutate(1, lambda d: d.pop(field, None))
                self.assertTrue(self.check())

    def scores(self, lane, gcx, baseline, non_inferior):
        def change(d):
            for sample, g, b, ok in zip(d["tasks"][0]["samples"], gcx, baseline, non_inferior):
                sample.update(gcx_quality_score=g, baseline_quality_score=b, quality_non_inferior=ok)
            d["tasks"][0]["quality_non_inferior"] = all(non_inferior)
        self.mutate(lane, change)

    def test_gains_in_other_rounds_do_not_pay_for_a_large_loss(self):
        self.scores(2, [1.0, 0.0, 1.0], [0.5, 0.5, 0.5], [True, False, True])
        self.assert_only_the_loss(self.check(), "0.1667", "0.0000")

    def test_native_lane_loss_far_above_the_limit_fails(self):
        self.scores(2, [1.0, 0.5, 1.0], [1.0, 1.0, 1.0], [True, False, True])
        self.assertTrue(any("gross quality loss" in e for e in self.check()))

    def test_native_task_regressed_in_every_round_fails(self):
        self.scores(1, [0.9, 0.9, 0.9], [1.0, 1.0, 1.0], [False, False, False])
        self.assertTrue(any("task/" in e or "/task:" in e for e in self.check()))

    def native_tasks(self, lane, per_task):
        """Give every result len(per_task) tasks; `lane` gets the (gcx, baseline) round scores."""
        ids = ["task"] + [f"task{n}" for n in range(2, len(per_task) + 1)]
        path = self.root / "suite.toml"
        path.write_text(path.read_text() + "".join(f'\n[[tasks]]\nid="{i}"\n' for i in ids[1:]))
        self.manifest["suite_sha256"] = gate.sha256(path)

        def tasks_for(data, scored):
            data["suite_sha256"] = self.manifest["suite_sha256"]
            template = data["tasks"][0]
            data["tasks"] = []
            for task_id, (gcx, baseline) in zip(ids, per_task):
                task = copy.deepcopy(template)
                task["id"] = task_id
                if scored:
                    for sample, g, b in zip(task["samples"], gcx, baseline):
                        sample.update(gcx_quality_score=g, baseline_quality_score=b, quality_non_inferior=g >= b)
                    task["quality_non_inferior"] = all(s["quality_non_inferior"] for s in task["samples"])
                data["tasks"].append(task)
        for index in range(len(self.manifest["results"])):
            self.mutate(index, lambda d, i=index: tasks_for(d, i == lane))

    GAIN = ([1.0, 1.0, 1.0], [0.0, 0.0, 0.0])

    def test_single_task_collapse_is_not_masked_by_gains_elsewhere(self):
        self.native_tasks(2, [([0.0, 0.0, 1.0], [1.0, 1.0, 1.0]), self.GAIN, self.GAIN])
        errors = self.check()
        self.assertTrue(any("/task:" in e and "mean gcx quality" in e for e in errors), errors)

    def test_majority_of_rounds_regressed_with_one_tie_fails(self):
        # The lane mean holds and the task is above the floor; only the per-round majority catches it.
        self.native_tasks(2, [([0.54, 0.54, 1.0], [0.6, 0.6, 1.0]), self.GAIN, self.GAIN])
        errors = self.check()
        self.assertTrue(any("/task:" in e and "majority" in e for e in errors), errors)
        self.assertFalse(any("gross quality loss" in e or "mean gcx" in e for e in errors), errors)

    TIED = ([1.0, 1.0, 1.0], [1.0, 1.0, 1.0])
    ONE_LOSS = ([0.5, 1.0, 1.0], [1.0, 1.0, 1.0])

    # The baseline alone varies between rounds: it loses 0.5 to itself over the three samples.
    UNSTEADY = ([1.0, 1.0, 1.0], [1.0, 0.5, 1.0])

    def assert_only_the_loss(self, errors, loss, allowed):
        self.assertEqual(len(errors), 1, errors)
        self.assertIn(f"claude-code-mcp-candidate: gcx gross quality loss {loss} per sample above {allowed}, "
                      "the loss of the baseline against itself", errors[0])

    def test_chance_loss_sums_the_mean_loss_between_different_rounds(self):
        for rounds, expected in [([1.0, 1.0, 1.0], 0.0), ([1.0, 0.5, 1.0], 0.5), ([0.0, 1.0, 0.0], 1.0),
                                 ([1.0, 0.5, 0.0], 1.0), ([1.0, 1.0, 0.0, 0.0], 4 / 3), ([0.0, 1.0], 1.0), ([1.0], 0.0), ([], 0.0)]:
            with self.subTest(rounds=rounds):
                self.assertAlmostEqual(gate.chance_loss(rounds), expected)

    def test_loss_equal_to_the_chance_loss_passes(self):
        self.native_tasks(2, [self.ONE_LOSS] * 4 + [self.UNSTEADY] * 4 + [self.TIED] * 27)
        self.assertEqual(self.check(), [])

    def test_equal_losses_pass_despite_rounding(self):
        self.native_tasks(2, [([0.7, 1.0, 1.0], [0.8, 0.8, 0.8]), ([0.6, 1.0, 1.0], [0.8, 0.8, 0.8]), ([1.0, 1.0, 1.0], [0.7, 1.0, 1.0])])
        self.assertEqual(self.check(), [])

    def test_loss_above_the_chance_loss_fails(self):
        self.native_tasks(2, [self.ONE_LOSS] * 5 + [self.UNSTEADY] * 4 + [self.TIED] * 26)
        self.assert_only_the_loss(self.check(), "0.0238", "0.0190")

    def test_a_steady_baseline_allows_no_loss(self):
        self.native_tasks(2, [self.ONE_LOSS] + [self.TIED] * 34)
        self.assert_only_the_loss(self.check(), "0.0048", "0.0000")

    def test_an_unsteady_gcx_arm_does_not_raise_the_limit(self):
        self.native_tasks(2, [self.ONE_LOSS] * 2 + [([1.0, 0.5, 1.0], [0.5, 0.5, 0.5])] * 33)
        self.assert_only_the_loss(self.check(), "0.0095", "0.0000")

    def test_gains_elsewhere_do_not_pay_for_a_missed_round_in_17_tasks(self):
        missed_round = ([0.0, 1.0, 1.0], [1.0, 1.0, 1.0])
        self.native_tasks(2, [missed_round] * 17 + [self.GAIN] * 18)  # gcx mean 0.838, baseline 0.486
        self.assert_only_the_loss(self.check(), "0.1619", "0.0000")

    def test_two_of_three_lower_rounds_fail_even_when_the_lane_holds(self):
        self.native_tasks(2, [([0.999, 0.999, 1.0], [1.0, 1.0, 1.0]), self.UNSTEADY])
        errors = self.check()
        self.assertEqual(len(errors), 1, errors)
        self.assertIn("/task: gcx not below baseline in only 1/3 rounds", errors[0])

    def test_every_lower_native_sample_is_listed(self):
        self.scores(1, [0.5, 1.0, 1.0], [1.0, 1.0, 0.5], [False, True, True])
        self.scores(2, [1.0, 1.0, 0.999], [1.0, 1.0, 1.0], [True, True, False])
        outcome = gate.outcome(self.root, self.manifest, ["kept"])
        self.assertEqual(outcome["ready"], False)
        self.assertEqual(outcome["errors"], ["kept"])
        self.assertEqual(outcome["lower_samples"], [
            {"result_id": "codex-graph-cli-candidate", "task_id": "task", "round": 1, "gcx": 0.5, "baseline": 1.0},
            {"result_id": "claude-code-mcp-candidate", "task_id": "task", "round": 3, "gcx": 0.999, "baseline": 1.0}])

    def test_only_native_lanes_are_listed_and_listing_does_not_fail_the_gate(self):
        self.scores(2, [0.97, 1.0, 1.0], [1.0, 0.5, 1.0], [False, True, True])
        self.scores(3, [0.5, 1.0, 1.0], [1.0, 1.0, 1.0], [False, True, True])
        outcome = gate.outcome(self.root, self.manifest, self.check())
        self.assertTrue(outcome["ready"], outcome["errors"])
        self.assertEqual([s["result_id"] for s in outcome["lower_samples"]], ["claude-code-mcp-candidate"])

    def test_listing_reads_each_result_once_and_only_checksummed_files_inside_the_root(self):
        self.scores(2, [0.5, 1.0, 1.0], [1.0, 1.0, 1.0], [False, True, True])
        entry = self.manifest["results"][2]
        self.manifest["results"].append(dict(entry))
        self.assertEqual(len(gate.lower_samples(self.root, self.manifest)), 1)
        self.manifest["results"] = [dict(entry, sha256="f" * 64)]
        self.assertEqual(gate.lower_samples(self.root, self.manifest), [])
        inner = self.root / "inner"
        inner.mkdir()
        self.manifest["results"] = [dict(entry, path="../" + entry["path"])]  # real file, matching checksum
        self.assertEqual(gate.lower_samples(inner, self.manifest), [])

    def test_listing_skips_an_id_already_used_by_a_non_native_result(self):
        self.scores(2, [0.5, 1.0, 1.0], [1.0, 1.0, 1.0], [False, True, True])
        self.mutate(0, lambda d: d.update(id="claude-code-mcp-candidate"))
        self.assertEqual(gate.lower_samples(self.root, self.manifest), [])

    def test_listing_lower_samples_survives_broken_evidence(self):
        self.mutate(1, lambda d: d.update(tasks=[None, {"id": "task", "samples": [None, {"round": 1}]}]))
        (self.root / self.manifest["results"][2]["path"]).unlink()
        self.assertEqual(gate.outcome(self.root, self.manifest, [])["lower_samples"], [])
        self.assertEqual(gate.outcome(self.root, {"results": None}, [])["lower_samples"], [])

    def test_flag_disagreeing_with_scores_fails(self):
        self.scores(2, [1.0, 1.0, 1.0], [0.5, 1.0, 1.0], [False, True, True])
        errors = self.check()
        self.assertTrue(any("disagrees" in e for e in errors), errors)

    def test_out_of_range_scores_fail(self):
        for gcx, baseline in [(1.5, 1.0), (1.0, -0.1)]:
            with self.subTest(gcx=gcx, baseline=baseline):
                self.setUp()
                self.scores(2, [gcx, 1.0, 1.0], [baseline, 1.0, 1.0], [gcx >= baseline, True, True])
                errors = self.check()
                self.assertTrue(any("[0, 1]" in e for e in errors), errors)

    def test_healthy_multi_task_native_lane_passes(self):
        self.native_tasks(2, [([1.0, 0.95, 1.0], [1.0, 1.0, 0.5]), ([0.97, 1.0, 1.0], [1.0, 1.0, 1.0]), self.GAIN])
        self.assertEqual(self.check(), [])

    def test_native_samples_without_scores_fail_closed(self):
        self.mutate(2, lambda d: d["tasks"][0]["samples"][0].pop("gcx_quality_score"))
        self.assertTrue(any("quality scores" in e for e in self.check()))

    def test_retrieval_lane_stays_strict_per_sample(self):
        self.scores(0, [0.5], [1.0], [False])
        self.assertTrue(self.check())

    def test_invalid_task_quality_and_rounds(self):
        self.mutate(0, lambda d: d["tasks"][0].update(valid=False))
        self.assertTrue(self.check())
        self.mutate(0, lambda d: d["tasks"][0].update(valid=True, quality_non_inferior=False))
        self.assertTrue(self.check())
        self.mutate(1, lambda d: d.update(rounds=1))
        self.assertTrue(self.check())

    def test_claim_requires_matching_result_and_task(self):
        self.manifest["claims"] = [{"id": "claim", "result_id": "absent", "task_ids": ["task"]}]
        self.assertTrue(self.check())
        self.manifest["claims"][0]["result_id"] = "retrieval-candidate"
        self.assertEqual(self.check(), [])
        self.manifest["claims"][0]["task_ids"] = ["invented"]
        self.assertTrue(self.check())

    def test_version_mismatch_and_dirty_worktree(self):
        self.assertTrue(self.check(versions={"cargo": "0.8.0", "npm": "0.7.6"}))
        self.assertTrue(self.check(dirty=True))

    def test_hash_tampering_and_path_escape(self):
        entry = self.manifest["results"][0]
        entry["sha256"] = "e" * 64
        self.assertTrue(self.check())
        entry["path"] = "../outside.json"
        self.assertTrue(self.check())

    def test_no_empty_or_duplicate_evidence(self):
        self.mutate(0, lambda d: d.update(tasks=[]))
        self.assertTrue(self.check())

    def test_raw_evidence_required_and_checksummed(self):
        self.mutate(0, lambda d: d.pop("artifacts"))
        self.assertTrue(self.check())

    def test_cannot_remove_lanes_or_task_samples(self):
        self.manifest["required_lanes"] = ["retrieval"]
        self.assertTrue(self.check())
        self.mutate(1, lambda d: d["tasks"][0].update(samples=[]))
        self.assertTrue(self.check())

    def test_pinned_inputs_and_repository_identity(self):
        self.mutate(0, lambda d: d.update(repo_commits={"fixture": "e" * 40}))
        self.assertTrue(self.check())

    def test_competitor_losses_are_retained_and_unpinned_tools_fail(self):
        self.mutate(3, lambda d: d["tasks"][0].update(quality_non_inferior=False, outcome="loss"))
        self.assertEqual(self.check(), [])
        self.mutate(3, lambda d: d.pop("competitor"))
        self.assertTrue(self.check())

    def test_excessive_rounds_and_malformed_claim_fail_closed(self):
        self.mutate(1, lambda d: d.update(rounds=10**20))
        self.manifest["claims"] = [{"result_id": {}, "task_ids": ["task"]}]
        self.assertTrue(self.check())

    def test_package_inventory_and_cargo_dependency_requirements(self):
        source = Path(__file__).resolve().parent.parent
        paths = [Path("Cargo.toml"), Path("Cargo.lock"), Path("python/src/gitcortex/__init__.py")]
        paths += [path.relative_to(source) for path in (source / "crates").glob("*/Cargo.toml")]
        paths += [path.relative_to(source) for path in (source / "npm/packages").glob("*/package.json")]
        for path in paths:
            (self.root / path).parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(source / path, self.root / path)
        versions = gate.package_versions(self.root)
        self.assertTrue(versions)
        cargo = self.root / "Cargo.toml"
        original = cargo.read_text()
        mutated = re.sub(r'(gitcortex-core\b.*version = )"[^"]+"', r'\1"0.0"', original)
        self.assertNotEqual(mutated, original)
        cargo.write_text(mutated)
        with self.assertRaises(ValueError):
            gate.package_versions(self.root)
        cargo.write_text(original)
        (self.root / "npm/packages/gitcortex-linux-arm64/package.json").unlink()
        with self.assertRaises(OSError):
            gate.package_versions(self.root)

    def test_source_tree_identity_survives_squash_but_detects_code_changes(self):
        def git(*args):
            return subprocess.run(["git", *args], cwd=self.root, check=True, capture_output=True, text=True).stdout.strip()
        git("init", "-b", "candidate")
        (self.root / "app.py").write_text("print('candidate')\n")
        git("add", "app.py")
        git("-c", "user.name=Test", "-c", "user.email=t@t", "commit", "-m", "candidate")
        candidate = gate.source_tree_hash(self.root)
        git("checkout", "--orphan", "squashed")
        git("-c", "user.name=Test", "-c", "user.email=t@t", "commit", "-m", "squashed")
        self.assertEqual(gate.source_tree_hash(self.root), candidate)
        (self.root / "docs").mkdir()
        (self.root / "docs/report.md").write_text("evidence")
        git("add", "docs/report.md")
        git("-c", "user.name=Test", "-c", "user.email=t@t", "commit", "-m", "evidence")
        self.assertEqual(gate.source_tree_hash(self.root), candidate)
        (self.root / "app.py").write_text("print('changed')\n")
        git("add", "app.py")
        git("-c", "user.name=Test", "-c", "user.email=t@t", "commit", "-m", "changed")
        self.assertNotEqual(gate.source_tree_hash(self.root), candidate)

    def test_suite_input_hash_change_fails(self):
        self.assertEqual(self.check(), [])
        (self.root / "suite.toml").write_text("changed suite")
        self.assertTrue(self.check())

    def test_raw_artifact_checksum_mismatch_fails(self):
        self.mutate(1, lambda d: d["artifacts"][0].update(sha256="f" * 64))
        self.assertTrue(self.check())

    def test_duplicate_result_ids_fail(self):
        self.manifest["results"].append(self.manifest["results"][1])
        self.assertTrue(self.check())

    def test_native_lane_needs_three_rounds(self):
        self.mutate(1, lambda d: d.update(rounds=1))
        self.assertTrue(self.check())

    def test_native_identity_cannot_be_none(self):
        self.mutate(1, lambda d: d.update(model="none"))
        self.assertTrue(self.check())

    def test_malformed_native_model_fails_without_exception(self):
        self.mutate(1, lambda d: d.update(model={"unexpected":"object"}))
        self.assertTrue(self.check())

    def test_empty_competitor_runtime_is_not_a_pin(self):
        path = self.root / "competitors.json"
        pins = json.loads(path.read_text())
        pins["graphify"]["runtime_versions"] = {"python":""}
        path.write_text(json.dumps(pins))
        self.manifest["competitors_sha256"] = gate.sha256(path)
        self.mutate(3, lambda d: d.update(competitor=pins["graphify"]))
        self.assertTrue(self.check())

    def test_malformed_claim_fails_without_other_errors(self):
        self.manifest["claims"] = [{"id": "claim", "result_id": {}, "task_ids": ["task"]}]
        self.assertTrue(self.check())

    def test_competitor_unsupported_is_accounted_for_and_excluded_from_claims(self):
        path = self.root / "suite.toml"
        path.write_text(path.read_text() + '\n[[tasks]]\nid="task2"\n')
        self.manifest["suite_sha256"] = gate.sha256(path)
        for index in range(len(self.manifest["results"])):
            def add_task(data):
                data["suite_sha256"] = self.manifest["suite_sha256"]
                task = copy.deepcopy(data["tasks"][0])
                task["id"] = "task2"
                data["tasks"].append(task)
            self.mutate(index, add_task)
        self.mutate(3, lambda d: d["tasks"][1].update(outcome="unsupported", reason="No documented counterpart", valid=False, samples=[]))
        self.assertEqual(self.check(), [])
        self.manifest["claims"] = [{"id":"bad", "result_id":"graphify-candidate", "task_ids":["task2"]}]
        self.assertTrue(self.check())


    def substitute_agy(self, **overrides):
        index = self.manifest["required_lanes"].index("codex-graph-cli")
        self.manifest["required_lanes"][index] = "agy-mcp"
        self.manifest["lane_substitutions"] = {"codex-graph-cli": {"lane": "agy-mcp", "reason": "Codex CLI unavailable for this release"}}
        def to_agy(data):
            data.update(id="agy-mcp-candidate", lane="agy-mcp", client="agy")
            data.update(overrides)
        self.mutate(1, to_agy)

    def test_declared_agy_lane_substitutes_for_codex(self):
        self.substitute_agy()
        self.assertEqual(self.check(), [])

    def test_agy_lane_without_declaration_does_not_replace_codex(self):
        self.substitute_agy()
        del self.manifest["lane_substitutions"]
        self.assertTrue(self.check())

    def test_substitution_requires_reason_and_allowed_lane(self):
        self.substitute_agy()
        self.manifest["lane_substitutions"]["codex-graph-cli"]["reason"] = " "
        self.assertTrue(self.check())
        self.manifest["lane_substitutions"] = {"codex-graph-cli": "agy-mcp"}
        self.assertTrue(self.check())
        self.manifest["lane_substitutions"] = {"codex-graph-cli": {"lane": "claude-code-mcp", "reason": "x"}}
        self.assertTrue(self.check())
        self.manifest["lane_substitutions"] = {"claude-code-mcp": {"lane": "agy-mcp", "reason": "x"}}
        self.assertTrue(self.check())

    def test_declared_substitute_lane_must_be_present(self):
        self.substitute_agy()
        self.manifest["results"].pop(1)
        self.assertTrue(self.check())

    def test_substitute_lane_stays_strict(self):
        for change in [{"client": "codex"}, {"model": "none"}, {"rounds": 1}]:
            with self.subTest(change=change):
                self.setUp()
                self.substitute_agy(**change)
                self.assertTrue(self.check())


class NormalizedNativeLaneTests(unittest.TestCase):
    """Raw agent traces through r1_normalize and then the gate."""

    LANE = 2  # claude-code-mcp
    FILES = [f"f{n}.go" for n in range(10)]

    def setUp(self):
        self.fixture = ReleaseGateTests("test_valid_evidence")
        self.fixture.setUp()
        self.addCleanup(self.fixture.doCleanups)
        self.root = self.fixture.root
        suite = self.root / "suite.toml"
        suite.write_text('suite = "fixture"\nversion = 1\n[[repos]]\nname = "fixture"\nurl = "https://example.invalid/fixture"\n'
                         f'commit = "{"d" * 40}"\n[[tasks]]\nid = "task"\nrepo = "fixture"\naction = "callers"\n'
                         f'query = "pkg.Thing"\nrequired = {json.dumps(self.FILES)}\n')
        self.fixture.manifest["suite_sha256"] = gate.sha256(suite)
        for index in range(len(self.fixture.manifest["results"])):
            self.fixture.mutate(index, lambda d: d.update(suite_sha256=self.fixture.manifest["suite_sha256"]))

    def arm(self, found, calls, **overrides):
        return {"total_tokens": 15, "uncached_tokens": 15, "commands": 1, "gcx_calls": calls, "gcx_errors": 0,
                "answer": "answer " + " ".join(self.FILES[:found]), "error_messages": [], **overrides}

    def check(self, gcx, baseline, gcx_arm=None, baseline_arm=None):
        """gcx, baseline: required files named per round, out of 10. Arm overrides apply to round 1."""
        manifest = self.fixture.manifest
        rows = [{"type": "meta", "lane": "claude-code-mcp", "client": "claude", "client_version": "x", "model": "haiku",
                 "suite_sha256": manifest["suite_sha256"], "gcx_sha256": manifest["binary_sha256"],
                 "repo_commits": {"fixture": "d" * 40}}]
        for n, (g, b) in enumerate(zip(gcx, baseline), 1):
            rows.append({"type": "sample", "task_id": "task", "repo": "fixture", "action": "callers", "round": n,
                         "baseline": self.arm(b, 0, **((baseline_arm or {}) if n == 1 else {})),
                         "gcx": self.arm(g, 1, **((gcx_arm or {}) if n == 1 else {})),
                         "token_ratio": 1.0, "uncached_token_ratio": 1.0})
        trace = self.root / "native.jsonl"
        trace.write_text("".join(json.dumps(row) + "\n" for row in rows))
        entry = manifest["results"][self.LANE]
        with redirect_stdout(io.StringIO()):
            code = r1_normalize.main(["native", "--trace", str(trace), "--id", "claude-code-mcp-candidate",
                                      "--candidate-commit", "a" * 40, "--suite", str(self.root / "suite.toml"),
                                      "--root", str(self.root), "--out", str(self.root / entry["path"])])
        self.assertEqual(code, 0)
        entry["sha256"] = gate.sha256(self.root / entry["path"])
        return self.fixture.check()

    def assert_only(self, errors, *fragments):
        self.assertEqual(len(errors), len(fragments), errors)
        for error, fragment in zip(errors, fragments):
            self.assertIn(fragment, error)

    def test_one_sample_slightly_below_baseline_passes(self):
        self.assertEqual(self.check([9, 10, 10, 10, 10, 10], [10, 10, 9, 10, 10, 10]), [])

    def test_gross_loss_above_the_chance_loss_fails(self):
        self.assert_only(self.check([9, 10, 10], [10, 10, 10]), "candidate: gcx gross quality loss 0.0333")

    def test_loss_in_majority_of_rounds_fails(self):
        self.assert_only(self.check([9, 9, 10], [10, 10, 10]), "not below baseline in only 1/3 rounds",
                         "candidate: gcx gross quality loss 0.0667")

    def test_errored_arm_fails(self):
        for arm in ["gcx_arm", "baseline_arm"]:
            for change in [{"error_messages": ["network"]}, {"total_tokens": 0}, {"answer": ""}]:
                with self.subTest(arm=arm, change=change):
                    errors = self.check([10, 10, 10], [10, 10, 10], **{arm: change})
                    self.assertIn("claude-code-mcp-candidate/task: invalid or quality regression", errors)
                    self.assertIn("claude-code-mcp-candidate/task: duplicate, invalid, or regressed round", errors)

    def test_wrong_gcx_call_count_fails(self):
        for arm, change in [("gcx_arm", {"gcx_calls": 2}), ("gcx_arm", {"gcx_errors": 1}), ("baseline_arm", {"gcx_calls": 1})]:
            with self.subTest(arm=arm, change=change):
                errors = self.check([10, 10, 10], [10, 10, 10], **{arm: change})
                self.assertTrue(any("invalid" in e for e in errors), errors)

    def test_task_below_quality_floor_fails_even_when_baseline_is_no_better(self):
        self.assert_only(self.check([4, 4, 4], [4, 4, 4]), "/task: mean gcx quality 0.400 below the floor 0.5",
                         "/task: gcx at or above the floor 0.5 in only 0/3 rounds")

    def test_task_at_quality_floor_passes(self):
        self.assertEqual(self.check([5, 5, 5], [5, 5, 5]), [])

    def test_one_sample_below_quality_floor_passes_when_task_mean_holds(self):
        self.assertEqual(self.check([4, 10, 10], [4, 10, 10]), [])

    def test_majority_of_rounds_below_quality_floor_fails_despite_task_mean(self):
        self.assert_only(self.check([4, 4, 7], [4, 4, 7]), "/task: gcx at or above the floor 0.5 in only 1/3 rounds")

    def test_blank_answer_is_an_error(self):
        for arm in ["gcx_arm", "baseline_arm"]:
            with self.subTest(arm=arm):
                errors = self.check([10, 10, 10], [10, 10, 10], **{arm: {"answer": " \n"}})
                self.assertTrue(any("invalid" in e for e in errors), errors)

    def test_claim_cannot_cite_a_task_with_a_lower_sample(self):
        self.fixture.manifest["claims"] = [{"id": "claim", "result_id": "claude-code-mcp-candidate", "task_ids": ["task"]}]
        self.assert_only(self.check([9, 10, 10, 10, 10, 10], [10, 10, 9, 10, 10, 10]), "claim claim: matching result")
        self.assertEqual(self.check([10, 10, 10], [10, 10, 9]), [])


if __name__ == "__main__":
    unittest.main()
