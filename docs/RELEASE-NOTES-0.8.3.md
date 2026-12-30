# GitCortex 0.8.3 release notes (draft)

Not published. The release log is built from CHANGELOG.md; delete this file once
the benchmark section is settled. Date and tag: to be set at tagging.

## Highlights

- **`cargo install gitcortex` works again.** Published versions could not build
  from crates.io. npm, PyPI and Homebrew were not affected.
- **Answers are stricter.** Guessed (name-only) links are hidden unless you ask
  for them, and an ambiguous name gets you a list to choose from.
- **The graph stays trustworthy.** An unreadable file no longer stops indexing,
  interrupted writes are refused rather than served, and storage is compacted
  automatically.

## Upgrade

Update every `gcx` on the machine, restart daemons and editor sessions, then run
`gcx init` once in each repository. Full list of changed answers: the 0.8.3 entry
in CHANGELOG.md.

The store schema is unchanged; the graph is rebuilt by `gcx init`.

## Known limitations

- Native Windows is not supported.
- The graph comes from syntax, not type inference, so some links are inferred by
  name or missing.

## Validation and evidence

<!-- PLACEHOLDER: fill after the release gate has run on the tagged candidate.
     No benchmark claims before that. -->

## Install and verify

```bash
brew install bharath03-a/tap/gitcortex   # or: pipx install gitcortex · npm install -g gitcortex
gcx --version                            # 0.8.3
```
