# loom-vcs command contract

Planned contract. Commands land one by one, and everything here may change until the first release. From the first
release, JSON field names are stable within a major version; new fields may be added.

## Output

Every command prints text for a person by default. With `--json` it prints exactly one JSON object on stdout, on one
line, and progress goes to stderr. `--json` is honoured even when the command line does not parse. There is never a
prompt or a pager without a terminal, and no command reads stdin except the `hook` commands, which read the harness's
JSON there.

```json
{"v":1,"ok":true,"op":null,"copy":null,"change":null,"behind":{"files":0,"trunk":0},"cwd_stale":false,
 "swapped_mid_call":false,"conflicts":[],"backups":[],"reverted_by_stale_write":[],"holders":[],
 "stack":[{"change":"…","base":"trunk","branch":null,"state":"unpublished","pr":null,"sent":null,"teammate_head":null}],
 "data":{},"warnings":[{"warning":"landed","message":"…","next":[["loom-vcs","…"]]}],"next":[["loom-vcs","…"]],
 "options":[]}
```

Every field is always present; `null` means the command does not know it. `data` holds the command's own fields and is
present only when `ok` is true. When `ok` is false, `error` replaces it:

```json
{"code":4,"rule":"cwd-retired","message":"…","retry":false,"retry_after_ms":null,"needs_owner":false,
 "next":[["cd","/path/to/copy"]],"options":[],"report":null,"intents":[]}
```

- `rule` is one of the closed list below; branch on it, never on `message`.
- `retry` says the same command may succeed if run again; `retry_after_ms` says when, for `busy`.
- `needs_owner` says only the owner, present at the machine, can take the step that clears it.
- `report` is the path of the bug report, for `bug` only.
- `intents` lists what a git verb may mean, on `dropped-command` and on a shared verb's line that does not parse, and
  is empty for every other error (see the git verbs rule).

`conflicts` lists every conflict in the copy's stack as `{"change", "path", "kind"}`, with `path` set for a file
conflict only. A conflict's kind is one of `file`, `description`, `parent`. `backups` lists `{"id", "why"}`. A
backup's why is one of `foreign`, `ignored`, `change-gone`, `never-published`, `rewritten-immutable`,
`foreign-divergent`.

`--version` answers with `data.version`, and `--help`, `help` and `help <command>` with `data.help`, without running a
command.

`crates/loom-vcs/schemas/` holds the JSON Schema of the envelope and of each command's `data`, and the tests check every
object the binary prints against them.

**`next`** is a list of steps to run in order, every one of them, as given: argument vectors, never a sentence to parse.
When there is more than one way forward, `next` is empty or holds only the steps every way shares, and **`options`**
lists the ways as `[{"label": …, "steps": [[argv…]]}]`; the reader picks one and runs its steps in order. The two
sides of a `parent-conflict` are answered this way. Each step is one of:

- `loom-vcs` and a command this build has;
- `["cd", <folder>]`;
- a host tool's login setup, from a closed list: `["gh", "auth", "setup-git"]` for GitHub, which gives git the login gh
  holds. A host with no such command gets no step; `api-login`'s message says what to set up.

The tests check every `next` any test prints. A process that must be restarted is named in a message, never in `next`.

## Exit codes

| Code | Meaning | Rules |
|---|---|---|
| 0 | Done; anything worth knowing is in `warnings` | |
| 1 | A bug in loom-vcs; a report was written | `bug` |
| 2 | The command line is wrong, names a git command loom-vcs dropped, or a command not built yet | `usage`, `url-credentials`, `not-conflicted`, `dropped-command`, `not-built` |
| 3 | Conflicts: files, a description or parent edges | `conflict`, `parent-conflict`, `markers-left` |
| 4 | Refused by a rule; `next` names the supported path | `copy-behind`, `copy-shared`, `cwd-retired`, `followed`, `superseded`, `immutable`, `shared-branch`, `built-on-ours`, `branch-orphaned`, `pr-closed`, `protected`, `secret`, `new-path`, `no-description`, `name-taken`, `inside-git`, `git-busy`, `checks-red`, `setup-failed`, `not-owner`, `obstruction`, `store-fs` |
| 5 | Busy: the store is locked; run again after `retry_after_ms` | `busy`, `stale` |
| 6 | The remote refused or could not be reached | `network`, `api-login`, `lease`, `protected-remote` |
| 7 | Free disk space is below the floor; the message names what can be closed | `disk` |
| 8 | A commit could not be exported to git stably | `export-unstable` |

`stale` is produced only once stores sync between devices. `store-fs`: the store's filesystem cannot hold its lock, so
writes are refused.

**Warnings** (exit 0): `kept-has-saves`, `landed`, `skipped-abandoned`, `built-on-ours`, `save-deferred`,
`hook-failed`.

**Branch states** (`stack[].state`): `unpublished`, `published`, `shared`, `replaced`, `orphaned`, `closed`, `landed`.

## Rules every command keeps

- **Global flags:** `--json`, `--at-op op` (reads only), `--no-update` and `-q` go before or after the command.
  `-C dir` and `--copy name` say where it runs, and go before it, as git's own `-C` does. After the command, `-C` is
  that command's own flag, so git's `commit -C <commit>` is a usage error, never a folder.
