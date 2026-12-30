"""User journeys run against one gcx binary inside a release verification sandbox."""

from __future__ import annotations

import json
import queue
import re
import shlex
import signal
import socket
import subprocess
import threading
import time
import urllib.error
import urllib.request
from pathlib import Path

from release_sandbox import CheckFailed, Sandbox, exited, spawn, stop, tail

HOOKS = ("post-commit", "post-merge", "post-rewrite", "post-checkout")
INIT_TIMEOUT = 300
SERVER_TIMEOUT = 60
RECOVERY_TIMEOUT = 90
INTERRUPT_FILES, INTERRUPT_FUNCTIONS = 300, 12

LIB_V1 = """pub fn leaf_helper() -> i32 {
    41
}

pub fn entry_caller() -> i32 {
    leaf_helper() + 1
}

pub fn before_rename() {}
"""
LIB_V2 = LIB_V1.replace("before_rename", "after_rename").replace("41", "42")
EXTRA = """use crate::leaf_helper;

pub fn added_later() -> i32 {
    leaf_helper()
}
"""


# ── repository helpers ───────────────────────────────────────────────────────


class Repo:
    def __init__(self, sb: Sandbox, name: str = "repo"):
        self.sb = sb
        self.path = sb.root / name
        self.path.mkdir(parents=True)
        self.git("init", "-b", "main")

    def git(self, *args: str, hooks: bool = True, timeout: float = INIT_TIMEOUT) -> str:
        prefix = [] if hooks else ["-c", "core.hooksPath=/dev/null"]
        return self.sb.run(["git", *prefix, *args], self.path, timeout).require().out

    def write(self, name: str, content: str) -> None:
        target = self.path / name
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_text(content)

    def commit(self, message: str, hooks: bool = True) -> str:
        self.git("add", "-A", hooks=hooks)
        return self.git("commit", "-q", "-m", message, hooks=hooks)

    def gcx(self, *args: str, timeout: float = INIT_TIMEOUT):
        return self.sb.run([str(self.sb.shim / "gcx"), *args], self.path, timeout)

    def init(self) -> None:
        self.gcx("init", "--editor", "none").require()

    def lookup(self, name: str) -> str:
        return self.gcx("query", "lookup-symbol", name).require().out

    def require_symbol(self, name: str, file: str) -> None:
        out = self.lookup(name)
        if file not in out:
            raise CheckFailed(f"lookup of {name} does not show {file}: {tail(out)}")

    def require_ready(self) -> None:
        status = self.gcx("status").require()
        if not re.search(r"^state:\s+ready\s*$", status.out, re.MULTILINE):
            raise CheckFailed(f"status is not ready: {tail(status.out)}")


def require_hook_ran(commit_output: str) -> None:
    if "gcx  [" not in commit_output or "deferred" in commit_output:
        raise CheckFailed(
            f"the commit hook did not index the commit: {tail(commit_output)!r}"
        )


def require_version(sb: Sandbox, expected: str) -> str:
    out = sb.run([str(sb.shim / "gcx"), "--version"]).require().out.strip()
    if out != f"gcx {expected}":
        raise CheckFailed(f"expected `gcx {expected}`, got `{tail(out)}`")
    return out


# ── MCP over stdio ───────────────────────────────────────────────────────────


