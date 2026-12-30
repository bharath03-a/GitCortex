#!/usr/bin/env python3
"""Prove that a gcx release works the way users get it.

  verify_release.py candidate --gcx target/release/gcx      before the tag
  verify_release.py published --version X.Y.Z               after publishing

Exit code: 0 everything passed, 1 something failed, 2 something was skipped.
"""

from __future__ import annotations

import argparse
import concurrent.futures
import hashlib
import json
import os
import platform
import re
import shutil
import signal
import sys
import tarfile
import tempfile
import threading
import time
import urllib.error
import urllib.request
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

import release_journey as journey  # noqa: E402
import release_sandbox as sandbox  # noqa: E402

CheckFailed = sandbox.CheckFailed
REPO = "bharath03-a/GitCortex"
TAP_FORMULA = (
    "https://raw.githubusercontent.com/bharath03-a/homebrew-tap/HEAD/"
    "Formula/gitcortex.rb"
)
UPGRADE_FROM = ("0.7.5", "0.8.1")
TARGETS = {
    ("Darwin", "arm64"): "aarch64-apple-darwin",
    ("Darwin", "x86_64"): "x86_64-apple-darwin",
    ("Linux", "x86_64"): "x86_64-unknown-linux-gnu",
    ("Linux", "aarch64"): "aarch64-unknown-linux-gnu",
}
NPM_PLATFORMS = ("darwin-arm64", "darwin-x64", "linux-arm64", "linux-x64")
WHEEL_TAGS = (
    "macosx_10_12_x86_64",
    "macosx_11_0_arm64",
    "manylinux2014_aarch64",
    "manylinux2014_x86_64",
)
HTTP_TIMEOUT = 60
DOWNLOAD_DEADLINE = 600
PACKAGE_TIMEOUT = 3600
CARGO_TIMEOUT = 3600

# One cargo build at a time.
CARGO_LOCK = threading.Lock()


# ── downloads ────────────────────────────────────────────────────────────────


def fetch(url: str, deadline: float = DOWNLOAD_DEADLINE) -> bytes:
    request = urllib.request.Request(url, headers={"User-Agent": "gcx-release-verify"})
    end = time.monotonic() + deadline
    chunks = []
    try:
        with urllib.request.urlopen(request, timeout=HTTP_TIMEOUT) as response:
            while chunk := response.read(1 << 16):
                chunks.append(chunk)
                if time.monotonic() > end:
                    raise CheckFailed(f"download of {url} exceeded {deadline}s")
    except (urllib.error.URLError, OSError) as error:
        raise CheckFailed(f"GET {url} failed: {error}") from error
    return b"".join(chunks)


def require_downloadable(url: str) -> None:
    request = urllib.request.Request(url, method="HEAD")
    try:
        urllib.request.urlopen(request, timeout=HTTP_TIMEOUT).close()
    except (urllib.error.URLError, OSError) as error:
        raise CheckFailed(f"HEAD {url} failed: {error}") from error


def asset_url(version: str, name: str) -> str:
    return f"https://github.com/{REPO}/releases/download/v{version}/{name}"


def published_sha256(version: str, name: str) -> str:
    fields = fetch(asset_url(version, name + ".sha256")).decode().split()
    if not fields or not re.fullmatch(r"[0-9a-f]{64}", fields[0]):
        raise CheckFailed(f"release publishes no usable checksum for {name}")
    return fields[0]


def verify_sha256(path: Path, expected: str) -> None:
    actual = hashlib.sha256(path.read_bytes()).hexdigest()
    if actual != expected:
        raise CheckFailed(
            f"sha256 mismatch for {path.name}: {actual}, expected {expected}"
        )


def safe_extract(archive: Path, destination: Path, symlinks: bool = False) -> None:
    if not hasattr(tarfile, "data_filter"):
        raise CheckFailed("this Python cannot extract safely; use 3.12 or newer")
    destination.mkdir(parents=True)
    with tarfile.open(archive) as handle:
        for member in handle.getmembers():
            parts = Path(member.name).parts
            if (
                member.name.startswith("/")
                or ".." in parts
                or not (
                    member.isfile()
                    or member.isdir()
                    or (symlinks and member.issym())
                )
            ):
                raise CheckFailed(f"unsafe archive member: {member.name}")
        handle.extractall(destination, filter="data")


