"""Verify automatic GC with an MCP owner and no branch-switch hooks."""
import argparse
import json
import os
from pathlib import Path
import subprocess
import tempfile
import time

from idle_replay import request
from replay_provenance import provenance


def check(binary, root, timeout=60):
    repo = root / "repo"
    repo.mkdir()
    data = root / "data"
    env = dict(PATH=os.environ["PATH"], HOME=str(root), GIT_CONFIG_NOSYSTEM="1",
               GCX_STORE_PATH=str(data), GCX_CACHE_PATH=str(root / "cache"),
               GCX_DISABLE_SEMANTIC="1")

    def run(*args):
        return subprocess.run(args, cwd=repo, env=env, timeout=60, check=True,
                              text=True, capture_output=True).stdout

    run("git", "init", "-qb", "main")
    (repo / "lib.rs").write_text("pub fn keep() {}\n")
    run("git", "add", ".")
    run("git", "-c", "user.name=Test", "-c", "user.email=test@example.invalid",
        "commit", "-qm", "fixture")
    run(binary, "init", "--editor", "none")
    for branch in ("deadbeef", "obsolete"):
        run("git", "branch", branch)
        run(binary, "index", "--branch", branch)
    registry, = data.glob("*/branches.json")
    marker = registry.with_name("last_branch_gc")

    def names():
        return sorted(item["name"] for item in json.loads(registry.read_text()))

    before = names()
    if before != ["deadbeef", "main", "obsolete"] or marker.exists():
        raise RuntimeError(f"unexpected initial inventory: {before}, due={not marker.exists()}")
    run("git", "branch", "-D", "obsolete")
    started = time.monotonic()
    # Optional runtime Git path for compatibility checks after modern fixture setup.
    if os.environ.get("GCX_REPLAY_GIT_DIR"):
        env["PATH"] = os.environ["GCX_REPLAY_GIT_DIR"] + os.pathsep + env["PATH"]
    client = subprocess.Popen([binary, "serve"], cwd=repo, env=env, text=True,
                              stdin=subprocess.PIPE, stdout=subprocess.PIPE)
    try:
        request(client, "initialize", {"protocolVersion": "2025-06-18", "capabilities": {},
                "clientInfo": {"name": "gc-replay", "version": "1"}}, 1)
        request(client, "notifications/initialized", {})
        request(client, "tools/list", {}, 2)
    finally:
        client.stdin.close()
        client.wait(timeout=15)
    # Periodic cleanup waits minutes; a short session gets it on daemon shutdown.
    while not marker.exists() and time.monotonic() - started < timeout:
        time.sleep(0.5)
    after = names()
    if not marker.exists() or after != ["deadbeef", "main"]:
        raise RuntimeError(f"unexpected final inventory after {timeout}s: {after}, "
                           f"gc_marker={marker.exists()}")
    return dict(before=before, after=after, elapsed=time.monotonic() - started,
                provenance=provenance(binary, env=env))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--timeout", type=int, default=60,
                        help="seconds to wait for branch GC after the daemon shuts down")
    args = parser.parse_args()
    if args.timeout < 1:
        parser.error("timeout must be positive")
    with tempfile.TemporaryDirectory() as folder:
        print(json.dumps(check(str(args.binary.absolute()), Path(folder).resolve(), args.timeout)))
