"""Prints whether Linux grants a write lease on a file, for CI evidence steps.

Usage: lease.py <file> <when> [--map]

With --map it first maps the file shared and writable and closes that descriptor, so only the mapping holds it.
"""

import errno
import fcntl
import mmap
import os
import sys

F_SETLEASE = 1024
F_WRLCK = 1


def main() -> None:
    path, when = sys.argv[1], sys.argv[2]
    mapping = None
    if "--map" in sys.argv[3:]:
        fd = os.open(path, os.O_RDWR)
        mapping = mmap.mmap(fd, os.fstat(fd).st_size, mmap.MAP_SHARED, mmap.PROT_READ | mmap.PROT_WRITE)
        os.close(fd)
    fd = os.open(path, os.O_RDONLY)
    try:
        fcntl.fcntl(fd, F_SETLEASE, F_WRLCK)
        print(f"evidence: a write lease {when}: granted")
    except OSError as e:
        print(f"evidence: a write lease {when}: not granted ({errno.errorcode.get(e.errno, e.errno)})")
    finally:
        os.close(fd)
        if mapping is not None:
            mapping.close()


if __name__ == "__main__":
    main()
