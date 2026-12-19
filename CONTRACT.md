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
