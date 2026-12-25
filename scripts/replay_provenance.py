"""Provenance for local replay evidence: script revision, binary digest, tool versions.

Records digests and versions only, never absolute paths, so evidence can be shared
without exposing local directory layout.
"""
import hashlib
import os
from pathlib import Path
import platform
import subprocess
import sys

SCRIPTS_DIR = Path(__file__).resolve().parent
UNAVAILABLE = "unavailable"


def sha256_file(path):
    digest = hashlib.sha256()
    with Path(path).open("rb") as stream:
        for chunk in iter(lambda: stream.read(1 << 20), b""):
            digest.update(chunk)
    return digest.hexdigest()


def tool_version(command, env=None):
    """First output line of a version command, or a marker when the tool is absent."""
    try:
        done = subprocess.run(command, env=env, capture_output=True, text=True,
                              timeout=30, check=False)
    except (OSError, subprocess.TimeoutExpired):
        return UNAVAILABLE
    lines = (done.stdout or done.stderr).strip().splitlines()
    return lines[0].strip() if done.returncode == 0 and lines else UNAVAILABLE


def script_revision(directory=SCRIPTS_DIR):
    """Commit of the checkout holding these scripts, suffixed when scripts/ is modified."""
    env = {k: v for k, v in os.environ.items() if not k.startswith("GIT_")}

    def git(*args):
        return subprocess.run(["git", "-C", str(directory), *args], env=env,
                              capture_output=True, text=True, timeout=30, check=False)

    head = git("rev-parse", "HEAD")
    if head.returncode != 0:
        return UNAVAILABLE
    dirty = git("status", "--porcelain", "--", ".").stdout.strip()
    return head.stdout.strip() + ("-dirty" if dirty else "")


def provenance(binary=None, tools=(), env=None):
    record = dict(revision=script_revision(), platform=platform.platform(),
                  python=platform.python_version(),
                  git=tool_version(["git", "--version"], env))
    if binary is not None:
        record.update(binary_sha256=sha256_file(binary),
                      binary_version=tool_version([str(binary), "--version"], env))
    for name, command in tools:
        record[name] = tool_version(command, env)
    return record


if __name__ == "__main__":
    import json
    print(json.dumps(provenance(Path(sys.argv[1]) if len(sys.argv) > 1 else None)))
