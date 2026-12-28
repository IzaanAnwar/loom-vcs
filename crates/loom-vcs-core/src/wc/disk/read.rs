//! Reading one entry the way a capture trusts: opened once without following a link, matched by identity against the
//! entry the walk listed, read, and stat'ed again. A writer between the two stats makes it try again; after three
//! tries the path is busy and keeps its previous value.

use std::ffi::CStr;
use std::io::{self, Read as _};
use std::os::unix::fs::MetadataExt;

use super::sys::{Dir, Kind, Stat};
use crate::lanes::history::{File, FileKind};

const TRIES: usize = 3;
/// The largest ignore file read; a larger one is not a list of patterns.
const MAX_IGNORE_FILE: u64 = 1 << 20;

/// What a read found.
#[derive(Debug)]
pub enum Read {
    /// The file as read, unchanged across the read, and its stat across it.
    File(File, Stat),
    /// It kept changing while read, or could not be opened: its previous value stands.
    Busy,
    /// It is no longer there, or is no longer a file or a link.
    Gone,
}

/// Reads `name` in `dir`, which the walk listed with `listed`.
pub fn read_entry(dir: &Dir, name: &CStr, listed: &Stat) -> io::Result<Read> {
    let mut expected = *listed;
    for _ in 0..TRIES {
        let attempt = match expected.kind {
            Kind::File => read_file(dir, name, &expected)?,
            Kind::Symlink => read_link(dir, name, &expected)?,
            Kind::Dir | Kind::Special => return Ok(Read::Gone),
        };
        if let Some(read) = attempt {
            return Ok(read);
        }
        match dir.stat_at(name)? {
            Some(now) => expected = now,
            None => return Ok(Read::Gone),
        }
    }
    Ok(Read::Busy)
}

#[cfg(feature = "test-fault")]
thread_local! {
    static OPENED: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
}

/// Runs `f` and returns, with its result, how many times it opened a regular file to read it on this thread.
#[cfg(feature = "test-fault")]
pub fn counting_reads<T>(f: impl FnOnce() -> T) -> (T, usize) {
    OPENED.with(|n| n.set(Some(0)));
    let out = f();
    (out, OPENED.with(|n| n.take()).unwrap_or(0))
}

/// One try at a regular file: `None` when it changed under the read.
fn read_file(dir: &Dir, name: &CStr, expected: &Stat) -> io::Result<Option<Read>> {
    #[cfg(feature = "test-fault")]
    OPENED.with(|n| n.set(n.get().map(|n| n + 1)));
    let mut file = match dir.open_file_at(name) {
        Ok(file) => file,
        Err(e) if super::sys::is_missing(&e) || super::sys::is_link_or_not_dir(&e) => return Ok(None),
        Err(e) if e.raw_os_error() == Some(libc::EACCES) => return Ok(Some(Read::Busy)),
        Err(e) => return Err(e),
    };
    let before = file.metadata()?;
    if before.ino() != expected.ino || before.dev() != expected.dev || !before.is_file() {
        return Ok(None);
    }
    let mut bytes = Vec::with_capacity(before.len() as usize);
    file.read_to_end(&mut bytes)?;
    let after = file.metadata()?;
    let same = |a: &std::fs::Metadata, b: &std::fs::Metadata| {
        (a.len(), a.mtime(), a.mtime_nsec(), a.ctime(), a.ctime_nsec(), a.mode())
            == (b.len(), b.mtime(), b.mtime_nsec(), b.ctime(), b.ctime_nsec(), b.mode())
    };
    if !same(&before, &after) || bytes.len() as u64 != after.len() {
        return Ok(None);
    }
    let kind = if after.mode() & 0o111 != 0 { FileKind::Executable } else { FileKind::Normal };
    Ok(Some(Read::File(File { kind, bytes: bytes.into() }, Stat::from(&after))))
}

/// One try at a link: its target, read between two stats that agree.
fn read_link(dir: &Dir, name: &CStr, expected: &Stat) -> io::Result<Option<Read>> {
    let target = match dir.read_link_at(name) {
        Ok(target) => target,
        Err(e) if super::sys::is_missing(&e) || e.raw_os_error() == Some(libc::EINVAL) => return Ok(None),
        Err(e) => return Err(e),
    };
    match dir.stat_at(name)? {
        Some(now) if now == *expected => {
            Ok(Some(Read::File(File { kind: FileKind::Symlink, bytes: target.into() }, now)))
        }
        _ => Ok(None),
    }
}

/// Reads a small regular file such as an ignore file; `None` when there is none. A link is not followed.
pub fn read_small(dir: &Dir, name: &CStr) -> io::Result<Option<Vec<u8>>> {
    let Some(stat) = dir.stat_at(name)? else { return Ok(None) };
    if stat.kind != Kind::File || stat.size > MAX_IGNORE_FILE {
        return Ok(None);
    }
    match read_entry(dir, name, &stat)? {
        Read::File(file, _) => Ok(Some(file.bytes.into_vec())),
        Read::Busy | Read::Gone => Ok(None),
    }
}