def host_target() -> str:
    key = (platform.system(), platform.machine())
    if key not in TARGETS:
        raise CheckFailed(f"no release binary exists for {key}")
    return TARGETS[key]


def release_binary(version: str, work: Path, url: str = "", sha: str = "") -> Path:
    """Download one release archive into a new folder, verify it, unpack gcx."""
    name = f"gitcortex-{host_target()}.tar.xz"
    work.mkdir(parents=True)
    archive = work / name
    archive.write_bytes(fetch(url or asset_url(version, name)))
    verify_sha256(archive, sha or published_sha256(version, name))
    safe_extract(archive, work / "unpacked")
    found = list((work / "unpacked").rglob("gcx"))
    if len(found) != 1:
        raise CheckFailed(f"{name} holds {len(found)} files named gcx")
    return found[0]


# ── Homebrew formula ─────────────────────────────────────────────────────────


def parse_formula(text: str) -> tuple[str, dict[str, tuple[str, str]]]:
    version = re.search(r'^\s*version "([^"]+)"', text, re.MULTILINE)
    pairs = re.findall(r'url "([^"]+)"\s*\n\s*sha256 "([0-9a-f]{64})"', text)
    if not version or not pairs:
        raise CheckFailed("formula has no version or no url/sha256 pair")
    return version.group(1), {url.rsplit("/", 1)[-1]: (url, sha) for url, sha in pairs}


# ── published channels ───────────────────────────────────────────────────────


class Run:
    def __init__(self, args, base: Path, report: sandbox.Report):
        self.args = args
        self.base = base
        self.report = report
        self.tools = sandbox.prepare_tools(base / "tools")

    def sandbox(self, name: str) -> sandbox.Sandbox:
        root = self.base / name
        root.mkdir()
        return sandbox.Sandbox(root, self.tools, self.args.prebuilt_kuzu)

    def channel(
        self, name: str, version: str, install, sb: sandbox.Sandbox | None = None
    ) -> bool:
        """Install through one channel, then run the journey with that binary."""
        sb = sb or self.sandbox(name)

        def do_install() -> str:
            binary, how = install(sb)
            sb.use_gcx(binary)
            return how

        return self.report.steps(
            name, [("install", do_install), *journey.journey_steps(sb, version)]
        )


def install_crates(run: Run, command: list[str], sb: sandbox.Sandbox):
    root = sb.root / "installed"
    with CARGO_LOCK:
        sb.run(
            [*command, "--root", str(root)],
            timeout=CARGO_TIMEOUT,
            CARGO_TARGET_DIR=str(sb.root / "target"),
        ).require()
    how = " ".join(command)
    if run.args.prebuilt_kuzu:
        how += " (linked against a prebuilt KuzuDB; users compile it from source)"
    return root / "bin/gcx", how


def install_npm(version: str, sb: sandbox.Sandbox):
    prefix = sb.root / "npm-prefix"
    sb.run(
        ["npm", "install", "-g", "--prefix", str(prefix), f"gitcortex@{version}"],
        timeout=DOWNLOAD_DEADLINE,
    ).require()
    return prefix / "bin/gcx", "npm install -g gitcortex (npm checks integrity)"


def install_pypi(version: str, sb: sandbox.Sandbox):
    venv = sb.root / "venv"
    sb.run([sys.executable, "-m", "venv", str(venv)]).require()
    sb.run(
        [
            str(venv / "bin/python"),
            "-m",
            "pip",
            "install",
            "--no-cache-dir",
            "--only-binary=:all:",
            f"gitcortex=={version}",
        ],
        timeout=DOWNLOAD_DEADLINE,
    ).require()
    return venv / "bin/gcx", "pip install into a new venv (pip checks hashes)"


def install_github(version: str, sb: sandbox.Sandbox):
    binary = release_binary(version, sb.root / "download")
    return binary, "release archive matches its published .sha256"


