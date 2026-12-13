#!/usr/bin/env python3
"""Minimal stand-in for gcx used by the replay self-tests. Not a product binary.

FAKE_GCX_MODE selects search behavior: ok (default), stale (claims a verified
working tree without the edit) or leak (returns sibling checkouts' symbols).
FAKE_GCX_GC selects when due branch GC runs: shutdown (default, on stdin EOF),
delayed (FAKE_GCX_GC_DELAY seconds after start, only while still connected) or none.
"""
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import threading
import time

STORE = Path(os.environ.get("GCX_STORE_PATH", ".")) / "fake"
REGISTRY = STORE / "branches.json"


def git_branches():
    out = subprocess.run(["git", "branch", "--format=%(refname:short)"], capture_output=True,
                         text=True, check=True).stdout
    return set(out.split())


def save(names):
    STORE.mkdir(parents=True, exist_ok=True)
    REGISTRY.write_text(json.dumps([{"name": n} for n in sorted(names)]))


def registered():
    return {item["name"] for item in json.loads(REGISTRY.read_text())} if REGISTRY.exists() else set()


def symbols(path):
    return re.findall(r"fn (\w+)", path.read_text()) if path.is_file() else []


class Search:
    def __init__(self, mode):
        self.mode, self.seen = mode, None

    def __call__(self):
        source = Path.cwd() / "f0.rs"
        current = source.read_text() if source.is_file() else ""
        found = symbols(source)
        if self.mode == "leak":
            found += [s for p in Path.cwd().parent.glob("*/f0.rs") for s in symbols(p)]
        settled = current == self.seen or self.mode == "stale"
        if self.mode == "stale":
            found = ["f0"]
        self.seen = current
        evidence = [{"symbol": s} for s in found] if settled else []
        index = {"state": "ready" if settled else "unverified", "working_tree_verified": settled}
        return {"structuredContent": {"evidence": evidence, "index": index}}


def branch_gc():
    if REGISTRY.exists():
        save(registered() & git_branches())
        (STORE / "last_branch_gc").write_text("done\n")


def delayed_gc(seconds):
    time.sleep(seconds)
    branch_gc()


def serve():
    lock = STORE / Path.cwd().name / "serve.lock"
    lock.parent.mkdir(parents=True, exist_ok=True)
    lock.write_text(f"pid {os.getpid()}\n")
    subprocess.run(["git", "status", "--short"], capture_output=True, check=False)
    gc = os.environ.get("FAKE_GCX_GC", "shutdown")
    if gc == "delayed":
        delay = float(os.environ.get("FAKE_GCX_GC_DELAY", "2"))
        threading.Thread(target=delayed_gc, args=(delay,), daemon=True).start()
    search = Search(os.environ.get("FAKE_GCX_MODE", "ok"))
    for line in sys.stdin:
        message = json.loads(line)
        if "id" not in message:
            continue
        method = message["method"]
        result = ({"tools": [{"name": "gcx"}]} if method == "tools/list"
                  else search() if method == "tools/call" else {})
        print(json.dumps({"jsonrpc": "2.0", "id": message["id"], "result": result}), flush=True)
    if gc == "shutdown":
        branch_gc()


def main(args):
    if args[:1] == ["--version"]:
        print("gcx 0.0.0-fake")
    elif args[:1] == ["init"]:
        save(registered() | {"main"})
    elif args[:2] == ["index", "--branch"]:
        save(registered() | {args[2]})
    elif args[:1] == ["serve"]:
        serve()
    else:
        sys.exit(f"fake gcx: unsupported {args}")


if __name__ == "__main__":
    main(sys.argv[1:])
