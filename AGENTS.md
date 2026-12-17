# loom-vcs: rules for contributors and agents

## Safety (binding)
1. A person can always push to GitHub with plain git, from any clone, before, during and after using loom-vcs.
2. Nothing is ever deleted: no branches (local or remote), commits, stashes, worktrees, uncommitted files or working
   copies. "Remove" means archived and recoverable through the operation log. Garbage collection and purge are explicit
   owner commands, never automatic.
3. A force push may drop only commits loom-vcs wrote, on a branch it has recorded pushing to. It is
   `--force-with-lease` against the remote head read just before, and the old head is kept as a ref. Never push to a
   trunk or protected branch directly. Never delete a remote branch.
4. An existing clone and its `.git` are never written, except by an explicit `adopt` or `detach` the person runs.
5. Tests use scratch repositories and local bare remotes only. No test pushes to a real remote.

## Code
- loom-vcs never imports a host tool. Hosts are to integrate through extension traits in `loom-vcs-core`.
- Once the engine lands, only its module in `loom-vcs-core` imports jj-lib. Everything else talks to loom-vcs's own
  types.
- The `git` program is to run only on stores loom-vcs owns, never on a tree an agent wrote, and always with hooks,
  system and global config, and external helpers disabled.
- Neutral names only: no company, product or person names in code, tests or docs (`scripts/check-neutral.sh`).
- Comments say why, not what. No step, review or ticket references in code comments.

## Tests
- Every behaviour gets a test in the same commit. Every safety guard gets a test that fails without it.
- Tests never read the wall clock or today's date: time comes from `LOOM_VCS_NOW` or an injected clock.
- Nothing switches a test or guard off (`scripts/check-no-skips.sh`): no `#[ignore]`, `if false`, `|| true`,
  commented-out asserts or `todo!`.
- Crash tests kill a real child process at named kill points (the `test-fault` feature), then reopen the store.

## Git
- Commits use the repository's configured identity. Never mention AI tools or assistants in commits, branches or PRs.
- Work on a branch and open a pull request into `main`.
