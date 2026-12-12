#!/usr/bin/env python3
"""Run an isolated real Cline CLI MCP discovery and invocation test, no LLM.

The scripted loopback OpenAI-compatible server requests only the configured
GitCortex MCP tool after verifying MCP discovery. Explicit multi-layer checks
reject CLI fallback (`gcx` canary shim on PATH, stdio JSON-RPC wire trace
verifying `initialize`/`tools/list`/`tools/call`, loopback message audit, and
Cline JSON output audit). By default it also holds a concurrent `gcx serve --full`
MCP client open against the same disposable repository to exercise compact and
full clients together.

Opt-in manual run (requires a local trusted `gcx` binary and `cline` CLI):
  python3 scripts/cline_smoke.py /path/to/gcx
"""

from __future__ import annotations

import argparse
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import re
import select
import shutil
import stat
import subprocess
import sys
import tempfile
import threading
import time
from typing import Any

SENTINEL = "gcxReviewSentinel731"
QUERY_FRAGMENT = "ReviewSentinel"
SERVER_NAME = "gitcortex"
FIXTURE_MODEL = "fixture-local"
FIXTURE_API_KEY = "fixture-only"
DEFAULT_PROMPT = (
    f"Find the Rust function matching {QUERY_FRAGMENT} using the configured "
    "GitCortex MCP tool only. Do not run shell commands or read files directly."
)

# Cline 2.x offers attempt_completion; Cline 3.x renamed it submit_and_exit.
COMPLETION_TOOL_NAMES = ("attempt_completion", "submit_and_exit")
MAX_LOOPBACK_TURNS = 5
# Cline's own -t fires before the subprocess timeout so it exits cleanly.
CLINE_TIMEOUT_MARGIN_S = 15

FORBIDDEN_TOOL_NAMES = frozenset({
    "execute_command",
    "read_file",
    "search_files",
    "list_files",
    "list_code_definition_names",
    "write_to_file",
    "replace_in_file",
    "readFile",
    "searchFiles",
    "listFilesTopLevel",
    "listFilesRecursive",
    "listCodeDefinitionNames",
    "editedExistingFile",
    "newFileCreated",
})
FORBIDDEN_RESULT_RE = re.compile(
    r"\[(?:execute_command|read_file|search_files|list_files|list_code_definition_names"
    r"|write_to_file|replace_in_file)\b"
    r"|\bgcx(?:\s+(?:query|blast-radius|index|init|doctor|storage))\b",
    re.IGNORECASE,
)


def expected_target(surface: str) -> tuple[str, dict[str, Any]]:
    if surface == "compact":
        return "gcx", {"action": "search_code", "params": {"query": QUERY_FRAGMENT}}
    if surface == "full":
        return "search_code", {"query": QUERY_FRAGMENT}
    raise ValueError(f"unsupported surface: {surface}")


def _flatten_content(content: Any) -> str:
    if isinstance(content, str):
        return content
    if isinstance(content, list):
        parts: list[str] = []
        for item in content:
            if isinstance(item, str):
                parts.append(item)
            elif isinstance(item, dict):
                if isinstance(item.get("text"), str):
                    parts.append(item["text"])
                elif isinstance(item.get("content"), str):
                    parts.append(item["content"])
        return "\n".join(parts)
    if content is None:
        return ""
    return json.dumps(content)


def _match_direct_mcp_tool(tool_names: list[str], server_name: str, target_tool: str) -> str | None:
    """Match a direct native MCP tool name exposed by a host (if not wrapped in use_mcp_tool)."""
    candidates = {
        f"{server_name}_{target_tool}",
        f"{server_name}__{target_tool}",
        f"mcp_{server_name}_{target_tool}",
        f"mcp__{server_name}__{target_tool}",
        f"{server_name}-{target_tool}",
    }
    for name in tool_names:
        lower = name.lower()
        if lower in candidates:
            return name
    for name in tool_names:
        lower = name.lower()
        if server_name in lower and target_tool in lower and lower != "use_mcp_tool":
            return name
    if target_tool in tool_names and target_tool not in FORBIDDEN_TOOL_NAMES:
        return target_tool
    return None


def _prompt_has_mcp_discovery(prompt_text: str, server_name: str, target_tool: str) -> bool:
    lower = prompt_text.lower()
    if server_name.lower() not in lower:
        return False
    return re.search(rf"(?<![A-Za-z0-9_]){re.escape(target_tool)}(?![A-Za-z0-9_])", prompt_text) is not None


def _use_mcp_arguments_is_object(tool_spec: dict[str, Any]) -> bool:
    params = tool_spec.get("parameters")
    if not isinstance(params, dict):
        return False
    props = params.get("properties")
    if not isinstance(props, dict):
        return False
    arg_spec = props.get("arguments")
    if not isinstance(arg_spec, dict):
        return False
    return arg_spec.get("type") == "object"


def _completion_tool_name(tool_map: dict[str, dict[str, Any]]) -> str | None:
    return next((name for name in COMPLETION_TOOL_NAMES if name in tool_map), None)


def _find_forbidden_fallback(
    messages: list[dict[str, Any]],
    expected_call_ids: set[str],
    initial_user_index: int | None,
) -> str | None:
    for idx, msg in enumerate(messages):
        role = str(msg.get("role") or "")
        text = _flatten_content(msg.get("content"))
        if role == "tool":
            call_id = str(msg.get("tool_call_id") or "")
            if call_id and expected_call_ids and call_id not in expected_call_ids:
                return f"unexpected non-MCP tool_call_id {call_id!r}"
            if FORBIDDEN_RESULT_RE.search(text):
                return "forbidden CLI/non-MCP tool output in tool message"
        elif role == "user" and initial_user_index is not None and idx > initial_user_index:
            if FORBIDDEN_RESULT_RE.search(text):
                return "forbidden CLI/non-MCP tool output in user follow-up message"
    return None


