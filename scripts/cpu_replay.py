"""Measure daemon CPU across linked worktrees during synchronized save bursts.

Reproduces the cpu-10wt evidence: N linked worktrees of a synthetic Rust repository,
one `gcx serve` session (and daemon) each, every worktree saving its probe file four
times per second. Scenarios:

  body         body-only edits, with a final symbol marker
  rename       a new symbol name on every save
  heavyrename  renames of a nested probe that calls into a shared target, with 63
               other files referencing that target; final views must resolve the call
  latency      quiet edit-to-verified-query latency, one save at a time

`suite` runs the archived sequence and writes one JSON per run plus summary.log.
macOS only (rusage_info_v2). Stores, caches and HOME live under a disposable folder.
"""
import argparse
import ctypes
import itertools
import json
import math
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time

from idle_replay import POLL_INTERVAL, classify, daemon_owners, request
from replay_provenance import provenance

REFERENCE_TARGET = "gcx_profile_shared_target"
REFERENCE_FILES = range(2, 65)
CADENCE = 0.25
BOOTSTRAP_TIMEOUT = 120
FINAL_VIEW_TIMEOUT = 25
LATENCY_TIMEOUT = 20
LATENCY_POLL = 0.05
SETTLE_SECONDS = 5
SCENARIOS = {
    "body": dict(body_only=True, nested=False, reference=False),
    "rename": dict(body_only=False, nested=False, reference=False),
    "heavyrename": dict(body_only=False, nested=True, reference=True),
}
SUITE = (("body", 1), ("rename", 1), ("body", 2), ("rename", 2), ("heavyrename", 1))


def percentile(values, fraction):
    """Nearest-rank percentile of a non-empty sequence."""
    ordered = sorted(values)
    return ordered[math.ceil(fraction * len(ordered)) - 1]


def reference_call(reference):
    return f"crate::f1::{REFERENCE_TARGET}()" if reference else "0"


def probe_path(nested):
    return "src/probes/f0.rs" if nested else "f0.rs"


def fixture_sources(file_count, body_only, nested, reference):
    """Relative path -> source for the seeded commit."""
    call = reference_call(reference)
    sources = {}
    for i in range(file_count):
        name = "MarkerBootstrap" if i == 0 else f"seeded_file_{i}"
        source = f"pub fn {name}() {{}}\n"
        if i == 0 and (body_only or reference):
            source = f"pub fn {name}() -> usize {{ {call} }}\n"
        if reference and i == 1:
            source = f"pub fn {REFERENCE_TARGET}() -> usize {{ 7 }}\n"
        elif reference and i in REFERENCE_FILES:
            source = f"pub fn {name}() -> usize {{ {call} }}\n"
        sources[probe_path(nested) if i == 0 else f"f{i}.rs"] = source
    return sources


def marker(step, view):
    return f"MarkerActive{step}View{view}End"


def save_source(step, steps, view, body_only, reference):
    """Probe contents for one save. The last body-only step writes a symbol marker."""
    call = reference_call(reference)
    if body_only and step < steps - 1:
        value = f"{call} + {step + 1}" if reference else str(step + 1)
        return f"pub fn MarkerBootstrap() -> usize {{ {value} }}\n"
    if reference:
        return f"pub fn {marker(step, view)}() -> usize {{ {call} }}\n"
    return f"pub fn {marker(step, view)}() {{}}\n"


def window_stats(windows):
    """CPU metrics from quarter-second windows, as percent of one core."""
    totals = [sum(w["own_daemon_cpu"]) + w["own_proxy_cpu"] + w["reaped_children_cpu"]
              for w in windows]
    elapsed = sum(w["seconds"] for w in windows)
    rates = [100 * cpu / w["seconds"] for cpu, w in zip(totals, windows)]
    rolling = [100 * sum(totals[i:i + 4]) / sum(w["seconds"] for w in windows[i:i + 4])
               for i in range(len(windows) - 3)]
    return {
        "elapsed_seconds": elapsed,
        "burst_cpu_seconds": sum(totals),
        "cpu_percent_one_core": 100 * sum(totals) / elapsed,
        "own_daemon_percent_one_core":
            100 * sum(sum(w["own_daemon_cpu"]) for w in windows) / elapsed,
        "reaped_children_percent_one_core":
            100 * sum(w["reaped_children_cpu"] for w in windows) / elapsed,
        "peak_rolling_second_cpu_percent_one_core": max(rolling) if rolling else max(rates),
        "p95_quarter_cpu_percent_one_core": percentile(rates, 0.95),
        "max_daemon_quarter": max(windows, key=lambda w: sum(w["own_daemon_cpu"]) / w["seconds"]),
    }


