# loom-vcs

Version control built for coding agents, that speaks plain git to everyone else.

git worktrees were made for people who switch branches by hand. Coding agents need something else: their own working
copy in a moment, every edit saved, undo for everything, rebases that never stop halfway, and stacks of changes that
stay current. loom-vcs is being built to give them that, and to push ordinary commits and branches, so your teammates
can keep using plain git and notice nothing.

## What works today

Nothing you can install and use yet. There is a Rust library, `loom-vcs-core`, with tests; the `loom-vcs` program has no
commands. The library can:

- **Keep history in a store of its own**, outside your project, so nothing there can damage it. Commits are real git
  commits.
- **Give each agent a working copy**: a plain directory with files and nothing else, no `.git` in it.
- **Save and update, apart.** Saving (`snapshot`) records the files of a working copy, except ignored ones, and never
  touches any. Only `update` changes them, when you ask, and it saves first.
- **Keep changes, not branches.** A change keeps its id while it is edited, described or moved. What is stacked on it
  moves along.
- **Record conflicts instead of stopping.** A rebase always finishes. A change with a conflict is marked, and cannot be
  pushed until you resolve it.
- **Undo.** Every operation is in a log. You can undo one, or return to any earlier state.
- **Survive crashes.** A process may be killed, or the power cut, at any moment. What was saved stays saved.
- **Work with git.** It imports history from a git clone without writing to it, fetches from git remotes that need no
  login, and pushes to bare repositories on the same disk.
- **Model working copies as lanes of generations** (`lanes`). An update builds the next generation privately and
  publishes it with one atomic exchange, so files never change under a process that is writing them. Creating,
  updating, archiving and recovering after a crash run over an in-memory reference backend and are checked by a model
  checker. There is no backend for real directories yet.

A push adds to a branch. It may also replace commits that loom-vcs itself wrote and put there, but if someone else
pushed to the branch in between, that is refused. What it replaces is kept in the store. It never pushes to `main` or
another protected branch, and never deletes a branch.

## What does not exist yet

- Commands, and the background process they will talk to.
- Logging in to a remote, over https or ssh. So it cannot push to GitHub yet.
- Turning an existing git clone into a loom-vcs store, and back.
- Working copies that start with their dependencies installed.
- Opening and updating pull requests.
- A `git` command for tools that only know git.
- Sharing a store between your own machines, other than by bundle files.
- Lanes over real directories, on disk.
- Freeing retired generations. The code that frees them after a proof runs only over the in-memory backend. It is
  planned, and its design is under review.

loom-vcs is built on [jj-lib](https://github.com/jj-vcs/jj) (Apache-2.0).

## Layout

| Crate | What it is |
|---|---|
| `crates/loom-vcs-core` | The library: store, changes, operation log, working copies, lanes (in memory), git import, fetch and push |
| `crates/loom-vcs` | The `loom-vcs` program: a placeholder |
| `crates/loom-vcs-shim` | The `git` command for tools that only know git: a placeholder |
| `crates/loom-vcs-fixtures` | Test fixtures: scratch git repos and local bare remotes |
| `crates/loom-vcs-fakehub` | A fake GitHub on loopback for automated tests: pull requests, landing styles, retargeting |

## Building and testing

The toolchain is pinned in `rust-toolchain.toml` to jj-lib's minimum supported Rust.

```sh
cargo test --locked --workspace --features loom-vcs-core/test-fault
scripts/check-neutral.sh
scripts/check-no-skips.sh
```

Tests never push to a real GitHub repository: they use local bare remotes and the fake GitHub in
`crates/loom-vcs-fakehub`.

## License

Apache-2.0. See `LICENSE`.
