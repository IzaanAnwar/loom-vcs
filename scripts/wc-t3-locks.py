#!/usr/bin/env python3
"""WC-T3: do flock, byte-range locks and SQLite in WAL mode work in a directory (a lazy working copy's mount)?

  python3 -I scripts/wc-t3-locks.py <dir>

Each check runs the competing holder in a second process, as two tools in one working copy would. Prints one line per
check and exits 1 if any fails. Writes only files named wc-t3-* in <dir> and removes them at the end.
"""
import fcntl
import multiprocessing as mp
import os
import sqlite3
import sys

DIR = sys.argv[1]


def path(name):
    return os.path.join(DIR, "wc-t3-" + name)


def hold(kind, name, ready, release):
    with open(path(name), "a+") as f:
        if kind == "flock":
            fcntl.flock(f, fcntl.LOCK_EX)
        else:
            fcntl.lockf(f, fcntl.LOCK_EX, 100, 0)
        ready.set()
        release.wait(30)


def try_lock(kind, name, start=0):
    with open(path(name), "a+") as f:
        try:
            if kind == "flock":
                fcntl.flock(f, fcntl.LOCK_EX | fcntl.LOCK_NB)
            else:
                fcntl.lockf(f, fcntl.LOCK_EX | fcntl.LOCK_NB, 10, start)
            return True
        except OSError:
            return False


def check_lock(kind):
    ready, release = mp.Event(), mp.Event()
    holder = mp.Process(target=hold, args=(kind, kind, ready, release))
    holder.start()
    if not ready.wait(30):
        holder.terminate()
        return False, "the holder never got its lock"
    blocked = not try_lock(kind, kind)
    free_range = try_lock(kind, kind, start=200) if kind == "range" else True
    release.set()
    holder.join(30)
    after = try_lock(kind, kind)
    ok = blocked and free_range and after
    return ok, f"second holder refused while held: {blocked}; other range free: {free_range}; free after release: {after}"


def sqlite_writer(n):
    db = sqlite3.connect(path("db.sqlite"), timeout=30)
    for i in range(n):
        db.execute("insert into t values (?)", (i,))
        db.commit()
    db.close()


def check_sqlite():
    db = sqlite3.connect(path("db.sqlite"), timeout=30)
    mode = db.execute("pragma journal_mode=wal").fetchone()[0]
    db.execute("create table if not exists t (v integer)")
    db.commit()
    writers = [mp.Process(target=sqlite_writer, args=(200,)) for _ in range(2)]
    for w in writers:
        w.start()
    for w in writers:
        w.join(120)
    count = db.execute("select count(*) from t").fetchone()[0]
    check = db.execute("pragma integrity_check").fetchone()[0]
    db.execute("pragma wal_checkpoint(truncate)")
    db.close()
    ok = mode == "wal" and count == 400 and check == "ok"
    return ok, f"journal_mode {mode}; rows {count} of 400 from two writer processes; integrity {check}"


def main():
    failed = False
    for name, fn in [("flock", lambda: check_lock("flock")), ("byte-range lock", lambda: check_lock("range")),
                     ("SQLite WAL", check_sqlite)]:
        try:
            ok, detail = fn()
        except Exception as e:  # a lock call that errors out is a failed check, reported as such
            ok, detail = False, f"error: {e!r}"
        failed |= not ok
        print(f"{'PASS' if ok else 'FAIL'} {name}: {detail}")
    for name in ["flock", "range", "db.sqlite", "db.sqlite-wal", "db.sqlite-shm"]:
        if os.path.exists(path(name)):
            os.remove(path(name))
    sys.exit(1 if failed else 0)


if __name__ == "__main__":
    mp.set_start_method("spawn")
    main()
