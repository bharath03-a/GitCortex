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
| Workspace path deps | `Cargo.toml` `workspace.dependencies.gitcortex-* version = "0.X"` |
| npm umbrella + per-platform pkgs | `npm/packages/*/package.json` `version` + `optionalDependencies` |
| Python sdist | `python/src/gitcortex/__init__.py` `__version__` |
| README example output | `README.md` (`gcx doctor` / `gcx update` examples) |

We follow **SemVer 0.x**:

- `0.X.0` — minor; allowed to break (current line)
- `0.X.Y` — patch; bugfix only, no schema bumps, no new MCP tools
- Bump `0.X` when schema (`SCHEMA_VERSION` in `gitcortex-core/src/schema.rs`)
  changes, when CLI/MCP surface gains/removes commands or tools, or when
  parser semantics change in a user-visible way.

**Version discipline (pre-traction rule):**

Until GitCortex has measurable organic traction, prefer patch releases for
compatible fixes. This does not override the compatibility rules above: schema,
public CLI/MCP contract, and user-visible parser changes require a minor bump
regardless of traction. Do not increase a version solely to imply momentum.

Rationale: rapidly incrementing `0.X.0` with no users signals fake momentum.
It also makes the project look further along than it is to potential
contributors, which sets wrong expectations.

For discretionary minor releases without a compatibility trigger, require at least one of:
- 50+ GitHub stars from external contributors
- A production user filing a real issue or PR
- A measurable week-over-week download trend from public registries

`1.0.0` = public launch or first confirmed production deployment.

R1's compatibility-first target is **0.8.0** because PRs 1–4 changed the schema
and public query contract. Version files remain unchanged until candidate
validation is complete. PR 5 must verify and document the one-time re-index
path; ordinary read queries must not destructively rebuild incompatible data.

Before tagging, run `python3 scripts/r1_release_gate.py`. See
[the combined R1 gate](docs/benchmarks/R1-RELEASE-GATE.md) for its evidence inputs.

---

## Quick checklist

```text
[ ] 1. Branch from main: codex/release-vX-Y-Z
[ ] 2. Complete implementation, version bumps, tests and required evidence
[ ] 3. Update CHANGELOG, reference, quickstart, migration and release-note draft
[ ] 4. Pass docs/DOCUMENTATION-STANDARD.md, including candidate examples/site build
[ ] 5. Open PR → main, get required review/checks, merge the final candidate
[ ] 6. Verify version agreement and required release gates on merged main
[ ] 7. dist plan       # sanity-check release.yml is up to date
[ ] 8. Tag the verified commit: git tag vX.Y.Z && git push origin vX.Y.Z
[ ] 9. Watch release.yml and publish.yml (crates.io), both started by the tag
[ ] 10. Watch publish-npm.yml and publish-pypi.yml (dispatched by release.yml), verify every channel
[ ] 11. Verify public documentation, install/upgrade and release notes; announce
```

---

## Bump versions

A single workspace bump touches multiple files. There is no `cargo workspace
bump` built-in; do it manually and verify with `grep`.

```bash
NEW_VERSION="0.3.0"

# 1. Cargo workspace
sed -i.bak "s/^version *= *\"[0-9.]*\"/version = \"${NEW_VERSION}\"/" Cargo.toml
# Also bump workspace.dependencies path deps' SemVer minor (e.g. 0.3)
# Manual edit: change every `version = "0.X"` line in the [workspace.dependencies] block.

# 2. npm packages
NPM_MAJOR_MINOR="${NEW_VERSION%.*}"  # not used; we replace exact strings
for f in npm/packages/*/package.json; do
  sed -i.bak "s/\"[0-9.]*\"/\"${NEW_VERSION}\"/g" "$f"
done

# 3. Python sdist
sed -i.bak "s/__version__ = \"[0-9.]*\"/__version__ = \"${NEW_VERSION}\"/" \
  python/src/gitcortex/__init__.py

# 4. README example output (gcx doctor / gcx update)
sed -i.bak "s/0\\.[0-9]*\\.[0-9]*/${NEW_VERSION}/g" README.md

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

Then run a real-world E2E:

```bash
./target/release/gcx --version          # should print the new version
cd /tmp && rm -rf gcx-rls-e2e && mkdir gcx-rls-e2e && cd gcx-rls-e2e
git init -q && echo 'fn main() {}' > main.rs && git add -A && \
  git -c user.email=t@t -c user.name=t commit -q -m init
/path/to/target/release/gcx init
/path/to/target/release/gcx query tour --branch master --limit 5
```

If E2E fails, fix before tagging.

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
3. After `host` succeeds, its `announce` job explicitly dispatches
   `publish-pypi.yml` and `publish-npm.yml` (`gh workflow run … --field tag=…`).
   `publish-npm.yml` publishes each `@gitcortex/gcx-<plat>` and finally the
   umbrella `gitcortex`; `publish-pypi.yml` builds wheels per platform tag and
   publishes via `pypa/gh-action-pypi-publish`.

Separately, `publish.yml` (on the same tag push) publishes the workspace
crates to crates.io. See [Publish to crates.io](#publish-to-cratesio).

So the approved tag push alone triggers, with no further approval: the GitHub
Release, crates.io, npm, and PyPI publication.

---

## Publish to crates.io

`.github/workflows/publish.yml` runs on the version tag push. It publishes
`gitcortex-core`, `gitcortex-indexer`, `gitcortex-store`, `gitcortex-mcp`,
`gitcortex-viz`, and `gitcortex` in that order with `cargo publish --no-verify`
and waits 30 seconds after each crate. It reads the `CARGO_REGISTRY_TOKEN`
repository secret. `--no-verify` skips the packaging build, so the local
verification above must pass before tagging.

If the workflow stops partway, publish the remaining crates by hand in the same
order:

```bash
# Dependency order matters — crates.io must index each before the next
# can pull it. There's no atomic "publish workspace" command.
cargo publish -p gitcortex-core
sleep 30
cargo publish -p gitcortex-indexer
cargo publish -p gitcortex-store
sleep 30
cargo publish -p gitcortex-mcp
cargo publish -p gitcortex-viz
sleep 30
cargo publish -p gitcortex
```

Each manual step requires:

- A valid `CARGO_REGISTRY_TOKEN` in your environment (or run
  `cargo login` once).
- The workspace path-deps in `Cargo.toml` carrying matching `version = "0.X"`
  pins (so crates.io accepts them without local-path fallback).

If a publish fails:

- **Duplicate version**: bump patch, re-tag, re-run.
- **Missing dependency**: wait longer between steps (crates.io indexing is
  eventually-consistent).
- **Broken metadata**: yank that version and patch.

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
| npm publish fails midway | Re-run `publish-npm.yml` from the Actions tab. Individual `@gitcortex/gcx-*` versions are idempotent — npm rejects republishing the same version, which is fine; the workflow will skip them. |
| PyPI wheel publish fails | Same: re-run `publish-pypi.yml`. PyPI rejects duplicate filenames; the workflow surfaces a friendly error. |
| crates.io publish fails late in the chain | Bump patch (`0.X.Y` → `0.X.(Y+1)`), publish only the missing crate + its descendants. The previous crates remain valid. |
| Bad binary published | `cargo yank --vers <X.Y.Z> <crate>` on every affected crate. Cut a patch with the fix. Users who installed via the yanked version aren't auto-upgraded; flag in next release notes. |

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
