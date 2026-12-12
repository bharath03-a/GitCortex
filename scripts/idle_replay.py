"""Replay idle MCP worktrees with disposable stores and count Git process starts.

Git Trace2 counts processes, not CPU. Compare matched binaries on the same host.
Run only with a local binary you trust. No repository or model downloads.
"""
import argparse
import json
import os
from pathlib import Path
import select
import subprocess
import tempfile
import time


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


def replay(binary, count, seconds, files):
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
        try:
            for i in range(count):
                path = repo if not i else root / f"wt{i}"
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
            offset = trace.stat().st_size
            start = time.monotonic()
            time.sleep(seconds)
            elapsed = time.monotonic() - start
            with trace.open("rb") as stream:
                stream.seek(offset)
                events = [json.loads(row) for row in stream if row.endswith(b"\n")]
            for client in clients:
                request(client, "tools/list", {}, 3)
            sizes = [p.stat() for p in store.rglob("*") if p.is_file() and not p.is_symlink()]
            return dict(version=version, worktrees=count, files=files, seconds=elapsed,
                        git_starts=sum(e.get("event") == "start" for e in events),
                        apparent_bytes=sum(s.st_size for s in sizes),
                        allocated_bytes=sum(s.st_blocks * 512 for s in sizes))
        finally:
            for client in clients:
                client.stdin.close()
                try:
                    client.wait(timeout=10)
                except subprocess.TimeoutExpired:
                    client.terminate()
                    client.wait(timeout=5)
            time.sleep(2)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--worktrees", type=int, default=1)
    parser.add_argument("--seconds", type=int, default=30)
    parser.add_argument("--files", type=int, default=10)
    args = parser.parse_args()
    if min(args.worktrees, args.seconds, args.files) < 1:
        parser.error("counts must be positive")
    print(json.dumps(replay(args.binary.absolute(), args.worktrees, args.seconds, args.files)))
