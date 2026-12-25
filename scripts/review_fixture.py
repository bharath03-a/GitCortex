"""Build and verify a clean textual merge with a broken Go contract.

Optionally supply a gcx executable to check exact CLI and compact MCP evidence.
All branches, GCX stores and hooks belong to a disposable Git repository.
"""
import argparse
import json
import os
from pathlib import Path
import subprocess
import tempfile

from idle_replay import request
from replay_provenance import provenance


def exercise(root, binary):
    env = {k: v for k, v in os.environ.items() if not k.startswith(("GIT_", "GCX_"))}
    env.update(GIT_CONFIG_NOSYSTEM="1", GIT_CONFIG_GLOBAL=os.devnull,
               GIT_AUTHOR_NAME="Fixture", GIT_COMMITTER_NAME="Fixture",
               GIT_AUTHOR_EMAIL="fixture@example.invalid",
               GIT_COMMITTER_EMAIL="fixture@example.invalid",
               GIT_AUTHOR_DATE="2025-01-01T00:00:00Z", GIT_COMMITTER_DATE="2025-01-01T00:00:00Z",
               GOWORK="off", GOPROXY="off", GOTOOLCHAIN="local",
               GCX_STORE_PATH=str(root / "graph"), GCX_CACHE_PATH=str(root / "cache"),
               GCX_DISABLE_SEMANTIC="1")
    repo = root / "fixture"
    repo.mkdir()

    def run(*args, check=True, **overrides):
        return subprocess.run(args, cwd=repo, env=dict(env, **overrides), timeout=120,
                              text=True, capture_output=True, check=check)

    def git(*args):
        return run("git", *args).stdout.strip()

    def commit(label):
        git("add", ".")
        git("commit", "-qm", label)
        return git("rev-parse", "HEAD")

    def build():
        run("go", "test", "./...")

    git("init", "-q", "-b", "main")
    (repo / "go.mod").write_text("module example.org/review\n\ngo 1.20\n")
    for package in ("auth", "billing"):
        (repo / package).mkdir()
        (repo / package / "api.go").write_text(
            f'package {package}\nfunc Validate(user, tenant string) bool {{ return user != "" }}\n')
    (repo / "auth/original.go").write_text(
        'package auth\nfunc Original() bool { return Validate("user", "tenant") }\n')
    base = commit("base")
    build()
    git("checkout", "-qb", "left")
    (repo / "auth/api.go").write_text(
        'package auth\nfunc Validate(user string) bool { return user != "" }\n')
    (repo / "auth/original.go").write_text(
        'package auth\nfunc Original() bool { return Validate("user") }\n')
    left = commit("remove tenant")
    build()
    refs = {"base": base, "left": left}
    for package, branch in (("auth", "right"), ("billing", "control")):
        git("checkout", "-qb", branch, base)
        (repo / "new.go").write_text(
            f'package review\nimport "example.org/review/{package}"\n'
            f'func Added() bool {{ return {package}.Validate("new", "tenant") }}\n')
        refs[branch] = commit(branch)
        build()
        git("checkout", "-qb", "combine-" + branch, left)
        git("merge", "--no-edit", branch)
        if branch == "right":
            failure = run("go", "test", "./...", check=False)
            if not failure.returncode or "new.go:3" not in failure.stderr or "too many arguments" not in failure.stderr:
                raise RuntimeError(failure.stderr)
            path = repo / "new.go"
            path.write_text(path.read_text().replace(', "tenant"', ''))
            commit("repair caller")
        build()
    result = dict(refs=refs, compiler=run("go", "version").stdout.strip(),
                  clean_merge_break="new.go:3", repaired=True, negative_control=True)
    result["provenance"] = provenance(binary, tools=[("go", ["go", "version"])], env=env)
    if not binary:
        return result

    # Account for every snapshot explicitly without installing hooks before checkout.
    for sha in refs.values():
        git("checkout", "--detach", sha)
        run(binary, "init", "--editor", "none", GCX_BRANCH_OVERRIDE=sha)
    cli = {}
    for branch in ("left", "right", "control"):
        raw = run(binary, "blast-radius", "--base", base, "--head", refs[branch],
                  "--format", "json").stdout
        cli[branch] = json.loads(raw)
        report = cli[branch]
        required = {"left": ("auth/api.go", "Validate"), "right": ("new.go", "Added"),
                    "control": ("new.go", "Added")}[branch]
        found = {(node["file"], node["name"]) for node in report["changed_nodes"]}
        if (report["base"], report["head"]) != (base, refs[branch]) or required not in found:
            raise RuntimeError(f"missing exact declaration {required} for {branch}: {report}")
    child = subprocess.Popen([binary, "serve"], cwd=repo, env=env, text=True,
                             stdin=subprocess.PIPE, stdout=subprocess.PIPE)
    try:
        request(child, "initialize", {"protocolVersion": "2025-06-18", "capabilities": {},
                "clientInfo": {"name": "review-fixture", "version": "1"}}, 1)
        request(child, "notifications/initialized", {})
        if not any(t["name"] == "gcx" for t in request(child, "tools/list", {}, 2)["tools"]):
            raise RuntimeError("missing gcx tool")
        for i, (branch, expected) in enumerate(cli.items(), 3):
            answer = request(child, "tools/call", {"name": "gcx", "arguments": {
                "action": "blast_radius", "params": {"base": base, "head": refs[branch]}}}, i)
            report = answer["structuredContent"]
            if report["state"] != "ready" or any(report[k] != v for k, v in expected.items()):
                raise RuntimeError(f"evidence mismatch for {branch}: {report}")
        result["transport"] = "compact MCP + CLI"
        result["evidence"] = cli
        result["binary_sha256"] = result["provenance"]["binary_sha256"]
    finally:
        child.stdin.close()
        child.wait(timeout=15)
    return result


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--gcx", type=Path)
    options = parser.parse_args()
    with tempfile.TemporaryDirectory() as folder:
        print(json.dumps(exercise(Path(folder).resolve(), options.gcx.resolve() if options.gcx else None)))