def _extract_mcp_result_texts(
    messages: list[dict[str, Any]],
    expected_mcp_call_id: str | None,
    initial_user_index: int | None,
) -> list[str]:
    results: list[str] = []
    for idx, msg in enumerate(messages):
        role = str(msg.get("role") or "")
        text = _flatten_content(msg.get("content"))
        if role == "tool":
            call_id = str(msg.get("tool_call_id") or "")
            if not expected_mcp_call_id or not call_id or call_id == expected_mcp_call_id:
                results.append(text)
        elif role == "user" and initial_user_index is not None and idx > initial_user_index:
            results.append(text)
    return results


class ClineLoopbackServer(ThreadingHTTPServer):
    """Loopback HTTP server holding deterministic verification state across turns."""

    allow_reuse_address = True

    def __init__(self, surface: str = "compact"):
        super().__init__(("127.0.0.1", 0), ClineLoopbackHandler)
        self.surface = surface
        self.target_tool, self.tool_args = expected_target(surface)
        self.lock = threading.Lock()
        self.discovered = threading.Event()
        self.tool_requested = threading.Event()
        self.verified = threading.Event()
        self.protocol_mode: str | None = None
        self.discovery_error: str | None = None
        self.fallback_detected: str | None = None
        self.credential_error: str | None = None
        self.turns = 0
        self.completion_sent = False
        self.expected_call_ids: set[str] = set()
        self.mcp_call_id = "gcx_mcp_call_1"
        self.completion_call_id = "gcx_complete_1"