def summary_fields(report):
    fields = {"cpu": round(report["cpu_percent_one_core"], 1),
              "peak": round(report["peak_rolling_second_cpu_percent_one_core"]),
              "v": report["verified_final_views"], "rv": report["verified_reference_views"],
              "git": report["git_starts"], "saves": report["saves"]}
    if "cpu_ms_per_save" in report:
        fields["ms"] = round(report["cpu_ms_per_save"], 2)
    return fields


def quartiles(values):
    """(q1, median, q3) with linear interpolation between closest ranks."""
    ordered = sorted(values)

    def at(fraction):
        position = fraction * (len(ordered) - 1)
        low = math.floor(position)
        high = min(low + 1, len(ordered) - 1)
        return ordered[low] + (ordered[high] - ordered[low]) * (position - low)

    return at(0.25), at(0.5), at(0.75)


def outlier_flags(values):
    """Tukey fences: True where a value lies beyond 1.5 IQR of the quartiles."""
    q1, _, q3 = quartiles(values)
    spread = 1.5 * (q3 - q1)
    return [v < q1 - spread or v > q3 + spread for v in values]


def scenario_stats(runs):
    """Median and IQR of CPU ms per save for one scenario's passing runs."""
    passing = [r for r in runs if r["ok"]]
    values = [r["ms_per_save"] for r in passing]
    if not values:
        return {"runs": len(runs), "passing": 0}
    q1, median, q3 = quartiles(values)
    flags = outlier_flags(values)
    return {"runs": len(runs), "passing": len(passing), "median_ms_per_save": median,
            "q1_ms_per_save": q1, "q3_ms_per_save": q3, "iqr_ms_per_save": q3 - q1,
            "outliers": [dict(r, outlier=True) for r, f in zip(passing, flags) if f]}


def latency_fields(report):
    return {"p50": report["p50_seconds"], "p95": report["p95_seconds"]}


def format_load(averages):
    return "{ " + " ".join(f"{value:.2f}" for value in averages) + " }"


def summary_line(label, rc, fields, load=None):
    line = f"{label} rc={rc} {json.dumps(fields, separators=(',', ':'))}"
    return line if load is None else f"{line} load={format_load(load)}"


def parse_summary_line(line):
    """Inverse of summary_line: label, rc, fields and optional load averages."""
    head, _, rest = line.strip().partition(" rc=")
    rc, _, rest = rest.partition(" ")
    body, _, load = rest.partition(" load=")
    averages = [float(v) for v in load.strip("{} \n").split()] if load else None
    return {"label": head, "rc": int(rc), "fields": json.loads(body), "load": averages}


def isolated_env(root):
    env = {k: v for k, v in os.environ.items() if not k.startswith(("GCX_", "GIT_", "XDG_"))}
    env.update(HOME=str(root), GIT_CONFIG_GLOBAL="/dev/null", GIT_CONFIG_NOSYSTEM="1",
               GCX_STORE_PATH=str(root / "store"), GCX_CACHE_PATH=str(root / "cache"),
               GCX_DISABLE_SEMANTIC="1")
    return env


def git_runner(root, env):
    def git(*args):
        return subprocess.run(
            ["git", "-c", "core.hooksPath=/dev/null", "-c", "user.name=Fixture",
             "-c", "user.email=fixture@example.invalid", *args],
            cwd=root, env=env, check=True, capture_output=True)
    return git


