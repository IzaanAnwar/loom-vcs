//! The save journal of one copy: what hooks report written, kept until a save that read it is published.
//!
//! A hook appends the paths its tool call wrote before it saves, so a save that defers, or a process that dies, leaves
//! them for the next save. A save reads every open entry, captures those paths, and clears through the last entry it
//! read only once what it captured is published, or once it found nothing to publish.
//!
//! The file is `journal` in a directory the backend gives each copy, guarded by `journal.lock`. A clear writes the
//! entries it keeps to a new file and renames it in, so an appender takes the lock first and only then opens
//! `journal` by path, never a file it opened before. Entries are numbered from a counter that only grows, across
//! clears too, so a clear drops exactly the entries the save read, whatever was appended or cut since.
//!
//! An entry is flushed with a plain `fsync`, which on macOS stays in the drive's cache. The header names the boot it
//! was written in, and every entry is CRC-checked: after a power cut, a torn entry or a header from another boot reads
//! as `Dirty::Unknown`, so the next save walks the whole copy instead of trusting hints that may be gone.

use std::fs::{File, OpenOptions};
use std::io::{Read as _, Seek as _, SeekFrom, Write as _};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use super::dirty::{Dirty, Touched};
use super::ids::GenId;
use crate::engine::store_git::durable;
use crate::{Error, Result};

/// The open entries of a journal, as one `Dirty`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Open {
    pub dirty: Dirty,
    /// The number of the last entry read: `clear_through` drops it and every one before it. Zero when none was.
    pub through: u64,
}

/// Where a copy's save journal lives.
pub trait Journal {
    /// Appends `dirty`; an empty set appends nothing. Paths already open are appended again: a save may have read
    /// the open entry already, and its clear drops it.
    fn append(&mut self, dirty: &Dirty) -> Result<()>;
    /// Every entry appended and not cleared yet.
    fn open(&mut self) -> Result<Open>;
    /// Drops the entries numbered up to `through`; later ones stay open.
    fn clear_through(&mut self, through: u64) -> Result<()>;
}

const MAGIC: &[u8; 4] = b"lvj1";
const JOURNAL: &str = "journal";
const LOCK: &str = "journal.lock";
const PATHS: u8 = 0;
const UNKNOWN: u8 = 1;
/// The longest boot identifier a header holds.
const BOOT_MAX: usize = 64;

/// A journal in a file of its own.
pub struct FileJournal {
    dir: PathBuf,
    boot: Vec<u8>,
}

impl FileJournal {
    /// The journal in `dir`, which must exist.
    pub fn at(dir: &Path) -> Self {
        Self { dir: dir.to_path_buf(), boot: boot_id() }
    }

    /// Makes an empty journal in `dir`, durably, for a copy made there. A journal that is not there later, or is
    /// empty, was lost to a power cut, and reads as `Unknown`.
    pub fn make(dir: &Path) -> Result<Self> {
        let journal = Self::at(dir);
        durable::write_atomic(&journal.path(), &header(0, &journal.boot))?;
        Ok(journal)
    }

    /// The journal in `dir` as read in the boot `boot`; `at` reads in the boot the machine is in.
    pub fn in_boot(dir: &Path, boot: &[u8]) -> Self {
        Self { dir: dir.to_path_buf(), boot: boot.to_vec() }
    }

    fn path(&self) -> PathBuf {
        self.dir.join(JOURNAL)
    }

    /// Holds the journal's lock while `f` runs on the file now at `journal`, made if there is none.
    fn locked<T>(&self, f: impl FnOnce(&mut File) -> Result<T>) -> Result<T> {
        let lock_path = self.dir.join(LOCK);
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&lock_path)
            .map_err(Error::io(lock_path.display()))?;
        lock.lock().map_err(Error::io(lock_path.display()))?;
        let path = self.path();
        let made = !path.exists();
        let mut file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&path)
            .map_err(Error::io(path.display()))?;
        if made {
            durable::sync_dir(&self.dir)?;
        }
        f(&mut file)
    }

    fn read(&self, file: &mut File) -> Result<Read> {
        let mut bytes = vec![];
        file.seek(SeekFrom::Start(0)).map_err(Error::io(self.path().display()))?;
        file.read_to_end(&mut bytes).map_err(Error::io(self.path().display()))?;
        Ok(Read::parse(&bytes, &self.boot))
    }

    /// Writes `header` and `entries` as the whole journal, through a new file renamed in. Not made durable here: a
    /// clear that a power cut loses leaves entries a save already holds, saved again, and one torn by the cut reads
    /// as `Unknown`.
    fn replace(&self, next: u64, entries: &[Entry]) -> Result<()> {
        let mut bytes = header(next, &self.boot);
        for entry in entries {
            bytes.extend(entry.encode());
        }
        let path = self.path();
        let tmp = self.dir.join(".journal.tmp");
        File::create(&tmp).and_then(|mut file| file.write_all(&bytes)).map_err(Error::io(tmp.display()))?;
        durable::sync_file(&tmp)?;
        std::fs::rename(&tmp, &path).map_err(Error::io(path.display()))?;
        durable::sync_dir(&self.dir)
    }
}