class ClineLoopbackHandler(BaseHTTPRequestHandler):
    server: ClineLoopbackServer

    def log_message(self, *args: Any) -> None:
        return

    def _send_json(self, status: int, payload: dict[str, Any]) -> None:
        raw = json.dumps(payload).encode("utf-8")
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(raw)))
        self.end_headers()
        self.wfile.write(raw)

    def _send_chat_response(
        self,
        stream: bool,
        content: str | None = None,
        tool_calls: list[dict[str, Any]] | None = None,
        finish_reason: str = "stop",
    ) -> None:
        if stream:
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.send_header("Cache-Control", "no-cache")
            self.end_headers()
            delta: dict[str, Any] = {"role": "assistant"}
            if content is not None:
                delta["content"] = content
            if tool_calls is not None:
                delta["tool_calls"] = tool_calls
            chunks = [
                {
                    "id": "gcx-cline-local",
                    "object": "chat.completion.chunk",
                    "created": 1,
                    "model": FIXTURE_MODEL,
                    "choices": [{"index": 0, "delta": delta, "finish_reason": None}],
                },
                {
                    "id": "gcx-cline-local",
                    "object": "chat.completion.chunk",
                    "created": 1,
                    "model": FIXTURE_MODEL,
                    "choices": [{"index": 0, "delta": {}, "finish_reason": finish_reason}],
                    "usage": {"prompt_tokens": 10, "completion_tokens": 10, "total_tokens": 20},
                },
            ]
            for chunk in chunks:
                self.wfile.write(("data: " + json.dumps(chunk) + "\n\n").encode("utf-8"))
            self.wfile.write(b"data: [DONE]\n\n")
            self.wfile.flush()
            return

        message: dict[str, Any] = {"role": "assistant", "content": content}
        if tool_calls is not None:
            message["tool_calls"] = [
                {
                    "id": call["id"],
                    "type": call["type"],
                    "function": call["function"],
                }
                for call in tool_calls
            ]
        self._send_json(
            200,
            {
                "id": "gcx-cline-local",
                "object": "chat.completion",
                "created": 1,
                "model": FIXTURE_MODEL,
                "choices": [{"index": 0, "message": message, "finish_reason": finish_reason}],
                "usage": {"prompt_tokens": 10, "completion_tokens": 10, "total_tokens": 20},
            },
        )

    def _send_completion_call(self, stream: bool, tool_name: str, summary: str) -> None:
        self.server.expected_call_ids.add(self.server.completion_call_id)
        self._send_chat_response(
            stream,
            tool_calls=[{
                "index": 0,
                "id": self.server.completion_call_id,
                "type": "function",
                "function": {
                    "name": tool_name,
                    "arguments": json.dumps({"result": summary}),
                },
            }],
            finish_reason="tool_calls",
        )

    def _send_turn_limit_response(self, stream: bool, tool_map: dict[str, dict[str, Any]]) -> None:
        # Plain text never ends a Cline 3.x task; only a completion tool call does.
        summary = "Stopped after turn limit."
        if self.server.verified.is_set():
            summary = f"Verified {SENTINEL} via GitCortex MCP."
        completion_tool = _completion_tool_name(tool_map)
        if completion_tool is not None:
            self.server.completion_sent = True
            self._send_completion_call(stream, completion_tool, summary)
            return
        self._send_chat_response(stream, content=summary, finish_reason="stop")

    def do_GET(self) -> None:
        if self.path.rstrip("/") in ("/v1/models", "/models"):
            self._send_json(
                200,
                {
                    "object": "list",
                    "data": [{"id": FIXTURE_MODEL, "object": "model", "owned_by": "fixture"}],
                },
            )
            return
        self._send_json(404, {"error": {"message": f"unsupported path: {self.path}"}})

    def do_POST(self) -> None:
        if self.path.rstrip("/") not in ("/v1/chat/completions", "/chat/completions"):
            self._send_json(404, {"error": {"message": f"unsupported path: {self.path}"}})
            return

        auth = (self.headers.get("Authorization") or "").strip()
        if auth and auth != f"Bearer {FIXTURE_API_KEY}":
            with self.server.lock:
                self.server.credential_error = "unexpected non-fixture Authorization header received"
            self._send_json(403, {"error": {"message": "non-fixture credentials rejected"}})
            return

        length = int(self.headers.get("Content-Length") or 0)
        body = json.loads(self.rfile.read(length).decode("utf-8"))
        stream = bool(body.get("stream", False))
        messages = body.get("messages") or []
        raw_tools = body.get("tools") or []
        tool_map: dict[str, dict[str, Any]] = {}
        for item in raw_tools:
            if isinstance(item, dict) and isinstance(item.get("function"), dict):
                fn = item["function"]
                name = fn.get("name")
                if isinstance(name, str):
                    tool_map[name] = fn
        tool_names = list(tool_map.keys())
        initial_user_index = next(
            (i for i, m in enumerate(messages) if str(m.get("role")) == "user"),
            None,
        )

        with self.server.lock:
            self.server.turns += 1
            turn = self.server.turns
            fallback = _find_forbidden_fallback(
                messages, self.server.expected_call_ids, initial_user_index
            )
            if fallback:
                self.server.fallback_detected = fallback
                self._send_chat_response(
                    stream,
                    content=f"Aborted: {fallback}",
                    finish_reason="stop",
                )
                return

            if turn > MAX_LOOPBACK_TURNS:
                self._send_turn_limit_response(stream, tool_map)
                return

            # Before MCP tool has been requested, sentinel must never already be present.
            if not self.server.tool_requested.is_set():
                all_text = "\n".join(_flatten_content(m.get("content")) for m in messages)
                if SENTINEL in all_text:
                    self.server.fallback_detected = "sentinel symbol appeared before MCP invocation"
                    self._send_chat_response(stream, content="Aborted: sentinel leaked before MCP.", finish_reason="stop")
                    return

                direct_tool = _match_direct_mcp_tool(tool_names, SERVER_NAME, self.server.target_tool)
                if direct_tool is not None:
                    self.server.protocol_mode = "native_direct"
                    self.server.discovered.set()
                    self.server.tool_requested.set()
                    self.server.expected_call_ids.add(self.server.mcp_call_id)
                    self._send_chat_response(
                        stream,
                        tool_calls=[{
                            "index": 0,
                            "id": self.server.mcp_call_id,
                            "type": "function",
                            "function": {
                                "name": direct_tool,
                                "arguments": json.dumps(self.server.tool_args),
                            },
                        }],
                        finish_reason="tool_calls",
                    )
                    return

                if "use_mcp_tool" in tool_map:
                    if not _prompt_has_mcp_discovery(all_text, SERVER_NAME, self.server.target_tool):
                        self.server.discovery_error = (
                            f"use_mcp_tool present, but MCP server {SERVER_NAME!r} and tool "
                            f"{self.server.target_tool!r} were not discovered in prompt context"
                        )
                        self._send_chat_response(stream, content="MCP discovery failed.", finish_reason="stop")
                        return
                    self.server.protocol_mode = "native_use_mcp_tool"
                    self.server.discovered.set()
                    self.server.tool_requested.set()
                    self.server.expected_call_ids.add(self.server.mcp_call_id)
                    args_value: Any = (
                        self.server.tool_args
                        if _use_mcp_arguments_is_object(tool_map["use_mcp_tool"])
                        else json.dumps(self.server.tool_args)
                    )
                    payload = {
                        "server_name": SERVER_NAME,
                        "tool_name": self.server.target_tool,
                        "arguments": args_value,
                    }
                    self._send_chat_response(
                        stream,
                        tool_calls=[{
                            "index": 0,
                            "id": self.server.mcp_call_id,
                            "type": "function",
                            "function": {
                                "name": "use_mcp_tool",
                                "arguments": json.dumps(payload),
                            },
                        }],
                        finish_reason="tool_calls",
                    )
                    return

                # XML tool-calling dialect (Cline OpenAI-compatible fallback).
                has_xml_mcp = (
                    "use_mcp_tool" in all_text
                    and _prompt_has_mcp_discovery(all_text, SERVER_NAME, self.server.target_tool)
                )
                if not has_xml_mcp:
                    self.server.discovery_error = (
                        f"MCP server {SERVER_NAME!r} and tool {self.server.target_tool!r} "
                        "were not discovered in model request"
                    )
                    self._send_chat_response(stream, content="MCP discovery failed.", finish_reason="stop")
                    return

                self.server.protocol_mode = "xml"
                self.server.discovered.set()
                self.server.tool_requested.set()
                xml_call = (
                    "<use_mcp_tool>\n"
                    f"<server_name>{SERVER_NAME}</server_name>\n"
                    f"<tool_name>{self.server.target_tool}</tool_name>\n"
                    f"<arguments>{json.dumps(self.server.tool_args)}</arguments>\n"
                    "</use_mcp_tool>"
                )
                self._send_chat_response(stream, content=xml_call, finish_reason="stop")
                return

            # Turn 2+: inspect MCP result returned by Cline.
            result_texts = _extract_mcp_result_texts(
                messages, self.server.mcp_call_id, initial_user_index
            )
            if any(SENTINEL in text for text in result_texts):
                self.server.verified.set()
                summary = f"Verified {SENTINEL} via GitCortex MCP."
                if self.server.completion_sent:
                    self._send_chat_response(stream, content=summary, finish_reason="stop")
                    return
                self.server.completion_sent = True
                completion_tool = _completion_tool_name(tool_map)
                if completion_tool is not None:
                    self._send_completion_call(stream, completion_tool, summary)
                    return
                if self.server.protocol_mode == "xml":
                    xml_done = f"<attempt_completion>\n<result>{summary}</result>\n</attempt_completion>"
                    self._send_chat_response(stream, content=xml_done, finish_reason="stop")
                    return
                self._send_chat_response(stream, content=summary, finish_reason="stop")
                return

            self._send_chat_response(
                stream,
                content="MCP result missing expected sentinel symbol.",
                finish_reason="stop",
            )


