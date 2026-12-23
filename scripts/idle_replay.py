"""Replay idle MCP worktrees with disposable stores and count Git process starts.

Git Trace2 counts processes, not CPU. Compare matched binaries on the same host.
Run only with a local binary you trust. No repository or model downloads.
With --verify, each checkout is edited twice before the idle window and every MCP
session must surface its own edit, never another checkout's, with a matching
readiness report.
"""
import argparse
import ctypes
import itertools
import json
import os
from pathlib import Path
import select
import sys
import subprocess
import tempfile
import time

from replay_provenance import provenance

VERIFY_PHASES = ("First", "Second")
VERIFY_TIMEOUT = 25
VERIFY_SETTLE = 3
POLL_INTERVAL = 0.25


def request(client, method, params, number=None):
    body = dict(jsonrpc="2.0", method=method, params=params)
    if number is not None:
        body["id"] = number
    client.stdin.write(json.dumps(body) + "\n")
    client.stdin.flush()
    if number is None:
        return
    if not select.select([client.stdout], [], [], 45)[0]:
        raise TimeoutError(method)
    reply = json.loads(client.stdout.readline())
    if reply.get("id") != number or "result" not in reply:
        raise ValueError(reply)
    return reply["result"]


def cpu_seconds(pids):
    """Darwin rusage_info_v2 CPU ticks, including reaped Git child CPU."""
    if sys.platform != "darwin":
        return None
    lib = ctypes.CDLL("/usr/lib/libproc.dylib", use_errno=True)
    timebase = (ctypes.c_uint32 * 2)()
    if ctypes.CDLL(None).mach_timebase_info(ctypes.byref(timebase)) != 0:
        raise RuntimeError("unable to read mach timebase")
    ticks = 0
    for pid in pids:
        # sys/resource.h defines a 16-byte UUID followed by 18 uint64 fields.
        usage = (ctypes.c_uint64 * 20)()
        if lib.proc_pid_rusage(pid, 2, ctypes.byref(usage)) != 0:
            raise OSError(ctypes.get_errno(), "cannot sample MCP process")
        ticks += usage[2] + usage[3] + usage[12] + usage[13]
    return ticks * timebase[0] / timebase[1] / 1e9


def daemon_owners(store):
    """PIDs recorded by `pid N` serve locks under the disposable store."""
    owners = set()
    for lock in store.rglob("serve.lock"):
        fields = lock.read_text().split()
        if len(fields) >= 2 and fields[0] == "pid" and fields[1].isdigit():
            owners.add(int(fields[1]))
    return owners


def classify(report, marker, others):
    """Classify one search reply after an edit as fresh, visible or pending.

    Raises when another checkout's edit leaks in, when readiness is absent, or when
    the server claims a verified working tree that does not contain the edit.
    """
    index = report.get("index")
    if not isinstance(index, dict) or "state" not in index:
        raise RuntimeError(f"search reply has no readiness report: {report}")
    text = json.dumps(report)
    leaked = [other for other in others if other in text]
    if leaked:
        raise RuntimeError(f"cross-view result for {marker}: {leaked}")
    verified = index["state"] == "ready" and index.get("working_tree_verified") is True
    if marker in text:
        return "fresh" if verified else "visible"
    if verified:
        raise RuntimeError(f"ready and verified without {marker}: {index}")
    return "pending"


def await_edit(client, marker, others, ids, deadline):
    """Poll one session until its edit is visible under a verified-ready report."""
    started = time.monotonic()
    polls = dict(pending=0, visible=0)
    while True:
        reply = request(client, "tools/call", {"name": "gcx", "arguments": {
            "action": "search_code", "params": {"query": "Marker"}}}, next(ids))
        outcome = classify(reply.get("structuredContent") or {}, marker, others)
        if outcome == "fresh":
            return dict(polls, seconds=time.monotonic() - started)
        polls[outcome] += 1
        if time.monotonic() > deadline:
            raise RuntimeError(f"{marker} not fresh after {VERIFY_TIMEOUT}s: {polls}")
        time.sleep(POLL_INTERVAL)


def verify_edits(clients, paths, ids):
    """Edit every checkout per phase and require isolated, honestly reported freshness."""
    views = []
    for phase in VERIFY_PHASES:
        markers = [f"Marker{phase}View{i}End" for i in range(len(clients))]
        for path, marker in zip(paths, markers):
            (path / "f0.rs").write_text(f"pub fn {marker}() {{}}\n")
        deadline = time.monotonic() + VERIFY_TIMEOUT
        for client, marker in zip(clients, markers):
            others = [m for m in markers if m != marker]
            views.append(await_edit(client, marker, others, ids, deadline))
    return dict(phases=len(VERIFY_PHASES), views=len(views),
                max_fresh_seconds=max(v["seconds"] for v in views),
                pending_polls=sum(v["pending"] for v in views),
                visible_unverified_polls=sum(v["visible"] for v in views))