def seed_worktrees(root, git, sources, count, prefix):
    repo = root / "repo"
    git("init", "-qb", "main", str(repo))
    for relative, source in sources.items():
        (repo / relative).parent.mkdir(parents=True, exist_ok=True)
        (repo / relative).write_text(source)
    git("-C", str(repo), "add", ".")
    git("-C", str(repo), "commit", "-qm", "Seed replay fixture")
    paths = [repo] + [root / f"{prefix}{i}" for i in range(1, count)]
    for path in paths[1:]:
        git("-C", str(repo), "worktree", "add", "-qb", path.name, str(path))
    return paths


def resolve_index(index, last):
    """(effective index, block to remember) under the server's per-session memo.

    Since 0.8.2 a ready block identical to the last full one is sent as
    {"state":"ready","unchanged":true}; non-ready blocks reset the memo.
    """
    if isinstance(index, dict) and index.get("unchanged") is True:
        if last is None:
            raise RuntimeError(f"compact readiness block before any full block: {index}")
        return last, last
    if isinstance(index, dict) and index.get("state") == "ready":
        return index, index
    return index, None


class Session:
    """One `gcx serve` MCP session that expands compacted readiness blocks."""

    def __init__(self, binary, path, env, ids):
        self.ids = ids
        self.last_index = None
        self.client = subprocess.Popen([str(binary), "serve"], cwd=path, env=env, text=True,
                                       stdin=subprocess.PIPE, stdout=subprocess.PIPE)
        self.pid = self.client.pid
        request(self.client, "initialize", {
            "protocolVersion": "2025-06-18", "capabilities": {},
            "clientInfo": {"name": "cpu-replay", "version": "1"}}, next(ids))
        request(self.client, "notifications/initialized", {})
        request(self.client, "tools/list", {}, next(ids))

    def tool(self, action, params):
        """(raw reply, structured report with the readiness block expanded)."""
        reply = request(self.client, "tools/call", {"name": "gcx", "arguments": {
            "action": action, "params": params}}, next(self.ids))
        report = dict(reply.get("structuredContent") or {})
        if "index" in report:
            report["index"], self.last_index = resolve_index(report["index"], self.last_index)
        return reply, report


def close_sessions(sessions):
    for session in sessions:
        client = session.client
        client.stdin.close()
        try:
            client.wait(timeout=15)
        except subprocess.TimeoutExpired:
            client.terminate()
            client.wait(timeout=5)
        client.stdout.close()
    # Proxies can exit before their daemons finish closing.
    time.sleep(2)


def lookup(session, name):
    """(verified, matched) for one lookup_symbol probe."""
    reply, report = session.tool("lookup_symbol", {"name": name})
    if reply.get("isError") and report.get("status") not in {"index_not_ready", "index_changed"}:
        raise RuntimeError(f"lookup failed: {reply}")
    index = report.get("index", {})
    verified = index.get("state") == "ready" and index.get("working_tree_verified") is True
    return verified, name in json.dumps(report.get("items", []))


def await_symbol(session, name, timeout, poll):
    deadline = time.monotonic() + timeout
    while lookup(session, name) != (True, True):
        if time.monotonic() > deadline:
            raise TimeoutError(f"{name} never returned a verified symbol")
        time.sleep(poll)


def await_edit(session, name, others, deadline):
    """Poll search_code until this session's edit is visible under a verified-ready block."""
    while True:
        _, report = session.tool("search_code", {"query": "Marker"})
        if classify(report, name, others) == "fresh":
            return
        if time.monotonic() > deadline:
            raise TimeoutError(f"{name} not fresh before the deadline")
        time.sleep(POLL_INTERVAL)


def verify_reference(session, name):
    relation, report = session.tool("find_callees", {"function_name": name})
    hops = report.get("hops", [])
    if not any(c.get("name") == REFERENCE_TARGET for hop in hops for c in hop.get("callees", [])):
        raise ValueError(f"reference probe {name} did not resolve: {relation}")


def count_git_starts(trace, offset):
    if not trace.is_file():
        return 0
    with trace.open("rb") as records:
        records.seek(offset)
        return sum(json.loads(line).get("event") == "start"
                   for line in records if line.endswith(b"\n"))