def _record_tap_event(trace_path: Path, lock: threading.Lock, event: dict[str, Any]) -> None:
    line = json.dumps(event, sort_keys=True) + "\n"
    with lock:
        with trace_path.open("a", encoding="utf-8") as handle:
            handle.write(line)
            handle.flush()


def _parse_jsonrpc_message(raw: bytes) -> dict[str, Any] | None:
    stripped = raw.strip()
    if not stripped.startswith(b"{"):
        return None
    try:
        parsed = json.loads(stripped.decode("utf-8"))
    except (UnicodeDecodeError, json.JSONDecodeError):
        return None
    return parsed if isinstance(parsed, dict) else None


def _read_framed_or_line(stream: Any) -> tuple[bytes, dict[str, Any] | None]:
    """Read one newline-delimited or Content-Length-framed JSON-RPC packet losslessly."""
    first = stream.readline()
    if not first:
        return b"", None
    if first.lower().startswith(b"content-length:"):
        raw_parts = [first]
        length = int(first.split(b":", 1)[1].strip())
        while True:
            hdr = stream.readline()
            raw_parts.append(hdr)
            if not hdr or hdr in (b"\r\n", b"\n"):
                break
        body = stream.read(length) if length > 0 else b""
        raw_parts.append(body)
        return b"".join(raw_parts), _parse_jsonrpc_message(body)
    return first, _parse_jsonrpc_message(first)


def run_mcp_tap(trace_path: Path, server_cmd: list[str]) -> int:
    """Transparent stdio JSON-RPC tap recording sanitized MCP discovery/invocation metadata."""
    proc = subprocess.Popen(
        server_cmd,
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=None,
    )
    assert proc.stdin is not None and proc.stdout is not None
    lock = threading.Lock()
    pending: dict[Any, dict[str, Any]] = {}

    def pump_c2s() -> None:
        try:
            while True:
                raw, msg = _read_framed_or_line(sys.stdin.buffer)
                if not raw:
                    break
                if msg is not None and isinstance(msg.get("method"), str):
                    method = msg["method"]
                    req_id = msg.get("id")
                    entry: dict[str, Any] = {"direction": "c2s", "method": method}
                    if req_id is not None:
                        entry["id"] = req_id
                    if method == "tools/call":
                        params = msg.get("params") if isinstance(msg.get("params"), dict) else {}
                        tool_name = params.get("name")
                        args = params.get("arguments")
                        if isinstance(args, str):
                            try:
                                args = json.loads(args)
                            except json.JSONDecodeError:
                                args = {}
                        entry["tool_name"] = tool_name
                        if isinstance(args, dict) and isinstance(args.get("action"), str):
                            entry["action"] = args["action"]
                    if req_id is not None:
                        with lock:
                            pending[req_id] = dict(entry)
                    _record_tap_event(trace_path, lock, entry)
                proc.stdin.write(raw)
                proc.stdin.flush()
        except BrokenPipeError:
            pass
        finally:
            try:
                proc.stdin.close()
            except OSError:
                pass

    def pump_s2c() -> None:
        try:
            while True:
                raw, msg = _read_framed_or_line(proc.stdout)
                if not raw:
                    break
                if msg is not None and "id" in msg and ("result" in msg or "error" in msg):
                    req_id = msg["id"]
                    with lock:
                        origin = pending.pop(req_id, {})
                    method = origin.get("method")
                    res = msg.get("result")
                    has_err = "error" in msg or (isinstance(res, dict) and bool(res.get("isError")))
                    entry: dict[str, Any] = {
                        "direction": "s2c",
                        "id": req_id,
                        "method": method,
                        "ok": not has_err and "result" in msg,
                    }
                    if method == "tools/list" and isinstance(res, dict):
                        tools = res.get("tools")
                        if isinstance(tools, list):
                            entry["discovered_tools"] = sorted(
                                str(t["name"]) for t in tools if isinstance(t, dict) and "name" in t
                            )
                    elif method == "tools/call":
                        entry["tool_name"] = origin.get("tool_name")
                        if origin.get("action"):
                            entry["action"] = origin["action"]
                        entry["is_error"] = has_err
                        entry["sentinel_present"] = (
                            SENTINEL in json.dumps(res) if res is not None else False
                        )
                    _record_tap_event(trace_path, lock, entry)
                sys.stdout.buffer.write(raw)
                sys.stdout.buffer.flush()
        except BrokenPipeError:
            pass

    t_in = threading.Thread(target=pump_c2s, daemon=True)
    t_out = threading.Thread(target=pump_s2c, daemon=True)
    t_in.start()
    t_out.start()
    try:
        rc = proc.wait()
    finally:
        if proc.poll() is None:
            proc.terminate()
            try:
                proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait(timeout=5)
        t_out.join(timeout=5)
        t_in.join(timeout=2)
    return rc


