# Releasing GitCortex

Operational runbook for cutting a new release. Aims for one-shot pushes when CI
is green; rollback paths included for the cases where it isn't.

Skip ahead to [Quick checklist](#quick-checklist) if you've done this before.

---

## Versioning

Single source of truth: `[workspace.package].version` in the workspace
`Cargo.toml`. All crates inherit it via `version.workspace = true`.

| Surface | Where the version lives |
|---|---|
| Workspace crates | `Cargo.toml` `workspace.package.version` |
| Workspace path deps | `Cargo.toml` `workspace.dependencies.gitcortex-* version = "0.X.Y"` |
| npm umbrella + per-platform pkgs | `npm/packages/*/package.json` `version` + `optionalDependencies` |
| Python sdist | `python/src/gitcortex/__init__.py` `__version__` |
| README example output | `README.md` (`gcx doctor` / `gcx update` examples) |

## Release policy

We follow SemVer 0.x. Why: [ADR 0006](docs/adr/0006-release-and-versioning.md).

The **public contract** is the `gcx` command line (commands, flags, exit codes,
JSON output), the MCP server (tools, actions, parameters, response fields) and
the on-disk store. The local HTTP API of `gcx viz` serves its own web UI and is
not part of it. The `gitcortex-*` library crates are published so that `gcx`
builds from crates.io. Their Rust API is internal and may change in any release.

### Patch (`0.X.Y`)

- Bug fixes and performance work.
- New MCP tools, actions, parameters and response fields.
- New CLI commands, flags and languages.
- Changed CLI or MCP answers that are more correct or more cautious: hiding
  unproven edges, listing candidates instead of guessing, reporting an error
  instead of an empty result.
- Smaller responses: leaving out repeated metadata that has not changed, or
  trimming an oversized list.
- Extractor changes that raise `INDEX_DERIVATION_VERSION`. Older stores report
  `degraded` until `gcx init` rebuilds them.
- Dependency and minimum Rust version updates.
- Library API changes, including new required `GraphStore` methods.

A patch needs an **upgrade note** in the CHANGELOG when an existing caller can
see a different answer, must run a command, or needs a newer toolchain. The note
says what changes, what to run, and how to get the old result where an option
exists.

### Minor (`0.X.0`) is required for

- A store format change: `SCHEMA_VERSION` in `gitcortex-core/src/schema.rs`, or a
  new storage backend.
- Removing or renaming a CLI command or flag, an MCP tool or action, or a
  response field, or changing a field's type or an exit code's meaning. A renamed
  command or action keeps its old name as an alias for one minor. Leaving out
  unchanged repeated metadata, or returning candidates instead of symbol data
  for an ambiguous name, is not removal.
- Dropping a supported platform.

Bundle breaking changes into as few minors as possible. 0.9.0 is the SQLite
storage change.

### Current line

The next release is **0.8.3**, a patch release with changed CLI and MCP answers.
0.8.2 was never tagged or published, so the 0.8.3 notes must include the 0.8.2
CHANGELOG entry and its upgrade note.

### 1.0

1.0.0 ships when all of these hold:

- Two minor releases in a row with no store format change.
- The core graph model is declared stable.
- Native Windows release.
- A public benchmark of edge precision.
- At least one production user.

### What we do not do

- Type inference or compilation. The graph is built from syntax, so some
  relations are inferred by name or missing.
- Editing your source code. GitCortex reads it; `gcx init` writes its own hooks
  and editor configuration.
- Hosting your code or graph. The store is on your machine.

### Release gate

Tagging needs maintainer approval and a passing
[benchmark release gate](docs/benchmarks/RELEASE-GATE.md):
`python3 scripts/r1_release_gate.py`. No workflow runs it for you. Edits to
this file change the source-tree fingerprint, so make them before the candidate
is benchmarked.

---

## Quick checklist

```text
[ ] 1. Branch from main: release/vX.Y.Z
[ ] 2. Complete implementation, version bumps, tests and required evidence
[ ] 3. Update CHANGELOG (with upgrade note), reference, quickstart, release-note draft
[ ] 4. Pass docs/DOCUMENTATION-STANDARD.md, including candidate examples/site build
[ ] 5. Open PR → main, get required review/checks, merge the final candidate
[ ] 6. Verify version agreement and the release gate on merged main
[ ] 7. dist plan       # sanity-check release.yml is up to date
       and pass `verify_release.py candidate` on the commit to be tagged (required)
[ ] 8. With maintainer approval, tag the verified commit: git tag -a vX.Y.Z && git push origin vX.Y.Z
[ ] 9. Watch release.yml and publish.yml (crates.io), both started by the tag
[ ] 10. Watch publish-npm.yml and publish-pypi.yml (dispatched by release.yml),
        then pass `verify_release.py published --version X.Y.Z` (required)
[ ] 11. When its crates.io/install check passes (`cargo install` into a temporary
        folder), remove the "does not build" notices for cargo install
[ ] 12. Verify public documentation, install/upgrade and release notes; announce
```

---

## Bump versions

A single workspace bump touches multiple files. There is no `cargo workspace
bump` built-in; do it manually and verify with `grep`.

```bash
NEW_VERSION="0.3.0"

# 1. Cargo workspace
sed -i.bak "s/^version *= *\"[0-9.]*\"/version = \"${NEW_VERSION}\"/" Cargo.toml
# Also set every gitcortex-* line in [workspace.dependencies] to the full new
# version, so a published crate never resolves to an older sibling.
cargo update --workspace   # workspace crates in Cargo.lock

# 2. npm packages
for f in npm/packages/*/package.json; do
  sed -i.bak "s/\"[0-9.]*\"/\"${NEW_VERSION}\"/g" "$f"
done

# 3. Python sdist
sed -i.bak "s/__version__ = \"[0-9.]*\"/__version__ = \"${NEW_VERSION}\"/" \
  python/src/gitcortex/__init__.py

# 4. README example output (gcx doctor / gcx update): edit by hand. README also
# cites older versions in benchmark results, which must not change.

# Clean up backups
find . -name '*.bak' -not -path './target/*' -not -path '*/node_modules/*' -delete
```

Then verify nothing else is stale:

```bash
grep -rE "0\.[0-9]+\.[0-9]+" Cargo.toml README.md \
  npm/packages/*/package.json python/src/gitcortex/__init__.py
```

---

## Local verification (must pass before tagging)

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo build --workspace --release
cargo test --workspace
cargo doc --workspace --no-deps

(cd viz && npm ci && npm run lint && npm test && npm run build && \
  npm audit --omit=dev --audit-level=high)

dist plan --output-format=json | jq '.releases[].artifacts | length'
```

### Release verification: candidate (required before tagging)

```bash
(cd viz && npm ci && npm run build)   # the packaged crates embed this bundle
cargo build --release --locked -p gitcortex
python3 scripts/verify_release.py candidate --gcx target/release/gcx
```

It runs the user journey (init, commit through the hooks, queries, MCP over
stdio, viz) with the binary, upgrades stores made by the released 0.7.5 and
0.8.1 binaries, kills a re-index midway, runs the script of the workflow that
`gcx init --ci` writes, and packages the crates from `HEAD` (so commit first),
then installs from those `.crate` files.

Exit code: `0` all passed, `1` a check failed, `2` a check was skipped. Only `0`
allows the tag. `--json FILE` writes the results; `--only NAME` is for debugging
and counts every other check as skipped.

The harness works in a temporary folder with its own HOME, git config and
package prefixes. It needs network access, and KuzuDB is compiled from source
unless `--prebuilt-kuzu` passes the `KUZU_*` variables of your shell through.
That flag records a skipped check, so it cannot pass a release.

---

## Tag + push

```bash
git tag -a "v${NEW_VERSION}" -m "GitCortex v${NEW_VERSION}"
git push origin "v${NEW_VERSION}"
```

The tag push triggers `.github/workflows/release.yml` and
`.github/workflows/publish.yml`. Pushing the tag publishes the crates to
crates.io, so push it only for an approved candidate. Watch in real time:

```bash
gh run watch
```

The release workflow:

1. Builds platform binaries via `dist` for the targets in
   `dist-workspace.toml` (currently: macOS arm64/x64, Linux x64/arm64).
2. Its `host` job creates and publishes the GitHub Release itself (via
   `GITHUB_TOKEN`) with binaries + checksums attached. No manual publish step.
   `sign-artifacts` then adds cosign signatures, and `publish-homebrew-formula`
   pushes the formula to `bharath03-a/homebrew-tap` (not for prereleases).
3. After `host` succeeds, its `announce` job explicitly dispatches
   `publish-pypi.yml` and `publish-npm.yml` (`gh workflow run … --field tag=…`).
   `announce` is skipped if the Homebrew job fails.
   `publish-npm.yml` publishes each `@gitcortex/gcx-<plat>` and finally the
   umbrella `gitcortex`; `publish-pypi.yml` builds wheels per platform tag and
   publishes via `pypa/gh-action-pypi-publish`.

Separately, `publish.yml` (on the same tag push) publishes the workspace
crates to crates.io. See [Publish to crates.io](#publish-to-cratesio).

So the approved tag push alone triggers, with no further approval: the GitHub
Release, Homebrew, crates.io, npm, and PyPI publication.

---

## Publish to crates.io

`.github/workflows/publish.yml` runs on the version tag push. It publishes
`gitcortex-core`, `gitcortex-indexer`, `gitcortex-store`, `gitcortex-mcp`,
`gitcortex-viz`, and `gitcortex` in that order and waits 30 seconds after each
crate. It has two jobs:

1. **verify** has no secrets. It builds the viz bundle, runs
   `cargo package --workspace --locked --allow-dirty`, which compiles every
   crate from its own package, and hands the bundle and the `.crate` checksums on.
2. **publish** runs only if that passed. It compiles nothing and runs no npm, so
   no third-party code runs next to `CARGO_REGISTRY_TOKEN`; every crate is
   published with `--no-verify` for that reason. Before the first upload it
   requires that only the viz bundle differs from the tagged commit, and that
   repackaging gives the verified checksums.

`--allow-dirty` is needed because Cargo counts the gitignored bundle as
uncommitted. `cargo publish` packages each crate once more, so the checksum
comparison covers the inputs, not the uploaded bytes themselves. The bundle is
only as trustworthy as the npm packages that built it.

CI runs the verified packaging on every Rust PR, so a broken package normally
shows up before a tag.

It has no manual trigger, and re-running it stops at the first crate that is
already published. If it stops partway, publish only the remaining crates by
hand, in the same order, from a fresh clone of the tag (`--allow-dirty` would
also package stray ignored files from a used checkout):

```bash
# gitcortex-viz ships this bundle, which is not committed.
(cd viz && npm ci && npm run build)

# Dependency order matters — crates.io must index each before the next
# can pull it. There's no atomic "publish workspace" command.
cargo publish -p gitcortex-core
sleep 30
cargo publish -p gitcortex-indexer
cargo publish -p gitcortex-store
sleep 30
cargo publish -p gitcortex-mcp
cargo publish -p gitcortex-viz --allow-dirty   # ships the gitignored bundle
sleep 30
cargo publish -p gitcortex
```

Each manual step requires:

- A valid `CARGO_REGISTRY_TOKEN` in your environment (or run
  `cargo login` once).
- The workspace path-deps in `Cargo.toml` carrying matching `version = "0.X.Y"`
  pins (so crates.io accepts them without local-path fallback).

If a publish fails:

- **Duplicate version**: that crate is already published; continue with the next.
- **Missing dependency**: wait longer between steps (crates.io indexing is
  eventually-consistent).
- **Broken metadata**: yank that version and patch.

---

## Release verification: published (required after publishing)

Run when `release.yml`, `publish.yml`, `publish-npm.yml` and `publish-pypi.yml`
have finished:

```bash
python3 scripts/verify_release.py published --version "${NEW_VERSION}"
```

It installs from crates.io, npm, PyPI and the GitHub release, checks the exact
version, runs the same journey with each binary and checks the install command
and script of the `gcx init --ci` workflow. It does not run `brew install`: it
checks the tap formula's version, URLs and checksums and tests the archive the
formula points to. It runs only this machine's platform; for the other three it
checks that the artifacts exist. The release is not done until this exits `0`.

---

## Release notes

Prepare release notes **before tagging**, using
[the authoring template](docs/RELEASE-NOTES-TEMPLATE.md) and
[the documentation standard](docs/DOCUMENTATION-STANDARD.md). Every patch and
minor release follows the same documentation gate; scale detail to the change.

`CHANGELOG.md` is the source for the public Pages release log, generated by
`scripts/build_release_page.py`. The GitHub Release body must agree with that
entry and add matching install/download links. Avoid maintaining a separate,
divergent narrative in tag messages. Do not publish unreleased changes as the
latest stable version merely because the documentation has merged to main.

Required coverage: user-facing outcomes, relevant fixes/additions, compatibility
and schema changes, tested migration/rollback (or explicitly no migration),
known limitations, and version-scoped validation. Keep dependency details only
when they affect users or maintainers' upgrade decisions.

After publication, verify the public site and install channels. Post-release
work verifies documentation; it must not be the first time notes are written.
Published tags and binaries are immutable: if a version already exists, verify
it instead of recreating it or reusing it for newer changes.

---

## Rollback

| Failure | Recovery |
|---|---|
| Tag pushed, release.yml fails | Transient error (runner, network, rate limit): re-run the failed jobs of the same run (`gh run rerun <run-id> --failed`). Source or config correction needed: fix on main and release a new patch version (`0.X.(Y+1)`). Never delete, move, or force-push the tag. |
| Homebrew job fails | Re-run the failed job. Until it succeeds, `announce` is skipped: dispatch with `gh workflow run publish-pypi.yml -f tag=vX.Y.Z` and the same for `publish-npm.yml`. If the re-run then succeeds, `announce` may dispatch them again. |
| npm publish fails midway | Re-run only the failed jobs. A new dispatch does not skip published packages: npm rejects them, and the main package is then not published. |
| PyPI wheel publish fails | Re-run `publish-pypi.yml`. It uses `skip-existing`, so uploaded wheels are skipped. |
| crates.io publish fails late in the chain | Publish the remaining crates by hand (see above). If the source must change, release a new patch. |
| Bad binary published | `cargo yank --version <X.Y.Z> <crate>` on every affected crate. Cut a patch with the fix. Users who installed the yanked version aren't auto-upgraded; flag in next release notes. |

Never delete a tag once binaries have been downloaded — bump and re-publish instead.

---

## Notes on platform coverage

- **Windows** is currently dropped. KuzuDB 0.11.3 (final upstream; repo
  archived 2025-10-10) doesn't link cleanly under MSVC. See
  `dist-workspace.toml` for the comment. Restore Windows when the embedded
  graph store is swapped.
- Linux x86_64 runner is pinned to `ubuntu-24.04` (GCC 13) because Kuzu's
  bundled `simsimd` needs `avx512fp16` / `__m512h`, available from GCC 12+
  only.
