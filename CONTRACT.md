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

## Pruning: what a prune never loses

A prune saves a retired generation's files before it frees them. It frees a saved file in two runs. First it renames the
file into the copy's private area, after a record of the bytes it saved. A later run frees the file only while it
holds a write lease on it and only when the bytes it then reads are the saved ones; bytes that moved are backed up
first. The kernel grants that lease only while no other open file description has the file, a writable mapping whose
descriptor was closed included, so it covers every process: any user, root, any namespace, a process that hides itself
from others, a sandboxed one, and a program that embeds loom.

- Where the volume grants no such lease, as each volume is tried once to find out, a prune frees a file only when a
  scan of the processes saw every process of the copy's user, none of them can write it, and no other user may write
  it: neither its group or other write bits nor an ACL allow it. A process is the user's when its effective user id
  is; one that runs as another user or root, a setuid program such as `sudo` included, is passed over. A process of
  this user the kernel will not show, one whose user id cannot be read, and a scan from inside a sandbox keep the
  generation, and the report names each such process and what the kernel refused. On Linux the report also gives the
  next step: put the copies' area on a volume that grants leases, a local ext4, XFS or btrfs. Linux volumes without
  leases (NFS, FUSE, leases turned off) are rare, and on them loom keeps a generation rather than risk a write. A
  process of the user that the kernel shows to no one, such as `systemd --user` and its `(sd-pam)` on most Linux
  systems, keeps every generation on such a volume for as long as it runs: loom trusts no process by its name. macOS
  gives leases to no ordinary process, so there the scan is the only guard.
- Out of scope: opening, by its path, a file inside a copy's private area, which only loom writes; `open_by_handle_at`;
  privileged writes that bypass paths, such as raw writes to the block device; and, where the volume grants no lease,
  a process of another user or root that writes a file it opened before the copy was retired, a descriptor the user's
  shell handed to `sudo` included, as in `sudo cmd >> file`.
- A program that embeds loom shares its process. Where the volume grants leases, the lease sees what that program
  holds. Where it does not, the scan never counts loom's own process, so what the program holds is not seen.
- Hard links are safe: freeing one name of a file with several frees no bytes the others hold.
- The space a prune set aside and has not yet freed is reported, so freeing that lands one run later is never a
  surprise.