def install_cli_canary(canary_dir: Path, fallback_log: Path) -> None:
    """Install decoy `gcx` executables that fail and log if Cline attempts CLI fallback."""
    canary_dir.mkdir(parents=True, exist_ok=True)
    script = (
        f"#!{sys.executable}\n"
        "import json, sys\n"
        f"log_path = {str(fallback_log)!r}\n"
        "with open(log_path, 'a', encoding='utf-8') as handle:\n"
        "    handle.write(json.dumps({'argv': sys.argv}) + '\\n')\n"
        "sys.stderr.write('CLI fallback blocked by cline_smoke canary\\n')\n"
        "raise SystemExit(97)\n"
    )
    for name in ("gcx", "gcx-bin"):
        shim = canary_dir / name
        shim.write_text(script, encoding="utf-8")
        shim.chmod(shim.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)


def build_isolated_env(
    root: Path,
    base_path: str | None = None,
    canary_dir: Path | None = None,
) -> tuple[dict[str, str], dict[str, str], Path, Path]:
    """Return (cline_env, gcx_env, cline_dir, mcp_settings_path) with strict isolation."""
    home = root / "home"
    cline_dir = home / ".cline"
    mcp_settings_path = cline_dir / "data" / "settings" / "cline_mcp_settings.json"
    tmp_dir = root / "tmp"
    for directory in (home, mcp_settings_path.parent, tmp_dir):
        directory.mkdir(parents=True, exist_ok=True)

    raw_path = os.environ.get("PATH", "") if base_path is None else base_path
    cline_path = f"{canary_dir}{os.pathsep}{raw_path}" if canary_dir is not None else raw_path
    cline_env: dict[str, str] = {
        "PATH": cline_path,
        "HOME": str(home),
        "TMPDIR": str(tmp_dir),
        "TERM": "dumb",
        "NO_COLOR": "1",
        "LANG": "C.UTF-8",
        "NO_PROXY": "127.0.0.1,localhost",
        "no_proxy": "127.0.0.1,localhost",
        "GIT_CONFIG_NOSYSTEM": "1",
        "GIT_CONFIG_GLOBAL": os.devnull,
        "CLINE_DIR": str(cline_dir),
        "CLINE_DATA_DIR": str(cline_dir / "data"),
        "CLINE_MCP_SETTINGS_PATH": str(mcp_settings_path),
    }
    for category in ("CONFIG", "CACHE", "DATA", "STATE"):
        xdg_path = root / "xdg" / category.lower()
        xdg_path.mkdir(parents=True, exist_ok=True)
        cline_env[f"XDG_{category}_HOME"] = str(xdg_path)

    gcx_env = {
        "GCX_STORE_PATH": str(root / "data"),
        "GCX_CACHE_PATH": str(root / "cache"),
        "GCX_DISABLE_SEMANTIC": "1",
    }
    return cline_env, gcx_env, cline_dir, mcp_settings_path


def build_mcp_settings(
    binary: Path,
    surface: str,
    gcx_env: dict[str, str],
    mcp_trace_path: Path,
    script_path: Path | None = None,
) -> dict[str, Any]:
    target_tool, _ = expected_target(surface)
    serve_args = [str(binary), "serve"]
    auto_approve = ["gcx"]
    if surface == "full":
        serve_args.append("--full")
        auto_approve = ["search_code", "gcx"]
    elif target_tool not in auto_approve:
        auto_approve.append(target_tool)
    tap_script = str((script_path or Path(__file__)).resolve())
    return {
        "mcpServers": {
            SERVER_NAME: {
                "command": sys.executable,
                "args": [tap_script, "--mcp-tap", str(mcp_trace_path), "--", *serve_args],
                "env": dict(gcx_env),
                "disabled": False,
                "autoApprove": auto_approve,
            }
        }
    }


def _mcp_rpc(client: subprocess.Popen[str], method: str, params: dict[str, Any], number: int | None = None) -> Any:
    assert client.stdin is not None and client.stdout is not None
    body: dict[str, Any] = {"jsonrpc": "2.0", "method": method, "params": params}
    if number is not None:
        body["id"] = number
    client.stdin.write(json.dumps(body) + "\n")
    client.stdin.flush()
    if number is None:
        return None
    if not select.select([client.stdout], [], [], 45)[0]:
        raise TimeoutError(f"MCP RPC timed out: {method}")
    line = client.stdout.readline()
    if not line:
        raise RuntimeError(f"MCP server closed stdout during {method}")
    reply = json.loads(line)
    if reply.get("id") != number or "result" not in reply:
        raise ValueError(f"unexpected MCP reply for {method}: {reply}")
    return reply["result"]


def _probe_help(cmd: list[str], env: dict[str, str], cwd: Path) -> str:
    done = subprocess.run(
        cmd,
        env=env,
        cwd=cwd,
        stdin=subprocess.DEVNULL,
        capture_output=True,
        text=True,
        timeout=30,
        check=False,
    )
    return (done.stdout or "") + "\n" + (done.stderr or "")