def install_homebrew(version: str, sb: sandbox.Sandbox):
    formula_version, assets = parse_formula(fetch(TAP_FORMULA).decode())
    if formula_version != version:
        raise CheckFailed(f"tap formula is {formula_version}, expected {version}")
    for target in TARGETS.values():
        name = f"gitcortex-{target}.tar.xz"
        if name not in assets:
            raise CheckFailed(f"formula lacks {name}")
        url, sha = assets[name]
        if url != asset_url(version, name):
            raise CheckFailed(f"formula URL is not the v{version} asset: {url}")
        if sha != published_sha256(version, name):
            raise CheckFailed(f"formula sha256 for {name} differs from the release")
    url, sha = assets[f"gitcortex-{host_target()}.tar.xz"]
    binary = release_binary(version, sb.root / "download", url, sha)
    return binary, (
        "`brew install` NOT run; formula version, 4 URLs and checksums match, "
        "and the archive it points to was tested"
    )


def check_all_platforms(version: str) -> str:
    """Platforms this machine cannot run must at least be published."""
    for target in TARGETS.values():
        published_sha256(version, f"gitcortex-{target}.tar.xz")
    for target in TARGETS.values():
        require_downloadable(asset_url(version, f"gitcortex-{target}.tar.xz"))
    umbrella = json.loads(fetch(f"https://registry.npmjs.org/gitcortex/{version}"))
    pins = umbrella.get("optionalDependencies", {})
    for name in NPM_PLATFORMS:
        if pins.get(f"@gitcortex/gcx-{name}") != version:
            raise CheckFailed(f"npm gitcortex does not pin gcx-{name} to {version}")
    wheels = json.loads(fetch(f"https://pypi.org/pypi/gitcortex/{version}/json"))
    names = [entry["filename"] for entry in wheels["urls"] if not entry["yanked"]]
    for tag in WHEEL_TAGS:
        if not any(name.endswith(f"-{tag}.whl") for name in names):
            raise CheckFailed(f"PyPI has no {tag} wheel for {version}")
    for name in NPM_PLATFORMS:
        fetch(f"https://registry.npmjs.org/@gitcortex%2fgcx-{name}/{version}")
    return "archives, wheels and npm packages exist for all four platforms"


def note_prebuilt_kuzu(run: Run) -> None:
    if run.args.prebuilt_kuzu:
        run.report.add(
            "kuzu-from-source",
            sandbox.SKIPPED,
            "--prebuilt-kuzu: the KuzuDB build that users run was not checked",
        )


def published(run: Run) -> None:
    note_prebuilt_kuzu(run)
    version = run.args.version
    crates_command = [
        "cargo",
        "install",
        "gitcortex",
        "--version",
        version,
        "--locked",
    ]
    channels = {
        "crates.io": lambda sb: install_crates(run, crates_command, sb),
        "npm": lambda sb: install_npm(version, sb),
        "pypi": lambda sb: install_pypi(version, sb),
        "github": lambda sb: install_github(version, sb),
        "homebrew": lambda sb: install_homebrew(version, sb),
    }
    installed: dict[str, sandbox.Sandbox] = {}

    def channel(name: str) -> None:
        sb = installed[name] = run.sandbox(name)
        run.channel(name, version, channels[name], sb)

    with concurrent.futures.ThreadPoolExecutor(run.args.jobs) as pool:
        list(pool.map(channel, channels))
        run.report.check("all-platforms", lambda: check_all_platforms(version))
    check_ci(run, version, installed)


def check_ci(run: Run, version: str, installed: dict) -> None:
    """The workflow `gcx init --ci` writes, using the first binary that runs."""
    usable = [
        name
        for name in installed
        if any(
            check.name == f"{name}/version" and check.status == sandbox.PASS
            for check in run.report.results
        )
    ]
    if not usable:
        for name in ("ci-workflow/install", "ci-workflow/analysis"):
            run.report.add(name, sandbox.SKIPPED, "no channel produced a working gcx")
        return
    sb = run.sandbox("ci-workflow")
    sb.use_gcx(installed[usable[0]].shim / "gcx")

    def install() -> str:
        command = journey.workflow_install_command(journey.generate_workflow(sb))
        expected = ["cargo", "install", "gitcortex", "--version", version, "--locked"]
        if command != expected:
            raise CheckFailed(f"workflow installs with `{' '.join(command)}`")
        same = [c for c in run.report.results if c.name == "crates.io/install"]
        if same[0].status != sandbox.PASS:
            raise CheckFailed(
                f"workflow runs `{' '.join(command)}`, which failed as crates.io/install"
            )
        return "same command as crates.io/install, which passed"

    run.report.check("ci-workflow/install", install)
    analysis = run.sandbox("ci-analysis")
    analysis.use_gcx(installed[usable[0]].shim / "gcx")
    run.report.check(
        "ci-workflow/analysis", lambda: journey.check_workflow_script(analysis)
    )


