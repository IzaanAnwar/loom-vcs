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
- **Work with git.** It imports history from a git clone without writing to it, and fetches from and pushes to any git
  host (GitHub, GitLab, Bitbucket, Gitea, Azure DevOps, your own server) over https or ssh, or a bare repository on the
  same disk.
- **Use the logins you already have.** Over https it asks your git credential helper: the system keychain, Git
  Credential Manager, or a host's CLI set up as one (`gh auth setup-git`, `glab auth login`). It depends on no host's
  tool. Each login goes only to the host it is for: the remote's to the remote, and a proxy's password (for a proxy
  URL that names only a user) to that proxy. None is ever stored, changed or erased, or put in a file, an argument, a
  URL or a message. Over ssh it uses your keys, agent and
  `~/.ssh/config`, and trusts only hosts already in your `known_hosts`. It never prompts: when a login is missing or
  refused, or a credential helper does not answer within 30 seconds, the error says what to do. Plain http is refused
  except to this machine, redirects are not followed, and a stalled transfer is given up.
- **Model working copies as lanes of generations** (`lanes`). An update builds the next generation privately and
  publishes it with one atomic exchange, so files never change under a process that is writing them. Creating,
  updating, archiving and recovering after a crash run over an in-memory reference backend. A model checker checks the
  decisions they share with the engine, and the paths it finds are replayed on the engine; engine tests cover the
  rest. There is no backend for real directories yet.

A push adds to a branch. It may also replace commits that loom-vcs itself wrote and put there, but if someone else
pushed to the branch in between, that is refused. What it replaces is kept in the store. It never pushes to `main` or
another protected branch, and never deletes a branch.

## What does not exist yet

- Commands, and the background process they will talk to.
- Sending an https login to git on Windows: use an ssh URL there for now.
- Turning an existing git clone into a loom-vcs store, and back.
- Working copies that start with their dependencies installed.
- Opening and updating pull requests.
- A `git` command for tools that only know git.
- Sharing a store between your own machines, other than by bundle files.
- Lanes over real directories, on disk.
- Freeing retired generations on disk. A prune, run only when a person or an agent asks, saves each retired
  generation and then removes only what it saved. It runs over the in-memory backend so far.

loom-vcs is built on [jj-lib](https://github.com/jj-vcs/jj) (Apache-2.0).

## Layout

| Crate | What it is |
|---|---|
| `crates/loom-vcs-core` | The library: store, changes, operation log, working copies, lanes (in memory), git import, fetch and push |
| `crates/loom-vcs` | The `loom-vcs` program: a placeholder |
| `crates/loom-vcs-shim` | The `git` command for tools that only know git: a placeholder |
| `crates/loom-vcs-fixtures` | Test fixtures: scratch git repos, local bare remotes, and git hosts on loopback over http and ssh |
| `crates/loom-vcs-fakehub` | A fake GitHub on loopback for automated tests: pull requests, landing styles, retargeting |

## Building and testing

The toolchain is pinned in `rust-toolchain.toml`, and rustup installs it on first use.

```sh
cargo build --locked --workspace
cargo test --locked --workspace --features loom-vcs-core/test-fault
scripts/check-no-skips.sh
scripts/check-neutral.sh   # needs NEUTRAL_PATTERNS or $XDG_CONFIG_HOME/loom-vcs/neutral-names (default ~/.config); skips without them
```

Tests never reach a real host or your own logins and keys: they use local bare remotes, git hosts that the tests run on
127.0.0.1 (`git http-backend` behind HTTP Basic authentication, and the system's `sshd` as your own user), and the fake
GitHub in `crates/loom-vcs-fakehub`. The ssh tests need `sshd`, `ssh-agent` and `ssh-keygen`.

The neutral-names check runs in CI on pushes to `main` and on pull requests from this repository. Pull requests from
forks get no secrets, so it skips there and runs again when the change reaches `main`.

## License

Apache-2.0. See `LICENSE`.