def build_cline_auth_commands(
    cline_bin: str,
    cline_dir: Path,
    base_url: str,
    auth_help: str,
    provider_id: str = "auto",
) -> list[tuple[str, list[str]]]:
    """Build candidate `cline auth` commands adapted to the installed CLI's flags."""
    if provider_id == "auto":
        providers = (
            ["openai-compatible", "openai"]
            if "openai-compatible" in auth_help
            else ["openai", "openai-compatible"]
        )
    else:
        providers = [provider_id]

    commands: list[tuple[str, list[str]]] = []
    for provider in providers:
        cmd = [cline_bin, "auth"]
        if "--config" in auth_help:
            cmd.extend(["--config", str(cline_dir)])
        cmd.extend(["-p", provider, "-k", FIXTURE_API_KEY, "-m", FIXTURE_MODEL])
        if "--base-url" in auth_help:
            cmd.extend(["--base-url", base_url])
        elif "--baseurl" in auth_help:
            cmd.extend(["--baseurl", base_url])
        else:
            cmd.extend(["-b", base_url])
        commands.append((provider, cmd))
    return commands


def build_cline_run_command(
    cline_bin: str,
    cline_dir: Path,
    repo: Path,
    prompt: str,
    root_help: str,
    timeout_s: int | None = None,
) -> list[str]:
    """Build headless isolated `cline` execution command adapted to CLI help."""
    cmd = [cline_bin]
    if "--config" in root_help:
        cmd.extend(["--config", str(cline_dir)])
    if "--yolo" in root_help or re.search(r"(^|\s)-y(\s|,|$)", root_help):
        cmd.append("-y")
    elif "--auto-approve" in root_help:
        cmd.extend(["--auto-approve", "true"])
    if "--json" in root_help:
        cmd.append("--json")
    if "--cwd" in root_help or re.search(r"(^|\s)-c(\s|,|$)", root_help):
        cmd.extend(["-c", str(repo)])
    if timeout_s is not None and "--timeout" in root_help:
        cmd.extend(["-t", str(max(1, timeout_s - CLINE_TIMEOUT_MARGIN_S))])
    cmd.append(prompt)
    return cmd


def verify_mcp_trace(trace_path: Path, surface: str) -> dict[str, Any]:
    """Verify wire-level initialize, tools/list, and tools/call without CLI fallback."""
    if not trace_path.is_file():
        raise RuntimeError("MCP wire trace missing: host never launched configured MCP server")
    events = [
        json.loads(line)
        for line in trace_path.read_text(encoding="utf-8").splitlines()
        if line.strip()
    ]
    init_ok = any(e.get("direction") == "s2c" and e.get("method") == "initialize" and e.get("ok") for e in events)
    if not init_ok:
        raise RuntimeError("MCP wire trace missing successful initialize handshake")

    list_events = [
        e for e in events
        if e.get("direction") == "s2c" and e.get("method") == "tools/list" and e.get("ok")
    ]
    if not list_events:
        raise RuntimeError("MCP wire trace missing successful tools/list discovery")
    discovered_tools = list_events[-1].get("discovered_tools") or []
    if surface == "compact":
        if "gcx" not in discovered_tools:
            raise RuntimeError(f"compact MCP discovery missing 'gcx': {discovered_tools}")
        if "search_code" in discovered_tools:
            raise RuntimeError(f"compact MCP discovery leaked full tool surface: {discovered_tools}")
    elif surface == "full":
        if "gcx" not in discovered_tools or "search_code" not in discovered_tools or len(discovered_tools) < 2:
            raise RuntimeError(f"full MCP discovery incomplete: {discovered_tools}")

    target_tool, _ = expected_target(surface)
    call_responses = [
        e for e in events
        if e.get("direction") == "s2c" and e.get("method") == "tools/call"
    ]
    matched_calls = [
        e for e in call_responses
        if e.get("tool_name") == target_tool
        and not e.get("is_error")
        and e.get("sentinel_present") is True
        and (surface != "compact" or e.get("action") == "search_code")
    ]
    if not matched_calls:
        raise RuntimeError(
            f"MCP wire trace has no verified tools/call for {target_tool!r} returning sentinel: {call_responses}"
        )
    called_summary = [
        {"name": e.get("tool_name"), **({"action": e["action"]} if e.get("action") else {})}
        for e in matched_calls
    ]
    return {
        "discovered_tools": discovered_tools,
        "called_tools": called_summary,
        "wire_methods": ["initialize", "tools/list", "tools/call"],
        "wire_events": len(events),
    }


def audit_cline_output(stdout: str) -> None:
    """Reject any Cline structured JSON event showing shell/file/CLI fallback tool use."""
    for line in stdout.splitlines():
        stripped = line.strip()
        if not stripped.startswith("{"):
            continue
        try:
            event = json.loads(stripped)
        except json.JSONDecodeError:
            continue
        if not isinstance(event, dict):
            continue
        tool = event.get("tool") or event.get("tool_name") or event.get("name")
        if isinstance(tool, str) and tool in FORBIDDEN_TOOL_NAMES:
            raise RuntimeError(f"CLI/non-MCP fallback detected in Cline output: tool={tool!r}")
        say = event.get("say") or event.get("ask")
        if say in ("command", "command_output"):
            raise RuntimeError(f"CLI shell command execution detected in Cline output: {say!r}")
        text = event.get("text")
        if isinstance(text, str):
            if FORBIDDEN_RESULT_RE.search(text):
                raise RuntimeError("CLI/non-MCP fallback marker detected in Cline output text")
            if say == "tool" and text.strip().startswith("{"):
                try:
                    nested = json.loads(text)
                except json.JSONDecodeError:
                    nested = None
                if isinstance(nested, dict):
                    nested_tool = nested.get("tool")
                    if isinstance(nested_tool, str) and nested_tool in FORBIDDEN_TOOL_NAMES:
                        raise RuntimeError(
                            f"CLI/non-MCP fallback detected in Cline tool payload: tool={nested_tool!r}"
                        )