# ── candidate ────────────────────────────────────────────────────────────────


def workspace_version(source: Path) -> str:
    text = (source / "Cargo.toml").read_text()
    match = re.search(
        r'^\[workspace\.package\][^\[]*?^version\s*=\s*"([^"]+)"',
        text,
        re.MULTILINE | re.DOTALL,
    )
    if not match:
        raise CheckFailed(f"no workspace version in {source}/Cargo.toml")
    return match.group(1)


def unregister_siblings(lock: str, names: set[str]) -> str:
    """Turn the packaged lockfile's registry entries for our crates into path ones."""
    blocks = lock.split("[[package]]")
    for index, block in enumerate(blocks):
        name = re.search(r'^name = "([^"]+)"', block, re.MULTILINE)
        if name and name.group(1) in names:
            blocks[index] = re.sub(
                r'^(source|checksum) = "[^"]*"\n', "", block, flags=re.MULTILINE
            )
    return "[[package]]".join(blocks)


def export_head(source: Path, sb: sandbox.Sandbox) -> Path:
    """The committed tree plus the built viz bundle, outside the user's HOME."""
    dirty = sb.run(["git", "--no-optional-locks", "status", "--porcelain"], source).require().out.strip()
    if dirty:
        raise CheckFailed(
            f"commit or stash first; a tag would not hold: {sandbox.tail(dirty)}"
        )
    bundle = source / "crates/gitcortex-viz/dist-viz"
    index = bundle / "index.html"
    if not index.is_file() or b"Viz frontend not built" in index.read_bytes():
        raise CheckFailed("build the viz bundle first: (cd viz && npm run build)")
    archive = sb.root / "head.tar"
    sb.run(["git", "archive", "-o", str(archive), "HEAD"], source).require()
    tree = sb.root / "src"
    safe_extract(archive, tree, symlinks=True)
    shutil.copytree(bundle, tree / "crates/gitcortex-viz/dist-viz", dirs_exist_ok=True)
    return tree


def install_packaged(run: Run, source: Path, version: str, sb: sandbox.Sandbox):
    """`cargo package` verifies each crate; then install gcx from those .crate files."""
    tree = export_head(source, sb)
    target = sb.root / "target"
    env = {"CARGO_TARGET_DIR": str(target)}
    with CARGO_LOCK:
        sb.run(
            ["cargo", "package", "--workspace", "--locked"],
            tree,
            PACKAGE_TIMEOUT,
            **env,
        ).require()
        packages = {}
        for crate in sorted((target / "package").glob(f"*-{version}.crate")):
            name = crate.name[: -len(f"-{version}.crate")]
            out = sb.root / "crates" / name
            safe_extract(crate, out)
            packages[name] = out / f"{name}-{version}"
        if "gitcortex" not in packages:
            raise CheckFailed(f"cargo package produced no gitcortex-{version}.crate")
        lock = packages["gitcortex"] / "Cargo.lock"
        siblings = set(packages) - {"gitcortex"}
        lock.write_text(unregister_siblings(lock.read_text(), siblings))
        patches = [
            arg
            for name in sorted(siblings)
            for arg in (
                "--config",
                f'patch.crates-io.{name}.path="{packages[name]}"',
            )
        ]
        root = sb.root / "installed"
        sb.run(
            ["cargo", "install", "--locked", "--path", str(packages["gitcortex"])]
            + ["--root", str(root), *patches],
            sb.root,
            CARGO_TIMEOUT,
            **env,
        ).require()
    how = f"{len(packages)} crates packaged, verified and installed from .crate files"
    if run.args.prebuilt_kuzu:
        how += " (linked against a prebuilt KuzuDB; users compile it from source)"
    return root / "bin/gcx", how


