"""Isolation, process control and reporting for the release verification harness."""

from __future__ import annotations

import os
import select
import shutil
import signal
import subprocess
import sys
import tempfile
import threading
import time
from dataclasses import dataclass
from pathlib import Path

PASS, FAIL, SKIPPED = "PASS", "FAIL", "SKIPPED"
SYSTEM_PATH = ["/usr/bin", "/bin", "/usr/sbin", "/sbin"]
# Everything else from the caller's environment is dropped.
PASSTHROUGH = (
    "LANG",
    "LC_ALL",
    "SSL_CERT_FILE",
    "HTTPS_PROXY",
    "HTTP_PROXY",
    "NO_PROXY",
    "CARGO_BUILD_JOBS",
)
PREBUILT_KUZU = (
    "KUZU_LIBRARY_DIR",
    "KUZU_INCLUDE_DIR",
    "KUZU_SHARED",
    "CPLUS_INCLUDE_PATH",
)
DEFAULT_TIMEOUT = 120
OUTPUT_TAIL = 600

_live_groups: set[int] = set()
# Reentrant: the signal handler may interrupt the thread that holds it.
_groups_lock = threading.RLock()
_shutting_down = threading.Event()


class CheckFailed(Exception):
    pass


def tail(text: str, limit: int = OUTPUT_TAIL) -> str:
    text = text.strip()
    return text if len(text) <= limit else "..." + text[-limit:]


# ── processes ────────────────────────────────────────────────────────────────


def kill_group(pgid: int, signals=(signal.SIGTERM, signal.SIGKILL)) -> None:
    """Kill a process group this harness created, including detached daemons."""
    for sig in signals:
        try:
            os.killpg(pgid, sig)
        except (ProcessLookupError, PermissionError):
            break
        time.sleep(0.1)
    with _groups_lock:
        _live_groups.discard(pgid)


def kill_all() -> None:
    """Final cleanup: no process can be started or reaped while it signals."""
    with _groups_lock:
        _shutting_down.set()
        for pgid in list(_live_groups):
            try:
                os.killpg(pgid, signal.SIGKILL)
            except (ProcessLookupError, PermissionError):
                pass  # already gone
        _live_groups.clear()


def spawn(argv: list[str], cwd: Path, env: dict[str, str], **pipes) -> subprocess.Popen:
    with _groups_lock:
        if _shutting_down.is_set():
            raise CheckFailed("the harness is shutting down")
        try:
            process = subprocess.Popen(
                argv, cwd=cwd, env=env, start_new_session=True, text=True, **pipes
            )
        except OSError as error:
            raise CheckFailed(f"cannot start {argv[0]}: {error}") from error
        _live_groups.add(process.pid)
    return process


def exited(pid: int, timeout: float = 0) -> bool:
    """Wait for a child to exit without reaping it.

    An unreaped leader keeps its PID and process group reserved, so the group
    can still be signalled without reaching a process someone else started.
    """
    if hasattr(os, "waitid"):
        end = time.monotonic() + timeout
        flags = os.WEXITED | os.WNOWAIT | os.WNOHANG
        while not os.waitid(os.P_PID, pid, flags):
            if time.monotonic() >= end:
                return False
            time.sleep(0.01)
        return True
    queue = select.kqueue()
    event = select.kevent(
        pid,
        filter=select.KQ_FILTER_PROC,
        flags=select.KQ_EV_ADD,
        fflags=select.KQ_NOTE_EXIT,
    )
    try:
        return bool(queue.control([event], 1, timeout))
    except ProcessLookupError:
        return True  # already exited
    finally:
        queue.close()


def stop(process: subprocess.Popen, signals=(signal.SIGTERM, signal.SIGKILL)) -> None:
    """Kill the group of a not yet reaped child, then reap it."""
    kill_group(process.pid, signals)
    try:
        process.wait(timeout=30)
    except subprocess.TimeoutExpired as error:
        raise CheckFailed(f"process {process.pid} survived SIGKILL") from error


@dataclass(frozen=True)
class Result:
    argv: list[str]
    code: int
    out: str

    def require(self) -> "Result":
        if self.code != 0:
            command = " ".join([Path(self.argv[0]).name, *self.argv[1:]])
            raise CheckFailed(f"`{command}` exited {self.code}: {tail(self.out)}")
        return self