class McpSession:
    """`gcx serve` in its own process group, so its daemon is stopped with it."""

    def __init__(self, repo: Repo):
        self.log = repo.sb.root / "mcp.stderr"
        with self.log.open("a") as log:
            self.process = spawn(
                [str(repo.sb.shim / "gcx"), "serve"],
                repo.path,
                repo.sb.env,
                stdin=subprocess.PIPE,
                stdout=subprocess.PIPE,
                stderr=log,
            )
        self.lines: queue.Queue = queue.Queue()
        self.next_id = 0
        threading.Thread(target=self._read, daemon=True).start()

    def _read(self) -> None:
        for line in self.process.stdout:
            self.lines.put(line)
        self.lines.put(None)

    def __enter__(self) -> "McpSession":
        try:
            self._handshake()
        except BaseException:
            self.__exit__()  # Python skips it when __enter__ raises
            raise
        return self

    def _handshake(self) -> None:
        self.request(
            "initialize",
            {
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": {"name": "gcx-verify", "version": "1"},
            },
        )
        self._send({"jsonrpc": "2.0", "method": "notifications/initialized"})

    def __exit__(self, *_exc) -> None:
        try:
            self.process.stdin.close()
        except OSError:
            pass  # the group is killed below either way
        exited(self.process.pid, 10)
        stop(self.process)

    def _send(self, message: dict) -> None:
        try:
            self.process.stdin.write(json.dumps(message) + "\n")
            self.process.stdin.flush()
        except OSError as error:
            raise CheckFailed(f"gcx serve closed its input: {error}") from error

    def request(self, method: str, params: dict) -> dict:
        self.next_id += 1
        self._send(
            {"jsonrpc": "2.0", "id": self.next_id, "method": method, "params": params}
        )
        deadline = time.monotonic() + SERVER_TIMEOUT
        while True:
            try:
                line = self.lines.get(timeout=max(0, deadline - time.monotonic()))
            except queue.Empty:
                raise CheckFailed(
                    f"MCP {method} timed out after {SERVER_TIMEOUT}s"
                ) from None
            if line is None:
                raise CheckFailed(
                    f"gcx serve exited during {method}: {tail(self.log.read_text())}"
                )
            try:
                reply = json.loads(line)
            except json.JSONDecodeError:
                raise CheckFailed(
                    f"non-JSON line on MCP stdout: {tail(line)}"
                ) from None
            if reply.get("id") == self.next_id:
                if "error" in reply:
                    raise CheckFailed(f"MCP {method} failed: {reply['error']}")
                return reply["result"]

    def tool(self, action: str, params: dict) -> dict:
        return self.request(
            "tools/call",
            {"name": "gcx", "arguments": {"action": action, "params": params}},
        )

    def wait_ready(self, action: str, params: dict, timeout: float) -> str:
        """Retry a tool call until the server reports a ready index."""
        deadline = time.monotonic() + timeout
        while True:
            result = self.tool(action, params)
            data = result.get("structuredContent") or {}
            state = (data.get("index") or {}).get("state")
            if state == "ready":
                if result.get("isError"):
                    raise CheckFailed(f"MCP {action} failed: {tail(json.dumps(data))}")
                return json.dumps(data)
            if time.monotonic() > deadline:
                raise CheckFailed(
                    f"index never became ready over MCP: {tail(json.dumps(result))}"
                )
            time.sleep(1)


def check_mcp(repo: Repo) -> str:
    with McpSession(repo) as session:
        names = [tool["name"] for tool in session.request("tools/list", {})["tools"]]
        if "gcx" not in names:
            raise CheckFailed(f"tools/list lacks the gcx tool: {names}")
        data = session.wait_ready(
            "find_callers", {"function_name": "leaf_helper"}, SERVER_TIMEOUT
        )
    for expected in ("entry_caller", "added_later"):
        if expected not in data:
            raise CheckFailed(f"MCP find_callers lacks {expected}: {tail(data)}")
    return "initialize, tools/list and find_callers answered over stdio"


# ── viz ──────────────────────────────────────────────────────────────────────


def html_assets(html: str) -> list[str]:
    return sorted(set(re.findall(r"""(?:src|href)="(/assets/[^"]+)\"""", html)))


def script_assets(source: str) -> list[str]:
    names = re.findall(r"""["'`](?:\./|/assets/|assets/)([\w.-]+\.js)["'`]""", source)
    return sorted({f"/assets/{name}" for name in names})


def _get(opener, url: str) -> str:
    try:
        with opener.open(url, timeout=30) as response:
            body = response.read().decode("utf-8", "replace")
    except (urllib.error.URLError, OSError) as error:
        raise CheckFailed(f"GET {url} failed: {error}") from error
    if not body:
        raise CheckFailed(f"GET {url} returned an empty body")
    return body


def _first_get(opener, url: str, process: subprocess.Popen) -> str:
    """The server announces itself just before it accepts connections."""
    for _ in range(50):
        if exited(process.pid):
            break
        try:
            return _get(opener, url)
        except CheckFailed:
            time.sleep(0.2)
    return _get(opener, url)


