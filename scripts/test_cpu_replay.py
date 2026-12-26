import unittest

import cpu_replay


def window(daemons, proxy=0.0, child=0.0, seconds=0.25):
    return {"seconds": seconds, "own_daemon_cpu": daemons,
            "own_proxy_cpu": proxy, "reaped_children_cpu": child}


class SummaryLineTest(unittest.TestCase):
    ARCHIVED = ('body 1 rc=0 {"cpu":21.4,"peak":136,"v":10,"rv":0,"git":0,"saves":1200} '
                'load={ 9.89 10.24 8.37 }')

    def test_parses_archived_v081_line(self):
        parsed = cpu_replay.parse_summary_line(self.ARCHIVED)
        self.assertEqual(parsed["label"], "body 1")
        self.assertEqual(parsed["rc"], 0)
        self.assertEqual(parsed["fields"]["cpu"], 21.4)
        self.assertEqual(parsed["fields"]["saves"], 1200)
        self.assertEqual(parsed["load"], [9.89, 10.24, 8.37])

    def test_round_trips_archived_shape(self):
        parsed = cpu_replay.parse_summary_line(self.ARCHIVED)
        line = cpu_replay.summary_line(parsed["label"], parsed["rc"], parsed["fields"],
                                       parsed["load"])
        self.assertEqual(line, self.ARCHIVED)

    def test_latency_line_has_no_load(self):
        line = cpu_replay.summary_line("latency", 0, {"p50": 0.7, "p95": 0.9})
        self.assertEqual(line, 'latency rc=0 {"p50":0.7,"p95":0.9}')
        self.assertIsNone(cpu_replay.parse_summary_line(line)["load"])

    def test_summary_fields_round_and_rename(self):
        report = {"cpu_percent_one_core": 21.44466, "peak_rolling_second_cpu_percent_one_core":
                  135.7488, "verified_final_views": 10, "verified_reference_views": 0,
                  "git_starts": 0, "saves": 1200}
        self.assertEqual(cpu_replay.summary_fields(report),
                         {"cpu": 21.4, "peak": 136, "v": 10, "rv": 0, "git": 0, "saves": 1200})


class WindowStatsTest(unittest.TestCase):
    def test_mean_includes_proxy_and_children(self):
        stats = cpu_replay.window_stats([window([0.1, 0.1], proxy=0.05, child=0.05)] * 4)
        self.assertAlmostEqual(stats["elapsed_seconds"], 1.0)
        self.assertAlmostEqual(stats["cpu_percent_one_core"], 120.0)
        self.assertAlmostEqual(stats["own_daemon_percent_one_core"], 80.0)
        self.assertAlmostEqual(stats["reaped_children_percent_one_core"], 20.0)

    def test_peak_is_best_rolling_second(self):
        windows = [window([0.0])] * 4 + [window([0.25])] * 4 + [window([0.0])] * 2
        stats = cpu_replay.window_stats(windows)
        self.assertAlmostEqual(stats["peak_rolling_second_cpu_percent_one_core"], 100.0)
        self.assertAlmostEqual(stats["cpu_percent_one_core"], 40.0)
        self.assertEqual(stats["max_daemon_quarter"]["own_daemon_cpu"], [0.25])

    def test_short_run_falls_back_to_quarter_peak(self):
        stats = cpu_replay.window_stats([window([0.05]), window([0.1])])
        self.assertAlmostEqual(stats["peak_rolling_second_cpu_percent_one_core"], 40.0)


class PercentileTest(unittest.TestCase):
    def test_nearest_rank(self):
        values = list(range(1, 21))
        self.assertEqual(cpu_replay.percentile(values, 0.5), 10)
        self.assertEqual(cpu_replay.percentile(values, 0.95), 19)
        self.assertEqual(cpu_replay.percentile([3.0], 0.95), 3.0)