def cpu_sampler():
    """pid -> (own, reaped children) CPU seconds via Darwin rusage_info_v2."""
    library = ctypes.CDLL("/usr/lib/libproc.dylib", use_errno=True)
    timebase = (ctypes.c_uint32 * 2)()
    if ctypes.CDLL(None).mach_timebase_info(ctypes.byref(timebase)) != 0:
        raise RuntimeError("unable to read mach timebase")
    scale = timebase[0] / timebase[1] / 1e9

    def sample(pid):
        # 16-byte UUID then uint64 fields: user/system at 2-3, child user/system at 12-13.
        usage = (ctypes.c_uint64 * 20)()
        if library.proc_pid_rusage(pid, 2, ctypes.byref(usage)) != 0:
            raise OSError(ctypes.get_errno(), "cannot sample MCP process")
        return (usage[2] + usage[3]) * scale, (usage[12] + usage[13]) * scale

    return sample


def burst(read_cpu, before, paths, processes, count, steps, edit_file, shape):
    windows = []
    previous = before
    previous_time = started = time.monotonic()
    for step in range(steps):
        for view, path in enumerate(paths):
            (path / edit_file).write_text(save_source(step, steps, view, **shape))
        time.sleep(max(0, started + (step + 1) * CADENCE - time.monotonic()))
        now = time.monotonic()
        current = [read_cpu(pid) for pid in processes]
        own = [a[0] - b[0] for a, b in zip(current, previous)]
        child = sum(a[1] - b[1] for a, b in zip(current, previous))
        windows.append({"seconds": now - previous_time, "own_daemon_cpu": own[:count],
                        "own_proxy_cpu": sum(own[count:]), "reaped_children_cpu": child})
        previous_time, previous = now, current
    return windows


def total_cpu(snapshot):
    return sum(own + child for own, child in snapshot)


def start_stack_sample(pid, seconds, report):
    return subprocess.Popen(["/usr/bin/sample", str(pid), str(seconds), "1", "-file", str(report)],
                            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)


def active_replay(binary, root, scenario, count, seconds, file_count, stack_report=None,
                  stack_seconds=20):
    flags = SCENARIOS[scenario]
    shape = dict(body_only=flags["body_only"], reference=flags["reference"])
    edit_file = probe_path(flags["nested"])
    env = isolated_env(root)
    trace = root / "git-trace.jsonl"
    git = git_runner(root, env)
    paths = seed_worktrees(root, git, fixture_sources(file_count, **flags), count, "view")
    ids = itertools.count(1)
    sessions, sampler = [], None
    try:
        started = time.monotonic()
        for path in paths:
            sessions.append(Session(binary, path, dict(env, GIT_TRACE2_EVENT=str(trace)), ids))
        for session in sessions:
            await_symbol(session, "MarkerBootstrap", BOOTSTRAP_TIMEOUT, 0.1)
        bootstrap_seconds = time.monotonic() - started
        time.sleep(SETTLE_SECONDS)
        owners = daemon_owners(root / "store")
        if len(owners) != count:
            raise RuntimeError(f"expected {count} daemon owners, found {len(owners)}")
        processes = sorted(owners) + sorted({s.pid for s in sessions} - owners)
        offset = trace.stat().st_size if trace.is_file() else 0
        steps = round(seconds / CADENCE)
        read_cpu = cpu_sampler()
        load_before = os.getloadavg()
        if stack_report is not None:
            sampler = start_stack_sample(processes[0], stack_seconds, stack_report)
        before = [read_cpu(pid) for pid in processes]
        windows = burst(read_cpu, before, paths, processes, count, steps, edit_file, shape)
        git_starts = count_git_starts(trace, offset)
        names = [marker(steps - 1, view) for view in range(count)]
        deadline = time.monotonic() + FINAL_VIEW_TIMEOUT
        failed, references = [], 0
        for session, name in zip(sessions, names):
            try:
                await_edit(session, name, [n for n in names if n != name], deadline)
                if flags["reference"]:
                    verify_reference(session, name)
                    references += 1
            except (RuntimeError, TimeoutError, ValueError) as error:
                failed.append({"marker": name, "error": str(error)})
        # Work queued during the burst can finish after it; count until views settle.
        settled = total_cpu([read_cpu(pid) for pid in processes]) - total_cpu(before)
        return {"scenario": scenario, "worktrees": count, "schedule": "synchronized",
                "files": file_count, "probe_path": edit_file,
                "reference_fixture": flags["reference"], "bootstrap_seconds": bootstrap_seconds,
                "saves": count * steps,
                "save_kind": "body, with a final symbol marker" if flags["body_only"]
                else "symbol renames",
                **window_stats(windows), "samples": windows, "git_starts": git_starts,
                "settled_cpu_seconds": settled, "cpu_ms_per_save": 1000 * settled / (count * steps),
                "load_before": load_before, "load_after": os.getloadavg(),
                "verified_final_views": count - len(failed),
                "verified_reference_views": references, "failed_final_views": failed,
                "provenance": provenance(binary, env=env)}
    finally:
        if sampler is not None:
            try:
                sampler.wait(timeout=stack_seconds + 30)
            except subprocess.TimeoutExpired:
                sampler.terminate()
        close_sessions(sessions)