def run(
    argv: list[str], cwd: Path, env: dict[str, str], timeout: float = DEFAULT_TIMEOUT
) -> Result:
    """Run to completion with a timeout; stdout and stderr are combined."""
    # A file, not a pipe: a straggler holding it open cannot block the read.
    with tempfile.TemporaryFile("w+", errors="replace") as output:
        process = spawn(
            argv,
            cwd,
            env,
            stdin=subprocess.DEVNULL,
            stdout=output,
            stderr=subprocess.STDOUT,
        )
        try:
            finished = exited(process.pid, timeout)
        finally:
            stop(process)
        if not finished:
            raise CheckFailed(f"`{' '.join(argv[:3])}` timed out after {timeout}s")
        output.seek(0)
        return Result(argv, process.returncode, output.read())


# ── sandbox ──────────────────────────────────────────────────────────────────


def build_env(
    root: Path,
    path_dirs: list[Path],
    outer: dict[str, str],
    prebuilt_kuzu: bool = False,
) -> dict[str, str]:
    """A fresh environment whose every writable location is under `root`.

    GCX_STORE_PATH and XDG_DATA_HOME stay unset: users do not set them, and old
    releases must resolve the same store as new ones under the temporary HOME.
    """
    home, tmp = root / "home", root / "tmp"
    for directory in (home, tmp):
        directory.mkdir(parents=True, exist_ok=True)
    gitconfig = home / ".gitconfig"
    gitconfig.write_text(
        "[user]\n\tname = gcx-verify\n\temail = verify@example.invalid\n"
        "[init]\n\tdefaultBranch = main\n[commit]\n\tgpgsign = false\n"
    )
    # npm refuses one file as both its user and global config.
    npm_user, npm_global = home / "npmrc", home / "npmrc-global"
    for path in (npm_user, npm_global):
        path.write_text("")
    env = {key: outer[key] for key in PASSTHROUGH if key in outer}
    if prebuilt_kuzu:
        env.update({key: outer[key] for key in PREBUILT_KUZU if key in outer})
    env.update(
        {
            "HOME": str(home),
            "TMPDIR": str(tmp),
            "PATH": os.pathsep.join([*map(str, path_dirs), *SYSTEM_PATH]),
            "SHELL": "/bin/sh",
            "NO_COLOR": "1",
            "GCX_NO_BROWSER": "1",
            "GIT_CONFIG_GLOBAL": str(gitconfig),
            "GIT_CONFIG_NOSYSTEM": "1",
            "GIT_TERMINAL_PROMPT": "0",
            "CARGO_HOME": str(root / "cargo-home"),
            "npm_config_cache": str(root / "npm-cache"),
            "npm_config_userconfig": str(npm_user),
            "npm_config_globalconfig": str(npm_global),
            "npm_config_update_notifier": "false",
            "PIP_CONFIG_FILE": os.devnull,
            "PIP_DISABLE_PIP_VERSION_CHECK": "1",
        }
    )
    return env


def prepare_tools(directory: Path) -> list[Path]:
    """Link only the build tools needed, so no installed gcx reaches PATH.

    Directories such as npm's or Homebrew's `bin` may hold the user's gcx.
    """
    directory.mkdir(parents=True, exist_ok=True)
    for name in ("node", "npm", "cmake", "make", "ninja", "git"):
        found = shutil.which(name)
        if found:
            (directory / name).symlink_to(found)
    (directory / "python3").symlink_to(sys.executable)
    rustup, cargo = shutil.which("rustup"), shutil.which("cargo")
    if rustup:
        found = subprocess.run(
            [rustup, "which", "cargo"], capture_output=True, text=True, timeout=30
        )
        if found.returncode != 0:
            raise CheckFailed(f"rustup which cargo failed: {tail(found.stderr)}")
        toolchain = Path(found.stdout.strip()).parent
        if (toolchain / "gcx").exists():
            raise CheckFailed(f"{toolchain} holds a gcx, so it cannot be on PATH")
        return [directory, toolchain]
    if cargo:
        for name in ("cargo", "rustc"):
            (directory / name).symlink_to(shutil.which(name) or cargo)
    return [directory]


