# Vendored: jj-local-working-copy 0.48.0

- Upstream: the `jj-local-working-copy` crate, version 0.48.0, from crates.io (source of the jj project,
  https://github.com/jj-vcs/jj), copied unchanged from the published package: `Cargo.toml` (as normalized by the
  registry), `LICENSE`, `README.md` and `src/`.
- License: Apache-2.0 (`LICENSE` in this directory), the same as loom-vcs.
- Why it is vendored: loom vcs's clone working copies need hooks the upstream crate does not have yet: a per-path
  content filter on checkout and snapshot, the path rules for names a git client would read as `.git`, a stat
  recheck with atomic writes before a checkout replaces or removes a file, and the split between the change tree and
  the backup tree on snapshot. The filter hook is meant to go upstream; until then it is carried here.
- How it is changed: the first commit that added this directory is the verbatim upstream copy. Every loom vcs change
  is a later, separate commit, and each changed place carries a `LOOM:` comment, so a jj upgrade is: copy the new
  upstream release over this directory, then re-apply the `LOOM:` hunks.
- It is used through `[patch.crates-io]` in the workspace `Cargo.toml`, and is excluded from the workspace members.
- The repository's checks for neutral names and switched-off tests skip exactly this directory, since its upstream
  code is kept as published.