def latency_replay(binary, root, count, trials, file_count):
    env = isolated_env(root)
    git = git_runner(root, env)
    sources = {f"f{i}.rs": f"pub fn marker_original_{i}() {{}}\n" for i in range(file_count)}
    paths = seed_worktrees(root, git, sources, count, "wt")
    ids = itertools.count(1)
    sessions, samples, false_ready = [], [], 0
    try:
        sessions = [Session(binary, path, env, ids) for path in paths]
        for session in sessions:
            await_symbol(session, "marker_original_0", 30, LATENCY_POLL)
        for trial in range(trials):
            view = trial % count
            name = f"marker_trial_{trial}"
            started = time.monotonic()
            (paths[view] / "f0.rs").write_text(f"pub fn {name}() {{}}\n")
            while True:
                verified, matched = lookup(sessions[view], name)
                if verified and matched:
                    samples.append(time.monotonic() - started)
                    break
                false_ready += verified
                if time.monotonic() > started + LATENCY_TIMEOUT:
                    raise TimeoutError(f"edit not verified: trial {trial}")
                time.sleep(LATENCY_POLL)
        return {"files_per_checkout": file_count, "worktrees": count, "trials": trials,
                "p50_seconds": percentile(samples, 0.5), "p95_seconds": percentile(samples, 0.95),
                "max_seconds": max(samples), "ready_without_symbol_polls": false_ready,
                "samples_seconds": samples, "provenance": provenance(binary, env=env)}
    finally:
        close_sessions(sessions)


def in_scratch(scratch, prefix, run):
    with tempfile.TemporaryDirectory(prefix=prefix, dir=scratch) as folder:
        return run(Path(folder).resolve())


def run_suite(args):
    out = args.out
    out.mkdir(parents=True, exist_ok=True)
    lines = []
    for scenario, repetition in SUITE:
        rc, fields = 0, {}
        try:
            report = in_scratch(args.scratch, "gcx-cpu-replay-", lambda root: active_replay(
                args.binary, root, scenario, args.worktrees, args.seconds, args.files))
            (out / f"{scenario}-{repetition}.json").write_text(json.dumps(report) + "\n")
            fields = summary_fields(report)
        except Exception as error:  # Record the failure and keep the suite going.
            rc = 1
            print(f"{scenario} {repetition} failed: {error}", file=sys.stderr)
        lines.append(summary_line(f"{scenario} {repetition}", rc, fields, os.getloadavg()))
        print(lines[-1], file=sys.stderr)
    rc, fields = 0, {}
    try:
        report = in_scratch(args.scratch, "gcx-latency-replay-", lambda root: latency_replay(
            args.binary, root, args.worktrees, args.trials, args.files))
        (out / "latency.json").write_text(json.dumps(report) + "\n")
        fields = latency_fields(report)
    except Exception as error:
        rc = 1
        print(f"latency failed: {error}", file=sys.stderr)
    lines.append(summary_line("latency", rc, fields))
    (out / "summary.log").write_text("\n".join(lines) + "\n")
    return 0 if all(parse_summary_line(line)["rc"] == 0 for line in lines) else 1