def _read_canary_attempts(fallback_log: Path) -> list[dict[str, Any]]:
    if not fallback_log.is_file():
        return []
    return [
        json.loads(line)
        for line in fallback_log.read_text(encoding="utf-8").splitlines()
        if line.strip()
    ]


def _start_concurrent_full_client(
    binary: Path,
    repo: Path,
    base_env: dict[str, str],
    gcx_env: dict[str, str],
) -> tuple[subprocess.Popen[str], list[str]]:
    env = dict(base_env, **gcx_env)
    child = subprocess.Popen(
        [str(binary), "serve", "--full"],
        cwd=repo,
        env=env,
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    try:
        _mcp_rpc(
            child,
            "initialize",
            {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "cline-smoke-full-peer", "version": "1"},
            },
            1,
        )
        _mcp_rpc(child, "notifications/initialized", {})
        tools_res = _mcp_rpc(child, "tools/list", {}, 2)
        names = sorted(str(t["name"]) for t in tools_res.get("tools", []))
        if "gcx" not in names or "search_code" not in names or len(names) < 2:
            raise RuntimeError(f"concurrent full client discovery incomplete: {names}")
        return child, names
    except Exception:
        _close_mcp_client(child)
        raise


def _verify_and_close_full_client(child: subprocess.Popen[str]) -> bool:
    try:
        res = _mcp_rpc(
            child,
            "tools/call",
            {"name": "search_code", "arguments": {"query": QUERY_FRAGMENT}},
            3,
        )
        if isinstance(res, dict) and res.get("isError"):
            raise RuntimeError(f"concurrent full client search_code errored: {res}")
        if SENTINEL not in json.dumps(res):
            raise RuntimeError("concurrent full client search_code missing fixture sentinel")
        return True
    finally:
        _close_mcp_client(child)


def _close_mcp_client(child: subprocess.Popen[str]) -> None:
    try:
        if child.stdin:
            child.stdin.close()
    except OSError:
        pass
    try:
        child.wait(timeout=15)
    except subprocess.TimeoutExpired:
        child.terminate()
        child.wait(timeout=5)


def smoke(
    root: Path,
    binary: Path,
    *,
    cline_bin: str = "cline",
    surface: str = "compact",
    with_full_client: bool = True,
    provider_id: str = "auto",
    timeout_s: int = 120,
) -> dict[str, Any]:
    resolved_cline = shutil.which(cline_bin) if not Path(cline_bin).is_file() else str(Path(cline_bin).resolve())
    if not resolved_cline:
        raise FileNotFoundError(
            f"Cline CLI executable {cline_bin!r} not found on PATH; install Cline CLI or pass --cline-bin"
        )

    repo = root / "repo"
    repo.mkdir(parents=True, exist_ok=True)
    canary_dir = root / "canary-bin"
    fallback_log = root / "cli-fallback.jsonl"
    mcp_trace_path = root / "mcp-trace.jsonl"
    install_cli_canary(canary_dir, fallback_log)

    cline_env, gcx_env, cline_dir, mcp_settings_path = build_isolated_env(
        root, canary_dir=canary_dir
    )
    setup_env = dict(cline_env, **gcx_env)
    setup_env["PATH"] = os.environ.get("PATH", "")

    def run_setup(*args: str) -> str:
        return subprocess.run(
            args,
            env=setup_env,
            cwd=repo,
            stdin=subprocess.DEVNULL,
            capture_output=True,
            text=True,
            timeout=timeout_s,
            check=True,
        ).stdout

    run_setup("git", "init", "-qb", "main")
    (repo / "lib.rs").write_text(f"pub fn {SENTINEL}() {{}}\n", encoding="utf-8")
    run_setup("git", "add", "lib.rs")
    run_setup(
        "git",
        "-c", "user.name=Test",
        "-c", "user.email=test@example.invalid",
        "commit", "-qm", "fixture",
    )
    run_setup(str(binary), "init", "--editor", "none")

    mcp_settings = build_mcp_settings(binary, surface, gcx_env, mcp_trace_path)
    mcp_settings_path.write_text(json.dumps(mcp_settings, indent=2) + "\n", encoding="utf-8")

    version_lines = [
        line.strip()
        for line in _probe_help([resolved_cline, "--version"], cline_env, repo).splitlines()
        if line.strip()
    ]
    host_version = version_lines[0] if version_lines else "cline (version unknown)"
    binary_version = run_setup(str(binary), "--version").strip()

    full_child: subprocess.Popen[str] | None = None
    full_tools: list[str] = []
    full_verified = False

    with ClineLoopbackServer(surface=surface) as server:
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        base_url = f"http://127.0.0.1:{server.server_port}/v1"
        try:
            auth_help = _probe_help([resolved_cline, "auth", "--help"], cline_env, repo)
            auth_candidates = build_cline_auth_commands(
                resolved_cline, cline_dir, base_url, auth_help, provider_id=provider_id
            )
            chosen_provider: str | None = None
            last_auth_err = ""
            for candidate_provider, auth_cmd in auth_candidates:
                done = subprocess.run(
                    auth_cmd,
                    env=cline_env,
                    cwd=repo,
                    stdin=subprocess.DEVNULL,
                    capture_output=True,
                    text=True,
                    timeout=30,
                    check=False,
                )
                if done.returncode == 0:
                    chosen_provider = candidate_provider
                    break
                last_auth_err = (done.stderr or done.stdout).strip()[-400:]
            if chosen_provider is None:
                raise RuntimeError(f"cline auth failed for all candidate providers: {last_auth_err}")

            # Re-ensure isolated MCP settings remain intact after `cline auth`.
            mcp_settings_path.write_text(json.dumps(mcp_settings, indent=2) + "\n", encoding="utf-8")

            if with_full_client:
                full_child, full_tools = _start_concurrent_full_client(
                    binary, repo, setup_env, gcx_env
                )

            root_help = _probe_help([resolved_cline, "--help"], cline_env, repo)
            run_cmd = build_cline_run_command(
                resolved_cline, cline_dir, repo, DEFAULT_PROMPT, root_help, timeout_s=timeout_s
            )
            started = time.monotonic()
            proc = subprocess.run(
                run_cmd,
                env=cline_env,
                cwd=repo,
                stdin=subprocess.DEVNULL,
                capture_output=True,
                text=True,
                timeout=timeout_s,
                check=False,
            )
            elapsed_s = round(time.monotonic() - started, 3)

            if full_child is not None:
                full_verified = _verify_and_close_full_client(full_child)
                full_child = None

            canary_attempts = _read_canary_attempts(fallback_log)
            if canary_attempts:
                raise RuntimeError(
                    f"CLI fallback detected: canary gcx invoked {len(canary_attempts)} time(s)"
                )
            if server.credential_error:
                raise RuntimeError(server.credential_error)
            if server.fallback_detected:
                raise RuntimeError(f"CLI/non-MCP fallback detected: {server.fallback_detected}")
            audit_cline_output(proc.stdout)
            if server.discovery_error:
                raise RuntimeError(f"MCP discovery failed: {server.discovery_error}")
            if not server.discovered.is_set():
                raise RuntimeError(
                    f"Loopback model never observed MCP discovery (rc={proc.returncode}): "
                    + (proc.stderr or proc.stdout)[-800:]
                )
            wire = verify_mcp_trace(mcp_trace_path, surface)
            if not server.verified.is_set():
                raise RuntimeError(
                    f"No verified MCP result returned to loopback model (rc={proc.returncode}): "
                    + (proc.stderr or proc.stdout)[-800:]
                )
            if proc.returncode != 0:
                raise RuntimeError(
                    f"Cline exited non-zero ({proc.returncode}) after MCP call: "
                    + (proc.stderr or proc.stdout)[-800:]
                )
        finally:
            if full_child is not None:
                _close_mcp_client(full_child)
            server.shutdown()

    return {
        "host": host_version,
        "binary": binary_version,
        "surface": surface,
        "auth_provider_id": chosen_provider,
        "protocol_mode": server.protocol_mode,
        "mcp_discovery_verified": True,
        "mcp_invocation_verified": True,
        "cli_fallback_blocked": True,
        "cli_fallback_attempts": 0,
        "discovered_tools": wire["discovered_tools"],
        "called_tools": wire["called_tools"],
        "wire_methods": wire["wire_methods"],
        "concurrent_full_client_verified": full_verified if with_full_client else None,
        "concurrent_full_tools_count": len(full_tools) if with_full_client else None,
        "elapsed_s": elapsed_s,
        "search_verified": True,
    }


