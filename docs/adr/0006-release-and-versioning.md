# ADR 0006: Release and versioning policy

**Status:** Accepted

## Context

The old rule allowed only bug fixes in a patch release and required a minor bump
for any CLI, MCP or parser change. 0.8.1 added an MCP tool in a patch, and the
work queued for 0.8.3 changes CLI and MCP answers
([#314](https://github.com/bharath03-a/GitCortex/issues/314)). It also tied
1.0.0 to a public launch.

## Decision

- A minor release is for what breaks a caller or a store: store format changes,
  removed or renamed commands, actions or fields, dropped platforms.
- Everything else is a patch. A visible change needs an upgrade note.
- The public contract is the CLI, the MCP server and the store, not the Rust API
  of the library crates.
- 1.0.0 has technical criteria, listed in [RELEASING.md](../../RELEASING.md).
- The benchmark gate is written down before a run:
  [RELEASE-GATE.md](../benchmarks/RELEASE-GATE.md).

## Consequences

- Fixes to wrong answers ship without waiting for a minor.
- A patch can change what a script or agent receives. The upgrade note is the
  only warning.
- A crate user who depends on `gitcortex-*` with a caret requirement can be
  broken by a patch.
- `cargo install gitcortex --version <older>` without `--locked` picks the
  newest `gitcortex-*` patch of that minor and may then fail to build.

## Alternatives considered

- Keep the old rule and record exceptions: two releases in a row needed one.
- Treat the library API as public: 0.8.3 would have to become 0.9.0, because it
  adds required `GraphStore` methods.

## See also

[RELEASING.md](../../RELEASING.md)
