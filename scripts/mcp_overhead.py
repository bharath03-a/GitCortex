"""Measure the fixed per-session MCP cost of a gcx binary, model-free.

Every agent session pays for the server instructions (initialize) and the tool
schemas (tools/list) before any result arrives; Claude Code additionally loads
deferred schemas through a ToolSearch round trip. This reports those bytes per
tool for the default compact mode and for --full, so transport cost can be
separated from result size in benchmark traces (#200).

Tokens are approximated as bytes / 4, the heuristic the gcx response budget uses.
Run only with a local binary you trust. No repository or model downloads.
"""
import argparse
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile

from idle_replay import request


def summarize(init_result, tools_result):
    instructions = init_result.get("instructions") or ""
    tools = [{"name": tool.get("name", ""),
              "bytes": len(json.dumps(tool, separators=(",", ":")).encode())}
             for tool in tools_result.get("tools", [])]
    tools_bytes = sum(tool["bytes"] for tool in tools)
    instructions_bytes = len(instructions.encode())
    return {"instructions_bytes": instructions_bytes, "tools": tools,
            "tools_bytes": tools_bytes,
            "approx_tokens": (tools_bytes + instructions_bytes) // 4}


def measure(binary, full):
    with tempfile.TemporaryDirectory() as folder:
        root = Path(folder).resolve()
        env = {key: value for key, value in os.environ.items()
               if not key.startswith(("GCX_", "GIT_"))}
        env.update(HOME=str(root), GIT_CONFIG_NOSYSTEM="1", GCX_STORE_PATH=str(root / "data"),
                   GCX_CACHE_PATH=str(root / "cache"), GCX_DISABLE_SEMANTIC="1")
        repo = root / "repo"
        subprocess.run(["git", "init", "-q", "-b", "main", str(repo)], env=env, check=True)
        client = subprocess.Popen([binary, "serve", *(["--full"] if full else [])], env=env,
                                  cwd=repo, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                  stderr=subprocess.DEVNULL, text=True)
        try:
            init = request(client, "initialize", {
                "protocolVersion": "2025-06-18", "capabilities": {},
                "clientInfo": {"name": "mcp-overhead", "version": "1"}}, 1)
            request(client, "notifications/initialized", {})
            tools = request(client, "tools/list", {}, 2)
        finally:
            client.stdin.close()
            client.terminate()
            client.wait(timeout=10)
    return summarize(init, tools)


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("binary", help="path to the gcx binary to measure")
    args = parser.parse_args(argv)
    version = subprocess.check_output([args.binary, "--version"], text=True).strip()
    report = {"binary": version, "compact": measure(args.binary, False),
              "full": measure(args.binary, True)}
    json.dump(report, sys.stdout, indent=2)
    print()
    return 0


if __name__ == "__main__":
    sys.exit(main())
