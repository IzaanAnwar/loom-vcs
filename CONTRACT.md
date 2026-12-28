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
