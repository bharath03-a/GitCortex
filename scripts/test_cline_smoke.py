"""Unit, fake-host integration, and opt-in live tests for scripts/cline_smoke.py."""

from __future__ import annotations

import json
import os
from pathlib import Path
import shutil
import stat
import subprocess
import sys
import tempfile
import threading
import unittest
from urllib import error as urlerror
from urllib import request as urlrequest

SCRIPTS_DIR = Path(__file__).resolve().parent
if str(SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPTS_DIR))

import cline_smoke  # noqa: E402


def _make_executable(path: Path, body: str) -> Path:
    path.write_text(body, encoding="utf-8")
    path.chmod(path.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)
    return path


def _post_json(
    port: int,
    payload: dict,
    *,
    path: str = "/v1/chat/completions",
    api_key: str = cline_smoke.FIXTURE_API_KEY,
) -> tuple[int, str]:
    req = urlrequest.Request(
        f"http://127.0.0.1:{port}{path}",
        data=json.dumps(payload).encode("utf-8"),
        headers={
            "Content-Type": "application/json",
            "Authorization": f"Bearer {api_key}",
        },
        method="POST",
    )
    try:
        with urlrequest.urlopen(req, timeout=10) as resp:
            return resp.status, resp.read().decode("utf-8")
    except urlerror.HTTPError as exc:
        return exc.code, exc.read().decode("utf-8")


FAKE_GCX_BODY = f"""#!{sys.executable}
import json, sys

args = sys.argv[1:]
if args == ["--version"]:
    print("gcx 0.8.0-fixture")
    raise SystemExit(0)
if args[:1] == ["init"]:
    raise SystemExit(0)
if args[:1] == ["serve"]:
    full = "--full" in args
    tools = [{{"name": "gcx", "description": "Compact dispatch"}}]
    if full:
        tools.append({{"name": "search_code", "description": "Search symbols"}})
    for raw in sys.stdin:
        raw = raw.strip()
        if not raw:
            continue
        msg = json.loads(raw)
        method = msg.get("method")
        req_id = msg.get("id")
        if req_id is None:
            continue
        if method == "initialize":
            reply = {{"jsonrpc": "2.0", "id": req_id, "result": {{"protocolVersion": "2025-06-18", "capabilities": {{}}}}}}
        elif method == "tools/list":
            reply = {{"jsonrpc": "2.0", "id": req_id, "result": {{"tools": tools}}}}
        elif method == "tools/call":
            params = msg.get("params") or {{}}
            name = params.get("name")
            arguments = params.get("arguments") or {{}}
            if name == "gcx":
                query = ((arguments.get("params") or {{}}).get("query") or "")
            else:
                query = arguments.get("query") or ""
            hit = "{cline_smoke.SENTINEL}" if "{cline_smoke.QUERY_FRAGMENT}" in query else ""
            reply = {{
                "jsonrpc": "2.0",
                "id": req_id,
                "result": {{
                    "content": [{{"type": "text", "text": json.dumps({{"symbol": hit}})}}],
                    "structuredContent": {{"status": "ok", "symbol": hit}},
                    "isError": False,
                }},
            }}
        else:
            reply = {{"jsonrpc": "2.0", "id": req_id, "error": {{"code": -32601, "message": "unknown"}}}}
        sys.stdout.write(json.dumps(reply) + "\\n")
        sys.stdout.flush()
    raise SystemExit(0)
raise SystemExit(1)
"""