impl Journal for FileJournal {
    fn append(&mut self, dirty: &Dirty) -> Result<()> {
        if dirty.is_nothing() {
            return Ok(());
        }
        self.locked(|file| {
            let read = self.read(file)?;
            let number = read.next.max(now_micros());
            if !read.trusted() {
                // What a torn entry or another boot's entries said may be lost: an `Unknown` first makes the next
                // save walk the copy.
                let mut entries = read.entries;
                entries.push(Entry { number, dirty: Dirty::Unknown });
                entries.push(Entry { number: number + 1, dirty: dirty.clone() });
                return self.replace(number + 2, &entries);
            }
            let path = self.path();
            file.seek(SeekFrom::Start(read.end as u64)).map_err(Error::io(path.display()))?;
            file.write_all(&Entry { number, dirty: dirty.clone() }.encode()).map_err(Error::io(path.display()))?;
            durable::sync_file(&path)
        })
    }

    fn open(&mut self) -> Result<Open> {
        self.locked(|file| Ok(self.read(file)?.open()))
    }

    fn clear_through(&mut self, through: u64) -> Result<()> {
        self.locked(|file| {
            let read = self.read(file)?;
            let drops = read.entries.iter().any(|entry| entry.number <= through);
            if !drops && read.trusted() {
                return Ok(());
            }
            let next = read.next.max(through + 1);
            let mut kept: Vec<Entry> = read.entries.into_iter().filter(|entry| entry.number > through).collect();
            // A tear, or a header gone, may have taken an entry appended after the save read the journal, naming a
            // path the save never read: an `Unknown` makes the next save walk. A header from another boot is written
            // again in this one and needs none: a power cut since the save read the journal would have ended the save.
            if read.torn {
                kept.push(Entry { number: next, dirty: Dirty::Unknown });
                return self.replace(next + 1, &kept);
            }
            self.replace(next, &kept)
        })
    }
}

/// One numbered entry.
struct Entry {
    number: u64,
    dirty: Dirty,
}

impl Entry {
    /// Number, payload length and CRC, then the payload: a kind byte, and for paths each generation and path.
    fn encode(&self) -> Vec<u8> {
        let mut payload = vec![];
        match &self.dirty {
            Dirty::Unknown => payload.push(UNKNOWN),
            Dirty::Paths(paths) => {
                payload.push(PATHS);
                for touched in paths {
                    payload.extend(touched.generation.0.to_be_bytes());
                    payload.extend((touched.path.len() as u32).to_be_bytes());
                    payload.extend(touched.path.as_bytes());
                }
            }
        }
        let mut out = self.number.to_be_bytes().to_vec();
        out.extend((payload.len() as u32).to_be_bytes());
        let mut crc = crc32fast::Hasher::new();
        crc.update(&out);
        crc.update(&payload);
        out.extend(crc.finalize().to_be_bytes());
        out.extend(payload);
        out
    }

    /// The entry at the start of `bytes` and its length; `None` when it is torn or damaged.
    fn decode(bytes: &[u8]) -> Option<(Self, usize)> {
        let number = u64::from_be_bytes(bytes.get(..8)?.try_into().ok()?);
        let len = u32::from_be_bytes(bytes.get(8..12)?.try_into().ok()?) as usize;
        let crc = u32::from_be_bytes(bytes.get(12..16)?.try_into().ok()?);
        let payload = bytes.get(16..16usize.checked_add(len)?)?;
        let mut hasher = crc32fast::Hasher::new();
        hasher.update(&bytes[..12]);
        hasher.update(payload);
        if hasher.finalize() != crc {
            return None;
        }
        let dirty = match payload.split_first()? {
            (&UNKNOWN, []) => Dirty::Unknown,
            (&PATHS, mut rest) => {
                let mut paths = std::collections::BTreeSet::new();
                while !rest.is_empty() {
                    let generation = GenId(u64::from_be_bytes(rest.get(..8)?.try_into().ok()?));
                    let len = u32::from_be_bytes(rest.get(8..12)?.try_into().ok()?) as usize;
                    let path = std::str::from_utf8(rest.get(12..12usize.checked_add(len)?)?).ok()?;
                    paths.insert(Touched { generation, path: path.to_string() });
                    rest = &rest[12 + len..];
                }
                Dirty::Paths(paths)
            }
            _ => return None,
        };
        Some((Self { number, dirty }, 16 + len))
    }
}

