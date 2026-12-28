# loom-vcs command contract

Planned contract. No command ships yet, and everything here may change until the first release.

Every command is to print human text by default and one JSON object with `--json`. From the first release, JSON field
names are stable within a major version; new fields may be added.

## Exit codes

| Code | Meaning |
|---|---|
| 0 | Done |
| 2 | Usage error |
| 3 | Conflict: the conflicted paths are printed |
| 4 | Refused by policy: the rule and the supported path are printed |
| 5 | Stale: the store moved underneath the command; run it again |
| 6 | Remote refused: lease failed, protected branch or network |
| 7 | Disk: free space is below the floor; the message names what can be closed |

No command ships yet: this records the planned contract, and commands are added here as they ship.

## Copy backends

A copy backend keeps each copy's private area: its save journal, its build log and the records that let an operation
skip work. These rules hold for every backend, so that a loss never reads as "nothing changed".

**What a backend must survive.** The loss of any whole file or whole directory in a private area: a power cut, a
crash, or a person removing the area or any directory in it. Each loss must make the next operation do the work the
lost record would have let it skip. A single internal file hand-edited to look valid is out of scope, as git treats a
hand-edited object.

**Missing means unknown.** Only the operation that makes a thing may write its clean state, and only where none is.
Every other reader reads a missing or unreadable record as unknown, and never writes a clean one in its place:

1. `lock_copy` must make the private area's directory when it is gone, before a save reads its journal, and never a
   journal. A clear can write nothing into a directory that is gone, so without it every save would walk.
2. Only a create calls `make_journal`, under the copy lock and before the copy is at its name. It only adds: the marks
   directory first, then the journal, each only where none is. A create run again, or finished by a recovery, leaves a
   journal that is there as it is.
3. `journal()` writes nothing and takes no lock, so a hook appends before it waits for the copy. A journal, its
   directory or its marks directory that is missing reads as `Unknown`.
4. A missing or unreadable epoch or captured record makes `written()` list that generation as written.
5. A missing or unreadable build log makes the backend list every generation in the area.

The known state comes back only through the save that read the loss and walked the copy: its clear writes the journal
again with an `Unknown` first and makes the marks directory again, so after a loss at most two saves walk the copy.
