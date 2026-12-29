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
file into the copy's private area, after a record of the bytes it saved. A later run frees the file only on a proof that
nothing can still write it, and only when the bytes it then reads are the saved ones; bytes that moved are backed up
first.

A proof reaches only as far as the machine that gives it. So a prune frees files only on a volume this machine alone
writes: a local file system (on Linux ext4, XFS, btrfs, tmpfs, f2fs, bcachefs or ZFS; on macOS APFS or HFS+ on a local
disk) that this machine does not export over NFS, by the kernel's server or by nfs-ganesha, whose configuration counts
as an export when loom cannot read it. On any other volume a prune keeps each retired generation whole: a network share
(NFS, SMB, CephFS), a folder a VM or container host shares in (virtiofs, 9p, vboxsf, Docker Desktop's bind mounts, WSL's
`/mnt/c`), any FUSE file system (sshfs, rclone), and an overlay. Exports are read at every run, so files set aside while
a volume was local are kept once it is exported. Creating a copy there and every prune report name the volume, the
reason, the space kept and the next step: put the copies on a local volume. A kept file whose stamp moved since it was
set aside is named by its path, so a late write is never unseen.

- On Linux the proof is a write lease, which the kernel grants only while no other open file description has the file, a
  writable mapping whose descriptor was closed included. It covers every process on this machine: any user, root, any
  container or namespace, a process that hides itself, a descriptor in flight, and a program that embeds loom. Each
  volume is tried once; one that does not grant leases as freeing needs them keeps generations. Linux frees nothing on a
  scan of processes.
- macOS gives leases to no ordinary process, so there the proof is a scan of this Mac's processes. A file is freed only
  when the scan saw every process of the copy's user, the files they hold as fileports included, none of them holds it,
  matched by its inode as well as its path, and no other user may write it: neither its group or other write bits nor
  an ACL allow it. A process is the user's when its effective user id is; one that runs as another user or root, `sudo`
  included, is passed over. A process of this user the kernel will not show, one whose user id cannot be read, and a
  scan from inside a sandbox keep the generation, and the report names each.
- Out of scope: opening, by its path, a file inside a copy's private area, which only loom writes; reaching a file with
  no open descriptor and opening it again, by a file handle (`open_by_handle_at`, macOS `/.vol` and `openbyid_np`) or
  through an `O_PATH` descriptor; writes below the file system, such as to the block device or by a second machine
  mounting the same disk; writing an overlay's layers directly. On macOS also: a process of another user or root that
  writes a file it opened before the copy was retired (`sudo cmd >> file`, or a file server of this Mac acting for
  another machine), a guest's writes through a VM's file server that holds no descriptor for the file, a memory entry a
  process made from a writable mapping and keeps after unmapping it, which no scan lists, and a descriptor in flight
  between processes when the scan runs.
- Not yet told apart: a volume this Mac shares over SMB. `sharing -l` lists the shares to an ordinary user, but loom
  does not read it yet. Not proven: whether gVisor answers `fstatfs` truthfully, and whether a lease in WSL2's home
  folder sees a write Windows makes there through 9p.
- A program that embeds loom shares its process. On Linux the lease sees what that program holds. On macOS the scan never
  counts loom's own process, so what the program holds is not seen.
- Hard links are safe: freeing one name of a file with several frees no bytes the others hold.
- The space a prune set aside and has not yet freed is reported, so freeing that lands one run later is never a
  surprise.