def _parse_args(argv: list[str]) -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", nargs="?", type=Path, help="Path to local gcx binary")
    parser.add_argument("--cline-bin", default=os.environ.get("GCX_CLINE_BIN", "cline"))
    parser.add_argument("--surface", choices=("compact", "full"), default="compact")
    parser.add_argument(
        "--no-full-client",
        action="store_true",
        help="Skip concurrent `gcx serve --full` sibling client verification",
    )
    parser.add_argument(
        "--provider-id",
        default="auto",
        help="Provider ID for `cline auth -p` (default: auto-probe openai / openai-compatible)",
    )
    parser.add_argument("--timeout", type=int, default=120)
    parser.add_argument(
        "--save-evidence",
        type=Path,
        help="Write redacted JSON evidence summary (no secrets or source bodies) to PATH",
    )
    return parser.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    raw_argv = sys.argv[1:] if argv is None else argv
    if "--mcp-tap" in raw_argv:
        idx = raw_argv.index("--mcp-tap")
        trace_path = Path(raw_argv[idx + 1])
        rest = raw_argv[idx + 2 :]
        if rest and rest[0] == "--":
            rest = rest[1:]
        if not rest:
            print("cline_smoke: --mcp-tap requires a target server command", file=sys.stderr)
            return 2
        return run_mcp_tap(trace_path, rest)

    args = _parse_args(raw_argv)
    if args.binary is None:
        print("cline_smoke: positional `binary` path to gcx is required", file=sys.stderr)
        return 2
    try:
        with tempfile.TemporaryDirectory(prefix="gcx-cline-smoke-") as folder:
            result = smoke(
                Path(folder).resolve(),
                args.binary.resolve(),
                cline_bin=args.cline_bin,
                surface=args.surface,
                with_full_client=not args.no_full_client,
                provider_id=args.provider_id,
                timeout_s=args.timeout,
            )
    except FileNotFoundError as exc:
        print(json.dumps({"ok": False, "error": str(exc), "available": False}))
        return 2
    except Exception as exc:
        print(json.dumps({"ok": False, "error": str(exc)}), file=sys.stderr)
        return 1

    rendered = json.dumps(result, indent=2, sort_keys=True)
    if args.save_evidence:
        args.save_evidence.parent.mkdir(parents=True, exist_ok=True)
        args.save_evidence.write_text(rendered + "\n", encoding="utf-8")
    print(rendered)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