def run_repeat(args):
    """Interleaved repeats of every active scenario; CPU time per save, not CPU%."""
    out = args.out
    out.mkdir(parents=True, exist_ok=True)
    runs = {name: [] for name in SCENARIOS}
    lines = []
    for repetition in range(1, args.repeats + 1):
        for scenario in SCENARIOS:
            rc, fields, row = 0, {}, {"repetition": repetition, "ok": False}
            try:
                report = in_scratch(args.scratch, "gcx-cpu-replay-", lambda root: active_replay(
                    args.binary, root, scenario, args.worktrees, args.seconds, args.files))
                (out / f"{scenario}-{repetition}.json").write_text(json.dumps(report) + "\n")
                fields = summary_fields(report)
                need = args.worktrees if SCENARIOS[scenario]["reference"] else 0
                row.update(ok=report["verified_final_views"] == args.worktrees
                           and report["verified_reference_views"] == need,
                           ms_per_save=report["cpu_ms_per_save"],
                           cpu_percent=report["cpu_percent_one_core"],
                           load_before=report["load_before"], load_after=report["load_after"])
                rc = 0 if row["ok"] else 1
            except Exception as error:  # Record the failure and keep repeating.
                rc = 1
                print(f"{scenario} {repetition} failed: {error}", file=sys.stderr)
            runs[scenario].append(row)
            lines.append(summary_line(f"{scenario} {repetition}", rc, fields, os.getloadavg()))
            print(lines[-1], file=sys.stderr)
    (out / "summary.log").write_text("\n".join(lines) + "\n")
    stats = {name: dict(scenario_stats(rows), samples=rows) for name, rows in runs.items()}
    (out / "stats.json").write_text(json.dumps(stats, indent=1) + "\n")
    return 0 if all(s["passing"] == s["runs"] for s in stats.values()) else 1


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__,
                                     formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("binary", type=Path)
    parser.add_argument("scenario", choices=(*SCENARIOS, "latency", "suite", "repeat"))
    parser.add_argument("--worktrees", type=int, default=10)
    parser.add_argument("--seconds", type=int, default=30)
    parser.add_argument("--files", type=int, default=1000)
    parser.add_argument("--trials", type=int, default=20)
    parser.add_argument("--scratch", type=Path, help="parent for disposable folders")
    parser.add_argument("--out", type=Path, help="suite or repeat output directory")
    parser.add_argument("--repeats", type=int, default=5)
    parser.add_argument("--stack-report", type=Path,
                        help="write a /usr/bin/sample stack report of one daemon during the burst")
    parser.add_argument("--stack-seconds", type=int, default=20)
    args = parser.parse_args(argv)
    if min(args.worktrees, args.seconds, args.trials) < 1 or args.files < 65:
        parser.error("counts must be positive and --files at least 65")
    if sys.platform != "darwin":
        parser.error("CPU sampling uses rusage_info_v2 and requires macOS")
    if args.scenario in ("suite", "repeat") and args.out is None:
        parser.error(f"{args.scenario} requires --out")
    args.binary = args.binary.resolve()
    if args.scenario == "suite":
        return run_suite(args)
    if args.scenario == "repeat":
        return run_repeat(args)
    if args.scenario == "latency":
        report = in_scratch(args.scratch, "gcx-latency-replay-", lambda root: latency_replay(
            args.binary, root, args.worktrees, args.trials, args.files))
    else:
        report = in_scratch(args.scratch, "gcx-cpu-replay-", lambda root: active_replay(
            args.binary, root, args.scenario, args.worktrees, args.seconds, args.files,
            args.stack_report.resolve() if args.stack_report else None, args.stack_seconds))
    print(json.dumps(report))
    return 0


if __name__ == "__main__":
    sys.exit(main())