def check_viz(repo: Repo) -> str:
    with socket.socket() as probe:
        probe.bind(("127.0.0.1", 0))
        port = probe.getsockname()[1]
    log = repo.sb.root / "viz.log"
    with log.open("w") as handle:
        process = spawn(
            [str(repo.sb.shim / "gcx"), "viz", "--port", str(port)],
            repo.path,
            repo.sb.env,
            stdin=subprocess.DEVNULL,
            stdout=handle,
            stderr=handle,
        )
    base = f"http://127.0.0.1:{port}"
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    try:
        deadline = time.monotonic() + SERVER_TIMEOUT
        # The port could be taken by someone else: only trust our live process.
        while "listening" not in log.read_text() and "Viz →" not in log.read_text():
            if exited(process.pid) or time.monotonic() > deadline:
                raise CheckFailed(f"gcx viz did not start: {tail(log.read_text())}")
            time.sleep(0.2)
        page = _first_get(opener, f"{base}/", process)
        if "Viz frontend not built" in page:
            raise CheckFailed("gcx viz serves the placeholder page, not the frontend")
        pending, seen = html_assets(page), set()
        if not any(asset.endswith(".js") for asset in pending):
            raise CheckFailed(f"the viz page references no script: {tail(page)}")
        while pending:
            asset = pending.pop()
            if asset in seen:
                continue
            seen.add(asset)
            body = _get(opener, base + asset)
            if asset.endswith(".js"):
                pending += script_assets(body)
        context = _get(opener, f"{base}/api/symbol-context/leaf_helper")
        if "src/lib.rs" not in context:
            raise CheckFailed(f"viz API does not know leaf_helper: {tail(context)}")
    finally:
        stop(process)
    return f"page, {len(seen)} assets and graph API served"


# ── the journey ──────────────────────────────────────────────────────────────


def journey_steps(sb: Sandbox, version: str) -> list[tuple[str, object]]:
    state: dict = {}

    def init() -> str:
        repo = state["repo"] = Repo(sb)
        repo.write("src/lib.rs", LIB_V1)
        repo.commit("base")
        repo.init()
        missing = [
            hook for hook in HOOKS if not (repo.path / ".git/hooks" / hook).exists()
        ]
        if missing:
            raise CheckFailed(f"init did not install hooks: {missing}")
        return "indexed and installed four hooks"

    def commit_hooks() -> str:
        repo = state["repo"]
        repo.write("src/lib.rs", LIB_V2)
        repo.write("src/extra.rs", EXTRA)
        require_hook_ran(repo.commit("change"))
        return "post-commit indexed the commit"

    def changed_files() -> str:
        repo = state["repo"]
        repo.require_symbol("after_rename", "src/lib.rs")
        repo.require_symbol("added_later", "src/extra.rs")
        stale = repo.lookup("before_rename")
        if "src/lib.rs" in stale:
            raise CheckFailed(f"removed symbol is still in the graph: {tail(stale)}")
        return "new symbols found, removed symbol gone"

    def lookup() -> str:
        state["repo"].require_symbol("leaf_helper", "src/lib.rs")
        return "lookup-symbol leaf_helper shows src/lib.rs"

    def callers() -> str:
        out = state["repo"].gcx("query", "find-callers", "leaf_helper").require().out
        for expected in ("entry_caller", "added_later"):
            if expected not in out:
                raise CheckFailed(f"find-callers lacks {expected}: {tail(out)}")
        return "both callers, one from the committed file"

    def search() -> str:
        out = state["repo"].gcx("query", "search", "added_lat").require().out
        if "src/extra.rs" not in out:
            raise CheckFailed(f"search does not find added_later: {tail(out)}")
        return "a name fragment finds added_later"

    def status() -> str:
        state["repo"].require_ready()
        return "ready"

    def doctor() -> str:
        state["repo"].gcx("doctor").require()
        return "exit 0"

    def branch_switch() -> str:
        repo = state["repo"]
        repo.git("checkout", "-q", "-b", "feature")
        repo.write("src/feature.rs", "pub fn only_on_feature() {}\n")
        require_hook_ran(repo.commit("feature"))
        repo.require_symbol("only_on_feature", "src/feature.rs")
        repo.git("checkout", "-q", "main")
        if "src/feature.rs" in repo.lookup("only_on_feature"):
            raise CheckFailed("main answers with a symbol from the feature branch")
        repo.require_ready()
        return "each branch answers with its own graph"

    return [
        ("version", lambda: require_version(sb, version)),
        ("init", init),
        ("commit-hooks", commit_hooks),
        ("changed-files", changed_files),
        ("lookup", lookup),
        ("callers", callers),
        ("search", search),
        ("status", status),
        ("doctor", doctor),
        ("branch-switch", branch_switch),
        ("viz", lambda: check_viz(state["repo"])),
        ("mcp", lambda: check_mcp(state["repo"])),
    ]


# ── upgrade from an older release's store ────────────────────────────────────