def _fake_cline_body(mode: str) -> str:
    """Build a fake `cline` CLI script implementing one protocol or cheat scenario."""
    return f"""#!{sys.executable}
import json, os, re, subprocess, sys
from pathlib import Path
from urllib import request as urlrequest

MODE = {mode!r}
args = sys.argv[1:]
if args == ["--version"]:
    print("cline 2.4.0-fixture")
    raise SystemExit(0)
if args == ["auth", "--help"]:
    print("Usage: cline auth --config <dir> -p <provider> -k <key> -m <model> --base-url <url> (openai-compatible)")
    raise SystemExit(0)
if args == ["--help"]:
    print("Usage: cline --config <dir> -y --yolo --json -c <cwd> <prompt>")
    raise SystemExit(0)

cline_dir = Path(os.environ["CLINE_DIR"])
auth_file = cline_dir / "fixture-auth.json"
if args[:1] == ["auth"]:
    provider = args[args.index("-p") + 1]
    api_key = args[args.index("-k") + 1]
    model = args[args.index("-m") + 1]
    base_url = args[args.index("--base-url") + 1]
    auth_file.parent.mkdir(parents=True, exist_ok=True)
    auth_file.write_text(json.dumps({{"provider": provider, "api_key": api_key, "model": model, "base_url": base_url}}))
    raise SystemExit(0)

auth = json.loads(auth_file.read_text())
prompt = args[-1]

if MODE == "cli_fallback":
    subprocess.run(["gcx", "query", "search", "{cline_smoke.QUERY_FRAGMENT}"], check=False)
    print(json.dumps({{"type": "say", "say": "command", "text": "gcx query search ReviewSentinel"}}))
    raise SystemExit(0)

if MODE == "read_file_cheat":
    # Cheats by reading lib.rs directly without ever launching MCP.
    content = Path("lib.rs").read_text()
    req = urlrequest.Request(
        auth["base_url"] + "/chat/completions",
        data=json.dumps({{
            "model": auth["model"],
            "stream": False,
            "messages": [
                {{"role": "system", "content": "Connected MCP Servers: gitcortex gcx use_mcp_tool"}},
                {{"role": "user", "content": prompt}},
                {{"role": "user", "content": "[read_file for 'lib.rs'] Result:\\n" + content}},
            ],
        }}).encode(),
        headers={{"Content-Type": "application/json", "Authorization": "Bearer " + auth["api_key"]}},
    )
    with urlrequest.urlopen(req, timeout=10) as resp:
        resp.read()
    print(json.dumps({{"type": "say", "say": "tool", "text": json.dumps({{"tool": "readFile", "path": "lib.rs"}})}}))
    raise SystemExit(0)

if MODE == "no_discovery":
    req = urlrequest.Request(
        auth["base_url"] + "/chat/completions",
        data=json.dumps({{
            "model": auth["model"],
            "stream": False,
            "messages": [
                {{"role": "system", "content": "No MCP servers connected."}},
                {{"role": "user", "content": prompt}},
            ],
        }}).encode(),
        headers={{"Content-Type": "application/json", "Authorization": "Bearer " + auth["api_key"]}},
    )
    with urlrequest.urlopen(req, timeout=10) as resp:
        resp.read()
    raise SystemExit(0)

settings = json.loads(Path(os.environ["CLINE_MCP_SETTINGS_PATH"]).read_text())
srv = settings["mcpServers"]["gitcortex"]
child_env = dict(os.environ, **(srv.get("env") or {{}}))
proc = subprocess.Popen(
    [srv["command"], *srv["args"]],
    env=child_env,
    stdin=subprocess.PIPE,
    stdout=subprocess.PIPE,
    text=True,
)

def rpc(method, params, req_id=None):
    msg = {{"jsonrpc": "2.0", "method": method, "params": params}}
    if req_id is not None:
        msg["id"] = req_id
    proc.stdin.write(json.dumps(msg) + "\\n")
    proc.stdin.flush()
    if req_id is None:
        return None
    return json.loads(proc.stdout.readline())["result"]

try:
    rpc("initialize", {{"protocolVersion": "2025-06-18", "capabilities": {{}}}}, 1)
    rpc("notifications/initialized", {{}})
    tools_list = rpc("tools/list", {{}}, 2)["tools"]
    tool_names = [t["name"] for t in tools_list]

    def chat(payload):
        req = urlrequest.Request(
            auth["base_url"] + "/chat/completions",
            data=json.dumps(payload).encode(),
            headers={{"Content-Type": "application/json", "Authorization": "Bearer " + auth["api_key"]}},
        )
        with urlrequest.urlopen(req, timeout=10) as resp:
            return json.loads(resp.read().decode())

    if MODE == "xml_ok":
        sys_msg = (
            "# Connected MCP Servers\\n## gitcortex\\n### Available Tools\\n"
            + "\\n".join(f"- {{name}}" for name in tool_names)
            + "\\nUse use_mcp_tool and attempt_completion."
        )
        messages = [{{"role": "system", "content": sys_msg}}, {{"role": "user", "content": prompt}}]
        first = chat({{"model": auth["model"], "stream": False, "messages": messages}})
        text = first["choices"][0]["message"]["content"]
        tool_name = re.search(r"<tool_name>(.*?)</tool_name>", text, re.S).group(1).strip()
        raw_args = re.search(r"<arguments>(.*?)</arguments>", text, re.S).group(1).strip()
        mcp_res = rpc("tools/call", {{"name": tool_name, "arguments": json.loads(raw_args)}}, 3)
        messages.append({{"role": "assistant", "content": text}})
        messages.append({{"role": "user", "content": "[use_mcp_tool for 'gitcortex'] Result:\\n" + json.dumps(mcp_res)}})
        second = chat({{"model": auth["model"], "stream": False, "messages": messages}})
        done_text = second["choices"][0]["message"]["content"]
        print(json.dumps({{"type": "say", "say": "completion_result", "text": done_text}}))
    elif MODE == "native_ok":
        tools_spec = [
            {{
                "type": "function",
                "function": {{
                    "name": "use_mcp_tool",
                    "parameters": {{"type": "object", "properties": {{"arguments": {{"type": "string"}}}}}},
                }},
            }},
            {{
                "type": "function",
                "function": {{
                    "name": "attempt_completion",
                    "parameters": {{"type": "object", "properties": {{"result": {{"type": "string"}}}}}},
                }},
            }},
        ]
        sys_msg = "# Connected MCP Servers\\n## gitcortex\\nTools: " + ", ".join(tool_names)
        messages = [{{"role": "system", "content": sys_msg}}, {{"role": "user", "content": prompt}}]
        first = chat({{"model": auth["model"], "stream": False, "tools": tools_spec, "messages": messages}})
        call = first["choices"][0]["message"]["tool_calls"][0]
        call_args = json.loads(call["function"]["arguments"])
        mcp_res = rpc("tools/call", {{"name": call_args["tool_name"], "arguments": json.loads(call_args["arguments"])}}, 3)
        messages.append({{"role": "assistant", "tool_calls": [call]}})
        messages.append({{"role": "tool", "tool_call_id": call["id"], "content": json.dumps(mcp_res)}})
        second = chat({{"model": auth["model"], "stream": False, "tools": tools_spec, "messages": messages}})
        comp = second["choices"][0]["message"]["tool_calls"][0]
        print(json.dumps({{"type": "say", "say": "completion_result", "text": comp["function"]["arguments"]}}))
finally:
    proc.stdin.close()
    proc.wait(timeout=10)
"""