- **git verbs.** A git verb loom-vcs also has as a command runs as loom-vcs's own. A line for it that does not
  parse, such as one with a flag only git has, names `["loom-vcs", "help", "git", <verb>]` in `next` and carries the
  verb's `intents`, as below. Any other git verb people and agents type exits 2
  `dropped-command`, whatever its arguments: no argument is read, and no git line is ever answered with a step that
  acts. Its only `next` is `["loom-vcs", "help", "git", <verb>]`, and `intents` lists what the verb may mean, the most
  common first, as `{"intent", "command", "example", "effect"}`:
  - `intent` is what was meant, `command` the command that does it, and `effect` what it does where that differs
    from git;
  - `example` is a whole command line with `<placeholders>` to fill in. A `loom-vcs` example carries the caller's
    `-C` and `--copy` as given, so it acts where the caller's line would have;
  - when no command does it yet, `example` is `null` and `available` says when one comes;
  - a shell answer has `"kind": "shell"`, and is never a step; when `-C` was given, its `effect` names that folder;
  - an example only the owner can run has `"needs_owner": true`.

  `help git <verb>` prints the same list, and with `--json` gives it as `data.intents`, in the same shape, with
  `data.verb` and `data.kind` (`shared` or `dropped`). `help git` alone says how loom-vcs differs from git, lists
  what git users most often mean, and gives every verb's kind in `data.verbs`. A first word that is neither a command
  nor a git verb is a `usage` error that keeps the parser's suggestion and names `help git`.
- **Owner-only commands** (`gc`, `undo --any-actor`, `abandon --force`) need the owner present at the machine, through
  the operating system's presence check. No flag skips it. Where no check is available they refuse with exit 4
  `not-owner` and `needs_owner: true`.
- **From a folder an update retired**, only `status` and `save` run; the rest refuse with exit 4 `cwd-retired` and
  `next: ["cd", <copy>]`. The rule applies to where `-C` or `--copy` resolves: `-C` into a retired folder is still
  there, and `--copy` naming the copy reaches its live folder.
- **Hooks never fail the tool call.** A harness reads a hook's non-zero exit as "block the call" or "ignore the hook",
  so every `hook` command run around a tool call exits 0, and runs from a retired folder too. `hook pre-tool` denies
  only a call that may land in a folder an update retired, or in a current directory that no longer exists, with the
  command that runs it from the copy in the reason. When it cannot decide (no store, a bad line, a bug) it gives no
  decision: exit 0 and nothing on stdout, with why on stderr and any bug report kept. That leaves the call to the
  person's own permission rules; it is never an allow, and one loom-vcs bug never blocks every tool call. The other
  hooks answer with a `hook-failed` warning.
- **`resolve --confirm <path>`** accepts marker-like lines left in a resolved file as content. Until then `publish`
  refuses with exit 3 `markers-left`, whose `next` is that command.
- **Provenance is attribution, never authorization.** Who made a change is recorded from the session's binding;
  nothing is allowed or refused because of it.

## Copy backends

A copy backend keeps each copy's private area: its save journal, its build log and the records that let an operation
skip work. These rules hold for every backend, so that a loss never reads as "nothing changed".

**What a backend must survive.** The loss of any whole file or whole directory in a private area: a power cut, a
crash, or a person removing the area or any directory in it. Each loss must make the next operation do the work the
lost record would have let it skip. A single internal file hand-edited to look valid is out of scope, as git treats a
hand-edited object.

**Only trust is written down.** A record that lets an operation skip work must be trusted only while something that
vouches for it is there. Anything missing, torn, unreadable or from another boot must read as unknown, so a loss can
only add work, never take it away:

1. Only two steps may write a journal's `journal.ok`, each for a journal it wrote in the same call: `make_journal`,
   which only a create calls, under the copy lock, and which writes only where no journal is; and a save's reset of
   a journal it read as untrusted. A journal left without its token must stay `Unknown`, and `lock_copy` must never
   make a journal.
2. A save that reads an untrusted journal must reset it before it walks: a new journal under an id the read did not
   see, holding one `Unknown`, then its token. Where the journal's directory is gone, the reset must make it again. A
   reset that fails must leave the journal untrusted, and its save must walk and clear nothing.
3. A clear must only remove the entries its save read, numbered below where that read ended, from the journal with
   the id it read and only while that journal is trusted. It must never write `journal.ok`, make a journal or repair
   one.
4. `journal()` must write nothing and take no lock, so a hook appends before it waits for the copy. A hook must
   append only to a trusted journal, and remove `journal.ok` where it finds one untrusted. It must open the journal's
   directory for each append, after its write, never through a handle kept from before. Every way an append fails
   must remove `journal.ok` by path and return an error: its own, or the removal's when that fails too. Only a
   directory that is gone may be left as it is.
5. Every step under the journal's lock must reach the journal's files through the directory it locked, and must
   refuse a link in the directory's place.
6. A missing or unreadable epoch or captured record must make `written()` list that generation as written.
7. A missing or unreadable build log must make the backend list every generation in the area.

After any loss exactly one save walks the copy: the one whose reset made the journal trusted again. Restoring or
copying a journal's directory while it is in use is out of scope, as hand-editing is.
