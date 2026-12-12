# Local regression checks for parallel development

Run from the repository root with a trusted debug or release binary. Set GCX_BIN to the executable to verify. The scripts require Python 3 and Git. Each creates disposable repositories and sets isolated store and cache roots.

```sh
python3 scripts/idle_replay.py "$GCX_BIN" --worktrees 3 --files 100 --seconds 35
python3 scripts/daemon_gc_replay.py "$GCX_BIN"
python3 scripts/review_fixture.py
python3 scripts/review_fixture.py --gcx "$GCX_BIN"
python3 scripts/opencode_smoke.py "$GCX_BIN"
# Opt-in Cline CLI check (requires `cline` installed locally; isolated config + loopback provider)
python3 scripts/cline_smoke.py "$GCX_BIN"
```

## Resource interpretation

Each linked checkout is on a separate branch at the same commit. The script establishes one compact MCP session per checkout and verifies tool discovery before and after the idle interval. Semantic indexing is disabled to isolate watcher behavior. Git Trace2 records process starts inside the test environment. This excludes in-process libgit2 scans. On macOS, process CPU includes daemon, proxy and reaped children via rusage_info_v2 and Mach timebase conversion. One fully occupied core measures 100%. Children still running at the boundary can shift counts between windows. Other platforms report null for CPU.

Use the same host and profile for both builds. Run several alternating trials on a quiet machine. Record the binary digest, Git version, OS and worktree count. Apparent and allocated graph file bytes exclude the build, the generated repositories and model cache. A short replay is a regression signal. For release qualification include normal semantic indexing, real repositories, active save bursts, missed notifications and long idle windows.

## Evidence checks

The Go fixture requires a local Go toolchain. Both changes compile independently. A clean merge breaks a caller in new.go. A repaired variant and an unrelated same-name control must pass. With GCX enabled, the script checks exact committed comparisons, changed declarations and compact MCP parity against CLI. It does not test automatic detection of interactions between two worktrees.

The OpenCode check requires the opencode executable. It runs the actual host with an isolated config and a loopback provider that requests a single GCX search. Only the MCP tool is allowed. Success requires the fixture symbol in the result delivered back to the provider. This checks interoperability independently from paid models and says nothing about voluntary adoption.

## Opt-in Cline CLI MCP check

The Cline check (`scripts/cline_smoke.py`) is **opt-in** and requires a locally installed `cline` CLI executable plus a trusted `gcx` binary. It never touches `~/.cline`, user settings, real API credentials, or external network services:

- **Strict isolation:** Sets `HOME`, `CLINE_DIR`, `CLINE_DATA_DIR`, `CLINE_MCP_SETTINGS_PATH`, `XDG_*`, `GIT_CONFIG_*`, and `GCX_*` inside a disposable temporary directory, strips provider API keys from the environment, and rejects any non-fixture `Authorization` header on the loopback provider (`127.0.0.1` ephemeral port).
- **Scripted loopback provider:** Serves an OpenAI-compatible `/v1/chat/completions` endpoint with no LLM. It verifies MCP discovery in the request, requests only the GitCortex MCP tool (supporting Cline's XML `<use_mcp_tool>` and native tool-calling dialects), and requires the fixture sentinel symbol (`gcxReviewSentinel731`, never present in the prompt) in the MCP tool result.
- **Explicit checks against CLI fallback:** Prepends a canary `gcx` executable on Cline's `PATH` that logs and fails on any CLI invocation, wraps `gcx serve` in a transparent stdio JSON-RPC tap (`--mcp-tap`) requiring wire-level `initialize`, `tools/list`, and `tools/call` responses with the sentinel symbol, rejects forbidden shell/file tool outputs (`execute_command`, `read_file`, `search_files`, `gcx query`) in loopback messages, and audits Cline's `--json` output for non-MCP tool fallback.
- **Compact + full coexistence:** By default (`--surface compact` without `--no-full-client`), holds a concurrent `gcx serve --full` MCP client connected to the same disposable repository and store while Cline runs its compact session, verifying both surfaces against the same daemon.

Run directly or via the opt-in unittest wrapper:

```sh
# Direct opt-in run (fails closed if `cline` is absent)
python3 scripts/cline_smoke.py "$GCX_BIN"
python3 scripts/cline_smoke.py "$GCX_BIN" --surface full --no-full-client --save-evidence "$PRIVATE_EVIDENCE_DIR/cline-evidence.json"

# Opt-in unittest entry point (skipped by default in `just bench-test`)
GCX_RUN_CLINE_SMOKE=1 GCX_TEST_BINARY="$GCX_BIN" python3 -m unittest scripts/test_cline_smoke.py -v
```

This checks real host MCP discovery and invocation independently of paid models and says nothing about voluntary adoption. When `cline` is not installed on the test host, unit and fake-host tests verify the harness logic, while real Cline CLI coverage remains unverified until run against an actual `cline` binary.
