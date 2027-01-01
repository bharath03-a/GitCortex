# GitCortex 0.8.3 release notes (draft)

Not published. The release log is built from CHANGELOG.md; delete this file once
the benchmark section is settled. Date and tag: to be set at tagging.

## Highlights

- **`cargo install gitcortex` is fixed.** Versions 0.7.5, 0.8.0 and 0.8.1, the
  ones we checked, could not build from crates.io.
- **Answers are stricter.** A match by name alone is no longer counted as a
  caller or callee; up to ten are listed apart as possible matches, and you can
  ask for all of them. An ambiguous name gets you a list to choose from.
- **Rust method calls are confirmed** through `self` and on parameters, fields
  and variables whose type the source states, also across crates of a workspace.
  They were only name matches before. A question about callers two hops away now also shows possible matches
  from the second hop.
- **Java method calls are confirmed** on parameters, fields and variables whose
  type the source states. An override that may run instead stays a possible match.
- **Impact answers keep their rows.** Over the token limit, repeated names and
  revisions go first, and a few possible matches in other files stay listed.
- **The graph stays trustworthy.** An unreadable file no longer stops indexing,
  a half-written graph is refused and then repaired by itself, and each graph
  store is compacted automatically.

## Upgrade

Update every `gcx` on the machine, restart daemons and editor sessions, then run
`gcx init` once in each repository. This is needed coming from 0.7.5 as well as
from 0.8.1. Full list of changed answers: the 0.8.3 entry
in CHANGELOG.md.

The store schema is the same as in 0.8.0 and 0.8.1. 0.7.5 used an older one, and
its store is refused until `gcx init` rebuilds it.

After a run that was killed mid-write, the next commit hook or a running MCP
server rebuilds the graph. That can hold up a commit. After three tries it asks
you to run `gcx init`.

## Known limitations

- **gcx does not remove the stores of deleted checkouts or worktrees by itself
  yet.** Preview with `gcx storage prune --orphaned`, delete with
  `gcx storage prune --orphaned --apply`. This covers stores whose folder is gone
  while its parent folder still exists. For stores with no recorded checkout,
  preview with `gcx storage prune --unknown-older-than 30`.
- Native Windows is not supported.
- The graph comes from syntax, not type inference, so some links are inferred by
  name or missing. Rust calls inside macros such as `debug_assert!` are not
  recorded.

## Validation and evidence

<!-- PLACEHOLDER: fill after the release gate has run on the tagged candidate.
     No benchmark claims before that. -->

## Install and verify

```bash
brew install bharath03-a/tap/gitcortex   # or: pipx install gitcortex · npm install -g gitcortex
gcx --version                            # 0.8.3
```