class FixtureTest(unittest.TestCase):
    def test_rename_fixture_is_flat(self):
        sources = cpu_replay.fixture_sources(100, **cpu_replay.SCENARIOS["rename"])
        self.assertEqual(len(sources), 100)
        self.assertEqual(sources["f0.rs"], "pub fn MarkerBootstrap() {}\n")
        self.assertEqual(sources["f5.rs"], "pub fn seeded_file_5() {}\n")

    def test_heavyrename_fixture_references_shared_target(self):
        sources = cpu_replay.fixture_sources(100, **cpu_replay.SCENARIOS["heavyrename"])
        self.assertIn("src/probes/f0.rs", sources)
        self.assertNotIn("f0.rs", sources)
        self.assertIn(cpu_replay.REFERENCE_TARGET, sources["f1.rs"])
        callers = [p for p, s in sources.items() if f"f1::{cpu_replay.REFERENCE_TARGET}" in s]
        self.assertEqual(len(callers), 64)
        self.assertEqual(sources["f65.rs"], "pub fn seeded_file_65() {}\n")

    def test_body_saves_end_with_symbol_marker(self):
        shape = dict(body_only=True, reference=False)
        self.assertEqual(cpu_replay.save_source(0, 3, 2, **shape),
                         "pub fn MarkerBootstrap() -> usize { 1 }\n")
        self.assertEqual(cpu_replay.save_source(2, 3, 2, **shape),
                         "pub fn MarkerActive2View2End() {}\n")

    def test_reference_saves_keep_the_call(self):
        source = cpu_replay.save_source(0, 3, 1, body_only=False, reference=True)
        self.assertEqual(source, "pub fn MarkerActive0View1End() -> usize "
                                 f"{{ crate::f1::{cpu_replay.REFERENCE_TARGET}() }}\n")


class RepeatStatsTest(unittest.TestCase):
    def test_quartiles_interpolate(self):
        self.assertEqual(cpu_replay.quartiles([1, 2, 3, 4, 5]), (2, 3, 4))
        self.assertEqual(cpu_replay.quartiles([1, 2, 3, 4]), (1.75, 2.5, 3.25))
        self.assertEqual(cpu_replay.quartiles([7.0]), (7.0, 7.0, 7.0))

    def test_tukey_outliers(self):
        self.assertEqual(cpu_replay.outlier_flags([10, 11, 12, 11, 40]),
                         [False, False, False, False, True])
        self.assertEqual(cpu_replay.outlier_flags([5, 5, 5]), [False, False, False])

    def test_scenario_stats_skip_failed_runs(self):
        runs = [{"ok": True, "ms_per_save": v} for v in (2.0, 3.0, 4.0, 3.0, 30.0)]
        runs.append({"ok": False})
        stats = cpu_replay.scenario_stats(runs)
        self.assertEqual((stats["runs"], stats["passing"]), (6, 5))
        self.assertEqual(stats["median_ms_per_save"], 3.0)
        self.assertEqual(stats["iqr_ms_per_save"], 1.0)
        self.assertEqual([o["ms_per_save"] for o in stats["outliers"]], [30.0])

    def test_scenario_stats_with_no_passing_runs(self):
        self.assertEqual(cpu_replay.scenario_stats([{"ok": False}]), {"runs": 1, "passing": 0})

    def test_summary_fields_add_ms_per_save_when_present(self):
        report = {"cpu_percent_one_core": 20.0, "peak_rolling_second_cpu_percent_one_core": 100,
                  "verified_final_views": 10, "verified_reference_views": 0, "git_starts": 0,
                  "saves": 1200, "cpu_ms_per_save": 5.4321}
        self.assertEqual(cpu_replay.summary_fields(report)["ms"], 5.43)


class ResolveIndexTest(unittest.TestCase):
    FULL = {"state": "ready", "branch": "main", "working_tree_verified": True}

    def test_full_ready_block_is_remembered(self):
        self.assertEqual(cpu_replay.resolve_index(self.FULL, None), (self.FULL, self.FULL))

    def test_compact_block_expands_to_last_full(self):
        compact = {"state": "ready", "unchanged": True, "branch": "main"}
        self.assertEqual(cpu_replay.resolve_index(compact, self.FULL), (self.FULL, self.FULL))

    def test_compact_block_without_history_fails(self):
        with self.assertRaises(RuntimeError):
            cpu_replay.resolve_index({"state": "ready", "unchanged": True}, None)

    def test_non_ready_block_resets_memo(self):
        pending = {"state": "indexing"}
        self.assertEqual(cpu_replay.resolve_index(pending, self.FULL), (pending, None))


class EnvTest(unittest.TestCase):
    def test_store_cache_and_home_stay_under_root(self):
        from pathlib import Path
        root = Path("/disposable")
        env = cpu_replay.isolated_env(root)
        self.assertEqual(env["GCX_STORE_PATH"], "/disposable/store")
        self.assertEqual(env["GCX_CACHE_PATH"], "/disposable/cache")
        self.assertEqual(env["HOME"], "/disposable")
        self.assertFalse(any(k.startswith("XDG_") for k in env))


if __name__ == "__main__":
    unittest.main()