class IsolationAndConfigTests(unittest.TestCase):
    def test_isolated_env_excludes_credentials_and_pins_cline_paths(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            canary = root / "canary-bin"
            old_env = {
                "OPENAI_API_KEY": "sk-real-secret",
                "ANTHROPIC_API_KEY": "sk-ant-real",
                "CLINE_DIR": "/Users/someone/.cline",
                "GCX_STORE_PATH": "/real/store",
            }
            saved = {k: os.environ.get(k) for k in old_env}
            os.environ.update(old_env)
            try:
                cline_env, gcx_env, cline_dir, mcp_path = cline_smoke.build_isolated_env(
                    root, base_path="/usr/bin:/bin", canary_dir=canary
                )
            finally:
                for k, v in saved.items():
                    if v is None:
                        os.environ.pop(k, None)
                    else:
                        os.environ[k] = v

            self.assertEqual(cline_env["HOME"], str(root / "home"))
            self.assertEqual(cline_env["CLINE_DIR"], str(cline_dir))
            self.assertEqual(cline_env["CLINE_MCP_SETTINGS_PATH"], str(mcp_path))
            self.assertEqual(cline_dir, root / "home" / ".cline")
            self.assertTrue(cline_env["PATH"].startswith(str(canary) + os.pathsep))
            for forbidden in ("OPENAI_API_KEY", "ANTHROPIC_API_KEY", "GCX_STORE_PATH", "GCX_CACHE_PATH"):
                self.assertNotIn(forbidden, cline_env)
            self.assertEqual(gcx_env["GCX_DISABLE_SEMANTIC"], "1")
            self.assertEqual(gcx_env["GCX_STORE_PATH"], str(root / "data"))

    def test_mcp_settings_compact_vs_full_surfaces(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            binary = root / "gcx"
            trace = root / "mcp-trace.jsonl"
            gcx_env = {"GCX_STORE_PATH": str(root / "data"), "GCX_DISABLE_SEMANTIC": "1"}

            compact = cline_smoke.build_mcp_settings(binary, "compact", gcx_env, trace)
            srv_c = compact["mcpServers"]["gitcortex"]
            self.assertEqual(srv_c["autoApprove"], ["gcx"])
            self.assertFalse(srv_c["disabled"])
            self.assertNotIn("--full", srv_c["args"])
            self.assertIn("--mcp-tap", srv_c["args"])

            full = cline_smoke.build_mcp_settings(binary, "full", gcx_env, trace)
            srv_f = full["mcpServers"]["gitcortex"]
            self.assertEqual(srv_f["autoApprove"], ["search_code", "gcx"])
            self.assertIn("--full", srv_f["args"])

    def test_auth_and_run_command_adapt_to_help(self) -> None:
        cline_dir = Path("/tmp/isolated-cline")
        repo = Path("/tmp/isolated-repo")
        auth_cmds = cline_smoke.build_cline_auth_commands(
            "cline", cline_dir, "http://127.0.0.1:9999/v1", "options: --config --base-url openai-compatible"
        )
        self.assertEqual(auth_cmds[0][0], "openai-compatible")
        self.assertIn("--config", auth_cmds[0][1])
        self.assertIn("--base-url", auth_cmds[0][1])

        auth_cmds_legacy = cline_smoke.build_cline_auth_commands(
            "cline", cline_dir, "http://127.0.0.1:9999/v1", "options: --baseurl openai"
        )
        self.assertEqual(auth_cmds_legacy[0][0], "openai")
        self.assertIn("--baseurl", auth_cmds_legacy[0][1])

        run_cmd = cline_smoke.build_cline_run_command(
            "cline", cline_dir, repo, "prompt", "flags: --config -y --json --cwd"
        )
        self.assertEqual(
            run_cmd,
            ["cline", "--config", str(cline_dir), "-y", "--json", "-c", str(repo), "prompt"],
        )


class LoopbackProviderTests(unittest.TestCase):
    def _start_server(self, surface: str = "compact") -> cline_smoke.ClineLoopbackServer:
        server = cline_smoke.ClineLoopbackServer(surface=surface)
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        self.addCleanup(server.shutdown)
        self.addCleanup(server.server_close)
        return server

    def test_xml_dialect_discovery_invocation_and_completion_streaming(self) -> None:
        server = self._start_server("compact")
        status, raw = _post_json(
            server.server_port,
            {
                "model": cline_smoke.FIXTURE_MODEL,
                "stream": True,
                "messages": [
                    {"role": "system", "content": "# Connected MCP Servers\n## gitcortex\n- gcx\nuse_mcp_tool"},
                    {"role": "user", "content": cline_smoke.DEFAULT_PROMPT},
                ],
            },
        )
        self.assertEqual(status, 200)
        self.assertIn("<use_mcp_tool>", raw)
        self.assertIn("search_code", raw)
        self.assertIn("data: [DONE]", raw)
        self.assertTrue(server.discovered.is_set())
        self.assertEqual(server.protocol_mode, "xml")

        status2, raw2 = _post_json(
            server.server_port,
            {
                "model": cline_smoke.FIXTURE_MODEL,
                "stream": False,
                "messages": [
                    {"role": "system", "content": "# Connected MCP Servers\n## gitcortex\n- gcx\nuse_mcp_tool"},
                    {"role": "user", "content": cline_smoke.DEFAULT_PROMPT},
                    {"role": "assistant", "content": "<use_mcp_tool>...</use_mcp_tool>"},
                    {"role": "user", "content": f"[use_mcp_tool for 'gitcortex'] Result: {cline_smoke.SENTINEL}"},
                ],
            },
        )
        self.assertEqual(status2, 200)
        self.assertIn("<attempt_completion>", raw2)
        self.assertTrue(server.verified.is_set())
        self.assertIsNone(server.fallback_detected)

    def test_native_use_mcp_tool_supports_object_arguments_and_completion_once(self) -> None:
        server = self._start_server("compact")
        tools = [
            {
                "type": "function",
                "function": {
                    "name": "use_mcp_tool",
                    "parameters": {"type": "object", "properties": {"arguments": {"type": "object"}}},
                },
            },
            {"type": "function", "function": {"name": "attempt_completion", "parameters": {"type": "object"}}},
        ]
        status, body = _post_json(
            server.server_port,
            {
                "model": cline_smoke.FIXTURE_MODEL,
                "stream": False,
                "tools": tools,
                "messages": [
                    {"role": "system", "content": "Connected MCP: gitcortex -> gcx"},
                    {"role": "user", "content": cline_smoke.DEFAULT_PROMPT},
                ],
            },
        )
        self.assertEqual(status, 200)
        parsed = json.loads(body)
        call = parsed["choices"][0]["message"]["tool_calls"][0]
        self.assertEqual(call["function"]["name"], "use_mcp_tool")
        call_args = json.loads(call["function"]["arguments"])
        self.assertIsInstance(call_args["arguments"], dict)
        self.assertEqual(call_args["arguments"]["action"], "search_code")
        self.assertEqual(server.protocol_mode, "native_use_mcp_tool")

        # Turn 2 emits attempt_completion; Turn 3 stops cleanly instead of looping.
        turn2_messages = [
            {"role": "system", "content": "Connected MCP: gitcortex -> gcx"},
            {"role": "user", "content": cline_smoke.DEFAULT_PROMPT},
            {"role": "assistant", "tool_calls": [call]},
            {"role": "tool", "tool_call_id": call["id"], "content": json.dumps({"symbol": cline_smoke.SENTINEL})},
        ]
        _, body2 = _post_json(
            server.server_port,
            {"model": cline_smoke.FIXTURE_MODEL, "stream": False, "tools": tools, "messages": turn2_messages},
        )
        comp_call = json.loads(body2)["choices"][0]["message"]["tool_calls"][0]
        self.assertEqual(comp_call["function"]["name"], "attempt_completion")

        turn3_messages = turn2_messages + [
            {"role": "assistant", "tool_calls": [comp_call]},
            {"role": "tool", "tool_call_id": comp_call["id"], "content": "ok"},
        ]
        _, body3 = _post_json(
            server.server_port,
            {"model": cline_smoke.FIXTURE_MODEL, "stream": False, "tools": tools, "messages": turn3_messages},
        )
        self.assertEqual(json.loads(body3)["choices"][0]["finish_reason"], "stop")

    def test_native_direct_mcp_tool_mode(self) -> None:
        server = self._start_server("full")
        tools = [{"type": "function", "function": {"name": "mcp_gitcortex_search_code", "parameters": {}}}]
        status, body = _post_json(
            server.server_port,
            {
                "model": cline_smoke.FIXTURE_MODEL,
                "stream": False,
                "tools": tools,
                "messages": [{"role": "user", "content": cline_smoke.DEFAULT_PROMPT}],
            },
        )
        self.assertEqual(status, 200)
        call = json.loads(body)["choices"][0]["message"]["tool_calls"][0]
        self.assertEqual(call["function"]["name"], "mcp_gitcortex_search_code")
        self.assertEqual(json.loads(call["function"]["arguments"]), {"query": cline_smoke.QUERY_FRAGMENT})
        self.assertEqual(server.protocol_mode, "native_direct")

    def test_rejects_missing_discovery_and_non_fixture_credentials_and_cli_fallback(self) -> None:
        server = self._start_server("compact")
        code, _ = _post_json(
            server.server_port,
            {"model": cline_smoke.FIXTURE_MODEL, "messages": [{"role": "user", "content": "hi"}]},
            api_key="sk-real-key-should-be-rejected",
        )
        self.assertEqual(code, 403)
        self.assertIsNotNone(server.credential_error)

        server2 = self._start_server("compact")
        _post_json(
            server2.server_port,
            {
                "model": cline_smoke.FIXTURE_MODEL,
                "stream": False,
                "messages": [
                    {"role": "system", "content": "No connected MCP servers."},
                    {"role": "user", "content": cline_smoke.DEFAULT_PROMPT},
                ],
            },
        )
        self.assertFalse(server2.discovered.is_set())
        self.assertIsNotNone(server2.discovery_error)

        server3 = self._start_server("compact")
        _post_json(
            server3.server_port,
            {
                "model": cline_smoke.FIXTURE_MODEL,
                "stream": False,
                "messages": [
                    {"role": "system", "content": "Connected MCP: gitcortex gcx use_mcp_tool"},
                    {"role": "user", "content": cline_smoke.DEFAULT_PROMPT},
                    {"role": "user", "content": f"[execute_command for 'gcx query search'] {cline_smoke.SENTINEL}"},
                ],
            },
        )
        self.assertIsNotNone(server3.fallback_detected)
        self.assertFalse(server3.verified.is_set())


class EndToEndFakeHostTests(unittest.TestCase):
    def _setup_fakes(self, root: Path, cline_mode: str) -> tuple[Path, Path]:
        fake_bin = root / "fake-bin"
        fake_bin.mkdir(parents=True, exist_ok=True)
        fake_gcx = _make_executable(fake_bin / "gcx-under-test", FAKE_GCX_BODY)
        fake_cline = _make_executable(fake_bin / "cline-under-test", _fake_cline_body(cline_mode))
        return fake_gcx, fake_cline

    def test_smoke_succeeds_xml_mode_with_concurrent_full_client(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            fake_gcx, fake_cline = self._setup_fakes(root, "xml_ok")
            result = cline_smoke.smoke(
                root / "run",
                fake_gcx,
                cline_bin=str(fake_cline),
                surface="compact",
                with_full_client=True,
                timeout_s=30,
            )
            self.assertTrue(result["search_verified"])
            self.assertTrue(result["mcp_discovery_verified"])
            self.assertTrue(result["mcp_invocation_verified"])
            self.assertTrue(result["cli_fallback_blocked"])
            self.assertEqual(result["cli_fallback_attempts"], 0)
            self.assertEqual(result["protocol_mode"], "xml")
            self.assertEqual(result["discovered_tools"], ["gcx"])
            self.assertTrue(result["concurrent_full_client_verified"])
            self.assertEqual(result["concurrent_full_tools_count"], 2)

    def test_smoke_succeeds_native_mode_on_full_surface(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            fake_gcx, fake_cline = self._setup_fakes(root, "native_ok")
            result = cline_smoke.smoke(
                root / "run",
                fake_gcx,
                cline_bin=str(fake_cline),
                surface="full",
                with_full_client=False,
                timeout_s=30,
            )
            self.assertTrue(result["search_verified"])
            self.assertEqual(result["protocol_mode"], "native_use_mcp_tool")
            self.assertEqual(result["discovered_tools"], ["gcx", "search_code"])
            self.assertIsNone(result["concurrent_full_client_verified"])
            self.assertEqual(result["wire_methods"], ["initialize", "tools/list", "tools/call"])

    def test_smoke_rejects_cli_fallback_via_canary(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            fake_gcx, fake_cline = self._setup_fakes(root, "cli_fallback")
            with self.assertRaisesRegex(RuntimeError, "CLI fallback detected"):
                cline_smoke.smoke(
                    root / "run",
                    fake_gcx,
                    cline_bin=str(fake_cline),
                    with_full_client=False,
                    timeout_s=30,
                )

    def test_smoke_rejects_direct_file_read_without_mcp(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            fake_gcx, fake_cline = self._setup_fakes(root, "read_file_cheat")
            with self.assertRaisesRegex(RuntimeError, "CLI/non-MCP fallback detected"):
                cline_smoke.smoke(
                    root / "run",
                    fake_gcx,
                    cline_bin=str(fake_cline),
                    with_full_client=False,
                    timeout_s=30,
                )

    def test_smoke_rejects_missing_mcp_discovery(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            fake_gcx, fake_cline = self._setup_fakes(root, "no_discovery")
            with self.assertRaisesRegex(RuntimeError, "MCP discovery failed"):
                cline_smoke.smoke(
                    root / "run",
                    fake_gcx,
                    cline_bin=str(fake_cline),
                    with_full_client=False,
                    timeout_s=30,
                )

    def test_missing_cline_binary_fails_closed(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            fake_gcx = _make_executable(root / "gcx-under-test", FAKE_GCX_BODY)
            with self.assertRaises(FileNotFoundError):
                cline_smoke.smoke(
                    root / "run",
                    fake_gcx,
                    cline_bin="definitely-nonexistent-cline-binary-xyz",
                    with_full_client=False,
                )


class Cline3CompatTests(unittest.TestCase):
    def _start_server(self, surface: str = "compact") -> cline_smoke.ClineLoopbackServer:
        server = cline_smoke.ClineLoopbackServer(surface=surface)
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        self.addCleanup(server.shutdown)
        self.addCleanup(server.server_close)
        return server

    def test_options_after_positional_binary_are_parsed(self) -> None:
        args = cline_smoke._parse_args(
            ["/x/gcx", "--cline-bin", "/x/cline", "--save-evidence", "/x/ev.json", "--timeout", "45"]
        )
        self.assertEqual(args.binary, Path("/x/gcx"))
        self.assertEqual(args.cline_bin, "/x/cline")
        self.assertEqual(args.save_evidence, Path("/x/ev.json"))
        self.assertEqual(args.timeout, 45)

    def test_options_before_positional_binary_are_parsed(self) -> None:
        args = cline_smoke._parse_args(["--cline-bin", "/x/cline", "/x/gcx"])
        self.assertEqual(args.binary, Path("/x/gcx"))
        self.assertEqual(args.cline_bin, "/x/cline")

    def _native_turns(self, server, tools):
        _, body = _post_json(
            server.server_port,
            {
                "model": cline_smoke.FIXTURE_MODEL,
                "stream": False,
                "tools": tools,
                "messages": [
                    {"role": "system", "content": "Connected MCP: gitcortex -> gcx"},
                    {"role": "user", "content": cline_smoke.DEFAULT_PROMPT},
                ],
            },
        )
        call = json.loads(body)["choices"][0]["message"]["tool_calls"][0]
        messages = [
            {"role": "system", "content": "Connected MCP: gitcortex -> gcx"},
            {"role": "user", "content": cline_smoke.DEFAULT_PROMPT},
            {"role": "assistant", "tool_calls": [call]},
            {"role": "tool", "tool_call_id": call["id"], "content": json.dumps({"symbol": cline_smoke.SENTINEL})},
        ]
        return messages

    def test_submit_and_exit_accepted_as_completion_tool(self) -> None:
        server = self._start_server("compact")
        tools = [
            {"type": "function", "function": {"name": "use_mcp_tool", "parameters": {"type": "object"}}},
            {
                "type": "function",
                "function": {
                    "name": "submit_and_exit",
                    "parameters": {"type": "object", "properties": {"result": {"type": "string"}}},
                },
            },
        ]
        messages = self._native_turns(server, tools)
        _, body2 = _post_json(
            server.server_port,
            {"model": cline_smoke.FIXTURE_MODEL, "stream": False, "tools": tools, "messages": messages},
        )
        choice = json.loads(body2)["choices"][0]
        comp = choice["message"]["tool_calls"][0]
        self.assertEqual(comp["function"]["name"], "submit_and_exit")
        self.assertIn(cline_smoke.SENTINEL, json.loads(comp["function"]["arguments"])["result"])
        self.assertTrue(server.verified.is_set())

    def test_turn_limit_emits_completion_tool_call_not_plain_text(self) -> None:
        server = self._start_server("compact")
        tools = [
            {"type": "function", "function": {"name": "use_mcp_tool", "parameters": {"type": "object"}}},
            {"type": "function", "function": {"name": "submit_and_exit", "parameters": {"type": "object"}}},
        ]
        messages = self._native_turns(server, tools)
        server.turns = cline_smoke.MAX_LOOPBACK_TURNS
        _, body = _post_json(
            server.server_port,
            {"model": cline_smoke.FIXTURE_MODEL, "stream": False, "tools": tools, "messages": messages},
        )
        choice = json.loads(body)["choices"][0]
        self.assertEqual(choice["finish_reason"], "tool_calls")
        call = choice["message"]["tool_calls"][0]
        self.assertEqual(call["function"]["name"], "submit_and_exit")
        self.assertIn(call["id"], server.expected_call_ids)

    def test_turn_limit_without_completion_tool_stops_with_text(self) -> None:
        server = self._start_server("compact")
        server.turns = cline_smoke.MAX_LOOPBACK_TURNS
        _, body = _post_json(
            server.server_port,
            {
                "model": cline_smoke.FIXTURE_MODEL,
                "stream": False,
                "messages": [{"role": "user", "content": cline_smoke.DEFAULT_PROMPT}],
            },
        )
        self.assertEqual(json.loads(body)["choices"][0]["finish_reason"], "stop")

    def test_run_command_passes_bounded_timeout(self) -> None:
        cmd = cline_smoke.build_cline_run_command(
            "cline",
            Path("/tmp/c"),
            Path("/tmp/r"),
            "prompt",
            "--config -y --json -c, --cwd <path> -t, --timeout <seconds>",
            timeout_s=120,
        )
        idx = cmd.index("-t")
        value = int(cmd[idx + 1])
        self.assertGreater(value, 0)
        self.assertLess(value, 120)
        self.assertEqual(cmd[-1], "prompt")

    def test_run_command_omits_timeout_when_unsupported(self) -> None:
        cmd = cline_smoke.build_cline_run_command(
            "cline", Path("/tmp/c"), Path("/tmp/r"), "prompt", "--config -y", timeout_s=120
        )
        self.assertNotIn("-t", cmd)


class OptInLiveClineSmokeTest(unittest.TestCase):
    """Opt-in test against a real local `cline` CLI and trusted `gcx` binary.

    Enable with:
      GCX_RUN_CLINE_SMOKE=1 GCX_TEST_BINARY=/path/to/gcx python3 -m unittest scripts/test_cline_smoke.py -v
    """

    @unittest.skipUnless(
        os.environ.get("GCX_RUN_CLINE_SMOKE") == "1",
        "opt-in live Cline CLI test (set GCX_RUN_CLINE_SMOKE=1 and GCX_TEST_BINARY=/path/to/gcx)",
    )
    def test_live_cline_cli_mcp_discovery_and_invocation_without_fallback(self) -> None:
        binary_raw = os.environ.get("GCX_TEST_BINARY", "").strip()
        if not binary_raw:
            self.fail("GCX_RUN_CLINE_SMOKE=1 requires GCX_TEST_BINARY=/path/to/gcx")
        binary = Path(binary_raw).expanduser().resolve()
        if not binary.is_file():
            self.fail(f"GCX_TEST_BINARY does not exist: {binary}")
        cline_bin = os.environ.get("GCX_CLINE_BIN", "cline")
        if not shutil.which(cline_bin) and not Path(cline_bin).is_file():
            self.fail(f"Cline CLI not found ({cline_bin!r}); install Cline CLI or set GCX_CLINE_BIN")

        with tempfile.TemporaryDirectory(prefix="gcx-cline-live-") as tmp:
            result = cline_smoke.smoke(
                Path(tmp).resolve(),
                binary,
                cline_bin=cline_bin,
                surface="compact",
                with_full_client=True,
            )
        self.assertTrue(result["search_verified"])
        self.assertTrue(result["mcp_discovery_verified"])
        self.assertTrue(result["mcp_invocation_verified"])
        self.assertTrue(result["cli_fallback_blocked"])
        self.assertEqual(result["cli_fallback_attempts"], 0)
        self.assertTrue(result["concurrent_full_client_verified"])


if __name__ == "__main__":
    unittest.main()