def candidate(run: Run) -> None:
    source = run.args.source.resolve()
    version = run.args.version or workspace_version(source)
    binary = run.args.gcx.resolve()
    note_prebuilt_kuzu(run)

    def steps(name: str, make) -> None:
        if run.args.only and not any(part in name for part in run.args.only):
            run.report.add(name, sandbox.SKIPPED, "excluded by --only")
            return
        sb = run.sandbox(name)
        run.report.steps(name, make(sb))

    def journey_check(sb):
        sb.use_gcx(binary)
        return journey.journey_steps(sb, version)

    def interrupted(sb):
        sb.use_gcx(binary)
        return journey.interrupted_steps(sb)

    def workflow(sb):
        sb.use_gcx(binary)
        return [("analysis", lambda: journey.check_workflow_script(sb))]

    def upgrade(old_version):
        def make(sb):
            def old() -> Path:
                return release_binary(old_version, sb.root / "old-release")

            return journey.upgrade_steps(sb, old, binary, version)

        return make

    def crates(sb):
        def install() -> str:
            path, how = install_packaged(run, source, version, sb)
            sb.use_gcx(path)
            return how

        return [("install", install), *journey.journey_steps(sb, version)]

    checks = [
        ("journey", journey_check),
        ("ci-workflow", workflow),
        *[(f"upgrade-{old}", upgrade(old)) for old in UPGRADE_FROM],
        ("interrupted-reindex", interrupted),
        ("packaged-crates", crates),
    ]
    with concurrent.futures.ThreadPoolExecutor(run.args.jobs) as pool:
        list(pool.map(lambda check: steps(*check), checks))


# ── main ─────────────────────────────────────────────────────────────────────


def parse_args(argv: list[str]) -> argparse.Namespace:
    common = argparse.ArgumentParser(add_help=False)
    common.add_argument("--json", type=Path, help="also write results as JSON")
    common.add_argument("--jobs", type=int, default=3, help="parallel checks")
    common.add_argument("--work-dir", type=Path, help="parent of the temporary folder")
    common.add_argument("--keep", action="store_true", help="keep the temporary folder")
    common.add_argument(
        "--prebuilt-kuzu",
        action="store_true",
        help="let cargo use KUZU_* from this shell instead of compiling KuzuDB",
    )
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    modes = parser.add_subparsers(dest="mode", required=True)
    before = modes.add_parser("candidate", parents=[common], help="before the tag")
    before.add_argument("--gcx", type=Path, required=True, help="candidate binary")
    before.add_argument(
        "--source",
        type=Path,
        default=Path(__file__).resolve().parent.parent,
        help="checkout to package (default: this one)",
    )
    before.add_argument("--version", help="expected version (default: Cargo.toml)")
    before.add_argument(
        "--only",
        action="append",
        help="run matching checks only; the others count as SKIPPED",
    )
    after = modes.add_parser("published", parents=[common], help="after publishing")
    after.add_argument("--version", required=True)
    args = parser.parse_args(argv)
    if args.version and not re.fullmatch(r"\d+\.\d+\.\d+([-+][\w.]+)?", args.version):
        parser.error(f"not a version: {args.version}")
    return args


def main(argv: list[str] | None = None) -> int:
    args = parse_args(sys.argv[1:] if argv is None else argv)
    if args.work_dir:
        args.work_dir.mkdir(parents=True, exist_ok=True)
    # A short parent keeps the daemon's fallback socket inside the temporary folder.
    parent = args.work_dir or ("/tmp" if os.path.isdir("/tmp") else None)
    base = Path(tempfile.mkdtemp(prefix="gcxv-", dir=parent)).resolve()
    report = sandbox.Report()

    def interrupted(signum, _frame):
        sandbox.kill_all()
        print(f"interrupted; temporary files remain in {base}", file=sys.stderr)
        os._exit(128 + signum)

    signal.signal(signal.SIGINT, interrupted)
    signal.signal(signal.SIGTERM, interrupted)
    try:
        run = Run(args, base, report)
        (candidate if args.mode == "candidate" else published)(run)
    except Exception as error:
        report.add("harness", sandbox.FAIL, f"{type(error).__name__}: {error}")
    finally:
        sandbox.kill_all()
        if args.keep:
            report.note(f"temporary files kept in {base}")
        else:
            shutil.rmtree(base, ignore_errors=True)
    print("\n" + report.summary())
    if args.json:
        args.json.write_text(json.dumps(report.to_json(), indent=2) + "\n")
    return report.exit_code()


if __name__ == "__main__":
    sys.exit(main())
