# loom-vcs

Version control built for coding agents, that speaks plain git to everyone else.

git worktrees were made for people switching branches by hand. Agents need something else: a fresh, isolated working
copy in under a second, with dependencies already in place; every edit saved, so deleting a copy never loses work;
undo for every operation; rebases that record conflicts instead of stopping; and stacks of changes that keep
themselves current. loom-vcs gives agents all of that and still pushes ordinary commits, branches and pull requests,
so a team where one person uses loom-vcs and everyone else uses plain git works normally.

## What it does

- **Instant working copies.** Copy-on-write clones of a prepared seed (tracked files plus declared caches such as
  `node_modules` or `target`). No per-copy installs, no duplicated disk blocks, no `.git` pointer inside the copy.
- **Changes, not branches.** A change keeps its id while it is rewritten. Branch names are assigned once, at the first
  publish.
- **Nothing is lost.** Every save is an operation in the operation log, and every operation can be undone.
- **Conflicts are data.** Rebases and syncs always finish. A conflicted change is marked and cannot be published until
  it is resolved.
- **Plain git outside.** Lossless adopt of an existing git clone and lossless detach back to it. Pushed commits are
  real git commits, and the same change always exports to the same commit id. Force pushes are only ever
  `--force-with-lease` against the head loom-vcs last published, on branches it created, and the old head is kept.
- **A `git` shim for agent harnesses.** Reads go to a read-only git view of the working copy; writes become loom-vcs
  operations.

loom-vcs is standalone. It is built on [jj-lib](https://github.com/jj-vcs/jj) (Apache-2.0). Hosts such as loom plug
in through extension traits (provenance, leases, sync, policy and events); loom-vcs never depends on a host.

## Status

Early development. Spikes and the core library are being built; nothing here is ready to use on real work yet.

## Layout

| Crate | What it is |
|---|---|
| `crates/loom-vcs-core` | The library: store, changes, operation log, working copies, git import and export, publishing |
| `crates/loom-vcs` | The `loom-vcs` command line and the local daemon that owns each store |
| `crates/loom-vcs-shim` | The `git` shim and the read-only git view |
| `crates/loom-vcs-fs` | File-system primitives for working copies: clone ladders per platform, seed manifests that verify clones; no engine dependency |
| `crates/loom-vcs-fixtures` | Test fixtures: scratch git repos and local bare remotes |
| `crates/loom-vcs-fakehub` | A fake GitHub on loopback for automated tests: pull requests, landing styles, retargeting |

## Building and testing

The toolchain is pinned in `rust-toolchain.toml` to jj-lib's minimum supported Rust.

```sh
cargo test --locked --workspace
scripts/check-neutral.sh
scripts/check-no-skips.sh
```

Tests never push to a real GitHub repository: they use local bare remotes and the fake GitHub in
`crates/loom-vcs-fakehub`.

## License

Apache-2.0. See `LICENSE`.