def replay(binary, count, seconds, files, verify=False):
    version = subprocess.check_output([binary, "--version"], text=True).strip()
    with tempfile.TemporaryDirectory() as folder:
        root = Path(folder).resolve()
        store = root / "data"
        trace = root / "trace.jsonl"
        env = {key: value for key, value in os.environ.items()
               if not key.startswith(("GCX_", "GIT_"))}
        env.update(HOME=str(root), GIT_CONFIG_NOSYSTEM="1", GCX_STORE_PATH=str(store),
                   GCX_CACHE_PATH=str(root / "cache"), GCX_DISABLE_SEMANTIC="1")

        def git(*args):
            subprocess.run(["git", "-c", "user.name=fixture", "-c",
                            "user.email=fixture@example.invalid", *args],
                           env=env, cwd=root, check=True, stdout=subprocess.DEVNULL)

        repo = root / "main"
        git("init", "-q", "-b", "main", str(repo))
        for n in range(files):
            (repo / f"f{n}.rs").write_text(f"pub fn f{n}() {{}}\n")
        git("-C", str(repo), "add", ".")
        git("-C", str(repo), "commit", "-qm", "seed")
        clients = []
        paths = [repo] + [root / f"wt{i}" for i in range(1, count)]
        ids = itertools.count(10)
        try:
            for i, path in enumerate(paths):
                if i:
                    git("-C", str(repo), "worktree", "add", "-q", "-b", path.name, str(path))
                client = subprocess.Popen(
                    [binary, "serve"], env=dict(env, GIT_TRACE2_EVENT=str(trace)),
                    cwd=path, stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)
                clients.append(client)
                request(client, "initialize", {
                    "protocolVersion": "2025-06-18", "capabilities": {},
                    "clientInfo": {"name": "idle-replay", "version": "1"}}, 1)
                request(client, "notifications/initialized", {})
                tools = request(client, "tools/list", {}, 2)
                if "gcx" not in [t["name"] for t in tools["tools"]]:
                    raise RuntimeError("No compact tool")
            time.sleep(5)
            if not trace.is_file() or not trace.stat().st_size:
                raise RuntimeError("Git Trace2 unavailable")
            # 0.8.x runs one daemon per checkout.
            owners = daemon_owners(store)
            if len(owners) != count:
                raise RuntimeError(f"expected {count} daemon owners, got {len(owners)}")
            freshness = verify_edits(clients, paths, ids) if verify else None
            if verify:
                # Keep verify-triggered watcher work out of the idle CPU window.
                time.sleep(VERIFY_SETTLE)
            processes = owners | {client.pid for client in clients}
            before = cpu_seconds(processes)
            offset = trace.stat().st_size
            start = time.monotonic()
            time.sleep(seconds)
            elapsed = time.monotonic() - start
            after = cpu_seconds(processes)
            percent = None if before is None else (after - before) * 100 / elapsed
            with trace.open("rb") as stream:
                stream.seek(offset)
                events = [json.loads(row) for row in stream if row.endswith(b"\n")]
            for client in clients:
                request(client, "tools/list", {}, next(ids))
            sizes = [p.stat() for p in store.rglob("*") if p.is_file() and not p.is_symlink()]
            starts = sum(e.get("event") == "start" for e in events)
            return dict(version=version, cpu_percent_one_core=percent, worktrees=count, files=files, seconds=elapsed,
                        daemon_owners=len(owners), git_starts=starts,
                        git_starts_per_worktree_minute=starts * 60 / elapsed / count,
                        apparent_bytes=sum(s.st_size for s in sizes),
                        allocated_bytes=sum(s.st_blocks * 512 for s in sizes),
                        freshness=freshness, provenance=provenance(binary, env=env))
        finally:
            for client in clients:
                client.stdin.close()
                try:
                    client.wait(timeout=10)
                except subprocess.TimeoutExpired:
                    client.terminate()
                    client.wait(timeout=5)
                client.stdout.close()
            time.sleep(2)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--worktrees", type=int, default=1)
    parser.add_argument("--seconds", type=int, default=30)
    parser.add_argument("--files", type=int, default=10)
    parser.add_argument("--verify", action="store_true",
                        help="edit each checkout and require isolated, fresh search results")
    args = parser.parse_args()
    if min(args.worktrees, args.seconds, args.files) < 1:
        parser.error("counts must be positive")
    print(json.dumps(replay(args.binary.absolute(), args.worktrees, args.seconds, args.files,
                            args.verify)))
