# Local regression checks for parallel development

Run from the repository root with a trusted debug or release binary. Set GCX_BIN to the executable to verify. The scripts require Python 3 and Git. Each creates disposable repositories and sets isolated store and cache roots.

```sh
python3 scripts/idle_replay.py "$GCX_BIN" --worktrees 3 --files 100 --seconds 35
python3 scripts/daemon_gc_replay.py "$GCX_BIN"
python3 scripts/review_fixture.py
python3 scripts/review_fixture.py --gcx "$GCX_BIN"
python3 scripts/opencode_smoke.py "$GCX_BIN"
```

## Resource interpretation

Each linked checkout is on a separate branch at the same commit. The script establishes one compact MCP session per checkout and verifies tool discovery before and after the idle interval. Semantic indexing is disabled to isolate watcher behavior. Git Trace2 records process starts inside the test environment. This excludes in-process libgit2 scans. On macOS, process CPU includes daemon, proxy and reaped children via rusage_info_v2 and Mach timebase conversion. One fully occupied core measures 100%. Children still running at the boundary can shift counts between windows. Other platforms report null for CPU.

Use the same host and profile for both builds. Run several alternating trials on a quiet machine. Record the binary digest, Git version, OS and worktree count. Apparent and allocated graph file bytes exclude the build, the generated repositories and model cache. A short replay is a regression signal. For release qualification include normal semantic indexing, real repositories, active save bursts, missed notifications and long idle windows.

## Evidence checks

The Go fixture requires a local Go toolchain. Both changes compile independently. A clean merge breaks a caller in new.go. A repaired variant and an unrelated same-name control must pass. With GCX enabled, the script checks exact committed comparisons, changed declarations and compact MCP parity against CLI. It does not test automatic detection of interactions between two worktrees.

The OpenCode check requires the opencode executable. It runs the actual host with an isolated config and a loopback provider that requests a single GCX search. Only the MCP tool is allowed. Success requires the fixture symbol in the result delivered back to the provider. This checks interoperability independently from paid models and says nothing about voluntary adoption.
