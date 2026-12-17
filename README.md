# loom-vcs

Version control for coding agents that speaks plain git to everyone else.

## Status

**Pre-release. Nothing here is usable yet.** `main` holds only the workspace: four crates with no engine code, and a
`loom-vcs` binary that prints "no commands yet" and exits. The engine is being built in a stack of open pull requests
and lands on `main` once it is reviewed. Commands, formats and APIs will change without notice until a first release.

## What it is meant to be

git worktrees were made for people switching branches by hand. Agents need something else:

- a fresh, isolated working copy in under a second;
- every edit saved, so removing a copy never loses work;
- undo for every operation;
- rebases that record conflicts instead of stopping;
- stacks of changes that keep themselves current.

loom-vcs aims to give agents all of that while still pushing ordinary commits, branches and pull requests. A team
where one person uses loom-vcs and everyone else uses plain git should work normally.

Everything in this section is **planned, not built**:

- **Working copies that are cheap to create.** Copy-on-write clones where the filesystem supports them, plain copies
  where it doesn't, with the cost shown.
- **Changes, not branches.** A change keeps its id while it is rewritten. A branch name is assigned when the change is
  first published.
- **Nothing is lost.** Every save is an operation in an operation log, and every operation can be undone.
- **Conflicts are data.** Rebases always finish. A conflicted change is marked, and it can't be published until it is
  resolved.
- **Plain git outside.** Adopting an existing git clone and detaching back to it, both without loss. Pushed commits are
  real git commits. A force push only ever drops commits loom-vcs wrote, is leased on the remote head it read just
  before, and keeps the old head.
- **A `git` shim for agent tools.** Reads go to a read-only git view of the working copy, and writes become loom-vcs
  operations.

loom-vcs is meant to be standalone. It is to be built on [jj-lib](https://github.com/jj-vcs/jj) (Apache-2.0); the engine
in the open pull requests uses it. Host tools are meant to plug in through extension traits, and loom-vcs is never to
depend on a host.

## Layout

| Crate | What it is |
|---|---|
| `crates/loom-vcs-core` | The library: store, changes, operation log, working copies, git import and export, publishing |
| `crates/loom-vcs` | The `loom-vcs` command line and the local daemon that owns each store |
| `crates/loom-vcs-shim` | The `git` shim and the read-only git view |
| `crates/loom-vcs-fixtures` | Test fixtures: scratch git repos and local bare remotes |
| `crates/loom-vcs-fakehub` | A fake GitHub on loopback for automated tests: pull requests, landing styles, retargeting |

## Building and testing

The toolchain is pinned in `rust-toolchain.toml`, and rustup installs it on first use.

```sh
cargo build --locked --workspace
cargo test --locked --workspace --features loom-vcs-core/test-fault
scripts/check-no-skips.sh
scripts/check-neutral.sh   # needs NEUTRAL_PATTERNS or $XDG_CONFIG_HOME/loom-vcs/neutral-names (default ~/.config); skips without them
```

Tests are never to push to a real remote. They use scratch repositories, local bare remotes and the fake GitHub in
`crates/loom-vcs-fakehub`.

The neutral-names check runs in CI on pushes to `main` and on pull requests from this repository. Pull requests from
forks get no secrets, so it skips there and runs again when the change reaches `main`.

## License

Apache-2.0. See `LICENSE`.