/// A journal file as read.
struct Read {
    /// The number the next entry takes at least.
    next: u64,
    entries: Vec<Entry>,
    /// Where the next entry goes: after the last whole one, or after the header.
    end: usize,
    /// The header is whole and from this boot.
    this_boot: bool,
    /// Bytes follow the last whole entry.
    torn: bool,
}

impl Read {
    fn parse(bytes: &[u8], boot: &[u8]) -> Self {
        let mut read = Self { next: 0, entries: vec![], end: 0, this_boot: false, torn: true };
        // Missing, empty or torn, the header was lost with whatever followed it.
        let Some((next, written_in, mut at)) = parse_header(bytes) else { return read };
        read.torn = false;
        read.next = next;
        read.this_boot = written_in == boot;
        while at < bytes.len() {
            let Some((entry, len)) = Entry::decode(&bytes[at..]) else {
                read.torn = true;
                break;
            };
            read.next = read.next.max(entry.number + 1);
            read.entries.push(entry);
            at += len;
        }
        read.end = at;
        read
    }

    /// Whether every entry appended is here to read: nothing torn, nothing from a boot whose flushes may be gone.
    fn trusted(&self) -> bool {
        self.this_boot && !self.torn
    }

    fn open(&self) -> Open {
        let through = self.entries.last().map_or(0, |entry| entry.number);
        let dirty = match self.trusted() {
            false => Dirty::Unknown,
            true => self.entries.iter().fold(Dirty::nothing(), |all, entry| all.with(&entry.dirty)),
        };
        Open { dirty, through }
    }
}

/// The magic, the number the next entry takes at least, the boot it was written in, and a CRC of all three.
fn header(next: u64, boot: &[u8]) -> Vec<u8> {
    let mut out = MAGIC.to_vec();
    out.extend(next.to_be_bytes());
    out.push(boot.len() as u8);
    out.extend(boot);
    let crc = crc32fast::hash(&out);
    out.extend(crc.to_be_bytes());
    out
}

/// The header's next number, its boot, and where the entries start.
fn parse_header(bytes: &[u8]) -> Option<(u64, &[u8], usize)> {
    if bytes.get(..4)? != MAGIC {
        return None;
    }
    let next = u64::from_be_bytes(bytes.get(4..12)?.try_into().ok()?);
    let boot_len = *bytes.get(12)? as usize;
    let boot = bytes.get(13..13 + boot_len)?;
    let end = 13 + boot_len;
    let crc = u32::from_be_bytes(bytes.get(end..end + 4)?.try_into().ok()?);
    (crc32fast::hash(&bytes[..end]) == crc).then_some((next, boot, end + 4))
}

/// A floor for entry numbers, so they keep growing after a header is lost with the number it kept.
fn now_micros() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |since| since.as_micros() as u64)
}

/// The boot the machine is in, where the system names one; otherwise empty, and every boot looks the same. Windows
/// names none, and its flush reaches the disk.
fn boot_id() -> Vec<u8> {
    let mut id = boot_id_of_system();
    id.truncate(BOOT_MAX);
    id
}

#[cfg(target_vendor = "apple")]
fn boot_id_of_system() -> Vec<u8> {
    let mut buf = [0u8; 128];
    let mut len = buf.len();
    // SAFETY: the name is NUL-terminated, and `buf` holds `len` bytes, which the call writes at most.
    let done = unsafe {
        libc::sysctlbyname(c"kern.bootsessionuuid".as_ptr(), buf.as_mut_ptr().cast(), &mut len, std::ptr::null_mut(), 0)
    };
    match done {
        0 => buf[..len].iter().copied().take_while(|byte| *byte != 0).collect(),
        _ => vec![],
    }
}

#[cfg(target_os = "linux")]
fn boot_id_of_system() -> Vec<u8> {
    std::fs::read("/proc/sys/kernel/random/boot_id").unwrap_or_default().trim_ascii().to_vec()
}

#[cfg(not(any(target_vendor = "apple", target_os = "linux")))]
fn boot_id_of_system() -> Vec<u8> {
    vec![]
}

#[cfg(test)]
mod tests;