class Sandbox:
    """One check's private HOME, temp folder, package prefixes and `gcx` on PATH."""

    def __init__(self, root: Path, tool_dirs: list[Path], prebuilt_kuzu: bool = False):
        self.root = root
        self.shim = root / "shim"
        self.shim.mkdir(parents=True, exist_ok=True)
        self.env = build_env(
            root, [self.shim, *tool_dirs], dict(os.environ), prebuilt_kuzu
        )

    def use_gcx(self, binary: Path) -> Path:
        """Make `binary` the gcx that hooks and workflows find."""
        # Hooks written before 0.8.1 put $HOME/.cargo/bin and /usr/local/bin
        # ahead of PATH, so the binary must be in the former too.
        target = Path(binary).resolve()
        home_bin = Path(self.env["HOME"]) / ".cargo/bin"
        home_bin.mkdir(parents=True, exist_ok=True)
        for link in (self.shim / "gcx", home_bin / "gcx"):
            if link.is_symlink():
                link.unlink()
            link.symlink_to(target)
        return self.shim / "gcx"

    def run(
        self,
        argv: list[str],
        cwd: Path | None = None,
        timeout: float = DEFAULT_TIMEOUT,
        **env,
    ) -> Result:
        return run(argv, cwd or self.root, {**self.env, **env}, timeout)


# ── report ───────────────────────────────────────────────────────────────────


@dataclass(frozen=True)
class Check:
    name: str
    status: str
    reason: str
    seconds: float = 0.0


class Report:
    def __init__(self, stream=None):
        self.results: list[Check] = []
        self.notes: list[str] = []
        self.stream = stream or sys.stdout
        self._lock = threading.Lock()

    def add(self, name: str, status: str, reason: str, seconds: float = 0.0) -> None:
        with self._lock:
            self.results.append(Check(name, status, reason, round(seconds, 1)))
            print(f"{status:<7} {name}: {reason}", file=self.stream, flush=True)

    def note(self, text: str) -> None:
        with self._lock:
            self.notes.append(text)
            print(f"NOTE    {text}", file=self.stream, flush=True)

    def check(self, name: str, action) -> bool:
        """Record `action()`; its return value is the PASS reason."""
        start = time.monotonic()
        try:
            reason = action() or "ok"
        except CheckFailed as error:
            self.add(name, FAIL, str(error), time.monotonic() - start)
            return False
        except Exception as error:  # a harness bug must not look like a pass
            reason = f"harness error: {type(error).__name__}: {error}"
            self.add(name, FAIL, reason, time.monotonic() - start)
            return False
        self.add(name, PASS, reason, time.monotonic() - start)
        return True

    def steps(self, prefix: str, steps: list[tuple[str, object]]) -> bool:
        """Run dependent checks; after a failure the rest are SKIPPED."""
        failed = None
        for name, action in steps:
            full = f"{prefix}/{name}"
            if failed:
                self.add(full, SKIPPED, f"not run because {failed} failed")
            elif not self.check(full, action):
                failed = full
        return failed is None

    def count(self, status: str) -> list[str]:
        return [check.name for check in self.results if check.status == status]

    def exit_code(self) -> int:
        """0 all passed, 1 a failure or nothing ran, 2 incomplete (skips only)."""
        if self.count(FAIL) or not self.results:
            return 1
        return 2 if self.count(SKIPPED) else 0

    def summary(self) -> str:
        failed, skipped = self.count(FAIL), self.count(SKIPPED)
        lines = [
            f"{len(self.count(PASS))} passed, {len(failed)} failed, "
            f"{len(skipped)} skipped"
        ]
        lines += [f"  FAIL    {name}" for name in failed]
        lines += [f"  SKIPPED {name}" for name in skipped]
        lines.append(
            "RESULT: "
            + {0: "PASS", 1: "FAIL", 2: "INCOMPLETE (skipped checks)"}[self.exit_code()]
        )
        return "\n".join(lines)

    def to_json(self) -> dict:
        return {
            "exit_code": self.exit_code(),
            "checks": [check.__dict__ for check in self.results],
            "notes": self.notes,
        }
