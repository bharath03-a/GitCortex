"""Run a real OpenCode MCP call with a scripted loopback provider, no LLM.

The provider requests only the GCX tool. Success requires its response to
contain the fixture's qualified symbol, which never appears in the prompt.
"""
import argparse
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import subprocess
import tempfile
import threading


class Provider(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        names = [t["function"]["name"] for t in body.get("tools", [])]
        results = [m["content"] for m in body["messages"] if m["role"] == "tool"]
        call = not results and "gitcortex_gcx" in names
        if results and "gcxReviewSentinel731" in json.dumps(results):
            self.server.verified.set()
        delta = {"role": "assistant", "content": "done"}
        if call:
            args = {"action": "search_code", "params": {"query": "ReviewSentinel"}}
            delta = {"role": "assistant", "tool_calls": [{
                "index": 0, "id": "gcx_one", "type": "function",
                "function": {"name": "gitcortex_gcx", "arguments": json.dumps(args)}
            }]}
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()
        for msg, reason in [(delta, None), ({}, "tool_calls" if call else "stop")]:
            chunk = dict(id="gcx-local", object="chat.completion.chunk", created=1,
                         model="fixture", choices=[dict(index=0, delta=msg, finish_reason=reason)])
            self.wfile.write(("data: " + json.dumps(chunk) + "\n\n").encode())
        self.wfile.write(b"data: [DONE]\n\n")


def smoke(root, binary):
    repo = root / "repo"
    repo.mkdir()
    # Use a minimal environment. Never inherit provider credentials or project config.
    env = dict(PATH=os.environ["PATH"], HOME=str(root), GIT_CONFIG_NOSYSTEM="1",
               OPENCODE_DISABLE_MODELS_FETCH="true", OPENCODE_DISABLE_AUTOUPDATE="true",
               OPENCODE_DISABLE_DEFAULT_PLUGINS="true", GCX_DISABLE_SEMANTIC="1",
               GCX_STORE_PATH=str(root / "data"), GCX_CACHE_PATH=str(root / "cache"))
    for category in ("CONFIG", "CACHE", "DATA", "STATE"):
        env["XDG_" + category + "_HOME"] = str(root / category)

    def run(*args):
        return subprocess.run(args, env=env, cwd=repo, capture_output=True, text=True,
                              timeout=90, check=True).stdout

    run("git", "init", "-qb", "main")
    (repo / "lib.rs").write_text("pub fn gcxReviewSentinel731() {}\n")
    run("git", "add", "lib.rs")
    run("git", "-c", "user.name=Test", "-c", "user.email=test@example.invalid",
        "commit", "-qm", "fixture")
    run(binary, "init", "--editor", "none")
    with ThreadingHTTPServer(("127.0.0.1", 0), Provider) as server:
        server.verified = threading.Event()
        threading.Thread(target=server.serve_forever, daemon=True).start()
        config = {
            "enabled_providers": ["fixture"],
            "provider": {"fixture": {"npm": "@ai-sdk/openai-compatible",
                         "models": {"local": {"name": "fixture"}},
                         "options": {"baseURL": f"http://127.0.0.1:{server.server_port}/v1",
                                     "apiKey": "fixture-only"}}},
            "mcp": {"gitcortex": {"type": "local", "command": [str(binary), "serve"],
                                  "environment": {k: v for k, v in env.items() if k.startswith("GCX_")}}},
            "permission": {"*": "deny", "gitcortex_gcx": "allow"}
        }
        (repo / "opencode.json").write_text(json.dumps(config))
        try:
            output = run("opencode", "run", "--format", "json", "--model", "fixture/local",
                         "--title", "Local fixture", "Search using the configured MCP tool.")
            if not server.verified.is_set():
                raise RuntimeError("No verified MCP result. " + output[-800:])
        finally:
            server.shutdown()
    print(json.dumps({"host": run("opencode", "--version").strip(),
                      "binary": run(binary, "--version").strip(), "search_verified": True}))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as folder:
        smoke(Path(folder).resolve(), args.binary.absolute())