def upgrade_steps(
    sb: Sandbox, old: object, new: Path, version: str
) -> list[tuple[str, object]]:
    """`old` returns the older release's binary, downloading it on first use."""
    state: dict = {}

    def old_store() -> str:
        sb.use_gcx(old())
        repo = state["repo"] = Repo(sb)
        repo.write("src/lib.rs", LIB_V1)
        repo.commit("base")
        repo.init()
        repo.write("src/extra.rs", EXTRA)
        require_hook_ran(repo.commit("indexed by the old release"))
        repo.require_symbol("added_later", "src/extra.rs")
        if not list(Path(sb.env["HOME"]).rglob("graph.kuzu")):
            raise CheckFailed("the old release wrote no store under the temporary HOME")
        return "store created and updated through hooks by the old binary"

    def first_run() -> str:
        sb.use_gcx(new)
        require_version(sb, version)
        repo = state["repo"]
        status = repo.gcx("status")
        if "panicked" in status.out:
            raise CheckFailed(f"new binary panics on the old store: {tail(status.out)}")
        if status.code == 0:
            repo.require_ready()
            repo.require_symbol("added_later", "src/extra.rs")
            return "new binary reads the old store and answers correctly"
        if "gcx init" not in status.out or "index missing" in status.out:
            raise CheckFailed(
                f"no usable instruction for the old store: {tail(status.out)}"
            )
        return "new binary refuses the old store and says to run gcx init"

    def old_hooks() -> str:
        repo = state["repo"]
        repo.write("src/lib.rs", LIB_V2)
        out = repo.commit("commit with the old hooks")
        # The old hook swallows a crash; a half-done write leaves this marker.
        if list(Path(sb.env["HOME"]).rglob("*.mutating")):
            raise CheckFailed(f"the hook died while writing the graph: {tail(out)}")
        hook = repo.gcx("hook")
        if hook.code < 0 or "panicked" in out + hook.out:
            raise CheckFailed(
                f"hook crashes on the old store (exit {hook.code}): {tail(hook.out)}"
            )
        return "a commit still succeeds before re-running init"

    def reinit() -> str:
        repo = state["repo"]
        repo.init()
        repo.require_symbol("after_rename", "src/lib.rs")
        repo.require_symbol("added_later", "src/extra.rs")
        repo.require_ready()
        repo.gcx("doctor").require()
        return "gcx init succeeds; answers, status and doctor are correct"

    def new_hooks() -> str:
        repo = state["repo"]
        repo.write("src/more.rs", "pub fn after_upgrade() {}\n")
        require_hook_ran(repo.commit("after upgrade"))
        repo.require_symbol("after_upgrade", "src/more.rs")
        return "hooks index new commits"

    return [
        ("old-store", old_store),
        ("first-run", first_run),
        ("old-hooks", old_hooks),
        ("init", reinit),
        ("new-hooks", new_hooks),
    ]


# ── interrupted re-index ─────────────────────────────────────────────────────


def _module(index: int, suffix: str) -> str:
    return "".join(
        f"pub fn f_{index}_{n}{suffix}() {{ f_{index}_{(n + 1) % INTERRUPT_FUNCTIONS}{suffix}() }}\n"
        for n in range(INTERRUPT_FUNCTIONS)
    )


def interrupted_steps(sb: Sandbox) -> list[tuple[str, object]]:
    state: dict = {}

    def prepare() -> str:
        repo = state["repo"] = Repo(sb)
        for index in range(INTERRUPT_FILES):
            repo.write(f"src/m{index}.rs", _module(index, ""))
        repo.commit("base")
        repo.init()
        for index in range(INTERRUPT_FILES):
            repo.write(f"src/m{index}.rs", _module(index, "_v2"))
        repo.commit("rewrite every file", hooks=False)
        return f"{INTERRUPT_FILES} changed files waiting to be indexed"

    def interrupt() -> str:
        repo, home = state["repo"], Path(sb.env["HOME"])
        with (sb.root / "hook.log").open("w") as log:
            process = spawn(
                [str(sb.shim / "gcx"), "hook"],
                repo.path,
                sb.env,
                stdin=subprocess.DEVNULL,
                stdout=log,
                stderr=log,
            )
        deadline = time.monotonic() + INIT_TIMEOUT
        try:
            # `.mutating` exists exactly while gcx rewrites the graph tables.
            while not any(home.rglob("*.mutating")):
                if exited(process.pid) or time.monotonic() > deadline:
                    raise CheckFailed(
                        "could not interrupt: the re-index was never seen writing"
                    )
                time.sleep(0.002)
        finally:
            # SIGKILL only: a following SIGTERM can win on a process busy in I/O.
            stop(process, (signal.SIGKILL,))
        if process.returncode != -signal.SIGKILL:
            raise CheckFailed(f"could not interrupt: the re-index exited with {process.returncode}")
        if not any(home.rglob("*.mutating")):
            raise CheckFailed("could not interrupt: the write had already ended")
        return "killed gcx hook while it was writing the graph"

    def fails_closed() -> str:
        """Half-written tables must be refused, not answered from."""
        repo = state["repo"]
        for args in (("status",), ("query", "lookup-symbol", "f_0_0")):
            result = repo.gcx(*args)
            if result.code == 0 or "interrupt" not in result.out.lower():
                raise CheckFailed(
                    f"`gcx {args[0]}` does not refuse the interrupted graph "
                    f"(exit {result.code}): {tail(result.out)}"
                )
        return "status and query refuse the interrupted graph"

    def recovers() -> str:
        """Ordinary use only: a commit and an editor session, never `gcx init`."""
        repo = state["repo"]
        repo.write("src/after.rs", "pub fn after_interrupt() {}\n")
        commit = repo.commit("next commit")
        try:
            with McpSession(repo) as session:
                session.wait_ready(
                    "lookup_symbol", {"name": "after_interrupt"}, RECOVERY_TIMEOUT
                )
            repo.require_ready()
            repo.require_symbol("after_interrupt", "src/after.rs")
            repo.require_symbol("f_0_0_v2", "src/m0.rs")
            repo.require_symbol(f"f_{INTERRUPT_FILES - 1}_0_v2", "src/m")
        except CheckFailed as error:
            raise CheckFailed(
                "not repaired by the next commit and MCP session: "
                f"{error} | hook said: {tail(commit, 200)}"
            ) from error
        return "next commit and MCP session repaired the graph without gcx init"

    return [
        ("prepare", prepare),
        ("interrupt", interrupt),
        ("fails-closed", fails_closed),
        ("recovery", recovers),
    ]


# ── the workflow that `gcx init --ci` writes ─────────────────────────────────


def workflow_install_command(workflow: str) -> list[str]:
    match = re.search(r"^\s*run:\s*(cargo install .+?)\s*$", workflow, re.MULTILINE)
    if not match:
        raise CheckFailed("the workflow has no `cargo install` step")
    return shlex.split(match.group(1))


def workflow_analysis_script(
    workflow: str, base: str, head: str, report_path: str
) -> str:
    lines = workflow.splitlines()
    try:
        start = next(
            index
            for index, line in enumerate(lines)
            if "name: Index exact PR revisions" in line
        )
        run_at = next(
            index
            for index in range(start, len(lines))
            if lines[index].strip() == "run: |"
        )
    except StopIteration:
        raise CheckFailed("the workflow has no analysis script") from None
    indent = len(lines[run_at]) - len(lines[run_at].lstrip())
    body = []
    for line in lines[run_at + 1 :]:
        if line.strip() and len(line) - len(line.lstrip()) <= indent:
            break
        body.append(line.strip())
    script = "\n".join(body)
    for name, value in (("base", base), ("head", head)):
        script = script.replace(
            "${{ github.event.pull_request.%s.sha }}" % name, value
        )
    if "${{" in script:
        raise CheckFailed("the workflow script uses an expression the harness lacks")
    if "/tmp/blast-radius.md" not in script:
        raise CheckFailed("the workflow report path changed; update the harness")
    return script.replace("/tmp/blast-radius.md", shlex.quote(report_path))


def generate_workflow(sb: Sandbox) -> str:
    repo = Repo(sb, "ci-author")
    repo.write("src/lib.rs", LIB_V1)
    repo.commit("base")
    repo.gcx("init", "--editor", "none", "--ci").require()
    path = repo.path / ".github/workflows/gcx-blast-radius.yml"
    if not path.is_file():
        raise CheckFailed("gcx init --ci wrote no workflow")
    return path.read_text()


def check_workflow_script(sb: Sandbox) -> str:
    """Run the workflow's analysis script on a fresh clone, as the runner would."""
    workflow = generate_workflow(sb)
    origin = Repo(sb, "ci-origin")
    origin.write("src/lib.rs", LIB_V1)
    origin.commit("base")
    base = origin.git("rev-parse", "HEAD").strip()
    origin.write("src/lib.rs", LIB_V2)
    origin.commit("head")
    head = origin.git("rev-parse", "HEAD").strip()
    checkout = sb.root / "ci-checkout"
    sb.run(["git", "clone", "-q", str(origin.path), str(checkout)]).require()
    report = sb.root / "blast-radius.md"
    script = workflow_analysis_script(workflow, base, head, str(report))
    sb.run(["bash", "-c", script], checkout, INIT_TIMEOUT).require()
    text = report.read_text() if report.is_file() else ""
    for expected in ("leaf_helper", "entry_caller"):
        if expected not in text:
            raise CheckFailed(f"the report lacks {expected}: {tail(text)!r}")
    return "report names the changed function and its caller"
